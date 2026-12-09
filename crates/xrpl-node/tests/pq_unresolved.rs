//! Catch-up 3, engine gap 1: a validation whose validator reference (`F2`) named no key is parsed again when a copy
//! arrives, as xrpld does since `xrplf/quantum` @ab285170bf (commit a5c67f8: `HashRouterFlags::UNRESOLVED`,
//! `PeerImp.cpp:3239`, `:3252`, `:3343`; its test "A copy of a validation that came before the manifest is parsed again
//! and relayed"). AlphaNet's code reaches the same end another way: it suppresses a validation only after checking it.
//! Until 2026-12-09 `live_viewer` remembered every message for up to 30 s before looking at it, so a validation that
//! came before its manifest was never counted. Each copy goes here through exactly the calls `live_viewer` makes
//! (`SeenMessages::first_copy`, `SeenMessages::check_validation` / `after_proposal`), then the engine's tally.
//!   cargo test -p xrpl-node --features pq --test pq_unresolved -- --nocapture --test-threads 1
//! Real data: the UOV private network's 30 validations and 30 proposals and its three manifests as the validators'
//! `SetManifest` envelopes carried them (`tests/vectors/pq_uov_2026-12-08.json`, `pq_manifests_2026-12-08.json`).
//! Made here: ML-DSA-44 validators under the quantum profile, with keys and signatures from the same crates as
//! `pq_verify.rs`.
#![cfg(feature = "pq")]

use std::sync::Mutex;

use ml_dsa::{ExpandedSigningKey, MlDsa44, B32};
use serde_json::Value;
use xrpl_core::crypto::{ed25519, signing::sha512_half};
use xrpl_node::consensus::sig_verify::{
    check_validation_blob, proposal_copy_parsed_again, proposal_signing_hash, verify_proposal, SigOutcome,
    ValidationCheck,
};
use xrpl_node::consensus_record::parse_validation;
use xrpl_node::manifests;
use xrpl_node::own_validated::Tally;
use xrpl_node::peer::message::PeerMessage;
use xrpl_node::peer::protocol::{TmProposeSet, TmValidation};
use xrpl_node::peer::seen::SeenMessages;
use xrpl_node::pq::{self, Profile};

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

/// AlphaNet's rules as the UOV private network had them.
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

/// The UOV private network's messages and manifests.
struct Net {
    masters: Vec<Vec<u8>>,
    validations: Vec<Vec<u8>>,
    proposals: Vec<TmProposeSet>,
    ledgers: Vec<(u32, [u8; 32])>,
    gossiped: Vec<Vec<u8>>,
}

fn net() -> Net {
    let m = load("pq_manifests_2026-12-08.json");
    let u = load("pq_uov_2026-12-08.json");
    let n = &u["privnet"];
    Net {
        masters: m["validators"].as_array().unwrap().iter().map(|v| hx(&v["master_name"])).collect(),
        validations: n["validations"].as_array().unwrap().iter().map(|v| hx(&v["data"])).collect(),
        proposals: n["proposals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| TmProposeSet {
                propose_seq: p["propose_seq"].as_u64().unwrap() as u32,
                current_tx_hash: hx(&p["tx_set_hash"]),
                node_pub_key: hx(&p["node_pub_key"]),
                close_time: p["close_time"].as_u64().unwrap() as u32,
                signature: hx(&p["signature"]),
                previousledger: hx(&p["previous_ledger"]),
                ..Default::default()
            })
            .collect(),
        ledgers: n["validated_ledgers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| (l["ledger_index"].as_u64().unwrap() as u32, hx(&l["ledger_hash"]).try_into().unwrap()))
            .collect(),
        gossiped: n["validators"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                // The SetManifest envelope's Manifest object (E0 F0 … E1): the manifest's own bytes.
                let env = hx(&v["set_manifest"]["tx_blob"]);
                let start = env.windows(2).position(|w| w == [0xE0, 0xF0]).expect("an sfManifest") + 2;
                env[start..env.len() - 1].to_vec()
            })
            .collect(),
    }
}

/// A live node's handling of each copy: the duplicate filter, the check (which hands back what xrpld would parse
/// again, unless `hand_back` is off: the filter until 2026-12-09), and the engine's tally of the valid validations.
struct Live {
    seen: SeenMessages,
    hand_back: bool,
    tally: Tally,
    counted: usize,
    skipped: usize,
}

impl Live {
    fn new(masters: &[Vec<u8>], hand_back: bool) -> Self {
        let mut tally = Tally::default();
        tally.set_unl(&masters.iter().map(|m| (hex::encode_upper(m), None)).collect::<Vec<_>>());
        Live { seen: SeenMessages::new(), hand_back, tally, counted: 0, skipped: 0 }
    }

