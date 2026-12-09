//! Catch-up 3, engine gap 2: the untrusted manifest tiers of rippled 3.5.0, as `xrplf/quantum` @ab285170bf ("Q5") has
//! them (`3d0dfea` "Admit and evict untrusted manifests by validation activity", `1d952bd` "Bound manifest intake").
//! Every test of xrpld's own `ManifestCacheTiers` suite (Q5 `src/tests/libxrpl/server/ManifestCache.cpp`), in the same
//! order, with the same bound (3 live, 12 probation, 30 remembered signers), the same steps and the same expectations,
//! run against the engine's [`ManifestCache`] with [`UntrustedRules::Tiers`] and a manual clock; then what the engine
//! adds around it (the gossip report, the ledger read, the profile's rules, the process's hooks).
//!   cargo test -p xrpl-node --features pq --test pq_manifest_tiers -- --nocapture --test-threads 1
//! Keys as xrpld's suite makes them: an Ed25519 master and a secp256k1 signing key, a new signing key at each rotation.
#![cfg(feature = "pq")]

use std::collections::HashSet;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use xrpl_core::crypto::{ed25519, secp256k1, signing::sha512_half};
use xrpl_node::manifests::{
    self, Cap, Clock, Disposition, ManifestCache, ManualClock, Source, Tier, UntrustedRules, LIVENESS_WINDOW,
    PROBATION_MULTIPLIER, RECENT_VALIDATORS_MULTIPLIER, UNTRUSTED_SWEEP_MIN_INTERVAL, UNTRUSTED_UPDATE_MIN_INTERVAL,
};
use xrpl_node::pq::{self, Profile};

static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    pq::force_profile(None);
    pq::force_quantum(None);
    pq::force_on_chain_manifests(None);
    manifests::reset();
    g
}

// ---- xrpld's fixture ----------------------------------------------------------------------------------------------

fn vl(len: usize) -> Vec<u8> {
    assert!(len <= 192);
    vec![len as u8]
}

/// A fresh 16-byte seed per key, as xrpld's `randomSecretKey`/`randomKeyPair` give a fresh key each time.
fn seed() -> [u8; 16] {
    static N: AtomicU32 = AtomicU32::new(1);
    let mut s = [0x3Cu8; 16];
    s[..4].copy_from_slice(&N.fetch_add(1, Ordering::Relaxed).to_be_bytes());
    s
}

/// xrpld's `Validator`: an Ed25519 master key and a secp256k1 signing key, replaced at each rotation.
struct Validator {
    master_sk: Vec<u8>,
    master: Vec<u8>,
    signing_sk: Vec<u8>,
    signing: Vec<u8>,
}

impl Validator {
    fn new() -> Self {
        let (master_sk, master) = ed25519::derive_keypair(&seed()).map(|(s, p)| (s.to_vec(), p)).unwrap();
        let (signing_sk, signing) = secp256k1::derive_keypair(&seed()).map(|(s, p)| (s.to_vec(), p)).unwrap();
        Validator { master_sk, master, signing_sk, signing }
    }

    /// The manifest at `seq`, signed by both keys over `MAN\0` ‖ fields (a revocation by the master alone).
    fn manifest(&self, seq: u32) -> Vec<u8> {
        let mut f = vec![0x24];
        f.extend_from_slice(&seq.to_be_bytes());
        f.push(0x71);
        f.extend(vl(self.master.len()));
        f.extend_from_slice(&self.master);
        let revocation = seq == u32::MAX;
        if !revocation {
            f.push(0x73);
            f.extend(vl(self.signing.len()));
            f.extend_from_slice(&self.signing);
        }
        let pre = [b"MAN\0".as_slice(), &f].concat();
        if !revocation {
            let es = secp256k1::sign(&self.signing_sk, &sha512_half(&pre)).unwrap();
            f.push(0x76);
            f.extend(vl(es.len()));
            f.extend_from_slice(&es);
        }
        let ms = ed25519::sign(&self.master_sk, &pre).unwrap();
        f.extend([0x70, 0x12]);
        f.extend(vl(ms.len()));
        f.extend_from_slice(&ms);
        f
    }

    fn revocation(&self) -> Vec<u8> {
        self.manifest(u32::MAX)
    }

    /// A new signing key, as a validator does when it rotates.
    fn rotate(&mut self) {
        let (sk, pk) = secp256k1::derive_keypair(&seed()).map(|(s, p)| (s.to_vec(), p)).unwrap();
        self.signing_sk = sk;
        self.signing = pk;
    }
}

const K_MAX: usize = 3;
const K_PROBATION: usize = K_MAX * PROBATION_MULTIPLIER;
const K_RECENT: usize = K_MAX * RECENT_VALIDATORS_MULTIPLIER;
const CAPPED: Cap = Cap::Capped;
const UNCAPPED: Cap = Cap::Uncapped;
use Disposition::{Accepted, AcceptedProbation, UntrustedCapacity, UntrustedThrottled};

/// `ManifestCacheTiers`: a cache of bound 3 on a manual clock, and the suite's helpers.
struct Tiers {
    clock: ManualClock,
    cache: ManifestCache,
}

