//! Validator manifests from every source xrpld takes them from (feature `pq`, catch-up 2's engine item 5): the
//! validator list, the ledger (`OnChainManifests`: the `Manifest` entries `SetManifest` writes) and peers
//! (`TMManifests`), kept by xrpld's own rules in one cache.
//!
//! **Why.** Until now the engine resolved a validator's 33-byte reference (`F2`) only through the manifests of the
//! published validator list, or a file given to the listener. A UOV validator's manifest (46,841 to 93,474 bytes) is
//! too big for a list ("A list carries no manifest with a uov key: a validator's peers relay it", AUF `Manifest.h:307`),
//! so `live_viewer` could not resolve a UOV validator at all, and a rotation the list had not caught up with was
//! missed for every key type.
//!
//! **xrpld's rules** (AUF = `xrplf/alphanet-uov-falcon` @8b755aec22, which AlphaNet runs; Q = `xrplf/quantum`
//! @683bd971f0; line numbers are AUF's unless marked Q):
//!
//! | | xrpld | here |
//! |---|---|---|
//! | One cache | every source goes through `ManifestCache::applyManifest` (`Manifest.cpp:651-900`): the list (`ValidatorList.cpp:1114-1134`), peers (`OverlayImpl.cpp:681-799`), the ledger (`Manifest.cpp:571-593`, `:596-648`; `ManifestLookup.cpp:125-193`), `[validator_token]` and the wallet database (`Wallet.cpp:93`) | [`ManifestCache::apply`]; [`Source`] records where each held manifest came from |
//! | Precedence | none by source: **the highest sequence wins** (`Stale` when not above the held one, `:671-680`); a revocation (sequence 2^32-1) is final; "a third source of manifests, not a more trusted one" | the same |
//! | Checks, in order | the untrusted cap (`:750-785`), stale, both signatures (`:682-691`), a revocation is kept, `BadMasterKey` if the master is someone's signing key (`:705-713`), a non-revocation needs a signing key that is no one's signing key or master (`:715-745`) | the same order, the same dispositions ([`Disposition`]) |
//! | What it keeps | master → current manifest (`map_`), signing key → master (`signingToMasterKeys_`, the old signing key erased on an update, `:872-881`); a UOV key is named by its `F2` (`manifestKey`, `:74-86`) | [`ManifestCache`]; the reference map ([`crate::pq::set_validator_references`]) is made from it ([`publish`]) |
//! | Capped | a manifest of a master no list names is `Capped`: at most 300 such masters (`kMaxUntrustedCount`, `Manifest.h:362`) | the same |
//! | Peers | a node sends its whole cache to each new peer (`PeerImp::doProtocolStart`, `PeerImp.cpp:975`); `[manifest_gossip] 0` drops every `TMManifests` (`OverlayImpl.cpp:687-693`); each manifest within `maxManifestBytes(validated rules)` (96,000 with QuantumUOV, `:711`), its keys allowed by those rules (`validatorKeysEnabled`, `:715-719`), a listed master `Uncapped`, others `Capped` and at most 300 per message (`:699-739`) | [`ManifestCache::apply_gossip`] |
//! | The ledger, each round | at round start, when the previous ledger has OnChainManifests, the trusted masters' copies at `keylet::manifest(master)` (`NetworkOPs.cpp:2434-2446`; `Manifest.cpp:571-593`); Q also reads the masters the cache holds, `Capped`, and checks the copy names the master it is stored under (Q `Manifest.cpp:462-541`) | [`ManifestCache::apply_ledger`], each validated ledger the engine holds |
//! | An unknown `F2` | `PeerImp::validatorKeyForm` → `ManifestLookup::keyFromLedger` (`PeerImp.cpp:2088-2105`; `ManifestLookup.cpp:34-96`): with OnChainManifests **and** QuantumUOV in the last validated ledger, one job per validated ledger applies the **trusted masters' copies** (never the reference's own keylet: "the reference of an untrusted validator causes no read at its own keylet", `ManifestLookup.h:37-42`), each checked to be stored under its own master and its keys allowed (`:166-179`); the message that missed is dropped, uncharged; a reference still unknown after that ledger's copies are applied goes into a per-ledger negative cache of 4,096 | [`ManifestCache::lookup_reference`] |
//! | An unknown signing key | a validation whose signing key maps to no master: one read of `keylet::manifest(signingKey)` per key per ledger, applied `Capped` (`RCLValidations.cpp:176-181`; `Manifest.cpp:596-648`, probe map cleared at 4,096) | [`ManifestCache::lookup_signing_key`] |
//! | Rebuilding | the entry's `Sequence`, `PublicKey`, `MasterSignature`, then `SigningPubKey`, `Signature`, `Domain`, `Version` when present, serialized canonically and parsed as a manifest (`manifestFromLedgerEntry`, `Manifest.cpp:547-568`) | [`manifest_from_entry`] |
//!
//! **Where this is stricter than AUF.** AUF's round-start read applies a trusted master's copy without checking that
//! its master key is the key it is stored under, or that the rules allow its keys (the spec's E2; Q and AUF's
//! `ManifestLookup` both check). Here every ledger copy is checked both ways, as `ManifestLookup` does. A copy that
//! fails either check names another master, or keys the rules refuse, so nothing it could resolve is lost.
//!
//! **The engine's ledger.** xrpld reads the previous ledger at round start, the last validated ledger in
//! `ManifestLookup` and the open ledger for an unknown signing key (Q: the last validated ledger). The engine holds
//! validated ledgers only, so it reads the newest one it holds, through a reader (`live_viewer`'s RocksDB state; the
//! listener's state proven from peers back to a ledger its own tally validated).