    /// None: a copy the filter skipped.
    fn validation(&mut self, blob: &[u8]) -> Option<ValidationCheck> {
        let key = SeenMessages::key(&PeerMessage::Validation(TmValidation { validation: blob.to_vec(), ..Default::default() }));
        if !self.seen.first_copy(key) {
            self.skipped += 1;
            return None;
        }
        let c = if self.hand_back { self.seen.check_validation(key, blob) } else { check_validation_blob(blob) };
        if c.outcome == SigOutcome::Valid {
            let p = parse_validation(blob, 0).expect("a valid validation parses");
            self.tally.vote(&p.signing_key, p.ledger_seq, p.ledger_hash, p.full, 0);
            self.counted += 1;
        }
        Some(c)
    }

    fn proposal(&mut self, p: &TmProposeSet) -> Option<SigOutcome> {
        let key = SeenMessages::key(&PeerMessage::ProposeSet(p.clone()));
        if !self.seen.first_copy(key) {
            self.skipped += 1;
            return None;
        }
        let o = verify_proposal(&p.node_pub_key, &p.signature, p.propose_seq, p.close_time, &p.previousledger, &p.current_tx_hash);
        if self.hand_back {
            self.seen.after_proposal(key, o);
        }
        Some(o)
    }

    fn ledgers_with_all(&self, ledgers: &[(u32, [u8; 32])], n: usize) -> usize {
        ledgers.iter().filter(|(s, h)| self.tally.count(*s, h) == n).count()
    }
}

const UNRESOLVED: ValidationCheck = ValidationCheck { outcome: SigOutcome::Unsupported, unresolved_reference: true };

/// The test xrpld's a5c67f8 adds, on the real UOV network: every validation and proposal arrives before its manifest
/// (Unsupported, the reference unresolved, handed back), then the manifests by gossip, then the same messages again
/// (a second peer's copies): parsed again, `Valid`, and counted, so the tally reaches all three validators on all ten
/// ledgers. A third copy is a duplicate. The filter as it was drops the second copies and counts nothing.
#[test]
fn a_validation_before_its_manifest_is_counted_from_a_later_copy() {
    let _g = serial();
    alphanet();
    let n = net();
    assert_eq!((n.validations.len(), n.proposals.len(), n.ledgers.len(), n.gossiped.len()), (30, 30, 10, 3));
    manifests::set_trusted(n.masters.clone());
    let mut live = Live::new(&n.masters, true);
    for v in &n.validations {
        let c = live.validation(v).expect("a first copy");
        assert_eq!(c, UNRESOLVED);
        assert!(c.copy_parsed_again());
    }
    for p in &n.proposals {
        assert_eq!(live.proposal(p), Some(SigOutcome::Unsupported));
    }
    assert!(live.seen.is_empty(), "every one handed back");
    assert_eq!((live.counted, live.ledgers_with_all(&n.ledgers, 1)), (0, 0));

    let g = manifests::on_gossip(&n.gossiped);
    assert_eq!(g.accepted, 3, "{:?}", g.results);

    for v in &n.validations {
        assert_eq!(live.validation(v).map(|c| c.outcome), Some(SigOutcome::Valid), "a copy is parsed again");
    }
    for p in &n.proposals {
        assert_eq!(live.proposal(p), Some(SigOutcome::Valid));
    }
    assert_eq!(live.counted, 30);
    assert_eq!(live.ledgers_with_all(&n.ledgers, 3), 10, "all three validators on all ten ledgers");
    assert_eq!(live.seen.len(), 60);
    for v in &n.validations {
        assert!(live.validation(v).is_none(), "resolved and counted: a copy now is a duplicate");
    }
    for p in &n.proposals {
        assert!(live.proposal(p).is_none());
    }
    assert_eq!((live.counted, live.skipped), (30, 60));

    // The filter until 2026-12-09 (38bb3f31), the same copies in the same order.
    manifests::reset();
    manifests::set_trusted(n.masters.clone());
    let mut old = Live::new(&n.masters, false);
    for v in &n.validations {
        assert_eq!(old.validation(v), Some(UNRESOLVED));
    }
    assert_eq!(manifests::on_gossip(&n.gossiped).accepted, 3);
    for v in &n.validations {
        assert!(old.validation(v).is_none(), "the old filter: dropped as a duplicate");
    }
    assert_eq!((old.counted, old.ledgers_with_all(&n.ledgers, 1)), (0, 0), "nothing counted");
    println!("before the manifest: 30 validations + 30 proposals Unsupported, handed back; the manifests by gossip; the second copies: all Valid, 30 validations counted, 10 of 10 ledgers with all 3; third copies duplicates. The old filter: 0 counted");
}