impl Tiers {
    fn new() -> Self {
        let clock = ManualClock::default();
        let cache = ManifestCache::with_limits(K_MAX, Some(UntrustedRules::Tiers), Clock::Manual(clock.clone()));
        Tiers { clock, cache }
    }
    fn advance(&self, d: Duration) {
        self.clock.advance(d);
    }
    fn apply(&mut self, m: Vec<u8>, cap: Cap) -> Disposition {
        self.cache.apply(&m, cap, Source::Gossip)
    }
    fn note(&mut self, v: &Validator) -> Option<Vec<u8>> {
        self.cache.note_key_use(&v.signing)
    }
    /// `tierOf`: the master must be held; its tier, or None for an untiered one.
    fn tier(&self, v: &Validator) -> Option<Tier> {
        assert!(self.cache.held(&v.master).is_some(), "master key not cached");
        self.cache.tier_of(&v.master)
    }
    fn cached(&self, v: &Validator) -> bool {
        self.cache.held(&v.master).is_some_and(|h| !h.revoked())
    }
    fn size(&self) -> usize {
        self.cache.len()
    }
    fn seq(&self) -> u64 {
        self.cache.served_sequence()
    }
    /// `getMasterKey(signing) == master`.
    fn resolves(&self, signing: &[u8], v: &Validator) -> bool {
        self.cache.master_of(signing) == Some(v.master.as_slice())
    }
    /// Promote a probation key by feeding a validation from its signing key.
    fn promote(&mut self, v: &Validator) {
        assert_eq!(self.apply(v.manifest(0), CAPPED), AcceptedProbation);
        assert!(self.note(v).is_some());
        assert_eq!(self.tier(v), Some(Tier::Live));
    }
    /// A new key whose validation arrived first.
    fn admit_validated(&mut self, v: &Validator) -> Disposition {
        assert!(self.note(v).is_none());
        self.apply(v.manifest(0), CAPPED)
    }
    /// Fill the live tier directly, leaving probation untouched.
    fn fill_live(&mut self, vs: &[Validator]) {
        for v in vs {
            assert_eq!(self.admit_validated(v), Accepted);
            assert_eq!(self.tier(v), Some(Tier::Live));
        }
    }
}

fn validators(n: usize) -> Vec<Validator> {
    (0..n).map(|_| Validator::new()).collect()
}

const MIN: Duration = Duration::from_secs(60);

// ---- xrpld's tests, one for one ---------------------------------------------------------------------------------------

#[test]
fn dispositions_and_the_production_bound() {
    assert_eq!(Disposition::AcceptedProbation.name(), "AcceptedProbation");
    assert_eq!(Disposition::UntrustedThrottled.name(), "UntrustedThrottled");
    assert!(AcceptedProbation.stored() && UntrustedThrottled.stored() && Accepted.stored());
    assert!(!UntrustedCapacity.stored() && !Disposition::Stale.stored());
    // default_cap_uses_production_constant
    assert_eq!(manifests::MAX_UNTRUSTED, 300);
    assert_eq!((PROBATION_MULTIPLIER, RECENT_VALIDATORS_MULTIPLIER), (4, 10));
    assert_eq!((UNTRUSTED_UPDATE_MIN_INTERVAL, LIVENESS_WINDOW, UNTRUSTED_SWEEP_MIN_INTERVAL), (MIN, 60 * MIN, Duration::from_secs(10)));
}

/// A1: a new capped key lands in probation, resolvable but not counted in seq_.
#[test]
fn first_sight_capped_enters_probation() {
    let mut t = Tiers::new();
    let v = Validator::new();
    let seq = t.seq();
    assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    assert_eq!(t.seq(), seq);
    assert!(t.resolves(&v.signing, &v));
    assert_eq!(t.cache.held(&v.master).and_then(|h| h.signing_key.clone()), Some(v.signing.clone()));
    assert_eq!(t.cache.held(&v.master).map(|h| h.sequence), Some(0));
    assert_eq!(t.tier(&v), Some(Tier::Probation));
}

/// A2: a validation seen before the manifest earns a live slot on arrival.
#[test]
fn first_sight_recently_validated_is_live() {
    let mut t = Tiers::new();
    let v = Validator::new();
    assert!(t.note(&v).is_none());
    let seq = t.seq();
    assert_eq!(t.apply(v.manifest(0), CAPPED), Accepted);
    assert!(t.seq() > seq);
    assert_eq!(t.tier(&v), Some(Tier::Live));
}

/// A2 fallback: a validation older than the liveness window does not count.
#[test]
fn first_sight_expired_validation_enters_probation() {
    let mut t = Tiers::new();
    let v = Validator::new();
    assert!(t.note(&v).is_none());
    t.advance(LIVENESS_WINDOW);
    assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    assert_eq!(t.tier(&v), Some(Tier::Probation));
}

/// A1 at capacity, F3: with live and probation full, a flood of new keys that never validate is refused before the
/// signature check and displaces nothing; a new key that has validated enters probation and displaces the oldest.
#[test]
fn probation_displaces_oldest() {
    let mut t = Tiers::new();
    let live = validators(K_MAX);
    t.fill_live(&live);
    let vs = validators(K_PROBATION);
    for v in &vs {
        assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    }
    let seq = t.seq();
    let flood = validators(K_PROBATION);
    for v in &flood {
        assert_eq!(t.apply(v.manifest(0), CAPPED), UntrustedCapacity);
        assert!(!t.cached(v));
    }
    assert_eq!(t.seq(), seq);
    assert_eq!(t.size(), K_MAX + K_PROBATION);
    for v in &vs {
        assert_eq!(t.tier(v), Some(Tier::Probation));
    }
    let validated = Validator::new();
    assert_eq!(t.admit_validated(&validated), AcceptedProbation);
    assert_eq!(t.seq(), seq);
    assert_eq!(t.size(), K_MAX + K_PROBATION);
    assert!(!t.cached(&vs[0]));
    assert_eq!(t.cache.master_of(&vs[0].signing), None, "the evicted manifest's signing key resolves no more");
    assert_eq!(t.tier(&validated), Some(Tier::Probation));
    // The displaced key is refused until it validates again, then re-enters as first sight.
    assert_eq!(t.apply(vs[0].manifest(0), CAPPED), UntrustedCapacity);
    assert_eq!(t.admit_validated(&vs[0]), AcceptedProbation);
    assert!(!t.cached(&vs[1]));
    assert_eq!(t.seq(), seq);
}

