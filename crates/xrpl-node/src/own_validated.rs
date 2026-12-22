//! Independence task 4.5: "validated" without .39.
//!
//! Today the validator learns which ledger is validated from the stock xrpld on .39: ws-sync takes a ledger only once
//! that node reports it validated. rippled decides for itself from the trusted validators' validations
//! (`LedgerMaster::checkAccept`, 3.4.1):
//! - the full validations (`vfFullValidation`) for the ledger's hash and sequence;
//! - from validators on the UNL, a signing key mapped to its master by the list's manifests
//!   (`Validations::getTrustedForLedger`);
//! - less those whose master key is on the ledger's negative UNL (`ValidatorList::negativeUNLFilter`);
//! - validated when they reach the quorum (`ValidatorList::quorum`, [`crate::consensus::quorum`]).
//!
//! This module counts the same thing from the validations the peer loop has already signature-checked, and holds
//! its verdict against .39's for every ledger ws-sync takes:
//! - **agree**: we reached quorum on the same hash, and how long before (or after) .39 said so;
//! - **differ**: we reached quorum on another hash for that sequence (a healthy network never does);
//! - **short**: we never reached quorum for that hash, judged once the ledger is [`GIVE_UP`] ledgers old;
//! - **late**: not judged, .39's word came after the tally had let the ledger's votes go ([`Verdict::Late`]).
//!
//! The validator signs on it: on the quorum's hash (cycle 183, `XRPL_SIGN_ON_QUORUM`), or, when the quorum falls
//! short here, on the hash .39 called validated and our own engine computed too (cycle 184, `XRPL_SIGN_ON_WITNESS`,
//! [`Tally::next_to_sign`]). With independence 5a (cycle 185, `XRPL_SIGN_OWN=1`) only on our own hash of the
//! ledger, once the quorum or .39 names it too ([`Tally::next_own_to_sign`]). `XRPL_OWN_VALIDATED=1` switches it
//! on (off by default); differences go to
//! `XRPL_OWN_VALIDATED_LOG` (default /mnt/xrpl-data/own_validated.jsonl, capped at 20 MB).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::io::Write as _;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};

/// A ledger .39 called validated, and we have not reached quorum on, is judged short once a ledger this many
/// sequences newer is taken.
pub const GIVE_UP: u32 = 8;
/// Sequences of votes kept.
const KEEP: u32 = 256;
/// Sequences whose agreed set is kept once their votes are let go: as far back as .39 keeps ledgers (its
/// `[ledger_history]` is 6000), so a ledger ws-sync lands long after it closed still gets the validators' set.
/// Mainnet #107886516 and #107886898 (25 Oct): .39's xrpld was out for about an hour, ws-sync landed them late,
/// their votes were gone, so Step 3 salted with the ledgers' own roots (not the validators' sets) and the order
/// differed at position 0; 30 trusted validations (quorum 28) had named each set.
pub const AGREED_KEEP: u32 = 6000;

/// `XRPL_OWN_VALIDATED=1`, read once.
pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("XRPL_OWN_VALIDATED").map(|v| v == "1").unwrap_or(false))
}

#[derive(Default)]
struct SeqVotes {
    /// Each trusted validator's latest full validation for this sequence: the hash, and when it arrived.
    votes: HashMap<Vec<u8>, ([u8; 32], u64)>,
    /// When each hash first reached quorum here.
    reached: HashMap<[u8; 32], u64>,
    /// Each trusted validator's `sfConsensusHash` for this sequence: the root of the transaction set it accepted.
    sets: HashMap<Vec<u8>, [u8; 32]>,
}

/// The tally behind the verdicts.
#[derive(Default)]
pub struct Tally {
    /// Signing key (ephemeral, or a master that signs itself) → master key.
    signer: HashMap<Vec<u8>, Vec<u8>>,
    masters: Vec<Vec<u8>>,
    negative: HashSet<Vec<u8>>,
    seqs: BTreeMap<u32, SeqVotes>,
    /// What .39 called validated and is not judged yet: sequence → (hash, when).
    pending: BTreeMap<u32, ([u8; 32], u64)>,
    /// How many ms before .39 we reached quorum, for the last judged ledgers (negative: after).
    leads: VecDeque<i64>,
    /// The first sequence a trusted validation named: ledgers before it closed before the tally listened.
    first_seq: Option<u32>,
    /// Ledgers .39 called validated whose hash our own engine computed too (independence 5.5, [`Self::witness`]).
    witnessed: BTreeMap<u32, [u8; 32]>,
    /// Our own hash of each ledger ws-sync landed, made from every part we compute; None when a part was borrowed
    /// (independence 5a, [`Self::own_ledger`]).
    own: BTreeMap<u32, Option<[u8; 32]>>,
    /// Ledgers the validator signed ([`Self::note_signed`]), so a short ledger's receipt says whether it was.
    signed: BTreeSet<u32>,
    /// The agreed set of each sequence whose votes were let go, [`AGREED_KEEP`] back ([`Self::agreed_set`]).
    agreed: BTreeMap<u32, [u8; 32]>,
}

/// Why the validator may sign a ledger ([`Tally::next_to_sign`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Basis {
    /// The trusted validations reaching us reached quorum on its hash.
    Quorum,
    /// They fell short, but .39 called it validated and our own hash of it is that hash.
    Witness,
    /// Our own hash of it, which the trusted validations reaching us reached quorum on too (independence 5a).
    Own,
}

/// Independence 5a's fallback: when the validator has had nothing of its own to sign for a while, it signs the
/// quorum's hash for a ledger it cannot make, and for one ws-sync has not landed while ledgers this many sequences
/// past the newest it did land are heard (a stall).
pub const STALL: u32 = 2;

/// How far ws-sync may trail the newest ledger heard while the validator still waits to sign the older ledgers in
/// order. Mainnet #107786761-772 (20 Oct): three heavy ledgers (1,001 to 1,536 transactions) and a burst of peer
/// reconnects left ws-sync 11 ledgers behind and our tally short on them; the quorum on #107786773 came first, the
/// validator signed it, and a validator cannot sign an older ledger after a newer one, so twelve went unsigned
/// though our own hash and .39's agreed on each a few seconds later. Within this many, the window of ledgers it
/// may still sign starts at the newest ws-sync landed, not the newest heard.
pub const CATCH_UP: u32 = 64;

/// One judged ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Agree { lead_ms: i64 },
    Differ { ours: [u8; 32] },
    /// `missing`: the trusted validators (master keys, less the negative UNL) whose full validation for .39's
    /// hash never reached us.
    Short { count: usize, quorum: usize, missing: Vec<Vec<u8>> },
    /// Not judged: the tally had let the ledger's votes go before .39's word on it came (ws-sync landed it long
    /// after it closed, as in a catch-up). Before cycle 189 these were judged short with a count of 0.
    Late,
}

/// Whose a validation's signing key is, by the verified list (a signing key or a master key on it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signer {
    Trusted(Vec<u8>),
    /// Not on the list: a validator outside the 35, or a trusted one that changed its signing key since the list
    /// loaded.
    NotListed,
    /// The list hasn't loaded (or the tally is off), so the key can't be judged.
    ListNotLoaded,
}

impl Tally {
    /// The verified validator list: each master key and its current signing key (hex).
    pub fn set_unl(&mut self, entries: &[(String, Option<String>)]) {
        self.signer.clear();
        self.masters.clear();
        for (master, signing) in entries {
            let Ok(m) = hex::decode(master) else { continue };
            self.signer.insert(m.clone(), m.clone());
            if let Some(sk) = signing.as_deref().and_then(|s| hex::decode(s).ok()) {
                self.signer.insert(sk, m.clone());
            }
            self.masters.push(m);
        }
    }

    /// Whose a signing key is: a trusted validator's (its master key), or no one's we trust.
    pub fn signer(&self, signing_key: &[u8]) -> Signer {
        if self.masters.is_empty() {
            return Signer::ListNotLoaded;
        }
        self.signer.get(signing_key).map_or(Signer::NotListed, |m| Signer::Trusted(m.clone()))
    }

