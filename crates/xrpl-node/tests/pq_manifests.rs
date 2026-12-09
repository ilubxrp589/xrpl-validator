//! Branch `pq/algorithms`, catch-up 2's engine item 5: validator manifests from the ledger (`OnChainManifests`, the
//! `Manifest` entries `SetManifest` writes) and from peers (`TMManifests`), kept with the list's in one cache by xrpld's
//! rules (`xrpl_node::manifests`). Rules: XRPLF `xrplf/alphanet-uov-falcon` @8b755aec22 ("AUF", what AlphaNet runs),
//! and `xrplf/quantum` @683bd971f0 under the engine's other profile.
//!   cargo test -p xrpl-node --features pq --test pq_manifests -- --nocapture --test-threads 1
//! Real data:
//! - `tests/vectors/pq_manifests_2026-12-08.json`: the six `Manifest` entries an xrpld of AUF wrote on the lab's UOV
//!   private network (three validators whose signing keys are UOV: n1 a UOV master, n2 Ed25519, n3 secp256k1), rebuilt
//!   from xrpld's own metadata of the three `SetManifest` 253 transactions;
//! - `tests/vectors/pq_uov_2026-12-08.json` (`privnet`): the 30 validations and 30 proposals those validators sent the
//!   engine, the ten ledgers they validated, and the three `SetManifest` envelopes (the manifests as gossiped).
//!
//! Made here: rotations, revocations, forgeries, caps and the other profile, with keys from the same crates.
#![cfg(feature = "pq")]

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use serde_json::Value;
use sha2::{Digest, Sha256, Sha512};
use xrpl_core::crypto::{ed25519, secp256k1, signing::sha512_half};
use xrpl_node::consensus::sig_verify::{verify_proposal, verify_validation_blob, SigOutcome};
use xrpl_node::consensus_record::parse_validation;
use xrpl_node::manifests::{self, Cap, Disposition, Lookup, ManifestCache, Source};
use xrpl_node::own_validated::Tally;
use xrpl_node::pq::{self, Profile};
use xrpl_node::unl_verify;

static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    reset();
    g
}

fn reset() {
    pq::force_quantum_uov(None);
    pq::force_quantum(None);
    pq::force_quantum_falcon(None);
    pq::force_profile(None);
    pq::force_on_chain_manifests(None);
    pq::set_network_id(0);
    manifests::reset();
}

/// AlphaNet's rules as the UOV private network had them: AlphaNet's profile, QuantumUOV and OnChainManifests on.
fn alphanet() {
    pq::force_profile(Some(Profile::AlphaNet));
    pq::force_quantum_uov(Some(true));
    pq::force_on_chain_manifests(Some(true));
}

fn load(name: &str) -> Value {
    let p = format!("{}/tests/vectors/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_str(&std::fs::read_to_string(p).expect("vectors")).expect("json")
}

fn hx(v: &Value) -> Vec<u8> {
    hex::decode(v.as_str().expect("a hex string")).expect("hex")
}

fn flip(b: &[u8], at: usize) -> Vec<u8> {
    let mut b = b.to_vec();
    b[at] ^= 0x01;
    b
}

/// The real data: the entries by keylet, the validators' names, and the live messages.
struct Real {
    /// keylet → the entry's bytes.
    state: HashMap<[u8; 32], Vec<u8>>,
    /// (name, master name, signing reference, manifest SHA-256 hex)
    validators: Vec<(String, Vec<u8>, Vec<u8>, String)>,
    entries: Vec<Value>,
    validations: Vec<Vec<u8>>,
    proposals: Vec<Value>,
    ledgers: Vec<(u32, [u8; 32])>,
    /// The manifests as the SetManifest envelopes carried them (what peers gossip).
    gossiped: Vec<Vec<u8>>,
}

fn real() -> Real {
    let m = load("pq_manifests_2026-12-08.json");
    let u = load("pq_uov_2026-12-08.json");
    let mut state = HashMap::new();
    for e in m["entries"].as_array().unwrap() {
        state.insert(<[u8; 32]>::try_from(hx(&e["index"])).unwrap(), hx(&e["data"]));
    }
    let validators = m["validators"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            (v["name"].as_str().unwrap().to_string(), hx(&v["master_name"]), hx(&v["signing_reference"]), v["manifest_sha256"].as_str().unwrap().to_uppercase())
        })
        .collect();
    let net = &u["privnet"];
    let gossiped = net["validators"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| {
            // The SetManifest envelope's Manifest object (E0 F0 … E1): the manifest's own bytes.
            let env = hx(&v["set_manifest"]["tx_blob"]);
            let start = env.windows(2).position(|w| w == [0xE0, 0xF0]).expect("an sfManifest") + 2;
            env[start..env.len() - 1].to_vec()
        })
        .collect();
    Real {
        state,
        validators,
        entries: m["entries"].as_array().unwrap().clone(),
        validations: net["validations"].as_array().unwrap().iter().map(|v| hx(&v["data"])).collect(),
        proposals: net["proposals"].as_array().unwrap().clone(),
        ledgers: net["validated_ledgers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| (l["ledger_index"].as_u64().unwrap() as u32, hx(&l["ledger_hash"]).try_into().unwrap()))
            .collect(),
        gossiped,
    }
}

impl Real {
    fn masters(&self) -> Vec<Vec<u8>> {
        self.validators.iter().map(|v| v.1.clone()).collect()
    }
    fn reader(&self) -> impl Fn(&[u8; 32]) -> Option<Vec<u8>> + '_ {
        |k| self.state.get(k).cloned()
    }
    fn proposal(&self, p: &Value) -> SigOutcome {
        let h = |k: &str| hx(&p[k]);
        verify_proposal(&h("node_pub_key"), &h("signature"), p["propose_seq"].as_u64().unwrap() as u32, p["close_time"].as_u64().unwrap() as u32, &h("previous_ledger"), &h("tx_set_hash"))
    }
    /// Every validation's and proposal's outcome, as (Valid, Unsupported, Invalid) counts.
    fn outcomes(&self) -> (usize, usize, usize) {
        let all: Vec<SigOutcome> = self.validations.iter().map(|v| verify_validation_blob(v)).chain(self.proposals.iter().map(|p| self.proposal(p))).collect();
        let n = |o| all.iter().filter(|x| **x == o).count();
        (n(SigOutcome::Valid), n(SigOutcome::Unsupported), n(SigOutcome::Invalid))
    }
    /// The engine's tally over the real validations, the three masters trusted with no signing key from a list (no list
    /// carries a UOV manifest): how many of the ten validated ledgers every validator counted for.
    fn ledgers_with_every_validator(&self) -> usize {
        let mut t = Tally::default();
        t.set_unl(&self.validators.iter().map(|v| (hex::encode_upper(&v.1), None)).collect::<Vec<_>>());
        for v in &self.validations {
            if verify_validation_blob(v) == SigOutcome::Valid {
                let p = parse_validation(v, 0).unwrap();
                t.vote(&p.signing_key, p.ledger_seq, p.ledger_hash, p.full, 0);
            }
        }
        self.ledgers.iter().filter(|(s, h)| t.count(*s, h) == 3).count()
    }
}