/// A3, A4: an update inside the interval is stored (resolvable, not counted in seq_); after the interval a probation
/// key stays in probation.
#[test]
fn probation_update_throttled() {
    let mut t = Tiers::new();
    let mut v = Validator::new();
    assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    let first_signing = v.signing.clone();
    v.rotate();
    let seq = t.seq();
    assert_eq!(t.apply(v.manifest(1), CAPPED), UntrustedThrottled);
    assert_eq!(t.seq(), seq);
    assert_eq!(t.cache.held(&v.master).map(|h| h.sequence), Some(1));
    assert_eq!(t.cache.held(&v.master).and_then(|h| h.signing_key.clone()), Some(v.signing.clone()));
    assert_eq!(t.cache.master_of(&first_signing), None);
    assert_eq!(t.tier(&v), Some(Tier::Probation));
    // The throttled store does not move the window: still inside it.
    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL / 2);
    v.rotate();
    assert_eq!(t.apply(v.manifest(2), CAPPED), UntrustedThrottled);
    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL / 2);
    v.rotate();
    assert_eq!(t.apply(v.manifest(3), CAPPED), AcceptedProbation);
    assert_eq!(t.seq(), seq);
    assert_eq!(t.cache.held(&v.master).map(|h| h.sequence), Some(3));
    assert_eq!(t.tier(&v), Some(Tier::Probation));
}

/// A4: an update does not refresh a probation key's place in the order, so the oldest unvalidated key is still the one
/// displaced.
#[test]
fn probation_update_keeps_order() {
    let mut t = Tiers::new();
    let live = validators(K_MAX);
    t.fill_live(&live);
    let mut vs = validators(K_PROBATION);
    for v in &vs {
        assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    }
    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL);
    vs[0].rotate();
    assert_eq!(t.apply(vs[0].manifest(1), CAPPED), AcceptedProbation);
    let fresh = Validator::new();
    assert_eq!(t.admit_validated(&fresh), AcceptedProbation);
    assert!(!t.cached(&vs[0]));
    for v in &vs[1..] {
        assert_eq!(t.tier(v), Some(Tier::Probation));
    }
    assert_eq!(t.tier(&fresh), Some(Tier::Probation));
}

/// A3, B2: a throttled update to a live key is stored and served (seq_ bumps) but relayed only by the first
/// validation after the interval, once.
#[test]
fn live_update_throttled_relays_on_validation() {
    let mut t = Tiers::new();
    let mut v = Validator::new();
    t.promote(&v);
    v.rotate();
    let m = v.manifest(1);
    let seq = t.seq();
    assert_eq!(t.apply(m.clone(), CAPPED), UntrustedThrottled);
    assert!(t.seq() > seq);
    assert_eq!(t.cache.held(&v.master).map(|h| h.sequence), Some(1));
    assert_eq!(t.tier(&v), Some(Tier::Live));
    // Inside the interval: liveness refreshed, nothing relayed.
    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL / 2);
    assert!(t.note(&v).is_none());
    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL / 2);
    assert_eq!(t.note(&v), Some(m));
    assert!(t.note(&v).is_none());
    assert_eq!(t.tier(&v), Some(Tier::Live));
    // The release restarts the window.
    v.rotate();
    assert_eq!(t.apply(v.manifest(2), CAPPED), UntrustedThrottled);
    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL);
    v.rotate();
    assert_eq!(t.apply(v.manifest(3), CAPPED), Accepted);
    assert_eq!(t.cache.totals().relay_released, 1);
}

/// A3, A5: an accepted update supersedes a pending relay, and a probation key's pending relay is covered by its
/// promotion.
#[test]
fn deferred_relay_superseded_by_update() {
    let mut t = Tiers::new();
    let mut live = Validator::new();
    t.promote(&live);
    live.rotate();
    assert_eq!(t.apply(live.manifest(1), CAPPED), UntrustedThrottled);
    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL);
    live.rotate();
    assert_eq!(t.apply(live.manifest(2), CAPPED), Accepted);
    assert!(t.note(&live).is_none());

    let mut probation = Validator::new();
    assert_eq!(t.apply(probation.manifest(0), CAPPED), AcceptedProbation);
    probation.rotate();
    assert_eq!(t.apply(probation.manifest(1), CAPPED), UntrustedThrottled);
    assert!(t.note(&probation).is_some());
    assert_eq!(t.tier(&probation), Some(Tier::Live));
    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL);
    assert!(t.note(&probation).is_none());
}

/// B3, A3: the promotion relay starts the interval, so an update just short of it is held and released by the first
/// validation after it.
#[test]
fn promotion_starts_relay_interval() {
    let mut t = Tiers::new();
    let mut v = Validator::new();
    assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL / 2);
    assert!(t.note(&v).is_some());
    t.advance(UNTRUSTED_UPDATE_MIN_INTERVAL - Duration::from_secs(1));
    v.rotate();
    let m = v.manifest(1);
    assert_eq!(t.apply(m.clone(), CAPPED), UntrustedThrottled);
    assert!(t.note(&v).is_none());
    t.advance(Duration::from_secs(1));
    assert_eq!(t.note(&v), Some(m));
}

/// A11: a stale replay inside the interval is reported as Stale, not throttled.
#[test]
fn stale_replay_not_throttled() {
    let mut t = Tiers::new();
    let v = Validator::new();
    assert_eq!(t.apply(v.manifest(1), CAPPED), AcceptedProbation);
    assert_eq!(t.apply(v.manifest(1), CAPPED), Disposition::Stale);
    assert_eq!(t.apply(v.manifest(0), CAPPED), Disposition::Stale);
}

/// A6, A7: revocations bypass the throttle in both tiers.
#[test]
fn revocation_not_throttled() {
    let mut t = Tiers::new();
    let probation = Validator::new();
    assert_eq!(t.apply(probation.manifest(0), CAPPED), AcceptedProbation);
    assert_eq!(t.apply(probation.revocation(), CAPPED), AcceptedProbation);
    assert!(t.cache.revoked(&probation.master));
    assert_eq!(t.tier(&probation), Some(Tier::Probation));

    let live = Validator::new();
    t.promote(&live);
    let seq = t.seq();
    assert_eq!(t.apply(live.revocation(), CAPPED), Accepted);
    assert!(t.seq() > seq);
    assert!(t.cache.revoked(&live.master));
    assert_eq!(t.tier(&live), Some(Tier::Live));
}

/// A9: uncapped arrivals have no tier and are never throttled.
#[test]
fn uncapped_never_throttled() {
    let mut t = Tiers::new();
    let mut v = Validator::new();
    for seq in 0..3 {
        assert_eq!(t.apply(v.manifest(seq), UNCAPPED), Accepted);
        v.rotate();
    }
    assert_eq!(t.tier(&v), None);
}