    pub fn set_negative_unl(&mut self, masters: Vec<Vec<u8>>) {
        self.negative = masters.into_iter().collect();
    }

    pub fn unl_size(&self) -> usize {
        self.masters.len()
    }

    pub fn negative_size(&self) -> usize {
        self.masters.iter().filter(|m| self.negative.contains(*m)).count()
    }

    pub fn quorum(&self) -> usize {
        // Feature pq: a master whose manifest the engine holds revoked is no longer trusted, as xrpld drops it from its
        // trusted keys (`ValidatorList::updateTrusted`, ValidatorList.cpp:2283-2321 in xrplf/alphanet-uov-falcon), so
        // the quorum is counted without it.
        let trusted = self.masters.iter().filter(|m| !Self::revoked(m)).count();
        let effective = self.masters.iter().filter(|m| !Self::revoked(m) && !self.negative.contains(*m)).count();
        crate::consensus::quorum::quorum(trusted, effective)
    }

    /// Feature pq: whether the engine's manifest cache holds a revocation for this master. Always false without pq.
    fn revoked(_master: &[u8]) -> bool {
        #[cfg(feature = "pq")]
        return crate::manifests::revoked(_master);
        #[cfg(not(feature = "pq"))]
        false
    }

    /// Whether a master's votes are left out of the count: on the negative UNL, or (pq) revoked.
    fn excluded(&self, master: &[u8]) -> bool {
        self.negative.contains(master) || Self::revoked(master)
    }

    /// The master a validation's signing key counts for, or None (not trusted).
    ///
    /// Without pq: the list's pairing (`set_unl`). With pq, xrpld's `getMasterKey` from the manifests the engine holds
    /// first ([`crate::manifests`]: the list's, the ledger's and peers' manifests, the newest of each master), so a
    /// validator that rotated its signing key on the ledger or by gossip counts under its new key, and its old key, which
    /// xrpld erases (`Manifest.cpp:872-881`), no longer counts; a revoked master counts for nothing. A key the engine's
    /// manifests do not know falls back to the list's pairing, as before.
    fn master_of(&self, signing_key: &[u8]) -> Option<Vec<u8>> {
        #[cfg(feature = "pq")]
        {
            if let Some(m) = crate::manifests::master_of(signing_key) {
                return (self.masters.contains(&m) && !Self::revoked(&m)).then_some(m);
            }
            let m = self.signer.get(signing_key)?;
            if Self::revoked(m) || (m.as_slice() != signing_key && crate::manifests::supersedes(m, signing_key)) {
                return None;
            }
            Some(m.clone())
        }
        #[cfg(not(feature = "pq"))]
        self.signer.get(signing_key).cloned()
    }

    /// Trusted, full validations for `hash` at `seq`, less the negative UNL's (and with pq, revoked masters').
    pub fn count(&self, seq: u32, hash: &[u8; 32]) -> usize {
        self.seqs.get(&seq).map_or(0, |s| {
            s.votes.iter().filter(|(m, (h, _))| h == hash && !self.excluded(m)).count()
        })
    }

    /// One signature-checked validation. Returns what it judged (a pending ledger it settled), if anything.
    pub fn vote(&mut self, signing_key: &[u8], seq: u32, hash: [u8; 32], full: bool, now_ms: u64) -> Vec<(u32, Verdict)> {
        let st = stats();
        st.validations.fetch_add(1, Ordering::Relaxed);
        if !full {
            st.partial.fetch_add(1, Ordering::Relaxed);
            return Vec::new();
        }
        let Some(master) = self.master_of(signing_key) else {
            st.untrusted.fetch_add(1, Ordering::Relaxed);
            return Vec::new();
        };
        if let Some(newest) = self.seqs.keys().next_back().copied() {
            if seq + KEEP < newest {
                return Vec::new(); // far too old to matter
            }
        }
        self.first_seq.get_or_insert(seq);
        let q = self.quorum();
        let negative = self.negative.contains(&master);
        let excluded: HashSet<Vec<u8>> = self.masters.iter().filter(|m| self.excluded(m)).cloned().collect();
        let s = self.seqs.entry(seq).or_default();
        s.votes.insert(master, (hash, now_ms));
        if !negative && !s.reached.contains_key(&hash) {
            let n = s.votes.iter().filter(|(m, (h, _))| *h == hash && !excluded.contains(*m)).count();
            if q > 0 && n >= q {
                s.reached.insert(hash, now_ms);
            }
        }
        self.let_go();
        self.judge_pending(None)
    }

    /// Lets the oldest votes go past [`KEEP`] sequences, keeping each one's agreed set.
    fn let_go(&mut self) {
        while self.seqs.len() as u32 > KEEP {
            let Some(&old) = self.seqs.keys().next() else { break };
            if let Some(set) = self.agreed_set(old) {
                self.agreed.insert(old, set);
            }
            self.seqs.remove(&old);
        }
        while self.agreed.len() as u32 > AGREED_KEEP {
            self.agreed.pop_first();
        }
    }

    /// The transaction set a full, trusted validation for `seq` says its validator accepted (`sfConsensusHash`).
    /// Kept beside the vote [`Self::vote`] just recorded, so only for a sequence the tally holds.
    pub fn note_set(&mut self, signing_key: &[u8], seq: u32, set: [u8; 32]) {
        let Some(master) = self.master_of(signing_key) else { return };
        if let Some(s) = self.seqs.get_mut(&seq) {
            s.sets.insert(master, set);
        }
    }

    /// The transaction set the trusted validators accepted for `seq` (their `sfConsensusHash`): the consensus set
    /// rippled salts its canonical order with. More than half the trusted list (less the negative UNL) must name it,
    /// not a full quorum: two sets can never both have that many, and when a few validations reach us late the ones
    /// that do still name the one set (mainnet #107700728: only 27 of quorum 28 reached us on #107700727-734, so the
    /// order fell back to the ledger's own root, and #107700728's set held a transaction the ledger never filed).
    /// None until then. Kept [`AGREED_KEEP`] sequences back, past the votes themselves.
    pub fn agreed_set(&self, seq: u32) -> Option<[u8; 32]> {
        let effective = self.masters.len() - self.negative_size();
        let Some(s) = self.seqs.get(&seq) else { return self.agreed.get(&seq).copied() };
        let mut counts: HashMap<[u8; 32], usize> = HashMap::new();
        for (m, set) in &s.sets {
            if !self.negative.contains(m) {
                *counts.entry(*set).or_default() += 1;
            }
        }
        counts.into_iter().find(|(_, n)| effective > 0 && *n > effective / 2).map(|(set, _)| set)
    }

    /// The transaction set the trusted validators of ledger `ledger` (this exact hash) at `seq` accepted: the one
    /// most of them named, None on a tie or with none. When no set has more than half ([`Self::agreed_set`]) because
    /// the validators split between two ledgers, the ones that validated the ledger being built still name the set
    /// it was built from (mainnet #108137503, 5 Nov: 17 of 35 on it, 15 on another ledger, no set over half).
    pub fn ledger_set(&self, seq: u32, ledger: &[u8; 32]) -> Option<[u8; 32]> {
        let s = self.seqs.get(&seq)?;
        let mut counts: HashMap<[u8; 32], usize> = HashMap::new();
        for (m, set) in &s.sets {
            if !self.negative.contains(m) && s.votes.get(m).is_some_and(|(h, _)| h == ledger) {
                *counts.entry(*set).or_default() += 1;
            }
        }
        let most = *counts.values().max()?;
        let mut top = counts.into_iter().filter(|(_, n)| *n == most);
        let (set, _) = top.next()?;
        top.next().is_none().then_some(set)
    }

    /// .39 called ledger `seq` validated with `hash`. Judges it now if it can, and every pending ledger that is
    /// now too old to wait for.
    pub fn network_validated(&mut self, seq: u32, hash: [u8; 32], now_ms: u64) -> Vec<(u32, Verdict)> {
        // Nothing to judge against until the list has loaded and the first trusted validation arrived, and a
        // ledger older than that first one was voted on before we listened.
        if self.masters.is_empty() || self.first_seq.is_none_or(|f| seq <= f) {
            stats().unjudged.fetch_add(1, Ordering::Relaxed);
            return self.judge_pending(Some(seq));
        }
        self.pending.insert(seq, (hash, now_ms));
        self.judge_pending(Some(seq))
    }