// ---- keys and manifests made here ---------------------------------------------------------------------------------

fn vl(len: usize) -> Vec<u8> {
    if len <= 192 {
        vec![len as u8]
    } else if len <= 12_480 {
        let a = len - 193;
        vec![(193 + (a >> 8)) as u8, (a & 0xFF) as u8]
    } else {
        let a = len - 12_481;
        vec![(241 + (a >> 16)) as u8, ((a >> 8) & 0xFF) as u8, (a & 0xFF) as u8]
    }
}

enum Key {
    Uov(xrpl_uov::SecretKey, Vec<u8>),
    Secp(Vec<u8>, Vec<u8>),
    Ed(Vec<u8>, Vec<u8>),
}

impl Key {
    fn pk(&self) -> &[u8] {
        match self {
            Key::Uov(_, form) => form,
            Key::Secp(_, pk) | Key::Ed(_, pk) => pk,
        }
    }
    /// The name a manifest gives it: a UOV key by `F2 ‖ SHA-512Half(form)`, computed here.
    fn name(&self) -> Vec<u8> {
        match self {
            Key::Uov(_, form) => [&[0xF2][..], &sha512_half(form)].concat(),
            _ => self.pk().to_vec(),
        }
    }
    fn sign(&self, msg: &[u8]) -> Vec<u8> {
        match self {
            Key::Uov(sk, _) => {
                let h = Sha512::digest([b"uov salt ".as_slice(), msg].concat());
                sk.sign_with_salt(msg, &h[..16].try_into().unwrap()).unwrap()
            }
            Key::Secp(sk, _) => secp256k1::sign(sk, &sha512_half(msg)).unwrap(),
            Key::Ed(sk, _) => ed25519::sign(sk, msg).unwrap(),
        }
    }
}

fn uov(seed: u8) -> Key {
    let (pk, sk) = xrpl_uov::keypair(&[seed; 32]);
    Key::Uov(sk, xrpl_uov::key_form(&pk).unwrap())
}

fn secp(seed: u16) -> Key {
    let mut s = [0x5Au8; 16];
    s[..2].copy_from_slice(&seed.to_be_bytes());
    let (sk, pk) = secp256k1::derive_keypair(&s).map(|(s, p)| (s.to_vec(), p)).unwrap();
    Key::Secp(sk, pk)
}

fn ed(seed: u16) -> Key {
    let mut s = [0xA5u8; 16];
    s[..2].copy_from_slice(&seed.to_be_bytes());
    let (sk, pk) = ed25519::derive_keypair(&s).map(|(s, p)| (s.to_vec(), p)).unwrap();
    Key::Ed(sk, pk)
}

/// A manifest of `master` naming `signing` at `seq`, signed by both over `MAN\0` ‖ fields, as xrpld signs one.
fn manifest(seq: u32, master: &Key, signing: &Key) -> Vec<u8> {
    let mut f = vec![0x24];
    f.extend_from_slice(&seq.to_be_bytes());
    f.push(0x71);
    f.extend(vl(master.pk().len()));
    f.extend_from_slice(master.pk());
    f.push(0x73);
    f.extend(vl(signing.pk().len()));
    f.extend_from_slice(signing.pk());
    let pre = [b"MAN\0".as_slice(), &f].concat();
    let (es, ms) = (signing.sign(&pre), master.sign(&pre));
    f.push(0x76);
    f.extend(vl(es.len()));
    f.extend_from_slice(&es);
    f.extend([0x70, 0x12]);
    f.extend(vl(ms.len()));
    f.extend_from_slice(&ms);
    f
}

/// A revocation: sequence 2^32-1, the master key and its signature only.
fn revocation(master: &Key) -> Vec<u8> {
    let mut f = vec![0x24];
    f.extend_from_slice(&u32::MAX.to_be_bytes());
    f.push(0x71);
    f.extend(vl(master.pk().len()));
    f.extend_from_slice(master.pk());
    let ms = master.sign(&[b"MAN\0".as_slice(), &f].concat());
    f.extend([0x70, 0x12]);
    f.extend(vl(ms.len()));
    f.extend_from_slice(&ms);
    f
}

/// The fields of a manifest, by (type, field).
fn fields(m: &[u8]) -> Vec<((u8, u8), Vec<u8>)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < m.len() {
        let (t, f, h) = match (m[i] >> 4, m[i] & 0x0F) {
            (t, 0) => (t, m[i + 1], 2),
            (t, f) => (t, f, 1),
        };
        let (len, p) = match t {
            1 => (2, 0),
            2 => (4, 0),
            7 => {
                let b0 = m[i + h] as usize;
                if b0 <= 192 {
                    (b0, 1)
                } else if b0 <= 240 {
                    (193 + (b0 - 193) * 256 + m[i + h + 1] as usize, 2)
                } else {
                    (12_481 + (b0 - 241) * 65_536 + m[i + h + 1] as usize * 256 + m[i + h + 2] as usize, 3)
                }
            }
            _ => panic!("a manifest field of type {t}"),
        };
        out.push(((t, f), m[i + h + p..i + h + p + len].to_vec()));
        i += h + p + len;
    }
    out
}

/// A `Manifest` ledger entry mirroring `m`, as SetManifest writes it (`SetManifest.cpp`, the spec's D): the entry type
/// and `ManifestID` of `profile`, Flags 0, the manifest's fields, the copies' pointer, the threading fields and the
/// master's account (any 20 bytes here: nothing reads it). Canonical order.
fn entry(m: &[u8], manifest_id: Option<[u8; 32]>, quantum: bool) -> Vec<u8> {
    let mut parts: Vec<((u8, u8), Vec<u8>)> = vec![
        ((1, 1), [vec![0x11], if quantum { vec![0x00, 0x4D] } else { vec![0x02, 0x1A] }].concat()),
        ((2, 2), vec![0x22, 0, 0, 0, 0]),
        ((2, 5), [vec![0x25], 34u32.to_be_bytes().to_vec()].concat()),
        ((5, 5), [vec![0x55], vec![0x77; 32]].concat()),
        ((8, 1), [vec![0x81, 0x14], vec![0x33; 20]].concat()),
    ];
    if let Some(id) = manifest_id {
        parts.push(((5, if quantum { 43 } else { 239 }), [if quantum { vec![0x50, 43] } else { vec![0x50, 239] }, id.to_vec()].concat()));
    }
    for ((t, f), v) in fields(m) {
        let head = match (t, f) {
            (1, 16) => vec![0x10, 0x10],
            (7, 18) => vec![0x70, 0x12],
            (t, f) => vec![(t << 4) | f],
        };
        let len = if t == 7 { vl(v.len()) } else { vec![] };
        parts.push(((t, f), [head, len, v].concat()));
    }
    parts.sort_by_key(|p| p.0);
    parts.into_iter().flat_map(|p| p.1).collect()
}