/// A9, A8: an uncapped update to a tiered key drops the tier; later capped updates run the untiered path.
#[test]
fn uncapped_update_clears_tier() {
    let mut t = Tiers::new();
    let mut v = Validator::new();
    assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    v.rotate();
    assert_eq!(t.apply(v.manifest(1), UNCAPPED), Accepted);
    assert_eq!(t.tier(&v), None);
    v.rotate();
    assert_eq!(t.apply(v.manifest(2), CAPPED), Accepted);
    assert_eq!(t.tier(&v), None);
}

/// A9 on a live key frees its slot: a fourth key promotes with no sweep.
#[test]
fn uncapped_update_frees_live_slot() {
    let mut t = Tiers::new();
    let mut vs = validators(K_MAX);
    for v in &vs {
        t.promote(v);
    }
    let d = Validator::new();
    assert_eq!(t.apply(d.manifest(0), CAPPED), AcceptedProbation);
    assert!(t.note(&d).is_none());
    assert_eq!(t.tier(&d), Some(Tier::Probation));
    vs[0].rotate();
    assert_eq!(t.apply(vs[0].manifest(1), UNCAPPED), Accepted);
    assert_eq!(t.tier(&vs[0]), None);
    assert!(t.note(&d).is_some());
    assert_eq!(t.tier(&d), Some(Tier::Live));
}

/// A10: listing a key drops its tier in either tier and bumps seq_, since a withheld probation manifest now goes out as
/// trusted.
#[test]
fn promote_to_trusted_clears_tier() {
    let mut t = Tiers::new();
    let mut probation = Validator::new();
    assert_eq!(t.apply(probation.manifest(0), CAPPED), AcceptedProbation);
    let seq = t.seq();
    t.cache.promote_to_trusted(&probation.master);
    assert_eq!(t.seq(), seq + 1);
    assert_eq!(t.tier(&probation), None);
    probation.rotate();
    assert_eq!(t.apply(probation.manifest(1), CAPPED), Accepted);

    let live = Validator::new();
    t.promote(&live);
    let seq = t.seq();
    t.cache.promote_to_trusted(&live.master);
    assert_eq!(t.seq(), seq + 1);
    assert_eq!(t.tier(&live), None);
    t.cache.promote_to_trusted(&live.master); // idempotent
    assert_eq!(t.seq(), seq + 1);
    assert!(t.cached(&live));
    let untracked = Validator::new();
    t.cache.promote_to_trusted(&untracked.master);
    assert_eq!(t.seq(), seq + 1);
}

/// B2, B3, B5: noteKeyUse promotes only a probation key with a free slot and hands back its manifest for relay.
#[test]
fn note_key_use_promotes_probation_key() {
    let mut t = Tiers::new();
    let v = Validator::new();
    let m = v.manifest(0);
    assert_eq!(t.apply(m.clone(), CAPPED), AcceptedProbation);
    let seq = t.seq();
    assert_eq!(t.note(&v), Some(m));
    assert!(t.seq() > seq);
    assert_eq!(t.tier(&v), Some(Tier::Live));
    // Already live: nothing to relay.
    assert!(t.note(&v).is_none());
    assert_eq!(t.seq(), seq + 1);
    let listed = Validator::new();
    assert_eq!(t.apply(listed.manifest(0), UNCAPPED), Accepted);
    assert!(t.note(&listed).is_none());
    assert_eq!(t.tier(&listed), None);
    assert_eq!(t.cache.totals().promoted, 1);
}

/// B6: validations from unknown signers are remembered, bounded by kRecentValidatorsMultiplier × N.
#[test]
fn unknown_signers_bounded() {
    let mut t = Tiers::new();
    let vs = validators(K_RECENT + 1);
    for v in &vs {
        assert!(t.note(v).is_none());
    }
    // Oldest was displaced; newest is still remembered.
    assert_eq!(t.apply(vs[0].manifest(0), CAPPED), AcceptedProbation);
    assert_eq!(t.apply(vs[K_RECENT].manifest(0), CAPPED), Accepted);
}

/// B4, C1, C2: with the live tier full of active keys, promotion waits; once they go stale the sweep demotes them
/// (still resolvable) and the slot opens.
#[test]
fn live_full_promotion_waits_for_stale_keys() {
    let mut t = Tiers::new();
    let vs = validators(K_MAX);
    for v in &vs {
        t.promote(v);
    }
    let d = Validator::new();
    assert_eq!(t.apply(d.manifest(0), CAPPED), AcceptedProbation);
    assert!(t.note(&d).is_none());
    assert_eq!(t.tier(&d), Some(Tier::Probation));
    for v in &vs {
        assert_eq!(t.tier(v), Some(Tier::Live));
    }
    t.advance(LIVENESS_WINDOW);
    let seq = t.seq();
    assert!(t.note(&d).is_some());
    assert!(t.seq() > seq);
    assert_eq!(t.tier(&d), Some(Tier::Live));
    for v in &vs {
        assert_eq!(t.tier(v), Some(Tier::Probation));
        assert!(t.resolves(&v.signing, v));
    }
    assert_eq!(t.cache.totals().demoted, 3);
}

/// C1: a live key that validated inside the window survives the sweep.
#[test]
fn sweep_keeps_active_live_keys() {
    let mut t = Tiers::new();
    let vs = validators(K_MAX);
    for v in &vs {
        t.promote(v);
    }
    let d = Validator::new();
    assert_eq!(t.apply(d.manifest(0), CAPPED), AcceptedProbation);
    t.advance(LIVENESS_WINDOW);
    assert!(t.note(&vs[0]).is_none()); // refresh lastUse
    assert!(t.note(&d).is_some());
    assert_eq!(t.tier(&vs[0]), Some(Tier::Live));
    assert_eq!(t.tier(&vs[1]), Some(Tier::Probation));
    assert_eq!(t.tier(&vs[2]), Some(Tier::Probation));
    assert_eq!(t.tier(&d), Some(Tier::Live));
}