/// Which `Unsupported` messages a copy is parsed again for, by the code each profile follows:
/// - quantum (Q5): only a validation whose reference named no key (`UNRESOLVED`); an ML-DSA-44 key before Quantum is
///   checked after the suppression, so its copy is a duplicate;
/// - AlphaNet (AUF): any validation it dropped unchecked, since it suppresses only after the checks; a UOV reference
///   before QuantumUOV included;
/// - proposals under both: anything `Unsupported` (checked before the suppression); an `Invalid` one is a duplicate.
#[test]
fn which_copies_are_parsed_again() {
    let _g = serial();
    let n = net();
    // AlphaNet, QuantumUOV off: the real UOV validations are Unsupported without being unresolved.
    pq::force_profile(Some(Profile::AlphaNet));
    pq::force_quantum_uov(Some(false));
    let c = check_validation_blob(&n.validations[0]);
    assert_eq!(c, ValidationCheck { outcome: SigOutcome::Unsupported, unresolved_reference: false });
    assert!(c.copy_parsed_again(), "AUF: dropped before its suppression");

    // Quantum profile, made ML-DSA-44 validators.
    reset();
    pq::force_profile(Some(Profile::Quantum));
    let k = mldsa(41);
    pq::force_quantum(Some(false));
    let full = val_blob(&k.pk, SEQ, HASH, |pre| k.sign(&sha512_half(pre)));
    let c = check_validation_blob(&full);
    assert_eq!(c, ValidationCheck { outcome: SigOutcome::Unsupported, unresolved_reference: false });
    assert!(!c.copy_parsed_again(), "Q5: an ML-DSA-44 key before Quantum is checked after the suppression");
    pq::force_profile(Some(Profile::AlphaNet));
    assert!(check_validation_blob(&full).copy_parsed_again(), "AUF: checked before the suppression");
    pq::force_profile(Some(Profile::Quantum));
    let r = ref_val(&k, SEQ, HASH);
    let c = check_validation_blob(&r);
    assert_eq!(c, UNRESOLVED, "a reference resolves (or not) under any rules");
    assert!(c.copy_parsed_again());
    pq::force_quantum(Some(true));
    let forged = {
        let mut b = full.clone();
        let n = b.len();
        b[n - 100] ^= 1;
        b
    };
    let c = check_validation_blob(&forged);
    assert_eq!((c.outcome, c.copy_parsed_again()), (SigOutcome::Invalid, false));
    assert!(proposal_copy_parsed_again(SigOutcome::Unsupported));
    assert!(!proposal_copy_parsed_again(SigOutcome::Invalid) && !proposal_copy_parsed_again(SigOutcome::Valid));
    println!("parsed again: Q5 an unresolved reference only; AUF anything Unsupported; proposals anything Unsupported; never an Invalid one");
}