/// The ledger state a SetManifest leaves for `m`: the master copy, and the signing copy unless `m` revokes.
fn copies(m: &[u8], master: &Key, signing: Option<&Key>, quantum: bool) -> Vec<([u8; 32], Vec<u8>)> {
    let space = if quantum { b'M' } else { b'&' };
    let kl = |name: &[u8]| sha512_half(&[&[0, space][..], name].concat());
    let mk = kl(&master.name());
    match signing {
        None => vec![(mk, entry(m, None, quantum))],
        Some(s) => {
            let sk = kl(&s.name());
            vec![(mk, entry(m, Some(sk), quantum)), (sk, entry(m, Some(mk), quantum))]
        }
    }
}

/// A full validation by `key` (as the message names it) for `seq`/`hash`, signed by `signer` over the 32-byte
/// SHA-512Half of `VAL\0` ‖ fields (as xrpld signs every algorithm but secp256k1's digest of it, which is the same here).
fn validation(name: &[u8], signer: &Key, seq: u32, hash: [u8; 32]) -> Vec<u8> {
    let mut f = vec![0x22];
    f.extend_from_slice(&0x8000_0001_u32.to_be_bytes());
    f.push(0x26);
    f.extend_from_slice(&seq.to_be_bytes());
    f.push(0x29);
    f.extend_from_slice(&800_000_123_u32.to_be_bytes());
    f.push(0x51);
    f.extend_from_slice(&hash);
    f.push(0x73);
    f.extend(vl(name.len()));
    f.extend_from_slice(name);
    let digest = sha512_half(&[b"VAL\0".as_slice(), &f].concat());
    let sig = match signer {
        Key::Secp(sk, _) => secp256k1::sign(sk, &digest).unwrap(),
        k => k.sign(&digest),
    };
    f.push(0x76);
    f.extend(vl(sig.len()));
    f.extend_from_slice(&sig);
    f
}

fn tally_of(masters: &[Vec<u8>], list_signing: &[Option<Vec<u8>>], votes: &[Vec<u8>]) -> Tally {
    let mut t = Tally::default();
    t.set_unl(&masters.iter().zip(list_signing).map(|(m, s)| (hex::encode_upper(m), s.as_ref().map(hex::encode_upper))).collect::<Vec<_>>());
    for v in votes {
        if verify_validation_blob(v) == SigOutcome::Valid {
            let p = parse_validation(v, 0).unwrap();
            t.vote(&p.signing_key, p.ledger_seq, p.ledger_hash, p.full, 0);
        }
    }
    t
}

// ---- real data ------------------------------------------------------------------------------------------------

/// Each of the six entries xrpld wrote sits at the keylet the engine computes for its key's name (space '&', a UOV key
/// by its `F2`), and rebuilds, as xrpld's `manifestFromLedgerEntry` does, to exactly the manifest its validator signed
/// (the SHA-256 of the lab's key record); that manifest verifies. Under the develop profile ('M', 0x004D) the same
/// bytes are no Manifest entry.
#[test]
fn the_ledger_entries_rebuild_to_the_signed_manifests() {
    let _g = serial();
    alphanet();
    let r = real();
    assert_eq!(r.entries.len(), 6);
    for e in &r.entries {
        let v = r.validators.iter().find(|v| v.0 == e["validator"].as_str().unwrap()).unwrap();
        let name = if e["copy"] == "master" { &v.1 } else { &v.2 };
        assert_eq!(manifests::keylet(name).to_vec(), hx(&e["index"]), "{} {}", v.0, e["copy"]);
        let data = hx(&e["data"]);
        let m = manifests::manifest_from_entry(&data).expect("rebuilds");
        assert_eq!(hex::encode_upper(Sha256::digest(&m)), v.3, "{}: the manifest the validator signed", v.0);
        let split = unl_verify::verify_manifest_or_revocation(&m).expect("verifies with QuantumUOV");
        assert_eq!(manifests::name_of(&split.master_key), v.1);
        assert_eq!(manifests::name_of(split.signing_key.as_deref().unwrap()), v.2);
        assert!(manifests::keys_enabled(&split));
        // Before QuantumUOV the keys are not allowed and the manifest does not verify.
        pq::force_quantum_uov(Some(false));
        assert!(!manifests::keys_enabled(&split) && unl_verify::verify_manifest_or_revocation(&m).is_err());
        pq::force_quantum_uov(Some(true));
        // Another profile's entry type.
        pq::force_profile(Some(Profile::Quantum));
        assert!(manifests::manifest_from_entry(&data).unwrap_err().contains("not a Manifest"));
        pq::force_profile(Some(Profile::AlphaNet));
    }
    println!("6 real Manifest entries (n1 UOV/UOV 93,576 B a copy, n2 Ed25519/UOV and n3 secp256k1/UOV 46,9xx B): each at the engine's keylet, each rebuilding to the exact manifest its validator signed, each verifying");
}