/// C rate limit: a second full-tier request inside the sweep interval leaves every tier unchanged.
#[test]
fn sweep_deferred_within_interval() {
    let mut t = Tiers::new();
    let vs = validators(K_MAX);
    for v in &vs {
        t.promote(v);
    }
    let (d, e) = (Validator::new(), Validator::new());
    assert_eq!(t.apply(d.manifest(0), CAPPED), AcceptedProbation);
    assert_eq!(t.apply(e.manifest(0), CAPPED), AcceptedProbation);
    // Live full, inside the interval: both requests defer the sweep.
    assert!(t.note(&d).is_none());
    t.advance(UNTRUSTED_SWEEP_MIN_INTERVAL / 2);
    let seq = t.seq();
    assert!(t.note(&e).is_none());
    assert_eq!(t.seq(), seq);
    for v in &vs {
        assert_eq!(t.tier(v), Some(Tier::Live));
    }
    assert_eq!(t.tier(&d), Some(Tier::Probation));
    assert_eq!(t.tier(&e), Some(Tier::Probation));
}

/// C1: the sweep runs on the interval, not only when live is full; a stale live key is demoted by the next promotion
/// even with slots free.
#[test]
fn sweep_demotes_stale_key_before_tier_full() {
    let mut t = Tiers::new();
    let a = Validator::new();
    t.promote(&a);
    let b = Validator::new();
    assert_eq!(t.apply(b.manifest(0), CAPPED), AcceptedProbation);
    t.advance(LIVENESS_WINDOW);
    assert!(t.note(&b).is_some());
    assert_eq!(t.tier(&a), Some(Tier::Probation));
    assert!(t.resolves(&a.signing, &a));
    assert_eq!(t.tier(&b), Some(Tier::Live));
}

/// C2: demoting into a full probation tier displaces its oldest entries, but never the key being promoted, even when it
/// is the oldest.
#[test]
fn demotion_into_full_probation_displaces_front() {
    let mut t = Tiers::new();
    let live = validators(K_MAX);
    for v in &live {
        t.promote(v);
    }
    let probation = validators(K_PROBATION);
    for v in &probation {
        assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    }
    t.advance(LIVENESS_WINDOW);
    assert!(t.note(&probation[0]).is_some());
    assert_eq!(t.tier(&probation[0]), Some(Tier::Live));
    for v in &live {
        assert_eq!(t.tier(v), Some(Tier::Probation));
    }
    assert!(!t.cached(&probation[1]));
    assert!(!t.cached(&probation[2]));
    assert_eq!(t.size(), K_PROBATION + 1);
}

/// C2: a demoted key enters probation at its lastUse position, so it is displaced ahead of probation keys validated more
/// recently than it.
#[test]
fn demotion_orders_by_last_use() {
    let mut t = Tiers::new();
    let live = validators(K_MAX);
    for v in &live {
        t.promote(v);
    }
    let probation = validators(K_PROBATION);
    for v in &probation {
        assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    }
    // Validate every probation key while live is still fresh and full.
    t.advance(LIVENESS_WINDOW / 2);
    for v in &probation {
        assert!(t.note(v).is_none());
    }
    t.advance(LIVENESS_WINDOW / 2);
    assert!(t.note(&probation[0]).is_some());
    assert_eq!(t.tier(&probation[0]), Some(Tier::Live));
    for v in &probation[1..] {
        assert_eq!(t.tier(v), Some(Tier::Probation));
    }
    // Only one stale live key fits; the other two are displaced instead.
    let kept: Vec<&Validator> = live.iter().filter(|v| t.cached(v)).collect();
    assert_eq!(kept.len(), 1);
    assert_eq!(t.tier(kept[0]), Some(Tier::Probation));
    assert_eq!(t.size(), K_PROBATION + 1);
}

/// C2: several stale keys demoted in one sweep each land at their lastUse position among probation keys validated at
/// interleaved times. The order is observed through the eviction sequence as new probation keys arrive.
#[test]
fn demotion_of_many_keys_interleaves_by_last_use() {
    let mut t = Tiers::new();
    let live = validators(K_MAX);
    for v in &live {
        t.promote(v);
    }
    let probation = validators(K_PROBATION);
    for v in &probation {
        assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    }
    // lastUse timeline: live[0]=0; probation[0..3]=5m; live[1]=10m; probation[4..7]=15m; live[2]=20m;
    // probation[8..11]=25m.
    let five = 5 * MIN;
    t.advance(five);
    for v in &probation[0..4] {
        assert!(t.note(v).is_none());
    }
    t.advance(five);
    assert!(t.note(&live[1]).is_none());
    t.advance(five);
    for v in &probation[4..8] {
        assert!(t.note(v).is_none());
    }
    t.advance(five);
    assert!(t.note(&live[2]).is_none());
    t.advance(five);
    for v in &probation[8..12] {
        assert!(t.note(v).is_none());
    }
    // All three live keys are stale; a recently validated newcomer triggers the sweep and takes a freed slot.
    t.advance(LIVENESS_WINDOW);
    let newcomer = Validator::new();
    assert!(t.note(&newcomer).is_none());
    assert_eq!(t.apply(newcomer.manifest(0), CAPPED), Accepted);
    assert_eq!(t.tier(&newcomer), Some(Tier::Live));
    // Merged order before trimming: live[0], p0..p3, live[1], p4..p7, live[2], p8..p11. Trimming evicts the first three.
    assert!(!t.cached(&live[0]));
    assert!(!t.cached(&probation[0]));
    assert!(!t.cached(&probation[1]));
    assert_eq!(t.size(), K_PROBATION + 1);
    // Refill the live tier so further validated keys land in probation.
    let refill = validators(K_MAX - 1);
    t.fill_live(&refill);
    // Each new probation key evicts the current front; the sequence exposes the remaining order.
    let expected = [&probation[2], &probation[3], &live[1], &probation[4], &probation[5], &probation[6], &probation[7], &live[2], &probation[8]];
    for victim in expected {
        assert!(t.cached(victim));
        let filler = Validator::new();
        assert_eq!(t.admit_validated(&filler), AcceptedProbation);
        assert!(!t.cached(victim));
    }
    assert!(t.cached(&probation[9]));
}