/// Under the quantum profile, ML-DSA-44 validators named by reference: one validation before its manifest, the manifest
/// by gossip, then the same validation and proposal again: counted. With the validator unlisted, its manifest comes in
/// probation (Q5's tiers) and still resolves the reference; the first valid validation then promotes it.
#[test]
fn the_quantum_profile_counts_a_later_copy_too() {
    let _g = serial();
    pq::force_profile(Some(Profile::Quantum));
    pq::force_quantum(Some(true));
    let (k, j) = (mldsa(42), mldsa(43));
    let (msk, mpk) = ed25519::derive_keypair(&[42u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    let (nsk, npk) = ed25519::derive_keypair(&[43u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    let mk = manifest(1, &mpk, &k.pk, |m| ed25519::sign(&msk, m).unwrap(), |m| k.sign(m));
    let mj = manifest(1, &npk, &j.pk, |m| ed25519::sign(&nsk, m).unwrap(), |m| j.sign(m));
    manifests::set_trusted(vec![mpk.clone()]);
    let mut live = Live::new(&[mpk.clone()], true);
    let (vk, vj) = (ref_val(&k, SEQ, HASH), ref_val(&j, SEQ, HASH));
    let pk_prop = TmProposeSet {
        propose_seq: 9,
        current_tx_hash: SET.to_vec(),
        node_pub_key: f2(&k.pk),
        close_time: 800_000_000,
        signature: k.sign(&proposal_signing_hash(9, 800_000_000, &PREV, &SET)),
        previousledger: PREV.to_vec(),
        ..Default::default()
    };
    assert_eq!(live.validation(&vk), Some(UNRESOLVED));
    assert_eq!(live.validation(&vj), Some(UNRESOLVED));
    assert_eq!(live.proposal(&pk_prop), Some(SigOutcome::Unsupported));
    let g = manifests::on_gossip(&[mk, mj.clone()]);
    assert_eq!((g.accepted, g.relayed, g.probation), (2, 1, 1), "{:?}", g.results);
    assert_eq!(live.validation(&vk).map(|c| c.outcome), Some(SigOutcome::Valid));
    assert_eq!(live.validation(&vj).map(|c| c.outcome), Some(SigOutcome::Valid), "a probation manifest resolves");
    assert_eq!(live.proposal(&pk_prop), Some(SigOutcome::Valid));
    assert_eq!(live.tally.count(SEQ, &HASH), 1, "the listed validator counted; the other is not trusted");
    assert!(live.validation(&vk).is_none() && live.proposal(&pk_prop).is_none());
    // `live_viewer` then calls `on_valid_validation` with the key the signature was checked with.
    assert!(manifests::on_valid_validation(&k.pk).is_none(), "listed");
    assert_eq!(manifests::on_valid_validation(&j.pk), Some(mj), "unlisted: promoted to the live tier, relayed once");
    println!("quantum profile: two ML-DSA-44 references before their manifests, then counted from later copies; the unlisted one's probation manifest promoted by its first valid validation");
}

// ---- ML-DSA-44 fixtures (as pq_verify.rs) ------------------------------------------------------------------------------

const SEQ: u32 = 100_000_000;
const HASH: [u8; 32] = [0x42; 32];
const PREV: [u8; 32] = [0x31; 32];
const SET: [u8; 32] = [0x32; 32];

fn vl(len: usize) -> Vec<u8> {
    if len <= 192 {
        vec![len as u8]
    } else {
        let a = len - 193;
        vec![(193 + (a >> 8)) as u8, (a & 0xFF) as u8]
    }
}

struct Mldsa {
    sk: ExpandedSigningKey<MlDsa44>,
    pk: Vec<u8>,
}

fn mldsa(seed: u8) -> Mldsa {
    let mut xi = B32::default();
    xi.copy_from_slice(&[seed; 32]);
    let sk = ExpandedSigningKey::<MlDsa44>::from_seed(&xi);
    let pk = sk.verifying_key().encode().to_vec();
    Mldsa { sk, pk }
}

impl Mldsa {
    fn sign(&self, msg: &[u8]) -> Vec<u8> {
        self.sk.sign_deterministic(msg, &[]).expect("ML-DSA sign").encode().to_vec()
    }
}

/// The reference rule: `F2` ‖ SHA-512Half(`F0 02` ‖ key).
fn f2(pk: &[u8]) -> Vec<u8> {
    [&[0xF2u8][..], &sha512_half(&[&[0xF0u8, 0x02][..], pk].concat())].concat()
}

/// A full validation naming `key`, signed over its `VAL\0` ‖ fields preimage by `sign`.
fn val_blob(key: &[u8], seq: u32, hash: [u8; 32], sign: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
    let mut f = vec![0x22];
    f.extend_from_slice(&0x8000_0001_u32.to_be_bytes());
    f.push(0x26);
    f.extend_from_slice(&seq.to_be_bytes());
    f.push(0x29);
    f.extend_from_slice(&800_000_123_u32.to_be_bytes());
    f.push(0x51);
    f.extend_from_slice(&hash);
    f.push(0x73);
    f.extend(vl(key.len()));
    f.extend_from_slice(key);
    let sig = sign(&[b"VAL\0".as_slice(), &f].concat());
    f.push(0x76);
    f.extend(vl(sig.len()));
    f.extend_from_slice(&sig);
    f
}

/// A validation that names its ML-DSA-44 key by reference, signed over the 32-byte signing hash.
fn ref_val(k: &Mldsa, seq: u32, hash: [u8; 32]) -> Vec<u8> {
    val_blob(&f2(&k.pk), seq, hash, |pre| k.sign(&sha512_half(pre)))
}

/// A manifest: master `master_pk` (signed by `msign`) binding `spk` (signed by `esign`), over `MAN\0` ‖ fields.
fn manifest(seq: u32, master_pk: &[u8], spk: &[u8], msign: impl Fn(&[u8]) -> Vec<u8>, esign: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
    let mut f = vec![0x24];
    f.extend_from_slice(&seq.to_be_bytes());
    f.push(0x71);
    f.extend(vl(master_pk.len()));
    f.extend_from_slice(master_pk);
    f.push(0x73);
    f.extend(vl(spk.len()));
    f.extend_from_slice(spk);
    let pre = [b"MAN\0".as_slice(), &f].concat();
    let (es, ms) = (esign(&pre), msign(&pre));
    f.push(0x76);
    f.extend(vl(es.len()));
    f.extend_from_slice(&es);
    f.extend([0x70, 0x12]);
    f.extend(vl(ms.len()));
    f.extend_from_slice(&ms);
    f
}