use std::collections::{HashMap, HashSet};
use std::sync::{OnceLock, RwLock};

use crate::consensus::sig_verify::{field_value_len, read_field_header};
use crate::pq;
use crate::unl_verify;

/// xrpld's `kMaxUntrustedCount` (`Manifest.h:362`): the masters no list names that the cache keeps, and the untrusted
/// manifests one `TMManifests` message may make it process (`untrustedManifestCount`, `OverlayImpl.cpp:699`).
pub const MAX_UNTRUSTED: usize = 300;

/// xrpld's `kProbeLimit` (`Manifest.h:717`), also `ManifestLookup::kMissLimit` (`ManifestLookup.h:65`): the probe and
/// miss maps are cleared when they hold this many keys.
pub const PROBE_LIMIT: usize = 4096;

/// Where a held manifest came from. It changes no decision: xrpld has no precedence by source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Source {
    /// The verified validator list (`ValidatorList.cpp:1114-1134`).
    List,
    /// A `Manifest` ledger entry, rebuilt (`manifestFromLedgerEntry`).
    Ledger,
    /// A peer's `TMManifests` (`OverlayImpl::onManifests`).
    Gossip,
    /// Given locally: the listener's `--manifests` file, as `[validator_token]` or the wallet database for xrpld.
    Local,
}

impl Source {
    pub fn name(self) -> &'static str {
        match self {
            Source::List => "list",
            Source::Ledger => "ledger",
            Source::Gossip => "gossip",
            Source::Local => "local",
        }
    }
}

/// `ManifestRateLimitCapPolicy`: whether a new master counts against [`MAX_UNTRUSTED`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cap {
    Uncapped,
    Capped,
}

/// `ManifestDisposition` (`Manifest.h:569-581`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Disposition {
    Accepted,
    /// The sequence is not above the one held.
    Stale,
    /// The master key is the signing key of a held manifest.
    BadMasterKey,
    /// The signing key is the signing key or the master key of a held manifest.
    BadEphemeralKey,
    /// Malformed, a signature that does not verify, or a key the rules do not allow.
    Invalid(String),
    /// A new master no list names, and [`MAX_UNTRUSTED`] are held.
    UntrustedCapacity,
}

impl Disposition {
    pub fn name(&self) -> String {
        match self {
            Disposition::Invalid(why) => format!("Invalid ({why})"),
            d => format!("{d:?}"),
        }
    }
}

/// The manifest held for one master.
#[derive(Debug, Clone)]
pub struct Held {
    pub sequence: u32,
    /// The master key as the manifest carries it (a UOV key form, or the key).
    pub master_key: Vec<u8>,
    /// The signing key as the manifest carries it; None for a revocation.
    pub signing_key: Option<Vec<u8>>,
    /// The manifest's bytes, as received or rebuilt.
    pub serialized: Vec<u8>,
    pub source: Source,
}

impl Held {
    pub fn revoked(&self) -> bool {
        self.sequence == u32::MAX
    }
}

/// The name a key goes by in the cache: a UOV key form by its validator reference, every other key by itself
/// (`manifestKey`, `Manifest.cpp:74-86`).
pub fn name_of(key: &[u8]) -> Vec<u8> {
    pq::manifest_key_name(key)
}

/// xrpld's `validatorKeysEnabled` (`Manifest.cpp:211-274`) with the engine's amendments: a UOV key (a master or a
/// signing key held as a key form) needs QuantumUOV on AlphaNet's rules, a UOV master signs only for a UOV signing key,
/// a Falcon key needs QuantumFalcon, an ML-DSA-44 key Quantum; secp256k1 and Ed25519 always.
pub fn keys_enabled(m: &unl_verify::SplitManifest) -> bool {
    let key_ok = |k: &[u8]| {
        if pq::is_uov_key_form(k) {
            pq::uov_enabled()
        } else if pq::is_falcon_key(k) {
            pq::quantum_falcon_enabled()
        } else if pq::is_dilithium_key(k) {
            pq::quantum_enabled()
        } else {
            k.len() == 33 && matches!(k[0], 0x02 | 0x03 | 0xED)
        }
    };
    if !key_ok(&m.master_key) {
        return false;
    }
    match m.signing_key.as_deref() {
        None => true,
        Some(s) if pq::is_uov_key_form(s) => pq::uov_enabled(),
        Some(s) => !pq::is_uov_key_form(&m.master_key) && key_ok(s),
    }
}