/// While the live tier is full and no sweep is due, a probation key's position in the eviction order is refreshed at
/// most once per sweep interval.
#[test]
fn probation_position_refreshes_once_per_interval() {
    let mut t = Tiers::new();
    let live = validators(K_MAX);
    for v in &live {
        t.promote(v);
    }
    let probation = validators(K_PROBATION);
    for v in &probation {
        assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    }
    // Make the sweep not due, then let the probation keys' lastUse age past the interval so the first validation of
    // each is a refresh.
    t.advance(UNTRUSTED_SWEEP_MIN_INTERVAL);
    assert!(t.note(&probation[0]).is_none()); // sweeps, moves p0
    t.advance(UNTRUSTED_SWEEP_MIN_INTERVAL / 2);
    assert!(t.note(&probation[1]).is_none()); // refresh, moves p1
    assert!(t.note(&probation[0]).is_none()); // gated, stays
    // Order now: p2.., p0, p1. Each new probation key evicts the front.
    for v in &probation[2..] {
        let filler = Validator::new();
        assert_eq!(t.admit_validated(&filler), AcceptedProbation);
        assert!(!t.cached(v));
    }
    assert!(t.cached(&probation[0]));
    assert!(t.cached(&probation[1]));
    let filler = Validator::new();
    assert_eq!(t.admit_validated(&filler), AcceptedProbation);
    assert!(!t.cached(&probation[0]));
    assert!(t.cached(&probation[1]));
}

/// A probation key that validates more often than the sweep interval still has its position refreshed once per
/// interval, timed from when it was last placed.
#[test]
fn probation_position_refreshes_for_frequent_validator() {
    let mut t = Tiers::new();
    let live = validators(K_MAX);
    for v in &live {
        t.promote(v);
    }
    let probation = validators(K_PROBATION);
    for v in &probation {
        assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    }
    // p0 and p1 both validate five times per interval; p0 goes first each time, so it takes the sweep when one comes
    // due and p1 can only move through its own refresh.
    for _ in 0..5 {
        t.advance(UNTRUSTED_SWEEP_MIN_INTERVAL / 5);
        assert!(t.note(&probation[0]).is_none());
        assert!(t.note(&probation[1]).is_none());
    }
    // Order now: p2.., p0, p1. The next new probation key evicts p2, not p1.
    let filler = Validator::new();
    assert_eq!(t.admit_validated(&filler), AcceptedProbation);
    assert!(t.cached(&probation[0]));
    assert!(t.cached(&probation[1]));
    assert!(!t.cached(&probation[2]));
}

/// G3: a displaced honest key whose validation arrives before its manifest is re-learned straight into the live tier.
#[test]
fn displaced_key_returns_live_after_validation() {
    let mut t = Tiers::new();
    let live = validators(K_MAX);
    t.fill_live(&live);
    let vs = validators(K_PROBATION);
    for v in &vs {
        assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    }
    let newcomer = Validator::new();
    assert_eq!(t.admit_validated(&newcomer), AcceptedProbation);
    assert!(!t.cached(&vs[0]));
    // The live tier goes stale; vs[0]'s validation arrives before its manifest.
    t.advance(LIVENESS_WINDOW);
    assert_eq!(t.admit_validated(&vs[0]), Accepted);
    assert_eq!(t.tier(&vs[0]), Some(Tier::Live));
}

/// Once probation is full, a new key whose signing key has not validated is refused before the signature check and
/// displaces nothing.
#[test]
fn probation_full_refuses_unvalidated_new_key() {
    let mut t = Tiers::new();
    let probation = validators(K_PROBATION);
    for v in &probation {
        assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    }
    let seq = t.seq();
    let flood = Validator::new();
    assert_eq!(t.apply(flood.manifest(0), CAPPED), UntrustedCapacity);
    assert!(!t.cached(&flood));
    assert_eq!(t.seq(), seq);
    assert!(probation.iter().all(|v| t.cached(v)));
    assert_eq!(t.size(), K_PROBATION);
}

/// Below the cap, an unvalidated new key still enters probation.
#[test]
fn probation_not_full_admits_unvalidated_new_key() {
    let mut t = Tiers::new();
    for v in &validators(K_PROBATION - 1) {
        assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    }
    let v = Validator::new();
    assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    assert_eq!(t.size(), K_PROBATION);
}

/// A revocation has no signing key, so one for an unknown key is refused at the cap like any other new key; a
/// revocation of a cached key still applies.
#[test]
fn probation_full_refuses_unknown_revocation() {
    let mut t = Tiers::new();
    let probation = validators(K_PROBATION);
    for v in &probation {
        assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    }
    let unknown = Validator::new();
    assert_eq!(t.apply(unknown.revocation(), CAPPED), UntrustedCapacity);
    assert!(t.cache.held(&unknown.master).is_none());
    assert_eq!(t.size(), K_PROBATION);
    assert_eq!(t.apply(probation[0].revocation(), CAPPED), AcceptedProbation);
    assert!(t.cache.revoked(&probation[0].master));
}

/// The admission check reads the signing key before the signature is verified: a forged manifest naming a validated
/// signing key gets past it and then fails verification.
#[test]
fn probation_full_forged_signing_key_fails_verification() {
    let mut t = Tiers::new();
    for v in &validators(K_PROBATION) {
        assert_eq!(t.apply(v.manifest(0), CAPPED), AcceptedProbation);
    }
    let honest = Validator::new();
    assert!(t.note(&honest).is_none());
    let mut forger = Validator::new();
    forger.signing = honest.signing.clone(); // claims the honest signing key, signs with its own
    assert!(matches!(t.apply(forger.manifest(0), CAPPED), Disposition::Invalid(_)));
    assert!(t.cache.held(&forger.master).is_none());
    assert_eq!(t.size(), K_PROBATION);
}