/// With NO manifest from a list, a file or a peer, the three UOV validators' manifests come from the ledger alone:
/// before, all 60 real messages are `Unsupported` (unresolved, as xrpld drops them) and the tally counts nobody;
/// after one read of the trusted masters' copies, all 60 are `Valid` and the tally reaches all three validators on all
/// ten ledgers. Without OnChainManifests nothing is read; without QuantumUOV every copy is refused.
#[test]
fn the_ledger_alone_resolves_every_uov_validator() {
    let _g = serial();
    alphanet();
    let r = real();
    let masters = r.masters();
    assert_eq!(r.outcomes(), (0, 60, 0), "no manifest held: unresolved, never Invalid");
    assert_eq!(r.ledgers_with_every_validator(), 0);

    pq::force_on_chain_manifests(Some(false));
    let none = manifests::update(|c| c.apply_ledger(&r.reader(), &masters, 34));
    assert_eq!((none.read, none.found, none.accepted.len()), (0, 0, 0), "OnChainManifests off: nothing read");
    pq::force_on_chain_manifests(Some(true));

    pq::force_quantum_uov(Some(false));
    let refused = manifests::update(|c| c.apply_ledger(&r.reader(), &masters, 34));
    assert_eq!((refused.found, refused.accepted.len(), refused.refused.len()), (3, 0, 3));
    assert!(refused.refused.iter().all(|(_, why)| why == "has a key the rules do not accept"));
    pq::force_quantum_uov(Some(true));
    // Refused at that sequence: not parsed again for the same copy.
    let again = manifests::update(|c| c.apply_ledger(&r.reader(), &masters, 35));
    assert_eq!((again.found, again.accepted.len(), again.refused.len()), (3, 0, 0), "a refused copy is not read again");
    manifests::reset();

    let rep = manifests::update(|c| c.apply_ledger(&r.reader(), &masters, 34));
    assert_eq!((rep.read, rep.found, rep.accepted.len(), rep.refused.len()), (3, 3, 3, 0), "{rep:?}");
    manifests::with(|c| {
        for v in &r.validators {
            let h = c.held(&v.1).expect("held");
            assert_eq!((h.sequence, h.source), (1, Source::Ledger));
            assert_eq!(manifests::name_of(h.signing_key.as_deref().unwrap()), v.2);
            assert_eq!(c.master_of(&v.2), Some(v.1.as_slice()));
        }
    });
    assert_eq!(r.outcomes(), (60, 0, 0), "every real validation and proposal Valid");
    assert_eq!(r.ledgers_with_every_validator(), 10, "all three validators on all ten ledgers");
    // Read again: nothing newer.
    let next = manifests::update(|c| c.apply_ledger(&r.reader(), &masters, 35));
    assert_eq!((next.found, next.accepted.len(), next.not_newer), (3, 0, 3));
    // A flipped byte in a real validation is still Invalid; in its reference, unresolved.
    let v = &r.validations[0];
    let s = xrpl_node::consensus::sig_verify::split_validation_blob(v).unwrap();
    let sig_at = v.windows(s.signature.len()).position(|w| w == s.signature.as_slice()).unwrap();
    let key_at = v.windows(33).position(|w| w == s.signing_pub_key.as_slice()).unwrap();
    assert_eq!(verify_validation_blob(&flip(v, sig_at + 60)), SigOutcome::Invalid);
    assert_eq!(verify_validation_blob(&flip(v, key_at + 5)), SigOutcome::Unsupported);
    println!("the ledger alone: 3 manifests read from 3 copies, 30 + 30 real messages Unsupported before and Valid after, the tally on all 10 ledgers with all 3 validators; OnChainManifests off reads nothing; QuantumUOV off refuses all 3 copies, once");
}

/// An `F2` no held manifest names, as AUF's `ManifestLookup::keyFromLedger` handles it: one read of the trusted
/// masters' copies per validated ledger (the message that missed stays unresolved, as xrpld drops it), never a read at
/// the reference's own keylet; then the reference resolves. A reference the copies do not name is remembered for that
/// ledger and costs no further read; the next ledger may read again. No validated ledger, OnChainManifests or QuantumUOV
/// off, or the develop profile: nothing is read.
#[test]
fn an_unknown_reference_reads_the_trusted_copies_once_per_ledger() {
    let _g = serial();
    alphanet();
    let r = real();
    let masters = r.masters();
    let reads: RefCell<Vec<[u8; 32]>> = RefCell::new(Vec::new());
    let reader = |k: &[u8; 32]| {
        reads.borrow_mut().push(*k);
        r.state.get(k).cloned()
    };
    let n1 = &r.validators[0].2;
    let unknown = flip(n1, 9);
    let mut c = ManifestCache::default();
    assert_eq!(c.lookup_reference(n1, &reader, &masters, None), Lookup::Unresolved, "no validated ledger");
    pq::force_quantum_uov(Some(false));
    assert_eq!(c.lookup_reference(n1, &reader, &masters, Some(34)), Lookup::Unresolved);
    pq::force_quantum_uov(Some(true));
    pq::force_profile(Some(Profile::Quantum));
    assert_eq!(c.lookup_reference(n1, &reader, &masters, Some(34)), Lookup::Unresolved, "xrplf/quantum reads only its cache");
    pq::force_profile(Some(Profile::AlphaNet));
    assert!(reads.borrow().is_empty());

    let Lookup::Read(rep) = c.lookup_reference(n1, &reader, &masters, Some(34)) else { panic!("a read") };
    assert_eq!(rep.accepted.len(), 3);
    let read_keys: HashSet<[u8; 32]> = reads.borrow().iter().copied().collect();
    let master_keylets: HashSet<[u8; 32]> = masters.iter().map(|m| manifests::keylet(m)).collect();
    assert_eq!(read_keys, master_keylets, "only the trusted masters' copies");
    assert!(!read_keys.contains(&manifests::keylet(n1)), "never the reference's own keylet");
    assert!(matches!(c.lookup_reference(n1, &reader, &masters, Some(34)), Lookup::Found(k) if pq::is_uov_key_form(&k)));
    let before = reads.borrow().len();
    assert_eq!(c.lookup_reference(&unknown, &reader, &masters, Some(34)), Lookup::Unresolved, "applied for 34; not named");
    assert_eq!(c.lookup_reference(&unknown, &reader, &masters, Some(34)), Lookup::Unresolved, "negative cache");
    assert_eq!(reads.borrow().len(), before, "no read for it at ledger 34");
    assert!(matches!(c.lookup_reference(&unknown, &reader, &masters, Some(35)), Lookup::Read(_)), "a newer ledger is read");
    assert_eq!(c.lookup_reference(&unknown, &reader, &masters, Some(35)), Lookup::Unresolved);
    println!("unknown F2: one read of the 3 trusted masters' copies per validated ledger (never the reference's own keylet), then found; an unnamed reference cached as a miss for that ledger");
}

/// A full signing key no manifest maps (xrpld's `applyLedgerSigningKey`, from `RCLValidations`): one read of
/// `keylet::manifest(key)` per key per ledger, the copy applied `Capped`. Shown on n2's real signing copy, read by its
/// reference (the name a UOV signing key goes by).
#[test]
fn an_unknown_signing_key_reads_its_own_keylet() {
    let _g = serial();
    alphanet();
    let r = real();
    let reads = RefCell::new(0);
    let reader = |k: &[u8; 32]| {
        *reads.borrow_mut() += 1;
        r.state.get(k).cloned()
    };
    let n2 = &r.validators[1];
    let form = manifests::manifest_from_entry(&r.state[&manifests::keylet(&n2.2)]).unwrap();
    let signing = unl_verify::split_manifest(&form).unwrap().signing_key.unwrap();
    let mut c = ManifestCache::default();
    assert_eq!(c.lookup_signing_key(&signing, &reader, 34), Some(n2.1.clone()));
    assert_eq!(*reads.borrow(), 1);
    assert_eq!(c.held(&n2.1).map(|h| h.source), Some(Source::Ledger));
    // Known now: no read.
    assert_eq!(c.lookup_signing_key(&signing, &reader, 35), Some(n2.1.clone()));
    assert_eq!(*reads.borrow(), 1);
    // A key no entry names: one read per ledger.
    let other = secp(7);
    assert_eq!(c.lookup_signing_key(other.pk(), &reader, 35), None);
    assert_eq!(c.lookup_signing_key(other.pk(), &reader, 35), None);
    assert_eq!(*reads.borrow(), 2, "one read for that key at ledger 35");
    assert_eq!(c.lookup_signing_key(other.pk(), &reader, 36), None);
    assert_eq!(*reads.borrow(), 3);
    pq::force_on_chain_manifests(Some(false));
    assert_eq!(c.lookup_signing_key(other.pk(), &reader, 37), None);
    assert_eq!(*reads.borrow(), 3, "OnChainManifests off: no read");
    println!("unknown signing key: n2's real signing copy read at its own keylet (by its F2) and applied; one read per key per ledger");
}