/// `keylet::manifest(key)`: SHA-512Half(`0x00` ‖ the profile's space ‖ the key's name) (`indexHash`, `Indexes.cpp:131-136`;
/// `keylet::manifest`, `:599-603`): space '&' on AlphaNet, 'M' under `xrplf/quantum`. A UOV key is stored under its `F2`.
pub fn keylet(name: &[u8]) -> [u8; 32] {
    let mut b = Vec::with_capacity(2 + name.len());
    b.push(0);
    b.push(pq::numbers().manifest_space);
    b.extend_from_slice(name);
    xrpl_core::crypto::signing::sha512_half(&b)
}

/// The field header bytes of `(type, field)`.
fn field_header(t: u8, f: u8) -> Vec<u8> {
    match (t < 16, f < 16) {
        (true, true) => vec![(t << 4) | f],
        (true, false) => vec![t << 4, f],
        (false, true) => vec![f, t],
        (false, false) => vec![0, t, f],
    }
}

/// A VL length prefix.
fn vl_prefix(len: usize) -> Option<Vec<u8>> {
    match len {
        0..=192 => Some(vec![len as u8]),
        193..=12_480 => {
            let l = len - 193;
            Some(vec![193 + (l >> 8) as u8, (l & 0xFF) as u8])
        }
        12_481..=918_744 => {
            let l = len - 12_481;
            Some(vec![241 + (l >> 16) as u8, ((l >> 8) & 0xFF) as u8, (l & 0xFF) as u8])
        }
        _ => None,
    }
}

/// The manifest a `Manifest` ledger entry mirrors, rebuilt as xrpld rebuilds it (`manifestFromLedgerEntry`,
/// `Manifest.cpp:547-568`): `Sequence`, `PublicKey`, `MasterSignature`, then `SigningPubKey`, `Signature` and `Domain`
/// when present, then `Version` when present, serialized canonically (`STObject::add`, fields in (type, field) order).
/// "The object is a lossless mirror written by SetManifest::doApply, so this round-trip is byte-identical to the blob
/// the master key signed." Err for an entry of another type (the profile's `ltMANIFEST`) or one missing a required
/// field. Nothing is verified here.
pub fn manifest_from_entry(entry: &[u8]) -> Result<Vec<u8>, String> {
    let want = pq::numbers().manifest_entry;
    let mut fields: HashMap<(u8, u8), Vec<u8>> = HashMap::new();
    let mut entry_type = None;
    let mut i = 0;
    while i < entry.len() {
        let (t, f, hdr) = read_field_header(entry, i).ok_or("entry: malformed field header")?;
        let (len, pfx) = field_value_len(entry, i + hdr, t).ok_or_else(|| format!("entry: a field of type {t} the reader does not know"))?;
        let value = entry.get(i + hdr + pfx..i + hdr + pfx + len).ok_or("entry: truncated")?;
        if (t, f) == (1, 1) {
            entry_type = Some(u16::from_be_bytes([value[0], value[1]]));
        }
        fields.insert((t, f), value.to_vec());
        i += hdr + pfx + len;
    }
    match entry_type {
        Some(ty) if ty == want => {}
        Some(ty) => return Err(format!("entry: type 0x{ty:04X}, not a Manifest (0x{want:04X})")),
        None => return Err("entry: no LedgerEntryType".into()),
    }
    let mut out = Vec::new();
    // Canonical order: Version (1,16), Sequence (2,4), PublicKey (7,1), SigningPubKey (7,3), Signature (7,6),
    // Domain (7,7), MasterSignature (7,18).
    for (t, f, required) in [(1, 16, false), (2, 4, true), (7, 1, true), (7, 3, false), (7, 6, false), (7, 7, false), (7, 18, true)] {
        let Some(v) = fields.get(&(t, f)) else {
            if required {
                return Err(format!("entry: no field ({t}, {f})"));
            }
            continue;
        };
        out.extend(field_header(t, f));
        if t == 7 {
            out.extend(vl_prefix(v.len()).ok_or("entry: a field too long for a VL length")?);
        }
        out.extend_from_slice(v);
    }
    Ok(out)
}

/// What [`ManifestCache::apply_ledger`] did with one ledger.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LedgerReport {
    pub ledger_seq: u32,
    /// Keylets read.
    pub read: usize,
    /// `Manifest` entries found at them.
    pub found: usize,
    /// Masters whose copy was applied (hex of the first bytes of their name).
    pub accepted: Vec<String>,
    /// Masters whose copy was not newer than the manifest held.
    pub not_newer: usize,
    /// Masters whose copy was refused, and why (remembered for that sequence, not parsed again).
    pub refused: Vec<(String, String)>,
    /// Q only: masters whose held manifest is newer than the ledger's copy (xrpld would publish it).
    pub held_newer: usize,
}