/// D1, D6: each tier is reported.
#[test]
fn for_each_manifest_reports_tiers() {
    let mut t = Tiers::new();
    let (listed, probation, live) = (Validator::new(), Validator::new(), Validator::new());
    assert_eq!(t.apply(listed.manifest(0), UNCAPPED), Accepted);
    assert_eq!(t.apply(probation.manifest(0), CAPPED), AcceptedProbation);
    t.promote(&live);
    assert_eq!(t.tier(&listed), None);
    assert_eq!(t.tier(&probation), Some(Tier::Probation));
    assert_eq!(t.tier(&live), Some(Tier::Live));
    assert_eq!(t.size(), 3);
    assert_eq!((t.cache.untrusted_count(), t.cache.tier_counts()), (2, (1, 1)));
    println!("xrpld's ManifestCacheTiers suite: every case as Q5 expects it");
}

// ---- around the cache: the gossip report, the ledger read, the profile, the process's hooks -----------------------------

/// A `TMManifests` under the tiers (Q5 `OverlayImpl::onManifests`): stored manifests count as accepted, only `Accepted`
/// ones would be relayed, and the first `Invalid` manifest ends the message. AlphaNet's code (AUF) reads on past it.
#[test]
fn gossip_under_the_tiers_stops_at_the_first_invalid_manifest() {
    let _g = serial();
    let (a, b, c, d) = (Validator::new(), Validator::new(), Validator::new(), Validator::new());
    let mut forged = c.manifest(1);
    let n = forged.len();
    forged[n - 10] ^= 0x01; // a byte of the master signature
    let listed: HashSet<Vec<u8>> = [a.master.clone()].into_iter().collect();
    let msg = vec![a.manifest(1), b.manifest(1), forged.clone(), d.manifest(1)];
    let mut tiers = ManifestCache::with_limits(K_MAX, Some(UntrustedRules::Tiers), Clock::Manual(ManualClock::default()));
    let r = tiers.apply_gossip(&msg, &listed, true);
    assert_eq!((r.accepted, r.relayed, r.probation, r.throttled, r.stopped_after_invalid), (2, 1, 1, 0, 1), "{:?}", r.results);
    assert!(r.results[2].1.starts_with("Invalid") && r.results.len() == 3);
    assert!(tiers.held(&d.master).is_none(), "after the Invalid one: not processed");
    let mut cap = ManifestCache::with_limits(K_MAX, Some(UntrustedRules::Cap), Clock::Manual(ManualClock::default()));
    let r = cap.apply_gossip(&msg, &listed, true);
    assert_eq!((r.accepted, r.relayed, r.probation, r.stopped_after_invalid), (3, 3, 0, 0));
    assert!(cap.held(&d.master).is_some());
    println!("gossip: under the tiers 2 stored (1 relayed, 1 probation), stopped at the Invalid one; AUF's cap reads all 4");
}

/// The rules follow the profile: AlphaNet's code (AUF) keeps the 300 cap (the 301st refused, no tiers); `xrplf/quantum`
/// since its 3.5.0 merge has the tiers. A rule set by hand wins over the profile.
#[test]
fn the_rules_follow_the_profile() {
    let _g = serial();
    pq::force_profile(Some(Profile::AlphaNet));
    let mut c = ManifestCache::with_limits(2, None, Clock::Manual(ManualClock::default()));
    assert_eq!(c.rules(), UntrustedRules::Cap);
    let vs = validators(3);
    assert_eq!(c.apply(&vs[0].manifest(1), CAPPED, Source::Gossip), Accepted);
    assert_eq!(c.apply(&vs[1].manifest(1), CAPPED, Source::Gossip), Accepted);
    assert_eq!(c.apply(&vs[2].manifest(1), CAPPED, Source::Gossip), UntrustedCapacity, "AUF: the bound refuses the next");
    assert!(c.note_key_use(&vs[0].signing).is_none(), "AUF has no noteKeyUse");
    pq::force_profile(Some(Profile::Quantum));
    assert_eq!(c.rules(), UntrustedRules::Tiers);
    let mut q = ManifestCache::with_limits(2, None, Clock::Manual(ManualClock::default()));
    for v in &vs {
        assert_eq!(q.apply(&v.manifest(1), CAPPED, Source::Gossip), AcceptedProbation, "Q5: probation holds 4 x 2");
    }
    q.set_rules(Some(UntrustedRules::Cap));
    assert_eq!(q.rules(), UntrustedRules::Cap);
    assert_eq!(ManifestCache::default().rules(), UntrustedRules::Tiers);
    println!("rules: AlphaNet's profile keeps AUF's 300 cap; the quantum profile has Q5's tiers; a set rule wins");
}

/// The ledger's copies (`applyLedger`, Q5 `Manifest.cpp:684-697`): a copy the tiers store as `AcceptedProbation` or
/// `UntrustedThrottled` counts as accepted and is not remembered as declined.
#[test]
fn ledger_copies_the_tiers_store_count_as_accepted() {
    let _g = serial();
    pq::force_profile(Some(Profile::Quantum));
    pq::force_on_chain_manifests(Some(true));
    let mut c = ManifestCache::with_limits(K_MAX, None, Clock::Manual(ManualClock::default()));
    let mut x = Validator::new();
    assert_eq!(c.apply(&x.manifest(1), CAPPED, Source::Gossip), AcceptedProbation);
    x.rotate();
    // The held (capped) master's copy at sequence 2, within a minute of the first: UntrustedThrottled, accepted.
    let copy = x.manifest(2);
    let entry = ledger_entry(&copy);
    let key = manifests::keylet(&x.master);
    let rep = c.apply_ledger(&|k| (*k == key).then(|| entry.clone()), &[], 60);
    assert_eq!((rep.accepted.len(), rep.refused.len()), (1, 0), "{rep:?}");
    assert_eq!(c.held(&x.master).map(|h| (h.sequence, h.source)), Some((2, Source::Ledger)));
    assert_eq!(c.tier_of(&x.master), Some(Tier::Probation));
    assert_eq!(c.totals().throttled, 1);
}