    fn judge_pending(&mut self, newest: Option<u32>) -> Vec<(u32, Verdict)> {
        let newest = newest.or_else(|| self.pending.keys().next_back().copied()).unwrap_or(0);
        let oldest = self.seqs.keys().next().copied();
        let mut out = Vec::new();
        let seqs: Vec<u32> = self.pending.keys().copied().collect();
        for seq in seqs {
            let (hash, net_ms) = self.pending[&seq];
            let s = self.seqs.get(&seq);
            let verdict = if let Some(at) = s.and_then(|s| s.reached.get(&hash)) {
                Some(Verdict::Agree { lead_ms: net_ms as i64 - *at as i64 })
            } else if let Some((other, _)) = s.and_then(|s| s.reached.iter().find(|(h, _)| **h != hash)) {
                Some(Verdict::Differ { ours: *other })
            } else if s.is_none() && oldest.is_some_and(|o| seq < o) {
                Some(Verdict::Late) // its votes were let go: a count now would read 0
            } else if newest >= seq + GIVE_UP {
                let missing = self
                    .masters
                    .iter()
                    .filter(|m| !self.negative.contains(*m) && s.and_then(|s| s.votes.get(*m)).map(|(h, _)| *h) != Some(hash))
                    .cloned()
                    .collect();
                Some(Verdict::Short { count: self.count(seq, &hash), quorum: self.quorum(), missing })
            } else {
                None
            };
            if let Some(v) = verdict {
                self.pending.remove(&seq);
                if let Verdict::Agree { lead_ms } = v {
                    self.leads.push_back(lead_ms);
                    while self.leads.len() > 256 {
                        self.leads.pop_front();
                    }
                }
                out.push((seq, v));
            }
        }
        out
    }

    /// The newest ledger that reached quorum here on one hash, with that hash. Step 4's peer source takes ledgers up
    /// to it.
    pub fn newest_quorum(&self) -> Option<(u32, [u8; 32])> {
        self.seqs
            .iter()
            .rev()
            .find_map(|(seq, s)| (s.reached.len() == 1).then(|| s.reached.keys().next().map(|h| (*seq, *h))).flatten())
    }

    /// The lowest ledger at or after `from` that reached quorum here on one hash, with that hash, among the votes
    /// still held. Step 4's peer source walks back from it by parent hash to a ledger that has no quorum here.
    pub fn first_quorum_from(&self, from: u32) -> Option<(u32, [u8; 32])> {
        self.seqs
            .range(from..)
            .find_map(|(seq, s)| (s.reached.len() == 1).then(|| s.reached.keys().next().map(|h| (*seq, *h))).flatten())
    }

    /// The oldest ledger after `after` that reached quorum here on one hash, with that hash. Only the last
    /// [`GIVE_UP`] sequences heard count: a ledger older than that is not signed late.
    pub fn next_quorum_after(&self, after: u32) -> Option<(u32, [u8; 32])> {
        let newest = *self.seqs.keys().next_back()?;
        let from = after.max(newest.saturating_sub(GIVE_UP)) + 1;
        self.seqs.range(from..).find_map(|(seq, s)| (s.reached.len() == 1).then(|| s.reached.keys().next().map(|h| (*seq, *h))).flatten())
    }

    /// Of the ledgers in `seqs`, how many the trusted validations reaching us reached quorum on. A ledger whose votes
    /// were let go counts as not.
    pub fn reached_in(&self, seqs: std::ops::Range<u32>) -> u64 {
        self.seqs.range(seqs).filter(|(_, s)| !s.reached.is_empty()).count() as u64
    }

    /// .39 called ledger `seq` validated with `hash`, and our own engine computed that same hash.
    pub fn witness(&mut self, seq: u32, hash: [u8; 32]) {
        self.witnessed.insert(seq, hash);
        while self.witnessed.len() as u32 > KEEP {
            self.witnessed.pop_first();
        }
    }

    /// The oldest recent ledger after `after` the validator may sign, its hash and why: the quorum's, or with
    /// `witness` the hash .39 and our own engine both have when the trusted validations reaching us fall short of
    /// quorum (mainnet #107783807-814, 20 Oct: 26 or 27 of quorum 28 reached us, so cycle 183 signed none of the
    /// eight). Never a hash another quorum here contradicts. Only the last [`GIVE_UP`] sequences heard count.
    pub fn next_to_sign(&self, after: u32, witness: bool) -> Option<(u32, [u8; 32], Basis)> {
        let newest = self.seqs.keys().next_back().into_iter().chain(self.witnessed.keys().next_back()).max().copied()?;
        let from = self.window_from(after, newest);
        // With the witness, a ledger ws-sync has not landed yet may still be signed on it: wait for it rather than
        // pass it over for a newer quorum, unless ws-sync is more than CATCH_UP behind.
        let wait = witness && self.own.keys().next_back().is_some_and(|l| newest <= l + CATCH_UP);
        for seq in from..=newest {
            let s = self.seqs.get(&seq);
            if let Some(q) = s.and_then(|s| (s.reached.len() == 1).then(|| s.reached.keys().next().copied()).flatten()) {
                return Some((seq, q, Basis::Quorum));
            }
            if !witness {
                continue;
            }
            if let Some(w) = self.witnessed.get(&seq) {
                if s.is_none_or(|s| s.reached.keys().all(|h| h == w)) {
                    return Some((seq, *w, Basis::Witness));
                }
            }
            if wait && !self.own.contains_key(&seq) {
                return None;
            }
        }
        None
    }

    /// The first sequence after `after` the validator may still sign: the last [`GIVE_UP`] before the newest ledger
    /// heard, or, while ws-sync trails by up to [`CATCH_UP`], before the newest it landed.
    fn window_from(&self, after: u32, newest: u32) -> u32 {
        let base = match self.own.keys().next_back() {
            Some(&landed) if landed < newest => landed.max(newest.saturating_sub(CATCH_UP)),
            _ => newest,
        };
        after.max(base.saturating_sub(GIVE_UP)) + 1
    }

    /// The validator signed ledger `seq`.
    pub fn note_signed(&mut self, seq: u32) {
        self.signed.insert(seq);
        while self.signed.len() as u32 > KEEP {
            self.signed.pop_first();
        }
    }

    /// ws-sync landed ledger `seq`: our own hash of it, or None when a part of it was borrowed.
    pub fn own_ledger(&mut self, seq: u32, ours: Option<[u8; 32]>) {
        self.own.insert(seq, ours);
        while self.own.len() as u32 > KEEP {
            self.own.pop_first();
        }
    }