/// Peers' manifests (`TMManifests`), as xrpld's `OverlayImpl::onManifests` takes them: the three real manifests (as
/// the validators' SetManifest envelopes carried them) resolve every real message; `[manifest_gossip] 0` drops them;
/// before QuantumUOV they are over the 358 / 7,616-byte bound and never read; forgeries are `Invalid`; at most 300
/// untrusted manifests a message and 300 untrusted masters in all.
#[test]
fn gossip_is_kept_as_xrpld_keeps_it() {
    let _g = serial();
    alphanet();
    let r = real();
    let listed: HashSet<Vec<u8>> = r.masters().into_iter().collect();
    assert_eq!(r.gossiped.len(), 3);
    let mut c = ManifestCache::default();
    let off = c.apply_gossip(&r.gossiped, &listed, false);
    assert!(off.dropped && c.is_empty(), "[manifest_gossip] 0");
    pq::force_quantum_uov(Some(false));
    assert_eq!(c.apply_gossip(&r.gossiped, &listed, true).refused_unread, 3, "358 bytes before QuantumUOV");
    pq::force_quantum(Some(true));
    assert_eq!(c.apply_gossip(&r.gossiped, &listed, true).refused_unread, 3, "7,616 bytes with Quantum alone");
    pq::force_quantum(None);
    pq::force_quantum_uov(Some(true));
    let forged: Vec<Vec<u8>> = r.gossiped.iter().map(|m| flip(m, m.len() - 30)).collect();
    let f = c.apply_gossip(&forged, &listed, true);
    assert_eq!(f.accepted, 0);
    assert!(f.results.iter().all(|(_, d)| d.starts_with("Invalid")), "{:?}", f.results);

    assert_eq!(manifests::update(|c| c.apply_gossip(&r.gossiped, &listed, true)).accepted, 3);
    assert_eq!(r.outcomes(), (60, 0, 0));
    assert_eq!(r.ledgers_with_every_validator(), 10);
    assert!(manifests::with(|c| r.validators.iter().all(|v| c.held(&v.1).is_some_and(|h| h.source == Source::Gossip))));
    // The same again: Stale.
    let again = manifests::update(|c| c.apply_gossip(&r.gossiped, &listed, true));
    assert!(again.results.iter().all(|(_, d)| d == "Stale"));

    // Untrusted masters: Capped, at most 300 a message, and 300 in all.
    let mut c = ManifestCache::default();
    let many: Vec<Vec<u8>> = (0..301u16).map(|i| manifest(1, &ed(i), &secp(i))).collect();
    let rep = c.apply_gossip(&many, &HashSet::new(), true);
    assert_eq!((rep.accepted, rep.skipped_untrusted), (300, 1));
    assert_eq!(c.apply(&many[300], Cap::Capped, Source::Gossip), Disposition::UntrustedCapacity);
    let trusted_one = manifest(1, &ed(1000), &secp(1000));
    let trusted: HashSet<Vec<u8>> = [ed(1000).name()].into_iter().collect();
    assert_eq!(c.apply_gossip(&[trusted_one], &trusted, true).accepted, 1, "a listed master is Uncapped");
    // An update of a held untrusted master still passes the cap.
    assert_eq!(c.apply(&manifest(2, &ed(5), &secp(2005)), Cap::Capped, Source::Gossip), Disposition::Accepted);
    println!("gossip: 3 real UOV manifests resolve all 60 messages; dropped with gossip off; unread over 358 / 7,616 bytes before QuantumUOV; forgeries Invalid; 300 untrusted a message and in all");
}

/// A real rotation and revocation (the vectors' `live_rotation`: the same validators on a fresh network, 2026-12-08
/// 22:59 UTC): n2's sequence-2 manifest with a new UOV signing key, put on the ledger by the validators' own xrpld, and n3's
/// revocation, as xrpld's `ledger_entry` gave them, the old signing copies gone. Read after the setup's copies: n2's old
/// reference stops resolving and its new one resolves; n3's resolves no more; the tally counts n1 and n2 and its quorum
/// is the two's.
#[test]
fn a_real_rotation_and_revocation_read_from_the_ledger() {
    let _g = serial();
    alphanet();
    let r = real();
    let live = load("pq_manifests_2026-12-08.json")["live_rotation"].clone();
    let masters = r.masters();
    let vals: HashMap<String, Vec<Vec<u8>>> = live["validations"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, v)| (k.clone(), v.as_array().unwrap().iter().map(|x| hx(&x["data"])).collect()))
        .collect();
    let (old2, new2) = (live["n2_old_signing_reference"].as_str().unwrap(), live["n2_new_signing_reference"].as_str().unwrap());
    let n1 = hex::encode_upper(&r.validators[0].2);
    let n3 = hex::encode_upper(&r.validators[2].2);
    let all = |k: &str| vals[k].iter().map(|v| verify_validation_blob(v)).collect::<Vec<_>>();
    // The setup's copies: n2's old key and n3 resolve, n2's new key does not.
    let mut state = r.state.clone();
    assert_eq!(manifests::update(|c| c.apply_ledger(&|k| state.get(k).cloned(), &masters, 34)).accepted.len(), 3);
    assert!(all(old2).iter().chain(all(&n3).iter()).chain(all(&n1).iter()).all(|o| *o == SigOutcome::Valid));
    assert!(all(new2).iter().all(|o| *o == SigOutcome::Unsupported), "the new key before its manifest");
    // The state after the rotation and the revocation.
    for e in live["entries"].as_array().unwrap() {
        state.insert(hx(&e["index"]).try_into().unwrap(), hx(&e["data"]));
    }
    for g in live["gone"].as_array().unwrap() {
        state.remove(&<[u8; 32]>::try_from(hx(g)).unwrap());
    }
    let rep = manifests::update(|c| c.apply_ledger(&|k| state.get(k).cloned(), &masters, live["ledger_index"].as_u64().unwrap() as u32));
    assert_eq!((rep.accepted.len(), rep.not_newer), (2, 1), "{rep:?}");
    assert!(manifests::revoked(&r.validators[2].1));
    assert_eq!(manifests::with(|c| c.held(&r.validators[1].1).map(|h| h.sequence)), Some(2));
    assert!(all(old2).iter().all(|o| *o == SigOutcome::Unsupported), "n2's old reference");
    assert!(all(new2).iter().all(|o| *o == SigOutcome::Valid), "n2's new reference");
    assert!(all(&n3).iter().all(|o| *o == SigOutcome::Unsupported), "the revoked validator");
    assert!(all(&n1).iter().all(|o| *o == SigOutcome::Valid));
    // The tally on the five ledgers after the rotation: n1 and n2 (new key) count, n3 does not; quorum of the two.
    let mut t = Tally::default();
    t.set_unl(&r.validators.iter().map(|v| (hex::encode_upper(&v.1), None)).collect::<Vec<_>>());
    let mut seqs = std::collections::BTreeMap::new();
    for v in vals[new2].iter().chain(vals[&n1].iter()).chain(vals[&n3].iter()) {
        if verify_validation_blob(v) == SigOutcome::Valid {
            let p = parse_validation(v, 0).unwrap();
            t.vote(&p.signing_key, p.ledger_seq, p.ledger_hash, p.full, 0);
            seqs.insert(p.ledger_seq, p.ledger_hash);
        }
    }
    assert_eq!(t.quorum(), xrpl_node::consensus::quorum::quorum(2, 2));
    let after: Vec<u32> = vals[new2].iter().map(|v| parse_validation(v, 0).unwrap().ledger_seq).collect();
    assert!(after.iter().all(|s| t.count(*s, &seqs[s]) == 2 && t.count(*s, &seqs[s]) >= t.quorum()), "n1 and n2 on each ledger, at quorum");
    println!("a real rotation and revocation read from the ledger: n2's old reference Unsupported, its new one Valid; n3 revoked, Unsupported; the tally at quorum with n1 and n2 on 5 ledgers");
}