/// A `Manifest` entry under the quantum profile (0x004D, the manifest's fields), enough for `manifest_from_entry`.
fn ledger_entry(m: &[u8]) -> Vec<u8> {
    let mut e = vec![0x11];
    e.extend_from_slice(&pq::numbers().manifest_entry.to_be_bytes());
    e.extend_from_slice(m);
    e
}

/// The process's hooks: a listed master leaves the tiers when the list names it (`set_trusted`, as
/// `ValidatorList::updatePublisherList` calls `promoteToTrusted`); a valid validation of an unlisted validator promotes
/// its manifest (`on_valid_validation`, as `RCLValidations`' `noteKeyUse`), and one of a listed validator touches nothing;
/// an evicted manifest's reference leaves the reference map.
#[test]
fn the_process_hooks() {
    let _g = serial();
    pq::force_profile(Some(Profile::Quantum));
    let (listed, other, unknown) = (Validator::new(), Validator::new(), Validator::new());
    manifests::set_trusted(vec![listed.master.clone()]);
    let om = other.manifest(1);
    let r = manifests::on_gossip(&[listed.manifest(1), om.clone()]);
    assert_eq!((r.accepted, r.relayed, r.probation), (2, 1, 1));
    assert_eq!(manifests::with(|c| (c.tier_of(&listed.master), c.tier_of(&other.master))), (None, Some(Tier::Probation)));
    assert!(manifests::on_valid_validation(&listed.signing).is_none(), "a listed validator");
    assert_eq!(manifests::on_valid_validation(&other.signing), Some(om), "promoted: xrpld relays it once");
    assert_eq!(manifests::with(|c| c.tier_of(&other.master)), Some(Tier::Live));
    assert!(manifests::on_valid_validation(&other.signing).is_none());
    // A signer with no manifest yet is remembered: its manifest then goes straight to the live tier.
    assert!(manifests::on_valid_validation(&unknown.signing).is_none());
    assert_eq!(manifests::on_gossip(&[unknown.manifest(1)]).relayed, 1);
    assert_eq!(manifests::with(|c| c.tier_of(&unknown.master)), Some(Tier::Live));
    // Listing a master takes it out of the tiers.
    manifests::set_trusted(vec![listed.master.clone(), other.master.clone()]);
    assert_eq!(manifests::with(|c| c.tier_of(&other.master)), None);
    println!("hooks: set_trusted promotes to trusted; a valid validation promotes a probation manifest; an unknown signer's manifest enters live");
}

/// Eviction erases the reference too (Q5 `Manifest.cpp:1294-1301`): an ML-DSA-44 validator named by its `F2` resolves
/// while its manifest is held in probation, and stops resolving once a full probation tier evicts it.
#[test]
fn eviction_erases_the_reference() {
    let _g = serial();
    pq::force_profile(Some(Profile::Quantum));
    pq::force_quantum(Some(true));
    use ml_dsa::{ExpandedSigningKey, MlDsa44, B32};
    let mut xi = B32::default();
    xi.copy_from_slice(&[0x77; 32]);
    let sk = ExpandedSigningKey::<MlDsa44>::from_seed(&xi);
    let pk = sk.verifying_key().encode().to_vec();
    let (msk, mpk) = ed25519::derive_keypair(&seed()).map(|(s, p)| (s.to_vec(), p)).unwrap();
    let mut f = vec![0x24, 0, 0, 0, 1, 0x71];
    f.extend(vl(mpk.len()));
    f.extend_from_slice(&mpk);
    f.push(0x73);
    f.extend([193 + ((pk.len() - 193) >> 8) as u8, ((pk.len() - 193) & 0xFF) as u8]);
    f.extend_from_slice(&pk);
    let pre = [b"MAN\0".as_slice(), &f].concat();
    let es = sk.sign_deterministic(&pre, &[]).unwrap().encode().to_vec();
    let ms = ed25519::sign(&msk, &pre).unwrap();
    f.push(0x76);
    f.extend([193 + ((es.len() - 193) >> 8) as u8, ((es.len() - 193) & 0xFF) as u8]);
    f.extend_from_slice(&es);
    f.extend([0x70, 0x12]);
    f.extend(vl(ms.len()));
    f.extend_from_slice(&ms);
    let reference = pq::validator_reference(&pk).expect("an ML-DSA-44 key has a reference").to_vec();
    let small = |c: &mut ManifestCache| *c = ManifestCache::with_limits(1, Some(UntrustedRules::Tiers), Clock::Manual(ManualClock::default()));
    manifests::update(small);
    // The one live slot taken by a master whose validation came first.
    let first = Validator::new();
    assert!(manifests::update(|c| c.note_key_use(&first.signing)).is_none());
    assert_eq!(manifests::update(|c| c.apply(&first.manifest(1), CAPPED, Source::Gossip)), Accepted);
    assert_eq!(manifests::update(|c| c.apply(&f, CAPPED, Source::Gossip)), AcceptedProbation);
    manifests::publish();
    assert_eq!(pq::resolve_validator_reference(&reference), Some(pk.clone()), "a probation manifest resolves");
    // Three more unvalidated masters fill probation (bound 1 x 4) and a fourth is refused; a master that validated
    // first passes the full tier, finds the live slot taken, and its arrival evicts the oldest probation entry: ours.
    let more = validators(4);
    for (i, v) in more.iter().enumerate() {
        let d = manifests::update(|c| c.apply(&v.manifest(1), CAPPED, Source::Gossip));
        assert_eq!(d, if i < 3 { AcceptedProbation } else { UntrustedCapacity }, "{i}");
    }
    let validated = Validator::new();
    assert!(manifests::update(|c| c.note_key_use(&validated.signing)).is_none());
    assert_eq!(manifests::update(|c| c.apply(&validated.manifest(1), CAPPED, Source::Gossip)), AcceptedProbation);
    assert_eq!(pq::resolve_validator_reference(&reference), None, "evicted: the reference names no key now");
    assert_eq!(manifests::with(|c| c.totals().probation_evicted), 1);
    println!("eviction: an ML-DSA-44 reference resolves from probation and stops resolving once evicted");
}