    /// Independence 5a: the oldest recent ledger after `after` whose hash the validator computed itself and may
    /// sign: ours when the trusted validations reaching us reached quorum on it ([`Basis::Own`]), or, short of
    /// quorum and with `witness`, when .39 validated that hash too ([`Basis::Witness`]). It waits for a ledger
    /// ws-sync has not landed yet and passes over one it cannot sign (a borrowed part, or ours differs). With
    /// `breaker` (the validator has had nothing of its own to sign for a while) those it passes over, and those
    /// ws-sync stalls on ([`STALL`]), get the quorum's hash ([`Basis::Quorum`]); ours still goes first. Only the
    /// last [`GIVE_UP`] sequences heard count.
    pub fn next_own_to_sign(&self, after: u32, witness: bool, breaker: bool) -> Option<(u32, [u8; 32], Basis)> {
        let newest = [self.seqs.keys().next_back(), self.witnessed.keys().next_back(), self.own.keys().next_back()]
            .into_iter()
            .flatten()
            .max()
            .copied()?;
        let from = self.window_from(after, newest);
        // ws-sync lands a ledger a few tens of ms after the quorum on it: hearing of ledgers well past the newest it
        // landed means it has stalled.
        let stalled = self.own.keys().next_back().is_none_or(|l| newest > l + STALL);
        for seq in from..=newest {
            let s = self.seqs.get(&seq);
            let quorum = s.and_then(|s| (s.reached.len() == 1).then(|| s.reached.keys().next().copied()).flatten());
            let contested = s.is_some_and(|s| s.reached.len() > 1);
            match self.own.get(&seq) {
                Some(Some(ours)) => {
                    if quorum == Some(*ours) {
                        return Some((seq, *ours, Basis::Own));
                    }
                    if quorum.is_some() || contested {
                        if let (true, Some(q)) = (breaker, quorum) {
                            return Some((seq, q, Basis::Quorum));
                        }
                        continue; // ours differs from the quorum's
                    }
                    if self.witnessed.get(&seq) != Some(ours) {
                        continue; // ours is not .39's either
                    }
                    if witness {
                        return Some((seq, *ours, Basis::Witness));
                    }
                    return None; // .39 agrees with us: wait for the quorum
                }
                Some(None) => {
                    if let (true, Some(q)) = (breaker, quorum) {
                        return Some((seq, q, Basis::Quorum));
                    }
                }
                None => {
                    if !(breaker && stalled) {
                        return None; // not landed yet: wait for it
                    }
                    if let Some(q) = quorum {
                        return Some((seq, q, Basis::Quorum));
                    }
                }
            }
        }
        None
    }

    /// The median of the recent leads (ms we were ahead of .39; negative: behind).
    pub fn median_lead(&self) -> Option<i64> {
        let mut v: Vec<i64> = self.leads.iter().copied().collect();
        v.sort_unstable();
        v.get(v.len() / 2).copied()
    }
}

// ---- the live tally, counters, receipts, /api/engine and /metrics ---------------------------------------------

/// Woken when a newer ledger reaches quorum ([`newest_quorum`] rose): Step 4's peer source waits on it. One waiter
/// (the source's trigger), so a wake while it is busy is kept for its next wait.
pub fn quorum_moved() -> &'static tokio::sync::Notify {
    static N: OnceLock<tokio::sync::Notify> = OnceLock::new();
    N.get_or_init(tokio::sync::Notify::new)
}

/// The newest quorum ledger after a vote: wakes [`quorum_moved`] when it is newer than any before.
fn moved(newest: Option<u32>) {
    static LAST: AtomicU32 = AtomicU32::new(0);
    if let Some(seq) = newest {
        if LAST.fetch_max(seq, Ordering::Relaxed) < seq {
            quorum_moved().notify_one();
        }
    }
}

fn tally() -> &'static Mutex<Tally> {
    static T: OnceLock<Mutex<Tally>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(Tally::default()))
}

#[derive(Default)]
pub struct OwnStats {
    pub validations: AtomicU64,
    pub untrusted: AtomicU64,
    pub partial: AtomicU64,
    /// Ledgers .39 validated before the list loaded or before the first trusted validation came in: not judged.
    pub unjudged: AtomicU64,
    pub judged: AtomicU64,
    pub agree: AtomicU64,
    pub differ: AtomicU64,
    pub short: AtomicU64,
    /// Ledgers .39 validated after the tally had let their votes go ([`Verdict::Late`]): not judged.
    pub late: AtomicU64,
    pub last_seq: AtomicU64,
}

pub fn stats() -> &'static OwnStats {
    static S: OnceLock<OwnStats> = OnceLock::new();
    S.get_or_init(OwnStats::default)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// The verified validator list (live_viewer, when it loads).
pub fn set_unl(entries: &[crate::unl_fetch::UnlEntry]) {
    if !enabled() {
        return;
    }
    let e: Vec<(String, Option<String>)> = entries.iter().map(|e| (e.public_key.clone(), e.signing_key.clone())).collect();
    let mut t = tally().lock().unwrap_or_else(|p| p.into_inner());
    t.set_unl(&e);
    eprintln!("[own-validated] ON — {} trusted validators, quorum {}", t.unl_size(), t.quorum());
}

/// Whose `signing_key` is, by the verified list ([`Signer::ListNotLoaded`] while the tally is off).
pub fn signer(signing_key: &[u8]) -> Signer {
    if !enabled() {
        return Signer::ListNotLoaded;
    }
    tally().lock().unwrap_or_else(|p| p.into_inner()).signer(signing_key)
}

/// The negative UNL of the newest ledger written, from its NegativeUNL object's bytes (None: there is none).
pub fn set_negative_unl(sle: Option<&[u8]>) {
    if !enabled() {
        return;
    }
    let masters = sle
        .and_then(|b| xrpl_core::codec::decode::decode_transaction_binary(b).ok())
        .map(|v| crate::consensus::quorum::disabled_validators(&v))
        .unwrap_or_default();
    tally().lock().unwrap_or_else(|p| p.into_inner()).set_negative_unl(masters);
}

/// A signature-checked validation blob, from the peer loop.
pub fn on_validation(blob: &[u8]) {
    if !enabled() {
        return;
    }
    let now = now_ms();
    // Feature pq: `parse_validation` gives the ML-DSA-44 key a 33-byte validator reference names (xrpld's
    // getSignerPublic()), so the signer map, keyed by the list's signing keys, needs no entry for references.
    let Some(v) = crate::consensus_record::parse_validation(blob, now) else { return };
    let (judged, newest) = {
        let mut t = tally().lock().unwrap_or_else(|p| p.into_inner());
        let judged = t.vote(&v.signing_key, v.ledger_seq, v.ledger_hash, v.full, now);
        if let (true, Some(set)) = (v.full, v.consensus_hash) {
            t.note_set(&v.signing_key, v.ledger_seq, set);
        }
        (judged, t.newest_quorum().map(|(seq, _)| seq))
    };
    moved(newest);
    settle(judged);
}

/// The hash our own tally reached quorum on for ledger `seq`, if one did (None also when off). Independence 5.5
/// holds our own ledger hash against it.
pub fn quorum_hash(seq: u32) -> Option<[u8; 32]> {
    if !enabled() {
        return None;
    }
    let t = tally().lock().unwrap_or_else(|p| p.into_inner());
    let s = t.seqs.get(&seq)?;
    // Two hashes at quorum for one sequence (never on a healthy network): no single answer.
    (s.reached.len() == 1).then(|| s.reached.keys().next().copied()).flatten()
}

/// The newest ledger the trusted validators reached quorum on, and its hash (None also when off).
pub fn newest_quorum() -> Option<(u32, [u8; 32])> {
    if !enabled() {
        return None;
    }
    tally().lock().unwrap_or_else(|p| p.into_inner()).newest_quorum()
}

/// The lowest ledger at or after `from` the trusted validators reached quorum on, among the votes still held, and its
/// hash (None also when off).
pub fn first_quorum_from(from: u32) -> Option<(u32, [u8; 32])> {
    if !enabled() {
        return None;
    }
    tally().lock().unwrap_or_else(|p| p.into_inner()).first_quorum_from(from)
}

/// The oldest recent ledger after `after` that the trusted validators reached quorum on, and its hash (None also
/// when off). With `XRPL_SIGN_ON_QUORUM` the validator signs that hash, not the first one a peer announces.
pub fn next_quorum_after(after: u32) -> Option<(u32, [u8; 32])> {
    if !enabled() {
        return None;
    }
    tally().lock().unwrap_or_else(|p| p.into_inner()).next_quorum_after(after)
}

/// .39 called ledger `seq` validated with `hash`, and our own engine computed that hash (independence 5.5, own_hash).
pub fn witness(seq: u32, hash: [u8; 32]) {
    if !enabled() {
        return;
    }
    tally().lock().unwrap_or_else(|p| p.into_inner()).witness(seq, hash);
}

/// The oldest recent ledger after `after` the validator may sign, its hash and why (None also when off): the
/// quorum's hash, or with `witness` the hash .39 and our own engine agree on when the quorum falls short here.
pub fn next_to_sign(after: u32, witness: bool) -> Option<(u32, [u8; 32], Basis)> {
    if !enabled() {
        return None;
    }
    tally().lock().unwrap_or_else(|p| p.into_inner()).next_to_sign(after, witness)
}