/// What [`ManifestCache::apply_gossip`] did with one `TMManifests` message.
#[derive(Debug, Default, Clone)]
pub struct GossipReport {
    pub received: usize,
    /// (master, disposition), for each manifest processed.
    pub results: Vec<(String, String)>,
    pub accepted: usize,
    /// Over the bound, or keys the rules refuse: dropped before any signature check.
    pub refused_unread: usize,
    /// Untrusted manifests past [`MAX_UNTRUSTED`] in this message (xrpld charges the sender, `OverlayImpl.cpp:783-792`).
    pub skipped_untrusted: usize,
    /// `[manifest_gossip] 0`: the whole message dropped.
    pub dropped: bool,
}

/// What [`ManifestCache::lookup_reference`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lookup {
    /// Not a 33-byte `F2` reference.
    NotReference,
    /// A held manifest names it: its signing key as the manifest carries it (a UOV key form).
    Found(Vec<u8>),
    /// The trusted masters' copies of this ledger were just applied for it ([`LedgerReport`] inside). xrpld drops the
    /// message that missed; a later one finds the key in the cache.
    Read(LedgerReport),
    /// Not resolved, and nothing to read: no validated ledger, OnChainManifests or QuantumUOV off, the profile has no
    /// ledger lookup, or this ledger's copies were applied already and do not name it (negative cache).
    Unresolved,
}

/// The engine's manifest cache: xrpld's `ManifestCache` and the ledger lookups around it.
#[derive(Debug)]
pub struct ManifestCache {
    /// Master name → its current manifest (`map_`).
    map: HashMap<Vec<u8>, Held>,
    /// Signing key name → master name (`signingToMasterKeys_`).
    signing_to_master: HashMap<Vec<u8>, Vec<u8>>,
    /// Masters no list names that the cache holds (`untrustedKeys_`).
    untrusted: HashSet<Vec<u8>>,
    max_untrusted: usize,
    /// `applyLedgerSigningKey`: signing key → the ledger it was last read for (`probed_`).
    probed: HashMap<Vec<u8>, u32>,
    /// Ledger copies refused, by master, at the sequence refused (`ManifestLookup::refused_`; Q `declined_`).
    declined: HashMap<Vec<u8>, u32>,
    /// `ManifestLookup::misses_`: reference → the ledger its trusted copies were applied for and did not name it.
    misses: HashMap<Vec<u8>, u32>,
    /// `ManifestLookup::appliedSeq_`: the newest ledger whose trusted copies were applied.
    applied_seq: Option<u32>,
    /// Bumped on every accepted manifest, so a consumer knows to refresh.
    generation: u64,
}

impl Default for ManifestCache {
    fn default() -> Self {
        ManifestCache {
            map: HashMap::new(),
            signing_to_master: HashMap::new(),
            untrusted: HashSet::new(),
            max_untrusted: MAX_UNTRUSTED,
            probed: HashMap::new(),
            declined: HashMap::new(),
            misses: HashMap::new(),
            applied_seq: None,
            generation: 0,
        }
    }
}

fn short(name: &[u8]) -> String {
    format!("{}…", hex::encode_upper(&name[..name.len().min(6)]))
}

impl ManifestCache {
    /// `ManifestCache::applyManifest` (`Manifest.cpp:651-900`), for a manifest's bytes from `source`.
    pub fn apply(&mut self, bytes: &[u8], cap: Cap, source: Source) -> Disposition {
        let Some(split) = unl_verify::split_manifest(bytes) else {
            return Disposition::Invalid("malformed".into());
        };
        let master = name_of(&split.master_key);
        let held = self.map.get(&master);
        // atUntrustedCap (:754-774): a new master no list names, once the cap is full.
        if held.is_none() && cap == Cap::Capped && self.untrusted.len() >= self.max_untrusted {
            return Disposition::UntrustedCapacity;
        }
        // Stale (:671-680).
        if held.is_some_and(|h| split.sequence <= h.sequence) {
            return Disposition::Stale;
        }
        // Both signatures (:682-691); a revocation on its master signature alone.
        let m = match unl_verify::verify_manifest_or_revocation(bytes) {
            Ok(m) => m,
            Err(e) => return Disposition::Invalid(e),
        };
        let revoked = m.sequence == u32::MAX;
        // The master key of this manifest is the signing key of another (:705-713).
        if self.signing_to_master.contains_key(&master) {
            return Disposition::BadMasterKey;
        }
        let signing = m.signing_key.as_deref().map(name_of);
        if !revoked {
            let Some(s) = signing.as_ref() else { return Disposition::Invalid("no signing key".into()) };
            // The signing key is another manifest's signing key, or a master key (:726-744).
            if self.signing_to_master.contains_key(s) || self.map.contains_key(s) {
                return Disposition::BadEphemeralKey;
            }
        }
        let new = Held { sequence: m.sequence, master_key: m.master_key.clone(), signing_key: m.signing_key.clone(), serialized: bytes.to_vec(), source };
        match self.map.get(&master).cloned() {
            None => {
                // The first manifest of this master (:830-859).
                if let Some(s) = signing {
                    self.signing_to_master.insert(s, master.clone());
                }
                if cap == Cap::Capped {
                    self.untrusted.insert(master.clone());
                }
                self.map.insert(master, new);
            }
            Some(old) => {
                // An update (:862-899): the old signing key no longer names this master.
                if cap == Cap::Uncapped {
                    self.untrusted.remove(&master);
                }
                if let Some(old_signing) = old.signing_key.as_deref() {
                    self.signing_to_master.remove(&name_of(old_signing));
                }
                if let Some(s) = signing {
                    self.signing_to_master.insert(s, master.clone());
                }
                self.map.insert(master, new);
            }
        }
        self.generation += 1;
        Disposition::Accepted
    }