// ---- made here --------------------------------------------------------------------------------------------------

/// xrpld has no precedence by source: the highest sequence wins, a revocation is final, and the ledger never rolls a
/// node back. A list's manifest, a newer one by gossip, the ledger's older copy, a newer one on the ledger, gossip at an
/// equal sequence, a revocation. The tally follows: the old signing key stops counting the moment a newer manifest is
/// held, and a revoked master leaves the quorum.
#[test]
fn the_highest_sequence_wins_whatever_the_source() {
    let _g = serial();
    alphanet();
    let (m, a, b) = (ed(1), ed(2), ed(3));
    let (k1, k2, k3, k3b) = (secp(11), secp(12), secp(13), secp(14));
    let listed: HashSet<Vec<u8>> = [m.name(), a.name(), b.name()].into_iter().collect();
    let masters: Vec<Vec<u8>> = vec![m.name(), a.name(), b.name()];
    let m1 = manifest(1, &m, &k1);
    let list = vec![m1.clone(), manifest(1, &a, &secp(21)), manifest(1, &b, &secp(22))];
    let d = manifests::update(|c| c.apply_list(&list, &listed));
    assert!(d.iter().all(|d| *d == Disposition::Accepted));
    assert_eq!(manifests::master_of(k1.pk()), Some(m.name()));

    // The tally, with the list's pairing (M ↔ k1): k1 counts.
    let ledger = |sig: &Key, name: &[u8], seq: u32| validation(name, sig, seq, [seq as u8; 32]);
    let t = tally_of(&masters, &[Some(k1.pk().to_vec()), None, None], &[ledger(&k1, k1.pk(), 5)]);
    assert_eq!(t.count(5, &[5; 32]), 1);

    // Gossip, sequence 2: accepted; k1 no longer names M (and stops counting, though the list paired them); k2 does.
    let m2 = manifest(2, &m, &k2);
    assert_eq!(manifests::update(|c| c.apply(&m2, Cap::Uncapped, Source::Gossip)), Disposition::Accepted);
    assert_eq!((manifests::master_of(k1.pk()), manifests::master_of(k2.pk())), (None, Some(m.name())));
    let t = tally_of(&masters, &[Some(k1.pk().to_vec()), None, None], &[ledger(&k1, k1.pk(), 6), ledger(&k2, k2.pk(), 7)]);
    assert_eq!((t.count(6, &[6; 32]), t.count(7, &[7; 32])), (0, 1), "the rotated-away key counts for nothing");

    // The ledger's older copy (sequence 1): never a rollback.
    let state1: HashMap<[u8; 32], Vec<u8>> = copies(&m1, &m, Some(&k1), false).into_iter().collect();
    let rep = manifests::update(|c| c.apply_ledger(&|k| state1.get(k).cloned(), &masters, 10));
    assert_eq!((rep.found, rep.accepted.len(), rep.not_newer), (1, 0, 1));
    // The list again with sequence 1: Stale.
    assert_eq!(manifests::update(|c| c.apply_list(&[m1.clone()], &listed)), vec![Disposition::Stale]);
    // A newer manifest on the ledger (sequence 3): accepted, from the ledger.
    let m3 = manifest(3, &m, &k3);
    let state3: HashMap<[u8; 32], Vec<u8>> = copies(&m3, &m, Some(&k3), false).into_iter().collect();
    let rep = manifests::update(|c| c.apply_ledger(&|k| state3.get(k).cloned(), &masters, 11));
    assert_eq!(rep.accepted.len(), 1);
    assert_eq!(manifests::with(|c| c.held(&m.name()).map(|h| (h.sequence, h.source))), Some((3, Source::Ledger)));
    // Gossip at the same sequence with another key: Stale (not above the held one).
    assert_eq!(manifests::update(|c| c.apply(&manifest(3, &m, &k3b), Cap::Uncapped, Source::Gossip)), Disposition::Stale);
    assert_eq!(manifests::master_of(k3.pk()), Some(m.name()));

    // The reference map follows the cache: an ML-DSA-free network has no references, but the published map is the
    // cache's current signing keys (secp256k1 keys have none).
    assert_eq!(manifests::publish(), 0);

    // A revocation by gossip: final. M's key no longer names it; nothing newer is taken; the tally drops M.
    let rev = revocation(&m);
    assert_eq!(manifests::update(|c| c.apply(&rev, Cap::Uncapped, Source::Gossip)), Disposition::Accepted);
    assert!(manifests::revoked(&m.name()));
    assert_eq!(manifests::master_of(k3.pk()), None);
    let state4: HashMap<[u8; 32], Vec<u8>> = copies(&manifest(4, &m, &k1), &m, Some(&k1), false).into_iter().collect();
    let rep = manifests::update(|c| c.apply_ledger(&|k| state4.get(k).cloned(), &masters, 12));
    assert_eq!((rep.accepted.len(), rep.not_newer), (0, 1), "nothing supersedes a revocation");
    assert_eq!(manifests::update(|c| c.apply(&manifest(5, &m, &k1), Cap::Uncapped, Source::Gossip)), Disposition::Stale);
    let votes = [ledger(&k3, k3.pk(), 8), ledger(&secp(21), secp(21).pk(), 8), ledger(&secp(22), secp(22).pk(), 8)];
    let t = tally_of(&masters, &[None, None, None], &votes);
    assert_eq!(t.count(8, &[8; 32]), 2, "the revoked master's vote is not counted");
    assert_eq!((t.unl_size(), t.quorum()), (3, xrpl_node::consensus::quorum::quorum(2, 2)), "the quorum of the two left");
    println!("precedence: list seq 1 < gossip seq 2 < ledger seq 3; the ledger's older copy, the list again and gossip at an equal sequence are Stale; a revocation is final and leaves the quorum");
}