/// The validator signed ledger `seq` (a short ledger's receipt says whether it was).
pub fn note_signed(seq: u32) {
    if !enabled() {
        return;
    }
    tally().lock().unwrap_or_else(|p| p.into_inner()).note_signed(seq);
}

/// ws-sync landed ledger `seq`: our own hash of it, made from every part we compute, or None when a part was
/// borrowed (independence 5a, own_hash).
pub fn own_ledger(seq: u32, ours: Option<[u8; 32]>) {
    if !enabled() {
        return;
    }
    tally().lock().unwrap_or_else(|p| p.into_inner()).own_ledger(seq, ours);
}

/// Independence 5a: the oldest recent ledger after `after` whose hash we computed ourselves and may sign, its hash
/// and why ([`Tally::next_own_to_sign`]; None also when off).
pub fn next_own_to_sign(after: u32, witness: bool, breaker: bool) -> Option<(u32, [u8; 32], Basis)> {
    if !enabled() {
        return None;
    }
    tally().lock().unwrap_or_else(|p| p.into_inner()).next_own_to_sign(after, witness, breaker)
}

/// The transaction set more than half the trusted validators accepted for ledger `seq` (None also when off).
/// Independence 3.3 salts our canonical order with it, as rippled salts with the consensus set's root: a set can hold
/// transactions the ledger never filed, so the root of the ledger's own transactions is not always that salt.
pub fn agreed_set(seq: u32) -> Option<[u8; 32]> {
    if !enabled() {
        return None;
    }
    tally().lock().unwrap_or_else(|p| p.into_inner()).agreed_set(seq)
}

/// The transaction set the trusted validators of ledger `ledger` (this exact hash) accepted for `seq`
/// ([`Tally::ledger_set`]; None also when off). Step 3's seed when no set has more than half.
pub fn ledger_set(seq: u32, ledger: &[u8; 32]) -> Option<[u8; 32]> {
    if !enabled() {
        return None;
    }
    tally().lock().unwrap_or_else(|p| p.into_inner()).ledger_set(seq, ledger)
}

/// Of ledgers `from..to`, how many the trusted validations reaching us reached quorum on (0 also when off). The
/// validator passed those over for want of a hash of its own to sign, not for want of a quorum.
pub fn reached_in(from: u32, to: u32) -> u64 {
    if !enabled() || to <= from {
        return 0;
    }
    tally().lock().unwrap_or_else(|p| p.into_inner()).reached_in(from..to)
}

/// .39 called ledger `seq` validated (ws-sync, as it takes the ledger).
pub fn network_validated(seq: u32, hash: [u8; 32]) {
    if !enabled() || hash == [0; 32] {
        return;
    }
    let judged = tally().lock().unwrap_or_else(|p| p.into_inner()).network_validated(seq, hash, now_ms());
    settle(judged);
}