    /// The manifest held for a master (by its name: a UOV master by its `F2`).
    pub fn held(&self, master: &[u8]) -> Option<&Held> {
        self.map.get(master)
    }

    /// Whether the master's held manifest is a revocation (`ManifestCache::revoked`, `Manifest.cpp:524-534`).
    pub fn revoked(&self, master: &[u8]) -> bool {
        self.map.get(master).is_some_and(Held::revoked)
    }

    /// The master a signing key (by its name) belongs to, in a current manifest (`getMasterKey`, `Manifest.cpp:461-470`,
    /// without its fallback to the key itself).
    pub fn master_of(&self, signing_name: &[u8]) -> Option<&[u8]> {
        self.signing_to_master.get(signing_name).map(Vec::as_slice)
    }

    /// The signing key a validator reference names, as the manifest carries it (`getSigningKeyForm`,
    /// `Manifest.cpp:472-486`): signing reference → master → its current manifest's signing key.
    pub fn signing_key_of_reference(&self, reference: &[u8]) -> Option<&[u8]> {
        let master = self.signing_to_master.get(reference)?;
        self.map.get(master)?.signing_key.as_deref()
    }

    /// The current signing key of every manifest held that is not a revocation.
    pub fn current_signing_keys(&self) -> Vec<Vec<u8>> {
        self.map.values().filter_map(|h| h.signing_key.clone()).collect()
    }