/// A UOV validator rotates its signing key and is then revoked, on the ledger (as AUF's `SetManifest` stores them:
/// both copies of the new manifest, the old signing copy gone; a revocation's master copy alone). Its old reference
/// stops resolving at once, the new one resolves, and after the revocation neither does.
#[test]
fn rotations_and_revocations_on_the_ledger() {
    let _g = serial();
    alphanet();
    let (m, u1, u2) = (ed(40), uov(41), uov(42));
    let (peer_a, peer_b) = ((ed(50), secp(51)), (ed(52), secp(53)));
    let masters = vec![m.name(), peer_a.0.name(), peer_b.0.name()];
    let mut state: HashMap<[u8; 32], Vec<u8>> = HashMap::new();
    for (mm, s) in [(&peer_a.0, &peer_a.1), (&peer_b.0, &peer_b.1)] {
        state.extend(copies(&manifest(1, mm, s), mm, Some(s), false));
    }
    let m1 = manifest(1, &m, &u1);
    state.extend(copies(&m1, &m, Some(&u1), false));
    let rep = manifests::update(|c| c.apply_ledger(&|k| state.get(k).cloned(), &masters, 20));
    assert_eq!(rep.accepted.len(), 3);
    let v1 = validation(&u1.name(), &u1, 20, [20; 32]);
    assert_eq!(verify_validation_blob(&v1), SigOutcome::Valid);

    // Rotation: sequence 2 names u2; SetManifest erases the old copies and writes two new ones.
    let m2 = manifest(2, &m, &u2);
    for (k, _) in copies(&m1, &m, Some(&u1), false) {
        state.remove(&k);
    }
    state.extend(copies(&m2, &m, Some(&u2), false));
    let rep = manifests::update(|c| c.apply_ledger(&|k| state.get(k).cloned(), &masters, 21));
    assert_eq!((rep.accepted.len(), rep.not_newer), (1, 2));
    assert_eq!(verify_validation_blob(&v1), SigOutcome::Unsupported, "the old reference no longer resolves");
    let v2 = validation(&u2.name(), &u2, 21, [21; 32]);
    assert_eq!(verify_validation_blob(&v2), SigOutcome::Valid);
    assert_eq!(manifests::with(|c| c.master_of(&u1.name()).is_none() && c.master_of(&u2.name()) == Some(m.name().as_slice())), true);
    let others = |seq: u32| vec![validation(peer_a.1.pk(), &peer_a.1, seq, [seq as u8; 32]), validation(peer_b.1.pk(), &peer_b.1, seq, [seq as u8; 32])];
    let t = tally_of(&masters, &[None, None, None], &[vec![v2.clone()], others(21)].concat());
    assert_eq!(t.count(21, &[21; 32]), 3);
    // The old signing copy is gone: its keylet holds nothing, so a lookup by the old key finds no master.
    assert!(state.get(&manifests::keylet(&u1.name())).is_none());
    assert_eq!(manifests::update(|c| c.lookup_signing_key(u1.pk(), &|k| state.get(k).cloned(), 21)), None);

    // Revocation: the master copy alone, sequence 2^32-1.
    for (k, _) in copies(&m2, &m, Some(&u2), false) {
        state.remove(&k);
    }
    let rev = revocation(&m);
    state.extend(copies(&rev, &m, None, false));
    let rep = manifests::update(|c| c.apply_ledger(&|k| state.get(k).cloned(), &masters, 22));
    assert_eq!(rep.accepted.len(), 1);
    assert!(manifests::revoked(&m.name()));
    let v3 = validation(&u2.name(), &u2, 22, [22; 32]);
    assert_eq!(verify_validation_blob(&v3), SigOutcome::Unsupported, "a revoked validator's reference resolves to nothing");
    let t = tally_of(&masters, &[None, None, None], &[vec![v3], others(22)].concat());
    assert_eq!((t.count(22, &[22; 32]), t.quorum()), (2, xrpl_node::consensus::quorum::quorum(2, 2)));
    // Rolling back to the sequence-2 copies changes nothing.
    state.extend(copies(&m2, &m, Some(&u2), false));
    let rep = manifests::update(|c| c.apply_ledger(&|k| state.get(k).cloned(), &masters, 23));
    assert_eq!(rep.accepted.len(), 0);
    assert!(manifests::revoked(&m.name()));
    println!("rotation on the ledger: the old UOV reference Unsupported at once, the new one Valid and counted; revocation: neither resolves, the master leaves the quorum; no rollback");
}