fn settle(judged: Vec<(u32, Verdict)>) {
    if judged.is_empty() {
        return;
    }
    let st = stats();
    let (q, unl, neg, signed) = {
        let t = tally().lock().unwrap_or_else(|p| p.into_inner());
        let signed: HashSet<u32> = judged.iter().map(|(s, _)| *s).filter(|s| t.signed.contains(s)).collect();
        (t.quorum(), t.unl_size(), t.negative_size(), signed)
    };
    for (seq, v) in judged {
        if v == Verdict::Late {
            st.late.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let n = st.judged.fetch_add(1, Ordering::Relaxed) + 1;
        st.last_seq.fetch_max(u64::from(seq), Ordering::Relaxed);
        let line = match v {
            Verdict::Agree { .. } => {
                st.agree.fetch_add(1, Ordering::Relaxed);
                None
            }
            Verdict::Differ { ours } => {
                st.differ.fetch_add(1, Ordering::Relaxed);
                Some(json!({"seq": seq, "differ": hex::encode_upper(ours), "quorum": q, "unl": unl, "negative_unl": neg}))
            }
            Verdict::Late => None, // counted above, not judged
            Verdict::Short { count, quorum, missing } => {
                st.short.fetch_add(1, Ordering::Relaxed);
                // Which validators' validations did not reach us, and whether the ledger was signed anyway (cycle 184's
                // witness, or 5a's): what a drill of a short run needs first.
                let missing: Vec<String> = missing.iter().map(|m| crate::peer::handshake::encode_node_public_key(m)).collect();
                Some(json!({"seq": seq, "short": count, "quorum": quorum, "unl": unl, "negative_unl": neg,
                            "missing": missing, "signed": signed.contains(&seq)}))
            }
        };
        if let Some(l) = line {
            log_receipt(&l);
        }
        if n % 256 == 1 {
            eprintln!("[own-validated] heartbeat #{seq}: {}", summary());
        }
    }
}

fn log_receipt(line: &Value) {
    let path = std::env::var("XRPL_OWN_VALIDATED_LOG").unwrap_or_else(|_| format!("{}/own_validated.jsonl", crate::paths::data_dir()));
    if std::fs::metadata(&path).map(|m| m.len() > 20 << 20).unwrap_or(false) {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{line}");
    }
}

pub fn summary() -> String {
    let st = stats();
    let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
    let t = tally().lock().unwrap_or_else(|p| p.into_inner());
    format!(
        "judged {} agree {} differ {} short {} late {} | lead median {} ms | quorum {} of {} (negative UNL {}) | validations {} untrusted {} partial {}",
        l(&st.judged), l(&st.agree), l(&st.differ), l(&st.short), l(&st.late),
        t.median_lead().map_or("-".into(), |m| m.to_string()), t.quorum(), t.unl_size(), t.negative_size(),
        l(&st.validations), l(&st.untrusted), l(&st.partial)
    )
}

/// The `/api/engine` section.
pub fn json() -> Value {
    let st = stats();
    let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
    let t = tally().lock().unwrap_or_else(|p| p.into_inner());
    json!({
        "enabled": enabled(), "last_seq": l(&st.last_seq), "judged": l(&st.judged), "agree": l(&st.agree),
        "differ": l(&st.differ), "short": l(&st.short), "lead_ms_median": t.median_lead(),
        "quorum": t.quorum(), "unl": t.unl_size(), "negative_unl": t.negative_size(),
        "validations": l(&st.validations), "untrusted": l(&st.untrusted), "partial": l(&st.partial),
        "unjudged": l(&st.unjudged), "late": l(&st.late),
    })
}

/// Extra /metrics lines.
pub fn metrics_text() -> String {
    let st = stats();
    let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
    let mut s = String::new();
    for (name, help, v) in [
        ("xrpl_own_validated_agree_total", "Ledgers we saw reach quorum on the hash .39 called validated.", l(&st.agree)),
        ("xrpl_own_validated_differ_total", "Ledgers where we saw quorum on another hash than .39's.", l(&st.differ)),
        ("xrpl_own_validated_short_total", "Ledgers .39 called validated that never reached quorum in our tally.", l(&st.short)),
        ("xrpl_own_validated_untrusted_total", "Validations from signing keys not on our list (rotated keys show here).", l(&st.untrusted)),
    ] {
        s.push_str(&format!("# HELP {name} {help}\n# TYPE {name} counter\n{name} {v}\n"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Validator i: master [i;33] (as hex), signing key [100+i;33].
    fn unl(n: u8) -> Vec<(String, Option<String>)> {
        (1..=n).map(|i| (hex::encode([i; 33]), Some(hex::encode([100 + i; 33])))).collect()
    }

    fn sk(i: u8) -> Vec<u8> {
        vec![100 + i; 33]
    }

    #[test]
    fn signer_names_the_trusted_validator_behind_a_key() {
        let mut t = Tally::default();
        assert_eq!(t.signer(&sk(1)), Signer::ListNotLoaded);
        t.set_unl(&unl(3));
        assert_eq!(t.signer(&sk(2)), Signer::Trusted(vec![2; 33]));
        assert_eq!(t.signer(&[2; 33]), Signer::Trusted(vec![2; 33]), "a master key is on the list too");
        assert_eq!(t.signer(&sk(9)), Signer::NotListed);
    }

    #[test]
    fn newest_quorum_follows_the_highest_reached_seq() {
        let mut t = Tally::default();
        t.set_unl(&unl(4));
        let (h10, h11) = ([10u8; 32], [11u8; 32]);
        assert_eq!(t.newest_quorum(), None);
        for i in 1..=4 {
            t.vote(&sk(i), 10, h10, true, 0);
        }
        assert_eq!(t.newest_quorum(), Some((10, h10)));
        for i in 1..=3 {
            t.vote(&sk(i), 11, h11, true, 0);
        }
        assert_eq!(t.newest_quorum(), Some((10, h10)), "3 of quorum 4 is not yet");
        t.vote(&sk(4), 11, h11, true, 0);
        assert_eq!(t.newest_quorum(), Some((11, h11)));
        assert_eq!(t.first_quorum_from(5), Some((10, h10)));
        assert_eq!(t.first_quorum_from(11), Some((11, h11)));
        assert_eq!(t.first_quorum_from(12), None);
    }

    #[tokio::test]
    async fn the_notify_fires_when_a_newer_seq_reaches_quorum() {
        let wait = || tokio::time::timeout(std::time::Duration::from_millis(100), quorum_moved().notified());
        moved(Some(900_000_010));
        assert!(wait().await.is_ok(), "a newer quorum ledger wakes the waiter");
        moved(Some(900_000_010));
        moved(Some(900_000_009));
        assert!(wait().await.is_err(), "the same or an older one does not");
        moved(None);
        assert!(wait().await.is_err());
        moved(Some(900_000_011));
        assert!(wait().await.is_ok());
    }

    #[test]
    fn quorum_is_rippleds_with_the_negative_unl() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        assert_eq!(t.quorum(), 28);
        t.set_negative_unl(vec![vec![1; 33]]);
        assert_eq!((t.negative_size(), t.quorum()), (1, 28), "0.8 × 34 = 27.2, up to 28");
        t.set_negative_unl((1..=7).map(|i| vec![i; 33]).collect());
        assert_eq!(t.quorum(), 23, "0.8 × 28 = 22.4 → 23, above 0.6 × 35 = 21");
        t.set_negative_unl(vec![vec![99; 33]]);
        assert_eq!(t.negative_size(), 0, "a key not on our list does not shrink it");
    }

    /// Mainnet #107652744: the validators' sfConsensusHash, not the root of the ledger's own transactions, is the set
    /// rippled salted its order with. More than half the trusted list must name it, short of a quorum if need be
    /// (#107700728); an untrusted key, or one on the negative UNL, never counts.
    #[test]
    fn the_agreed_set_is_the_consensus_hash_more_than_half_the_trusted_list_names() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        let (ledger, set, other) = ([7u8; 32], [0xA5u8; 32], [0x5Au8; 32]);
        for i in 1..=17 {
            t.vote(&sk(i), 100, ledger, true, 0);
            t.note_set(&sk(i), 100, set);
        }
        t.vote(&[200; 33], 100, ledger, true, 0);
        t.note_set(&[200; 33], 100, set);
        assert_eq!(t.agreed_set(100), None, "17 trusted of 35 is not more than half, and an untrusted key adds nothing");
        t.vote(&sk(18), 100, ledger, true, 0);
        t.note_set(&sk(18), 100, other);
        assert_eq!(t.agreed_set(100), None, "18 voted, but only 17 named the set");
        t.vote(&sk(19), 100, ledger, true, 0);
        t.note_set(&sk(19), 100, set);
        assert_eq!(t.agreed_set(100), Some(set), "18 of 35 named it: more than half, though short of quorum 28");
        assert_eq!(t.agreed_set(101), None);
        t.set_negative_unl(vec![vec![1; 33]]);
        assert_eq!(t.agreed_set(100), None, "one of the 18 is on the negative UNL: 17 of 34 is not more than half");
        t.set_negative_unl(Vec::new());
        for i in 20..=35 {
            t.vote(&sk(i), 100, ledger, true, 0);
            t.note_set(&sk(i), 100, set);
        }
        assert_eq!(t.agreed_set(100), Some(set), "and a full quorum names it too");
    }

    /// Mainnet #108137503 (5 Nov): the trusted validators split, 17 of 35 validating this ledger and 15 another, so no
    /// set had more than half and Step 3 salted with the ledger's own root. The validators of this exact ledger name
    /// the set it was built from; another ledger's validators name theirs. Untrusted keys and the negative UNL never
    /// count.
    #[test]
    fn in_a_split_the_set_is_the_one_this_ledgers_own_validators_named() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        let (ours, theirs, third) = ([7u8; 32], [8u8; 32], [9u8; 32]);
        let (set, other, odd) = ([0xA5u8; 32], [0x5Au8; 32], [0x33u8; 32]);
        for i in 1..=17 {
            t.vote(&sk(i), 100, ours, true, 0);
            t.note_set(&sk(i), 100, set);
        }
        for i in 18..=32 {
            t.vote(&sk(i), 100, theirs, true, 0);
            t.note_set(&sk(i), 100, other);
        }
        t.vote(&sk(33), 100, third, true, 0);
        t.note_set(&sk(33), 100, odd);
        assert_eq!(t.agreed_set(100), None, "17 of 35 is not more than half");
        assert_eq!(t.ledger_set(100, &ours), Some(set));
        assert_eq!(t.ledger_set(100, &theirs), Some(other));
        assert_eq!(t.ledger_set(100, &third), Some(odd), "one trusted validation of that ledger is enough");
        assert_eq!(t.ledger_set(100, &[1u8; 32]), None, "no trusted validation of that ledger");
        assert_eq!(t.ledger_set(101, &ours), None);
        t.vote(&[200; 33], 100, ours, true, 0);
        t.note_set(&[200; 33], 100, odd);
        assert_eq!(t.ledger_set(100, &ours), Some(set), "an untrusted key adds nothing");
        t.vote(&sk(34), 100, ours, true, 0);
        t.note_set(&sk(34), 100, odd);
        assert_eq!(t.ledger_set(100, &ours), Some(set), "the set most of this ledger's validators named");

        let x = [0x11u8; 32];
        let (a, b) = ([0xAAu8; 32], [0xBBu8; 32]);
        t.vote(&sk(1), 102, x, true, 0);
        t.note_set(&sk(1), 102, a);
        t.vote(&sk(2), 102, x, true, 0);
        t.note_set(&sk(2), 102, b);
        assert_eq!(t.ledger_set(102, &x), None, "a tie names no set");
        t.vote(&sk(3), 102, x, true, 0);
        t.note_set(&sk(3), 102, b);
        assert_eq!(t.ledger_set(102, &x), Some(b));
        t.set_negative_unl(vec![vec![2; 33], vec![3; 33]]);
        assert_eq!(t.ledger_set(102, &x), Some(a), "the two on the negative UNL don't count");
    }

    /// Mainnet #107886516 and #107886898 (25 Oct): ws-sync landed them an hour late, after a .39 outage, and their
    /// votes were gone, so Step 3 salted with the ledgers' own roots. The agreed set outlives the votes, and a ledger
    /// .39 calls validated after its votes went is not judged short with a count of 0.
    #[test]
    fn a_ledger_landed_after_its_votes_were_let_go_keeps_its_agreed_set_and_is_not_judged() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        let (ledger, set) = ([7u8; 32], [0xA5u8; 32]);
        t.vote(&sk(1), 99, [9; 32], true, 0); // listening since #99
        for i in 1..=30 {
            t.vote(&sk(i), 100, ledger, true, 0);
            t.note_set(&sk(i), 100, set);
        }
        assert_eq!(t.reached_in(100..101), 1);
        for seq in 101..=100 + KEEP {
            t.vote(&sk(1), seq, [1; 32], true, 0);
        }
        assert!(!t.seqs.contains_key(&100), "its votes were let go");
        assert_eq!(t.agreed_set(100), Some(set), "its agreed set was not");
        assert_eq!(t.reached_in(100..101), 0, "a ledger whose votes went counts as not reached");
        assert_eq!(t.network_validated(100, ledger, 0), vec![(100, Verdict::Late)], "not short with a count of 0");
        assert!(t.pending.is_empty());

        let newest = 100 + KEEP;
        assert!(t.network_validated(newest - 5, [3; 32], 0).is_empty(), "one inside the window still waits");
        let judged = t.network_validated(newest + GIVE_UP, [3; 32], 0);
        assert!(judged.iter().any(|(s, v)| *s == newest - 5 && matches!(v, Verdict::Short { count: 0, .. })), "{judged:?}");

        for seq in 0..AGREED_KEEP + 10 {
            t.agreed.insert(1_000_000 + seq, set);
        }
        t.let_go();
        assert_eq!(t.agreed.len() as u32, AGREED_KEEP, "kept {AGREED_KEEP} back");
        assert_eq!(t.agreed_set(100), None, "the oldest went first");
    }

    #[test]
    fn a_ledger_agrees_once_the_quorum_of_trusted_full_validations_names_its_hash() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        let h = [7u8; 32];
        t.vote(&sk(30), 99, [9; 32], true, 0); // listening since #99
        for i in 1..=27 {
            assert!(t.vote(&sk(i), 100, h, true, 1_000 + u64::from(i)).is_empty());
        }
        assert_eq!(t.network_validated(100, h, 2_000), vec![], "27 of 28: not yet");
        let v = t.vote(&sk(28), 100, h, true, 1_500);
        assert_eq!(v, vec![(100, Verdict::Agree { lead_ms: 500 })], "quorum at 1.5 s, .39 at 2.0 s: 500 ms ahead");
        assert_eq!(t.median_lead(), Some(500));
    }

    #[test]
    fn untrusted_partial_and_negative_unl_validations_do_not_count() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        t.set_negative_unl(vec![vec![1; 33]]);
        let h = [7u8; 32];
        t.vote(&[200; 33], 5, h, true, 0); // not on the list
        t.vote(&sk(2), 5, h, false, 0); // not full
        t.vote(&sk(1), 5, h, true, 0); // on the negative UNL
        t.vote(&sk(3), 5, h, true, 0);
        assert_eq!(t.count(5, &h), 1);
        // A master key that signs for itself is trusted too.
        t.vote(&[4; 33], 5, h, true, 0);
        assert_eq!(t.count(5, &h), 2);
    }

    #[test]
    fn quorum_on_another_hash_differs_and_a_ledger_that_never_gets_there_is_short() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        let (ours, theirs) = ([1u8; 32], [2u8; 32]);
        for i in 1..=28 {
            t.vote(&sk(i), 50, ours, true, 0);
        }
        assert_eq!(t.network_validated(50, theirs, 10), vec![], "the first voted sequence itself is not judged");
        for i in 1..=28 {
            t.vote(&sk(i), 51, ours, true, 0);
        }
        assert_eq!(t.network_validated(51, theirs, 10), vec![(51, Verdict::Differ { ours })]);
        assert!(t.network_validated(60, theirs, 10).is_empty(), "nobody voted yet: wait");
        assert!(t.network_validated(60 + GIVE_UP - 1, theirs, 10).iter().all(|(s, _)| *s != 60));
        let late = t.network_validated(60 + GIVE_UP, theirs, 10);
        assert!(
            late.iter().any(|(s, v)| *s == 60 && matches!(v, Verdict::Short { count: 0, quorum: 28, missing } if missing.len() == 35)),
            "{late:?}"
        );
    }

    #[test]
    fn nothing_is_judged_before_the_list_loads_or_before_the_tally_listened() {
        let mut t = Tally::default();
        assert!(t.network_validated(10, [1; 32], 0).is_empty(), "no list yet");
        t.set_unl(&unl(35));
        assert!(t.network_validated(11, [1; 32], 0).is_empty(), "no trusted validation yet");
        t.vote(&sk(1), 20, [1; 32], true, 0);
        assert!(t.network_validated(19, [1; 32], 0).is_empty(), "voted on before we listened");
        assert!(t.network_validated(19 + 2 * GIVE_UP, [1; 32], 0).is_empty(), "and never judged short later");
        assert!(t.pending.is_empty() || !t.pending.contains_key(&19));
    }

    #[test]
    fn a_validator_counts_once_per_ledger_with_its_latest_hash() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        t.vote(&sk(1), 9, [1; 32], true, 0);
        t.vote(&sk(1), 9, [1; 32], true, 1);
        assert_eq!(t.count(9, &[1; 32]), 1);
        t.vote(&sk(1), 9, [2; 32], true, 2);
        assert_eq!((t.count(9, &[1; 32]), t.count(9, &[2; 32])), (0, 1));
    }

    /// Mainnet #107746977 (16:37, 18 Oct): the first peer to announce it had built another ledger (0EFB756A…), and we
    /// signed that; the trusted validators validated 686B488A…. The ledger to sign comes from their quorum instead.
    #[test]
    fn the_ledger_to_sign_is_the_one_the_trusted_validators_reached_quorum_on() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        let (peer_said, validated) = ([0x0Eu8; 32], [0x68u8; 32]);
        assert_eq!(t.next_quorum_after(0), None, "nothing heard yet");
        for i in 1..=3 {
            t.vote(&sk(i), 100, peer_said, true, 0);
        }
        for i in 4..=30 {
            t.vote(&sk(i), 100, validated, true, 0);
        }
        assert_eq!(t.next_quorum_after(99), None, "27 of quorum 28: not yet");
        t.vote(&sk(31), 100, validated, true, 0);
        assert_eq!(t.next_quorum_after(99), Some((100, validated)));
        assert_eq!(t.next_quorum_after(100), None, "already taken");
        t.vote(&[200; 33], 101, validated, true, 0);
        assert_eq!(t.next_quorum_after(100), None, "an untrusted key brings no quorum");
    }

    #[test]
    fn the_ledger_to_sign_is_the_oldest_recent_one_after_the_last() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        for seq in [200, 201, 203] {
            for i in 1..=28 {
                t.vote(&sk(i), seq, [seq as u8; 32], true, 0);
            }
        }
        for i in 1..=10 {
            t.vote(&sk(i), 202, [202u8; 32], true, 0); // short of quorum so far
        }
        assert_eq!(t.next_quorum_after(199), Some((200, [200; 32])));
        assert_eq!(t.next_quorum_after(201), Some((203, [203; 32])), "#202 has no quorum: the next one that does");
        for i in 1..=28 {
            t.vote(&sk(i), 203 + GIVE_UP + 1, [9; 32], true, 0);
        }
        assert_eq!(t.next_quorum_after(0), Some((203 + GIVE_UP + 1, [9; 32])), "older than GIVE_UP behind the newest: not signed late");
    }

    /// Mainnet #107783807-814 (20 Oct): only 26 or 27 trusted validations of quorum 28 reached us for eight ledgers
    /// in a row, so cycle 183 signed none of them, though .39 validated each and our own hash of each was its hash.
    #[test]
    fn a_ledger_short_of_quorum_here_is_signed_on_39s_word_and_our_own_hash() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        let validated = [0xC1u8; 32];
        for i in 1..=27 {
            t.vote(&sk(i), 300, validated, true, 0);
        }
        assert_eq!(t.next_to_sign(299, true), None, "27 of quorum 28, and no witness yet");
        t.witness(300, validated);
        assert_eq!(t.next_to_sign(299, true), Some((300, validated, Basis::Witness)));
        assert_eq!(t.next_to_sign(299, false), None, "the witness is off");
        assert_eq!(t.next_to_sign(300, true), None, "already taken");
        t.vote(&sk(28), 300, validated, true, 0);
        assert_eq!(t.next_to_sign(299, true), Some((300, validated, Basis::Quorum)), "the quorum, once it is there");
    }

    #[test]
    fn the_witness_never_signs_past_a_quorum_or_against_one() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        for i in 1..=28 {
            t.vote(&sk(i), 401, [41; 32], true, 0);
            t.vote(&sk(i), 402, [42; 32], true, 0);
        }
        t.witness(400, [40; 32]);
        t.witness(402, [7; 32]);
        assert_eq!(t.next_to_sign(399, true), Some((400, [40; 32], Basis::Witness)), "the oldest first, whichever says so");
        assert_eq!(t.next_to_sign(400, true), Some((401, [41; 32], Basis::Quorum)));
        assert_eq!(t.next_to_sign(401, true), Some((402, [42; 32], Basis::Quorum)), "a quorum on another hash wins");
        t.vote(&sk(1), 404, [44; 32], true, 0);
        t.witness(403, [7; 32]);
        for i in 1..=28 {
            t.vote(&sk(i), 403, [43; 32], true, 0);
        }
        assert_eq!(t.next_to_sign(402, true), Some((403, [43; 32], Basis::Quorum)), "never against the quorum here");
        t.witness(404, [44; 32]);
        assert_eq!(t.next_to_sign(403, true), Some((404, [44; 32], Basis::Witness)));
        t.witness(404 + GIVE_UP + 1, [9; 32]);
        assert_eq!(t.next_to_sign(403, true), Some((404 + GIVE_UP + 1, [9; 32], Basis::Witness)),
            "#404 is more than GIVE_UP behind the newest: not signed late");
    }

    /// Mainnet #107786761-772 (20 Oct): ws-sync 11 behind, our tally short, and the quorum on #107786773 first.
    #[test]
    fn while_ws_sync_catches_up_the_older_ledgers_are_waited_for_and_signed_in_order() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        own_and_quorum(&mut t, 760, [60; 32], Some([60; 32]));
        for i in 1..=7 {
            t.vote(&sk(i), 761, [61; 32], true, 0); // short: 7 of 28
        }
        quorum_on(&mut t, 773, [73; 32]);
        assert_eq!(t.next_to_sign(760, true), None, "#761 not landed yet: wait, not #773");
        assert_eq!(t.next_own_to_sign(760, true, false), None);
        t.own_ledger(761, Some([61; 32]));
        t.witness(761, [61; 32]);
        assert_eq!(t.next_to_sign(760, true), Some((761, [61; 32], Basis::Witness)));
        assert_eq!(t.next_own_to_sign(760, true, false), Some((761, [61; 32], Basis::Witness)));
        assert_eq!(t.next_to_sign(760, false), Some((773, [73; 32], Basis::Quorum)), "without the witness: as before");
        for seq in 762..=772 {
            t.own_ledger(seq, None); // landed, a part borrowed: nothing to sign it on
        }
        assert_eq!(t.next_to_sign(761, true), Some((773, [73; 32], Basis::Quorum)), "then on to the quorum");
        let mut far = Tally::default();
        far.set_unl(&unl(35));
        own_and_quorum(&mut far, 1_000, [1; 32], Some([1; 32]));
        quorum_on(&mut far, 1_000 + CATCH_UP + 1, [2; 32]);
        assert_eq!(far.next_to_sign(1_000, true), Some((1_000 + CATCH_UP + 1, [2; 32], Basis::Quorum)),
            "ws-sync more than CATCH_UP behind: no waiting");
    }

    /// Mainnet #107786161-196 (20 Oct): 25 to 27 of quorum 28 reached us for 36 ledgers; the receipt names who.
    #[test]
    fn a_short_ledger_names_the_trusted_validators_whose_validations_never_reached_us() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        let hash = [0x77; 32];
        t.vote(&sk(1), 899, [0x11; 32], true, 0); // the tally listens from #899 on
        for i in 1..=27 {
            t.vote(&sk(i), 900, hash, true, 0);
        }
        t.vote(&sk(28), 900, [0x66; 32], true, 0); // another hash: still not ours
        assert!(t.network_validated(900, hash, 0).is_empty(), "short so far: wait");
        let judged = t.network_validated(900 + GIVE_UP, [0x88; 32], 0);
        let (_, v) = judged.iter().find(|(s, _)| *s == 900).expect("judged");
        let Verdict::Short { count, missing, .. } = v else { panic!("{v:?}") };
        assert_eq!(*count, 27);
        assert_eq!(missing.len(), 8, "28 on another hash, 29 to 35 silent");
        assert!(missing.contains(&hex::decode(&unl(35)[27].0).unwrap()));
    }

    fn quorum_on(t: &mut Tally, seq: u32, hash: [u8; 32]) {
        for i in 1..=28 {
            t.vote(&sk(i), seq, hash, true, 0);
        }
    }

    /// Independence 5a: the validator signs a ledger only with a hash it made itself, once the quorum names it too.
    #[test]
    fn under_5a_a_ledger_is_signed_with_our_own_hash_once_it_lands_and_the_quorum_agrees() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        own_and_quorum(&mut t, 499, [49; 32], Some([49; 32]));
        quorum_on(&mut t, 500, [50; 32]);
        assert_eq!(t.next_own_to_sign(499, true, false), None, "the quorum is in, our own hash not yet: wait");
        assert_eq!(t.next_own_to_sign(499, true, true), None, "waiting is not a stall, even with the breaker");
        t.own_ledger(500, Some([50; 32]));
        assert_eq!(t.next_own_to_sign(499, true, false), Some((500, [50; 32], Basis::Own)));
        own_and_quorum(&mut t, 501, [51; 32], Some([66; 32]));
        own_and_quorum(&mut t, 502, [52; 32], None);
        own_and_quorum(&mut t, 503, [53; 32], Some([53; 32]));
        assert_eq!(t.next_own_to_sign(500, true, false), Some((503, [53; 32], Basis::Own)),
            "#501 ours differs and #502 borrowed a part: neither is signed");
        assert_eq!(t.next_own_to_sign(500, true, true), Some((501, [51; 32], Basis::Quorum)),
            "with the breaker, the quorum's hash for a ledger we cannot make");
    }

    fn own_and_quorum(t: &mut Tally, seq: u32, quorum: [u8; 32], ours: Option<[u8; 32]>) {
        quorum_on(t, seq, quorum);
        t.own_ledger(seq, ours);
    }

    #[test]
    fn under_5a_short_of_quorum_our_hash_is_signed_only_when_39_validated_it_too() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        for i in 1..=27 {
            t.vote(&sk(i), 600, [60; 32], true, 0);
            t.vote(&sk(i), 601, [61; 32], true, 0);
        }
        t.own_ledger(600, Some([60; 32]));
        t.witness(600, [60; 32]);
        t.own_ledger(601, Some([61; 32])); // .39 validated another hash: no witness
        assert_eq!(t.next_own_to_sign(599, true, false), Some((600, [60; 32], Basis::Witness)));
        assert_eq!(t.next_own_to_sign(599, false, false), None, "no witness: wait for the quorum");
        assert_eq!(t.next_own_to_sign(600, true, true), None, "ours is not .39's, and no quorum to fall back on");
    }

    #[test]
    fn under_5a_a_stalled_ws_sync_is_waited_for_until_the_breaker_signs_the_quorums_hash() {
        let mut t = Tally::default();
        t.set_unl(&unl(35));
        own_and_quorum(&mut t, 700, [70; 32], Some([70; 32]));
        for seq in 701..=704 {
            quorum_on(&mut t, seq, [seq as u8; 32]);
        }
        assert_eq!(t.next_own_to_sign(700, true, false), None, "never a hash we did not make");
        assert_eq!(t.next_own_to_sign(700, true, true), Some((701, [701u16 as u8; 32], Basis::Quorum)),
            "ledgers 4 past the newest landed: a stall");
        let mut fresh = Tally::default();
        fresh.set_unl(&unl(35));
        quorum_on(&mut fresh, 800, [80; 32]);
        assert_eq!(fresh.next_own_to_sign(0, true, false), None, "nothing landed since the start: wait");
        assert_eq!(fresh.next_own_to_sign(0, true, true), Some((800, [80; 32], Basis::Quorum)));
    }

    #[test]
    fn every_metrics_line_starts_at_the_margin() {
        for line in metrics_text().lines() {
            assert!(!line.starts_with(' '), "{line:?}");
        }
    }
}