    /// Every master held, with its manifest.
    pub fn masters(&self) -> impl Iterator<Item = (&Vec<u8>, &Held)> {
        self.map.iter()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// A list's manifests (`ValidatorList.cpp:1114-1134`): each one whose master the list names, `Uncapped`.
    pub fn apply_list(&mut self, manifests: &[Vec<u8>], listed: &HashSet<Vec<u8>>) -> Vec<Disposition> {
        manifests
            .iter()
            .map(|b| match unl_verify::split_manifest(b) {
                Some(m) if listed.contains(&name_of(&m.master_key)) => self.apply(b, Cap::Uncapped, Source::List),
                Some(_) => Disposition::Invalid("its master is not on the list".into()),
                None => Disposition::Invalid("malformed".into()),
            })
            .collect()
    }

    /// One `TMManifests` message (`OverlayImpl::onManifests`, `OverlayImpl.cpp:681-799`): with `gossip` off every
    /// manifest is dropped (`[manifest_gossip] 0`, `:687-693`); each manifest must fit `maxManifestBytes` of the
    /// validated rules (`:711`) and have keys those rules allow (`:715-719`); a master a list names is `Uncapped`, any
    /// other `Capped`, and at most [`MAX_UNTRUSTED`] untrusted ones are processed per message (`:699-739`). The engine
    /// relays nothing.
    pub fn apply_gossip(&mut self, manifests: &[Vec<u8>], listed: &HashSet<Vec<u8>>, gossip: bool) -> GossipReport {
        let mut r = GossipReport { received: manifests.len(), ..Default::default() };
        if !gossip {
            r.dropped = true;
            return r;
        }
        let bound = pq::max_manifest_bytes();
        let mut untrusted = 0;
        for b in manifests {
            let Some(m) = (b.len() <= bound).then(|| unl_verify::split_manifest(b)).flatten() else {
                r.refused_unread += 1;
                continue;
            };
            if !keys_enabled(&m) {
                r.refused_unread += 1;
                continue;
            }
            let master = name_of(&m.master_key);
            let trusted = listed.contains(&master);
            if !trusted {
                if untrusted >= MAX_UNTRUSTED {
                    r.skipped_untrusted += 1;
                    continue;
                }
                untrusted += 1;
            }
            let d = self.apply(b, if trusted { Cap::Uncapped } else { Cap::Capped }, Source::Gossip);
            r.accepted += usize::from(d == Disposition::Accepted);
            r.results.push((short(&master), d.name()));
        }
        r
    }

    /// The trusted masters' `Manifest` entries in one ledger (`ledger_seq`), read through `read` (key → the entry's
    /// bytes): xrpld's round-start read (`NetworkOPs.cpp:2434-2446`; `Manifest.cpp:571-593`) and its UOV lookup job
    /// (`ManifestLookup::applyTrustedManifests`, `ManifestLookup.cpp:125-193`). For each master: the copy at
    /// `keylet::manifest(master)`, of the profile's entry type; skipped when the master is revoked or the copy is not
    /// newer than the manifest held (`:140-146`), or the same copy was refused before (`:148-151`); refused when it does
    /// not rebuild, names another master (`:166-173`), or has keys the rules refuse (`:175-179`); else applied
    /// `Uncapped` (`:181-191`). Under `xrplf/quantum` (Q `Manifest.cpp:462-541`) the masters the cache holds are read
    /// too, `Capped`, and a held manifest newer than the copy is counted (xrpld publishes it; the engine does not).
    /// Does nothing unless OnChainManifests is enabled.
    pub fn apply_ledger(&mut self, read: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>, trusted: &[Vec<u8>], ledger_seq: u32) -> LedgerReport {
        let mut r = LedgerReport { ledger_seq, ..Default::default() };
        if !pq::on_chain_manifests_enabled() {
            return r;
        }
        let quantum = pq::profile() == pq::Profile::Quantum;
        let trusted_set: HashSet<&Vec<u8>> = trusted.iter().collect();
        // AUF forgets a refusal once the master is no longer trusted (`ManifestLookup.cpp:132`).
        if !quantum {
            self.declined.retain(|m, _| trusted_set.contains(m));
        }
        let mut keys: Vec<(Vec<u8>, bool)> = trusted.iter().map(|m| (m.clone(), true)).collect();
        if quantum {
            keys.extend(self.map.keys().filter(|m| !trusted_set.contains(m)).map(|m| (m.clone(), false)));
        }
        for (master, given) in keys {
            r.read += 1;
            let Some(entry) = read(&keylet(&master)) else { continue };
            // Another entry type at the keylet is no copy (`sle->getType() != ltMANIFEST`).
            let Some((ty, seq)) = entry_type_and_sequence(&entry) else { continue };
            if ty != pq::numbers().manifest_entry {
                continue;
            }
            r.found += 1;
            if self.revoked(&master) {
                r.not_newer += 1;
                continue;
            }
            if let Some(h) = self.map.get(&master) {
                if h.sequence >= seq {
                    if quantum && given && h.sequence > seq {
                        r.held_newer += 1;
                    }
                    r.not_newer += 1;
                    continue;
                }
            }
            if self.declined.get(&master) == Some(&seq) {
                continue;
            }
            let rebuilt = manifest_from_entry(&entry).ok().and_then(|b| unl_verify::split_manifest(&b).map(|m| (b, m)));
            let why = match rebuilt {
                None => Some("does not parse".to_string()),
                Some((_, m)) if name_of(&m.master_key) != master => Some("names another master key".to_string()),
                Some((_, m)) if !keys_enabled(&m) => Some("has a key the rules do not accept".to_string()),
                Some((bytes, _)) => match self.apply(&bytes, if given { Cap::Uncapped } else { Cap::Capped }, Source::Ledger) {
                    Disposition::Accepted => None,
                    Disposition::Stale => {
                        r.not_newer += 1;
                        continue;
                    }
                    d => Some(d.name()),
                },
            };
            match why {
                None => {
                    self.declined.remove(&master);
                    r.accepted.push(short(&master));
                }
                Some(why) => {
                    self.declined.insert(master.clone(), seq);
                    r.refused.push((short(&master), why));
                }
            }
        }
        r
    }

    /// An `F2` that no held manifest names (`PeerImp::validatorKeyForm` → `ManifestLookup::keyFromLedger`,
    /// `PeerImp.cpp:2088-2105`, `ManifestLookup.cpp:34-96`; AlphaNet's rules only, as `xrplf/quantum` reads only its cache
    /// for a reference, Q `PeerImp.cpp:1943-1956`). With a validated ledger (`validated_seq`) whose rules have
    /// OnChainManifests and QuantumUOV, the trusted masters' copies of that ledger are applied once ([`Self::apply_ledger`])
    /// and this message still counts as unresolved (xrpld drops it; a later one finds the key). Once they are applied,
    /// a reference they do not name is remembered for that ledger (negative cache, cleared at [`PROBE_LIMIT`]).
    pub fn lookup_reference(&mut self, reference: &[u8], read: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>, trusted: &[Vec<u8>], validated_seq: Option<u32>) -> Lookup {
        if !pq::is_validator_reference(reference) {
            return Lookup::NotReference;
        }
        if let Some(k) = self.signing_key_of_reference(reference) {
            return Lookup::Found(k.to_vec());
        }
        let Some(seq) = validated_seq else { return Lookup::Unresolved };
        if pq::profile() != pq::Profile::AlphaNet || !pq::on_chain_manifests_enabled() || !pq::quantum_uov_enabled() {
            return Lookup::Unresolved;
        }
        if self.misses.get(reference) == Some(&seq) {
            return Lookup::Unresolved;
        }
        if self.applied_seq.is_some_and(|a| a >= seq) {
            if let Some(k) = self.signing_key_of_reference(reference) {
                return Lookup::Found(k.to_vec());
            }
            if self.misses.len() >= PROBE_LIMIT {
                self.misses.clear();
            }
            self.misses.insert(reference.to_vec(), seq);
            return Lookup::Unresolved;
        }
        let report = self.apply_ledger(read, trusted, seq);
        self.applied_seq = Some(seq);
        Lookup::Read(report)
    }

    /// A full signing key that no held manifest maps to a master (`applyLedgerSigningKey`, `Manifest.cpp:596-648`,
    /// called from `RCLValidations.cpp:176-181` when OnChainManifests is enabled): one read of
    /// `keylet::manifest(signingKey)` per key per ledger (the probe map cleared at [`PROBE_LIMIT`]), the copy there
    /// applied `Capped` (its signatures verified, so it cannot bind a key its holder did not sign for). Returns the
    /// master the key belongs to, if it does now.
    pub fn lookup_signing_key(&mut self, signing_key: &[u8], read: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>, ledger_seq: u32) -> Option<Vec<u8>> {
        let name = name_of(signing_key);
        if let Some(m) = self.signing_to_master.get(&name) {
            return Some(m.clone());
        }
        if !pq::on_chain_manifests_enabled() {
            return None;
        }
        if self.probed.len() >= PROBE_LIMIT {
            self.probed.clear();
        }
        if self.probed.insert(name.clone(), ledger_seq) == Some(ledger_seq) {
            return None;
        }
        if let Some(bytes) = read(&keylet(&name)).and_then(|e| manifest_from_entry(&e).ok()) {
            let _ = self.apply(&bytes, Cap::Capped, Source::Ledger);
        }
        self.signing_to_master.get(&name).cloned()
    }
}

/// An entry's `LedgerEntryType` and its `Sequence` (0 when it has none).
fn entry_type_and_sequence(entry: &[u8]) -> Option<(u16, u32)> {
    let (mut ty, mut seq) = (None, 0);
    let mut i = 0;
    while i < entry.len() {
        let (t, f, hdr) = read_field_header(entry, i)?;
        let (len, pfx) = field_value_len(entry, i + hdr, t)?;
        let v = entry.get(i + hdr + pfx..i + hdr + pfx + len)?;
        match (t, f) {
            (1, 1) => ty = Some(u16::from_be_bytes([v[0], v[1]])),
            (2, 4) => seq = u32::from_be_bytes([v[0], v[1], v[2], v[3]]),
            _ => {}
        }
        i += hdr + pfx + len;
    }
    Some((ty?, seq))
}

// ---- the process's cache ---------------------------------------------------------------------------------------

fn global() -> &'static RwLock<ManifestCache> {
    static CACHE: OnceLock<RwLock<ManifestCache>> = OnceLock::new();
    CACHE.get_or_init(|| RwLock::new(ManifestCache::default()))
}