/// Copies the ledger read refuses, as AUF's `ManifestLookup` refuses them (and remembers, so the same copy is not
/// parsed and verified again): one stored under another master's key, a forged one, keys the rules do not allow;
/// another entry type at the keylet is no copy at all; xrpld's `BadMasterKey` and `BadEphemeralKey`.
#[test]
fn ledger_copies_that_are_refused() {
    let _g = serial();
    alphanet();
    let (a, b, ka, kb) = (ed(60), ed(61), secp(62), secp(63));
    let masters = vec![a.name(), b.name()];
    let ma = manifest(1, &a, &ka);
    let mb = manifest(1, &b, &kb);
    // B's manifest stored under A's key.
    let mut state: HashMap<[u8; 32], Vec<u8>> = HashMap::new();
    state.insert(manifests::keylet(&a.name()), copies(&mb, &b, Some(&kb), false)[0].1.clone());
    // A forged copy for B: a flipped byte of its master signature.
    let forged = flip(&mb, mb.len() - 10);
    state.insert(manifests::keylet(&b.name()), entry(&forged, None, false));
    let mut c = ManifestCache::default();
    let rep = c.apply_ledger(&|k| state.get(k).cloned(), &masters, 30);
    assert_eq!(rep.accepted.len(), 0);
    let why: HashMap<String, String> = rep.refused.iter().cloned().collect();
    assert_eq!(why.len(), 2);
    assert!(why.values().any(|w| w == "names another master key"));
    assert!(why.values().any(|w| w.starts_with("Invalid")));
    let rep = c.apply_ledger(&|k| state.get(k).cloned(), &masters, 31);
    assert_eq!(rep.refused.len(), 0, "the same copies are not parsed again");
    // Another entry type at the keylet: no copy.
    let mut other = entry(&ma, None, false);
    other[1..3].copy_from_slice(&[0x00, 0x61]);
    let st2: HashMap<[u8; 32], Vec<u8>> = [(manifests::keylet(&a.name()), other)].into_iter().collect();
    let rep = ManifestCache::default().apply_ledger(&|k| st2.get(k).cloned(), &masters, 30);
    assert_eq!((rep.found, rep.refused.len()), (0, 0));
    // BadMasterKey: a manifest whose master is a held manifest's signing key; BadEphemeralKey: a signing key in use.
    let mut c = ManifestCache::default();
    assert_eq!(c.apply(&ma, Cap::Uncapped, Source::Gossip), Disposition::Accepted);
    // `secp(62)` again is A's signing key `ka`, now as a master.
    assert_eq!(c.apply(&manifest(1, &secp(62), &secp(64)), Cap::Uncapped, Source::Gossip), Disposition::BadMasterKey);
    assert_eq!(c.apply(&manifest(1, &b, &ka), Cap::Uncapped, Source::Gossip), Disposition::BadEphemeralKey);
    assert_eq!(c.apply(&manifest(1, &b, &a), Cap::Uncapped, Source::Gossip), Disposition::BadEphemeralKey, "a master as a signing key");
    println!("refused copies: another master's, a forged one (remembered, not verified again); another entry type ignored; BadMasterKey and BadEphemeralKey as xrpld");
}

/// Under the develop profile (`xrplf/quantum` @683bd971f0) the entries are 0x004D in space 'M' with `ManifestID` 43, the
/// masters the cache holds are read too (`Capped`), and a held manifest newer than the ledger's copy is counted (xrpld
/// publishes it). AlphaNet's keylets and entry type are not read there, and the other way round.
#[test]
fn the_quantum_profile_reads_develops_keylets() {
    let _g = serial();
    pq::force_profile(Some(Profile::Quantum));
    pq::force_on_chain_manifests(Some(true));
    let (a, ka, ka2, x, kx, kx2) = (ed(70), secp(71), secp(72), ed(73), secp(74), secp(75));
    let masters = vec![a.name()];
    let mut c = ManifestCache::default();
    // X is held (from gossip, untrusted) but not trusted. Since `xrplf/quantum`'s merge of rippled 3.5.0 (@ab285170bf)
    // its manifest waits in the probation tier until X validates (catch-up 3; `tests/pq_manifest_tiers.rs`).
    assert_eq!(c.apply(&manifest(1, &x, &kx), Cap::Capped, Source::Gossip), Disposition::AcceptedProbation);
    let mut state: HashMap<[u8; 32], Vec<u8>> = HashMap::new();
    state.extend(copies(&manifest(2, &a, &ka2), &a, Some(&ka2), true));
    state.extend(copies(&manifest(2, &x, &kx2), &x, Some(&kx2), true));
    assert_eq!(manifests::keylet(&a.name()), sha512_half(&[&[0, b'M'][..], &a.name()].concat()));
    let rep = c.apply_ledger(&|k| state.get(k).cloned(), &masters, 40);
    assert_eq!(rep.accepted.len(), 2, "the trusted master and the held one (its update stored, UntrustedThrottled)");
    assert_eq!(c.master_of(kx2.pk()), Some(x.name().as_slice()));
    // A held manifest newer than the ledger's: counted, not applied.
    assert_eq!(c.apply(&manifest(3, &a, &ka), Cap::Uncapped, Source::Gossip), Disposition::Accepted);
    let rep = c.apply_ledger(&|k| state.get(k).cloned(), &masters, 41);
    assert_eq!((rep.held_newer, rep.accepted.len()), (1, 0));
    // AlphaNet's profile reads other keylets and refuses 0x004D.
    pq::force_profile(Some(Profile::AlphaNet));
    pq::force_quantum_uov(Some(true));
    let rep = ManifestCache::default().apply_ledger(&|k| state.get(k).cloned(), &masters, 40);
    assert_eq!((rep.found, rep.accepted.len()), (0, 0));
    let moved: HashMap<[u8; 32], Vec<u8>> = state.values().map(|e| (manifests::keylet(&a.name()), e.clone())).collect();
    let rep = ManifestCache::default().apply_ledger(&|k| moved.get(k).cloned(), &masters, 40);
    assert_eq!((rep.found, rep.accepted.len()), (0, 0), "a 0x004D entry is no Manifest on AlphaNet");
    println!("develop profile: space 'M', type 0x004D; held masters read too; a held newer manifest counted; neither profile reads the other's entries");
}

/// The list goes through the same cache (`note_list`, as `live_viewer` and `unl_refresh` load one): its masters become
/// the trusted ones, its manifests are applied `Uncapped`, and a newer manifest from the ledger is not undone by the
/// list loading again.
#[test]
fn the_list_feeds_the_same_cache() {
    let _g = serial();
    alphanet();
    let (m, k1, k2) = (ed(80), secp(81), secp(82));
    let m1 = manifest(1, &m, &k1);
    let v = unl_verify::VerifiedUnl {
        publisher: "ED00".into(),
        sequence: 1,
        expiration: 0,
        entries: vec![xrpl_node::unl_fetch::UnlEntry { public_key: hex::encode_upper(m.name()), signing_key: Some(hex::encode_upper(k1.pk())) }],
        manifests_rejected: 0,
        masters_waiting: 0,
        manifests: vec![m1.clone()],
    };
    manifests::note_list(&v);
    assert_eq!(manifests::trusted(), vec![m.name()]);
    assert_eq!(manifests::with(|c| c.held(&m.name()).map(|h| h.source)), Some(Source::List));
    let state: HashMap<[u8; 32], Vec<u8>> = copies(&manifest(2, &m, &k2), &m, Some(&k2), false).into_iter().collect();
    let rep = manifests::on_validated_ledger(50, &|k| state.get(k).cloned());
    assert_eq!(rep.accepted.len(), 1);
    manifests::note_list(&v);
    assert_eq!(manifests::with(|c| c.held(&m.name()).map(|h| (h.sequence, h.source))), Some((2, Source::Ledger)), "the list's older manifest is Stale");
    assert_eq!(manifests::master_of(k1.pk()), None);
    println!("the list's manifests go through the same cache; the ledger's newer one stays when the list loads again");
}