fn trusted_masters() -> &'static RwLock<Vec<Vec<u8>>> {
    static TRUSTED: OnceLock<RwLock<Vec<Vec<u8>>>> = OnceLock::new();
    TRUSTED.get_or_init(|| RwLock::new(Vec::new()))
}

/// Read the process's cache.
pub fn with<T>(f: impl FnOnce(&ManifestCache) -> T) -> T {
    f(&global().read().unwrap_or_else(|e| e.into_inner()))
}

/// Change the process's cache, then publish the reference map from it ([`publish`]) if anything was accepted.
pub fn update<T>(f: impl FnOnce(&mut ManifestCache) -> T) -> T {
    let (out, changed) = {
        let mut c = global().write().unwrap_or_else(|e| e.into_inner());
        let before = c.generation();
        let out = f(&mut c);
        (out, c.generation() != before)
    };
    if changed {
        publish();
    }
    out
}

/// Empty the process's cache and its trusted masters (tests and tools).
pub fn reset() {
    *global().write().unwrap_or_else(|e| e.into_inner()) = ManifestCache::default();
    trusted_masters().write().unwrap_or_else(|e| e.into_inner()).clear();
    pq::set_validator_references(Vec::<Vec<u8>>::new());
}

/// The masters the lists (or the config) name, by name (a UOV master by its `F2`): xrpld's trusted master keys, whose
/// ledger copies are read and whose gossip is `Uncapped`.
pub fn set_trusted(masters: Vec<Vec<u8>>) {
    *trusted_masters().write().unwrap_or_else(|e| e.into_inner()) = masters;
}

pub fn trusted() -> Vec<Vec<u8>> {
    trusted_masters().read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn trusted_set() -> HashSet<Vec<u8>> {
    trusted().into_iter().collect()
}

/// Make the reference map ([`pq::set_validator_references`]) hold exactly the current signing keys of the manifests
/// the cache holds: xrpld's `getSigningKeyForm` answers from its cache (`Manifest.cpp:472-486`). Returns how many
/// references it holds.
pub fn publish() -> usize {
    pq::set_validator_references(with(ManifestCache::current_signing_keys))
}

/// A verified list loaded: its masters become the trusted ones and its manifests are applied (`Uncapped`). Returns the
/// references held after.
pub fn note_list(v: &unl_verify::VerifiedUnl) -> usize {
    let masters: Vec<Vec<u8>> = v.entries.iter().filter_map(|e| hex::decode(&e.public_key).ok()).collect();
    set_trusted(masters.clone());
    let listed: HashSet<Vec<u8>> = masters.into_iter().collect();
    update(|c| c.apply_list(&v.manifests, &listed));
    publish()
}

/// A list's entries handed to the engine (`live_viewer`'s start, `unl_refresh`): the reference map from the cache. When
/// the cache holds nothing (the list came from the unverified fallback parse, so no manifest was verified), the entries'
/// own signing keys, as before this cache ([`pq::note_validator_list`]). Returns the references held.
pub fn note_entries(entries: &[crate::unl_fetch::UnlEntry]) -> usize {
    if with(ManifestCache::is_empty) {
        set_trusted(entries.iter().filter_map(|e| hex::decode(&e.public_key).ok()).collect());
        return pq::note_validator_list(entries);
    }
    publish()
}

/// A peer's `TMManifests` ([`ManifestCache::apply_gossip`]), against the trusted masters. `XRPL_MANIFEST_GOSSIP=0`
/// stands for `[manifest_gossip] 0`.
pub fn on_gossip(manifests: &[Vec<u8>]) -> GossipReport {
    static GOSSIP: OnceLock<bool> = OnceLock::new();
    let on = *GOSSIP.get_or_init(|| std::env::var("XRPL_MANIFEST_GOSSIP").map_or(true, |v| v != "0"));
    let listed = trusted_set();
    update(|c| c.apply_gossip(manifests, &listed, on))
}

/// A validated ledger the engine holds, read through `read`: the trusted masters' copies
/// ([`ManifestCache::apply_ledger`]). Nothing happens unless OnChainManifests is enabled, so mainnet reads nothing.
pub fn on_validated_ledger(seq: u32, read: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>) -> LedgerReport {
    if !pq::on_chain_manifests_enabled() {
        return LedgerReport { ledger_seq: seq, ..Default::default() };
    }
    let masters = trusted();
    let r = update(|c| c.apply_ledger(read, &masters, seq));
    if !r.accepted.is_empty() || !r.refused.is_empty() {
        eprintln!(
            "[pq] ledger #{seq}: validator manifests from the ledger: {} applied {:?}, {} refused {:?}",
            r.accepted.len(),
            r.accepted,
            r.refused.len(),
            r.refused
        );
    }
    r
}

/// The master a signing key belongs to, in the process's cache: `Some(master)` when a current manifest names it.
pub fn master_of(signing_key: &[u8]) -> Option<Vec<u8>> {
    with(|c| c.master_of(&name_of(signing_key)).map(<[u8]>::to_vec))
}

/// Whether the process's cache holds a manifest for `master` (by name) whose signing key is not `signing_key`: a
/// newer manifest rotated the key away, or a revocation. A list's pairing of the two is then stale, as xrpld erases
/// the old signing key (`Manifest.cpp:872-881`).
pub fn supersedes(master: &[u8], signing_key: &[u8]) -> bool {
    with(|c| c.held(master).is_some_and(|h| h.revoked() || h.signing_key.as_deref().map(name_of) != Some(name_of(signing_key))))
}

/// Whether the process's cache holds a revocation for `master` (by name).
pub fn revoked(master: &[u8]) -> bool {
    with(|c| c.revoked(master))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vl_prefixes_and_field_headers() {
        assert_eq!(vl_prefix(192), Some(vec![192]));
        assert_eq!(vl_prefix(193), Some(vec![193, 0]));
        assert_eq!(vl_prefix(12_480), Some(vec![240, 255]));
        assert_eq!(vl_prefix(12_481), Some(vec![241, 0, 0]));
        // A UOV key form (46,593 bytes) is F1 85 40, as the UOV spec says; a 135-byte signature 87.
        assert_eq!(vl_prefix(46_593), Some(vec![0xF1, 0x85, 0x40]));
        assert_eq!(vl_prefix(135), Some(vec![0x87]));
        assert_eq!(vl_prefix(918_745), None);
        // Each prefix reads back through the engine's own reader.
        for len in [0, 1, 192, 193, 500, 12_480, 12_481, 46_593, 918_744] {
            let p = vl_prefix(len).unwrap();
            assert_eq!(crate::consensus::sig_verify::read_vl_length(&p, 0), Some((len, p.len())));
        }
        assert_eq!(field_header(7, 18), vec![0x70, 0x12]);
        assert_eq!(field_header(1, 16), vec![0x10, 0x10]);
        assert_eq!(field_header(2, 4), vec![0x24]);
        assert_eq!(field_header(5, 239), vec![0x50, 0xEF]);
    }
}
