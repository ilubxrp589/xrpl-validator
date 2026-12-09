//! Test branch `pq/verify-dilithium`: the engine checks ML-DSA-44 ("dilithium") signatures at its four
//! signature sites once `Quantum` is enabled, and counts switched validators again.
//!   cargo test -p xrpl-node --features pq --test pq_verify -- --nocapture
//! Real data: tests/vectors/pq_dilithium_2026-12-04.json (validations signed by XRPLF's xrpld on a private
//! Dilithium network; transactions signed by our SDK, xrpld and xrpl.js, two of them validated on AlphaNet).
//! The fixtures made here are signed with ml-dsa's deterministic signing over exactly what rippled signs.
#![cfg(feature = "pq")]

use std::sync::Mutex;

use ml_dsa::{ExpandedSigningKey, MlDsa44, B32};
use serde_json::{json, Value};
use xrpl_core::crypto::{ed25519, secp256k1, signing::sha512_half};
use xrpl_node::consensus::sig_verify::{
    proposal_signing_hash, split_validation_blob, verify_proposal, verify_validation_blob, SigOutcome, PROPOSAL_SIG,
    VALIDATION_SIG,
};
use xrpl_node::consensus_record::parse_validation;
use xrpl_node::mempool::validate::{validate_transaction, ValidationResult};
use xrpl_node::own_validated::Tally;
use xrpl_node::pq;
use xrpl_node::unl_fetch::UnlEntry;
use xrpl_node::unl_verify::{verify_manifest, verify_vl_at};

/// `pq::force_quantum` is process-wide and the tests run on several threads: one at a time.
static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn vectors() -> Value {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/pq_dilithium_2026-12-04.json");
    serde_json::from_str(&std::fs::read_to_string(p).expect("vectors")).expect("json")
}

// ---- fixtures -------------------------------------------------------------------------------------------

/// rippled's VL length prefix (1, 2 or 3 bytes).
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

struct Mldsa {
    sk: ExpandedSigningKey<MlDsa44>,
    pk: Vec<u8>,
}

fn mldsa(seed: u8) -> Mldsa {
    let mut xi = B32::default();
    xi.copy_from_slice(&[seed; 32]);
    let sk = ExpandedSigningKey::<MlDsa44>::from_seed(&xi);
    let pk = sk.verifying_key().encode().to_vec();
    assert_eq!(pk.len(), pq::PUBLIC_KEY_LEN);
    Mldsa { sk, pk }
}

impl Mldsa {
    fn sign(&self, msg: &[u8]) -> Vec<u8> {
        let s = self.sk.sign_deterministic(msg, &[]).expect("ML-DSA sign").encode().to_vec();
        assert_eq!(s.len(), pq::SIGNATURE_LEN);
        s
    }
}

const SEQ: u32 = 100_000_000;
const HASH: [u8; 32] = [0x42; 32];

/// A full validation, signed over its 'VAL\0' ‖ fields preimage by `sign`.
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
    let mut pre = b"VAL\0".to_vec();
    pre.extend_from_slice(&f);
    let sig = sign(&pre);
    f.push(0x76);
    f.extend(vl(sig.len()));
    f.extend_from_slice(&sig);
    f
}

/// What rippled signs for a Dilithium validation: the 32-byte SHA-512Half of the preimage.
fn mldsa_val(k: &Mldsa, seq: u32, hash: [u8; 32]) -> Vec<u8> {
    val_blob(&k.pk, seq, hash, |pre| k.sign(&sha512_half(pre)))
}

/// A manifest: master `master_pk` (signed by `msign`) binding ephemeral `spk` (signed by `esign`).
fn manifest(seq: u32, master_pk: &[u8], spk: &[u8], msign: impl Fn(&[u8]) -> Vec<u8>, esign: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
    let mut f = vec![0x24];
    f.extend_from_slice(&seq.to_be_bytes());
    f.push(0x71);
    f.extend(vl(master_pk.len()));
    f.extend_from_slice(master_pk);
    f.push(0x73);
    f.extend(vl(spk.len()));
    f.extend_from_slice(spk);
    let mut pre = b"MAN\0".to_vec();
    pre.extend_from_slice(&f);
    let (es, ms) = (esign(&pre), msign(&pre));
    let mut m = f;
    m.push(0x76);
    m.extend(vl(es.len()));
    m.extend_from_slice(&es);
    m.extend([0x70, 0x12]);
    m.extend(vl(ms.len()));
    m.extend_from_slice(&ms);
    m
}

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in data.chunks(3) {
        let n = (u32::from(c[0]) << 16) | (u32::from(*c.get(1).unwrap_or(&0)) << 8) | u32::from(*c.get(2).unwrap_or(&0));
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            s.push(if i <= c.len() { T[(n >> shift) as usize & 63] as char } else { '=' });
        }
    }
    s
}

/// The live gate, copied from bin/live_viewer.rs:2653-2669: only `Valid` reaches the tally.
fn gate(t: &mut Tally, blob: &[u8]) -> SigOutcome {
    let outcome = verify_validation_blob(blob);
    if outcome == SigOutcome::Valid {
        let v = parse_validation(blob, 0).expect("a Valid blob parses");
        t.vote(&v.signing_key, v.ledger_seq, v.ledger_hash, v.full, 0);
    }
    outcome
}

fn flip(blob: &[u8], at: usize) -> Vec<u8> {
    let mut b = blob.to_vec();
    b[at] ^= 0x01;
    b
}

// ---- real data ------------------------------------------------------------------------------------------

#[test]
fn real_xrpld_validations_verify_once_quantum_is_on() {
    let _g = serial();
    let v = vectors();
    let vals = v["validations"].as_array().expect("validations");
    assert_eq!(vals.len(), 32);
    pq::force_quantum(Some(true));
    for x in vals {
        let blob = hex::decode(x["data"].as_str().unwrap()).unwrap();
        assert_eq!(verify_validation_blob(&blob), SigOutcome::Valid, "{} ledger {}", x["validator"], x["ledger_index"]);
        // one byte of the signature, of the ledger hash, of the key: each is a forgery
        let sig_at = blob.len() - 100;
        let s = split_validation_blob(&blob).unwrap();
        let hash_at = blob.windows(32).position(|w| hex::encode_upper(w) == x["ledger_hash"].as_str().unwrap()).unwrap();
        let key_at = blob.windows(32).position(|w| w == &s.signing_pub_key[..32]).unwrap() + 500;
        for at in [sig_at, hash_at + 5, key_at] {
            assert_eq!(verify_validation_blob(&flip(&blob, at)), SigOutcome::Invalid, "flipped byte {at}");
        }
    }
    // Before Quantum: not counted, and no longer called a forgery.
    pq::force_quantum(Some(false));
    for x in vals {
        let blob = hex::decode(x["data"].as_str().unwrap()).unwrap();
        assert_eq!(verify_validation_blob(&blob), SigOutcome::Unsupported);
    }
    pq::force_quantum(None);
    println!("32 real ML-DSA-44 validations from XRPLF's xrpld: 32 Valid; 96 one-byte forgeries Invalid; before Quantum all Unsupported");
}

#[test]
fn real_xrpld_validations_reach_quorum_in_our_tally() {
    let _g = serial();
    let v = vectors();
    pq::force_quantum(Some(true));
    // The private network's validators sign with their master key (validation_seed, no manifest).
    let mut t = Tally::default();
    let entries: Vec<(String, Option<String>)> = v["validators"]
        .as_array()
        .unwrap()
        .iter()
        .map(|k| (k["public_key"].as_str().unwrap().to_string(), None))
        .collect();
    t.set_unl(&entries);
    assert_eq!((t.unl_size(), t.quorum()), (3, 3));
    for x in v["validations"].as_array().unwrap() {
        assert_eq!(gate(&mut t, &hex::decode(x["data"].as_str().unwrap()).unwrap()), SigOutcome::Valid);
    }
    let validated: std::collections::HashMap<u64, String> = v["validated_ledgers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| (l["ledger_index"].as_u64().unwrap(), l["ledger_hash"].as_str().unwrap().to_string()))
        .collect();
    let mut reached = Vec::new();
    for seq in 22..=32u32 {
        let h: [u8; 32] = hex::decode(&validated[&u64::from(seq)]).unwrap().try_into().unwrap();
        let n = t.count(seq, &h);
        if n == 3 {
            reached.push(seq);
        }
        println!("ledger {seq}: {n}/3 validations for the network's validated hash {}…", &validated[&u64::from(seq)][..12]);
    }
    pq::force_quantum(None);
    // Ledger 22: n1's validation came before the recording started. Ledger 23: n1's validation is a partial one
    // (flags 0x80000000, no vfFullValidation), which rippled and our tally both leave out of the quorum count;
    // its signature still verifies (the test above checks all 32). Every later ledger has three full validations.
    let flags_23_n1 = v["validations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|x| x["ledger_index"] == 23 && x["validator"] == "n1d")
        .map(|x| u32::from_str_radix(&x["data"].as_str().unwrap()[2..10], 16).unwrap());
    assert_eq!(flags_23_n1, Some(0x8000_0000), "n1's validation of ledger 23 is partial");
    assert_eq!(reached, (24..=32).collect::<Vec<_>>());
    let (nseq, nhash) = t.newest_quorum().expect("quorum");
    assert_eq!((u64::from(nseq), hex::encode_upper(nhash)), (32, validated[&32].clone()));
    println!("our tally reaches quorum on ledgers 24..=32 (23: one partial validation), each on the hash the Dilithium network validated");
}

/// The NetworkID a transaction carries (UInt32 field 1, right after its type: `12 tt tt 21 nn nn nn nn`), else 0.
fn network_of(blob: &[u8]) -> u32 {
    match blob {
        [0x12, _, _, 0x21, a, b, c, d, ..] => u32::from_be_bytes([*a, *b, *c, *d]),
        _ => 0,
    }
}

#[test]
fn real_dilithium_transactions_verify() {
    let _g = serial();
    let v = vectors();
    pq::force_quantum(Some(true));
    let (mut ok, mut forged) = (0, 0);
    for t in v["transactions"].as_array().unwrap() {
        let blob = hex::decode(t["tx_blob"].as_str().unwrap()).unwrap();
        // Since 2026-12-09 the mempool applies xrpld's NetworkID rule (preflight0): the two transactions validated on
        // AlphaNet carry NetworkID 24100 (`21 00 00 5E 24` after the type), so they are judged as on that network.
        pq::set_network_id(network_of(&blob));
        let (r, _, _) = validate_transaction(&blob);
        pq::set_network_id(0);
        match t["expect"].as_str().unwrap() {
            "valid" => {
                assert_eq!(r, ValidationResult::Valid, "{}", t["label"]);
                ok += 1;
            }
            _ => {
                assert_eq!(r, ValidationResult::Invalid("signature verification failed".into()), "{}", t["label"]);
                forged += 1;
            }
        }
    }
    pq::force_quantum(Some(false));
    for t in v["transactions"].as_array().unwrap().iter().filter(|t| t["expect"] == "valid") {
        let blob = hex::decode(t["tx_blob"].as_str().unwrap()).unwrap();
        pq::set_network_id(network_of(&blob));
        let (r, _, _) = validate_transaction(&blob);
        pq::set_network_id(0);
        assert_eq!(r, ValidationResult::Invalid("ML-DSA-44 (dilithium) key before Quantum".into()));
    }
    pq::force_quantum(None);
    assert_eq!((ok, forged), (12, 6));
    println!("transactions: 12 genuine (our SDK, xrpld, xrpl.js, 2 validated on AlphaNet) Valid; 6 one-byte forgeries Invalid; before Quantum all refused");
}

#[test]
fn real_xrpld_proposals_verify_when_recorded() {
    let _g = serial();
    let v = vectors();
    let props = v["proposals"].as_array().cloned().unwrap_or_default();
    if props.is_empty() {
        println!("no recorded proposals in the vectors yet");
        return;
    }
    pq::force_quantum(Some(true));
    for p in &props {
        let h = |k: &str| hex::decode(p[k].as_str().unwrap()).unwrap();
        let (key, sig) = (h("node_pub_key"), h("signature"));
        let (seq, ct) = (p["propose_seq"].as_u64().unwrap() as u32, p["close_time"].as_u64().unwrap() as u32);
        let (prev, set) = (h("previous_ledger"), h("tx_set_hash"));
        assert_eq!(verify_proposal(&key, &sig, seq, ct, &prev, &set), SigOutcome::Valid);
        assert_eq!(verify_proposal(&key, &flip(&sig, 100), seq, ct, &prev, &set), SigOutcome::Invalid);
        assert_eq!(verify_proposal(&key, &sig, seq + 1, ct, &prev, &set), SigOutcome::Invalid);
    }
    pq::force_quantum(None);
    println!("{} real ML-DSA-44 proposals from XRPLF's xrpld: all Valid; forgeries Invalid", props.len());
}

// ---- made here, signed as rippled signs -----------------------------------------------------------------

#[test]
fn proposals_sign_the_digest() {
    let _g = serial();
    let k = mldsa(1);
    let (prev, set) = ([0x11u8; 32], [0x22u8; 32]);
    let digest = proposal_signing_hash(7, 800_000_000, &prev, &set);
    let sig = k.sign(&digest);
    pq::force_quantum(Some(true));
    assert_eq!(verify_proposal(&k.pk, &sig, 7, 800_000_000, &prev, &set), SigOutcome::Valid);
    assert_eq!(verify_proposal(&k.pk, &sig, 8, 800_000_000, &prev, &set), SigOutcome::Invalid);
    // signing the 76-byte preimage instead of its digest is not what rippled checks
    let mut pre = vec![0x50, 0x52, 0x50, 0x00];
    pre.extend_from_slice(&7u32.to_be_bytes());
    pre.extend_from_slice(&800_000_000u32.to_be_bytes());
    pre.extend_from_slice(&prev);
    pre.extend_from_slice(&set);
    assert_eq!(sha512_half(&pre), digest);
    assert_eq!(verify_proposal(&k.pk, &k.sign(&pre), 7, 800_000_000, &prev, &set), SigOutcome::Invalid);
    pq::force_quantum(Some(false));
    assert_eq!(verify_proposal(&k.pk, &sig, 7, 800_000_000, &prev, &set), SigOutcome::Unsupported);
    pq::force_quantum(None);
}

#[test]
fn switched_validators_count_again() {
    let _g = serial();
    // 35 validators, ed25519 masters, secp256k1 signing keys; validator i < k switches its signing key to ML-DSA-44.
    let masters: Vec<Vec<u8>> = (0..35).map(|i| ed25519::derive_keypair(&[i as u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap().1).collect();
    let secp: Vec<(Vec<u8>, Vec<u8>)> = (0..35).map(|i| secp256k1::derive_keypair(&[100 + i as u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap()).collect();
    let pqk: Vec<Mldsa> = (0..35).map(|i| mldsa(200u8.wrapping_add(i as u8))).collect();
    let secp_vals: Vec<Vec<u8>> =
        secp.iter().map(|(sk, pk)| val_blob(pk, SEQ, HASH, |m| secp256k1::sign(sk, &sha512_half(m)).unwrap())).collect();
    let pq_vals: Vec<Vec<u8>> = pqk.iter().map(|k| mldsa_val(k, SEQ, HASH)).collect();
    let run = |k: usize| -> (usize, usize, bool) {
        let mut t = Tally::default();
        let entries: Vec<(String, Option<String>)> = (0..35)
            .map(|i| (hex::encode(&masters[i]), Some(hex::encode(if i < k { &pqk[i].pk } else { &secp[i].1 }))))
            .collect();
        t.set_unl(&entries);
        for i in 0..35 {
            gate(&mut t, if i < k { &pq_vals[i] } else { &secp_vals[i] });
        }
        (t.count(SEQ, &HASH), t.quorum(), t.newest_quorum() == Some((SEQ, HASH)))
    };
    println!("switched | Quantum on: counted, validated? | Quantum off: counted, validated?");
    for k in [0, 1, 7, 8, 9, 20, 35] {
        pq::force_quantum(Some(true));
        let on = run(k);
        pq::force_quantum(Some(false));
        let off = run(k);
        println!("{k:>8} | {:>2} {:<3} | {:>2} {}", on.0, if on.2 { "yes" } else { "NO" }, off.0, if off.2 { "yes" } else { "NO" });
        assert_eq!(on, (35, 28, true), "Quantum on, k={k}");
        assert_eq!(off, (35 - k, 28, k <= 7), "Quantum off, k={k}");
    }
    pq::force_quantum(None);
}

#[test]
fn dilithium_manifests_and_a_dilithium_signed_validator_list() {
    let _g = serial();
    // Publisher: ed25519 master, ML-DSA-44 signing key. Validators: ed25519 masters; 10 of 35 with ML-DSA-44
    // signing keys, the rest secp256k1. The list blob is signed by the publisher's ML-DSA key.
    let (pub_msk, pub_mpk) = ed25519::derive_keypair(&[77u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    let pub_sk = mldsa(77);
    let pub_manifest = manifest(1, &pub_mpk, &pub_sk.pk, |m| ed25519::sign(&pub_msk, m).unwrap(), |m| pub_sk.sign(m));
    let mut validators = Vec::new();
    let mut expect_signing = Vec::new();
    for i in 0..35u8 {
        let (msk, mpk) = ed25519::derive_keypair(&[i; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
        let m = if i < 10 {
            let k = mldsa(i);
            expect_signing.push(hex::encode_upper(&k.pk));
            manifest(1, &mpk, &k.pk, |p| ed25519::sign(&msk, p).unwrap(), |p| k.sign(p))
        } else {
            let (ssk, spk) = secp256k1::derive_keypair(&[100 + i; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
            expect_signing.push(hex::encode_upper(&spk));
            manifest(1, &mpk, &spk, |p| ed25519::sign(&msk, p).unwrap(), |p| secp256k1::sign(&ssk, &sha512_half(p)).unwrap())
        };
        validators.push(json!({"validation_public_key": hex::encode_upper(&mpk), "manifest": b64(&m)}));
    }
    let blob = serde_json::to_vec(&json!({"sequence": 5, "expiration": 900_000_000u64, "validators": validators})).unwrap();
    let body = json!({
        "public_key": hex::encode_upper(&pub_mpk),
        "manifest": b64(&pub_manifest),
        "blob": b64(&blob),
        "signature": hex::encode_upper(pub_sk.sign(&blob)),
    });
    let pin = hex::encode_upper(&pub_mpk);

    pq::force_quantum(Some(true));
    let ok = verify_vl_at(&body, Some(&pin), 800_000_000).expect("a Dilithium-signed list verifies once Quantum is on");
    assert_eq!((ok.entries.len(), ok.manifests_rejected), (35, 0));
    let got: Vec<String> = ok.entries.iter().map(|e| e.signing_key.clone().expect("signing key")).collect();
    assert_eq!(got, expect_signing, "each validator's signing key, Dilithium or not, comes from its own manifest");
    // a forged list blob, or a forged ephemeral signature, still fails
    let mut bad = body.clone();
    bad["blob"] = json!(b64(&flip(&blob, 40)));
    assert!(verify_vl_at(&bad, Some(&pin), 800_000_000).is_err());
    let forged = flip(&pub_manifest, pub_manifest.len() - 200);
    assert!(verify_manifest(&forged).is_err());

    pq::force_quantum(Some(false));
    let err = verify_vl_at(&body, Some(&pin), 800_000_000).expect_err("before Quantum the list is refused");
    assert!(err.contains("ephemeral signature invalid"), "{err}");
    pq::force_quantum(None);
    println!("validator list: Dilithium publisher key + 10 Dilithium validator keys verify with Quantum on; refused before");
}

/// Branch `pq/algorithms`, 2026-12-08: an ML-DSA-44 **master** key is left out of a validator list before Quantum, as
/// xrpld leaves it out ("Invalid node identity": `parseListEntries` asks `validatorMasterKeyEnabled`, xrplf/quantum
/// @683bd971f0 ValidatorList.cpp:65-81; xrplf/alphanet-uov-falcon @8b755aec22 ValidatorList.cpp:82-110 and
/// PublicKey.cpp:322-344) and so out of its trusted keys, which makes its quorum count without it. Until this change
/// the engine kept the master in `entries` with its signing key withheld (`pq/verify-dilithium` still does).
#[test]
fn an_ml_dsa_44_master_is_left_out_of_a_list_before_quantum() {
    let _g = serial();
    let (pub_msk, pub_mpk) = ed25519::derive_keypair(&[201u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    let (pub_ssk, pub_spk) = secp256k1::derive_keypair(&[202u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    let pub_manifest = manifest(
        1,
        &pub_mpk,
        &pub_spk,
        |m| ed25519::sign(&pub_msk, m).unwrap(),
        |m| secp256k1::sign(&pub_ssk, &sha512_half(m)).unwrap(),
    );
    // An ML-DSA-44 master with an ML-DSA-44 signing key (7,482 bytes, inside the 7,616-byte bound of a listed
    // manifest with Quantum); an Ed25519 master with an ML-DSA-44 signing key; an Ed25519 master with a secp256k1 one.
    let (m1, s1) = (mldsa(203), mldsa(204));
    let (e2sk, e2pk) = ed25519::derive_keypair(&[205u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    let s2 = mldsa(206);
    let (e3sk, e3pk) = ed25519::derive_keypair(&[207u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    let (s3sk, s3pk) = secp256k1::derive_keypair(&[208u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    let man1 = manifest(1, &m1.pk, &s1.pk, |p| m1.sign(p), |p| s1.sign(p));
    assert_eq!(man1.len(), 7482);
    let man2 = manifest(1, &e2pk, &s2.pk, |p| ed25519::sign(&e2sk, p).unwrap(), |p| s2.sign(p));
    let man3 = manifest(1, &e3pk, &s3pk, |p| ed25519::sign(&e3sk, p).unwrap(), |p| secp256k1::sign(&s3sk, &sha512_half(p)).unwrap());
    let listed: Vec<Value> = [(&m1.pk, &man1), (&e2pk, &man2), (&e3pk, &man3)]
        .iter()
        .map(|(k, m)| json!({"validation_public_key": hex::encode_upper(k), "manifest": b64(m)}))
        .collect();
    let blob = serde_json::to_vec(&json!({"sequence": 9, "expiration": 900_000_000u64, "validators": listed})).unwrap();
    let body = json!({
        "public_key": hex::encode_upper(&pub_mpk),
        "manifest": b64(&pub_manifest),
        "blob": b64(&blob),
        "signature": hex::encode_upper(secp256k1::sign(&pub_ssk, &sha512_half(&blob)).unwrap()),
    });
    let pin = hex::encode_upper(&pub_mpk);
    let rows = |q: bool| {
        pq::force_quantum(Some(q));
        let v = verify_vl_at(&body, Some(&pin), 800_000_000).expect("a classic list verifies");
        let rows: Vec<(String, Option<String>)> = v.entries.iter().map(|e| (e.public_key.clone(), e.signing_key.clone())).collect();
        (rows, v.masters_waiting, v.manifests_rejected)
    };
    let h = |k: &[u8]| hex::encode_upper(k);
    // Before Quantum: the ML-DSA-44 master is left out (it was listed, signing key withheld, until this change); the
    // Ed25519 master's ML-DSA-44 manifest is refused, so its signing key is withheld; the classic one is untouched.
    assert_eq!(rows(false), (vec![(h(&e2pk), None), (h(&e3pk), Some(h(&s3pk)))], 1, 1));
    // With Quantum: all three, each with its signing key.
    assert_eq!(rows(true), (vec![(h(&m1.pk), Some(h(&s1.pk))), (h(&e2pk), Some(h(&s2.pk))), (h(&e3pk), Some(h(&s3pk)))], 0, 0));
    pq::force_quantum(None);
    println!("correction (a): before Quantum an ML-DSA-44 master is left out of the list (1 waiting), as xrpld leaves it out of its trusted keys; with Quantum it is listed with its signing key");
}

// ---- catch-up with XRPLF xrplf/quantum ee54310ad4..d3b91dc310 (12-03/04) ----------------------------------

/// rippled `quantumGatesSignature` (5c919aaa4a, 268a1a6ec6, 681fa6b1b8): before Quantum a Dilithium key in ANY
/// signature object refuses the transaction, without verifying anything; once Quantum is on the same blob is
/// judged again. Real: a Payment multisigned by one Dilithium signer that XRPLF's xrpld applied and validated.
/// Made here: the same Payment with a Dilithium counterparty, batch signer, or a multi-signer inside either,
/// and the same objects with a secp256k1 key, which the gate must leave alone.
#[test]
fn quantum_gates_every_signature_object() {
    let _g = serial();
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/pq_dilithium_catchup_2026-12-04.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(p).expect("catch-up vectors")).expect("json");
    let gate = ValidationResult::Invalid("ML-DSA-44 (dilithium) key before Quantum".into());
    let ms = &v["multisigned"][0];
    let blob = hex::decode(ms["tx_blob"].as_str().unwrap()).unwrap();

    // The real multisigned Payment: its hash is the one the ledger holds.
    pq::force_quantum(Some(false));
    let (r, h, _) = validate_transaction(&blob);
    assert_eq!(hex::encode_upper(h.0), ms["hash"].as_str().unwrap());
    assert_eq!(r, gate, "a Dilithium multi-signer before Quantum");
    pq::force_quantum(Some(true));
    // Judged again once Quantum is on; since 2026-12-09 its Dilithium signer's signature is verified (SMT\0 ‖ fields ‖
    // the signer's account), and it is genuine.
    assert_eq!(validate_transaction(&blob).0, ValidationResult::Valid, "judged again once Quantum is on");
    let mut forged = blob.clone();
    let sig = forged.windows(3).position(|w| w == [0x74, 0xC9, 0xB3]).expect("the signer's 2,420-byte TxnSignature") + 3;
    forged[sig + 500] ^= 1;
    assert!(
        matches!(validate_transaction(&forged).0, ValidationResult::Invalid(ref m) if m.starts_with("Invalid signature on account")),
        "a flipped byte in the Dilithium signer's signature"
    );

    // Made here, from the same Payment with no signer at all.
    let mut base = xrpl_core::codec::decode_transaction_binary(&blob).expect("decode");
    base.as_object_mut().unwrap().remove("Signers");
    let dil = hex::encode_upper(&mldsa(41).pk);
    let dil_sig = hex::encode_upper(vec![0xA5u8; pq::SIGNATURE_LEN]);
    let secp = "02".to_owned() + &"11".repeat(32);
    let signer = |key: &str| json!({"Account": "rU6JPyxc6JJfEVCvSrp7xdhPSCv1crZz6a", "SigningPubKey": key, "TxnSignature": dil_sig});
    let cases: Vec<(&str, &str, Value)> = vec![
        ("CounterpartySignature, own key", "CounterpartySignature", json!({"SigningPubKey": dil, "TxnSignature": dil_sig})),
        ("CounterpartySignature, a multi-signer", "CounterpartySignature", json!({"SigningPubKey": "", "Signers": [{"Signer": signer(&dil)}]})),
        ("BatchSigner, own key", "BatchSigners", json!([{"BatchSigner": signer(&dil)}])),
        ("BatchSigner, a multi-signer", "BatchSigners", json!([{"BatchSigner": {"Account": "rU6JPyxc6JJfEVCvSrp7xdhPSCv1crZz6a", "SigningPubKey": "", "Signers": [{"Signer": signer(&dil)}]}}])),
    ];
    let mut n = 0;
    for (label, field, object) in cases {
        let with = |obj: &Value| {
            let mut tx = base.clone();
            tx.as_object_mut().unwrap().insert(field.into(), obj.clone());
            as_its_type(&mut tx);
            xrpl_core::codec::encode_transaction_json(&tx).unwrap_or_else(|e| panic!("{label}: encode: {e}"))
        };
        let dilithium = with(&object);
        let secp_object: Value = serde_json::from_str(&object.to_string().replace(&dil, &secp)).unwrap();
        let control = with(&secp_object);
        pq::force_quantum(Some(false));
        assert_eq!(validate_transaction(&dilithium).0, gate, "{label}: refused before Quantum");
        assert_ne!(validate_transaction(&control).0, gate, "{label}: a secp256k1 key is not gated");
        pq::force_quantum(Some(true));
        assert_ne!(validate_transaction(&dilithium).0, gate, "{label}: not gated once Quantum is on");
        n += 1;
    }

    // "Without verifying it" (5c919aaa4a): before Quantum a forged Dilithium transaction gets the gate's answer,
    // not "signature verification failed".
    pq::force_quantum(Some(false));
    let forged: Vec<_> = vectors()["transactions"].as_array().unwrap().iter().filter(|t| t["expect"] == "invalid").cloned().collect();
    for t in &forged {
        assert_eq!(validate_transaction(&hex::decode(t["tx_blob"].as_str().unwrap()).unwrap()).0, gate, "{}", t["label"]);
    }
    pq::force_quantum(None);
    println!("quantum gate: a real multisigned Payment (one Dilithium signer, validated by xrpld) refused before Quantum, passes after; {n} made objects (counterparty, batch signer, each own key and multi-signer) refused before Quantum, their secp256k1 twins not; {} forgeries refused before Quantum without verifying", forged.len());
}

/// Since 2026-12-09 the mempool refuses what xrpld cannot build (its template): a CounterpartySignature belongs to a
/// LoanSet, BatchSigners to a Batch (with RawTransactions). A made transaction carrying one is retyped so the object
/// under test reaches the gates: a LoanSet, or a Batch of two inner Payments (one from the account, one from each batch
/// signer's account, so the batch signers are exactly the ones its inner transactions need).
fn as_its_type(tx: &mut Value) {
    if tx.get("CounterpartySignature").is_some() {
        tx["TransactionType"] = json!("LoanSet");
    }
    if let Some(signers) = tx.get("BatchSigners").and_then(Value::as_array).cloned() {
        tx["TransactionType"] = json!("Batch");
        tx["Flags"] = json!(0x0001_0000);
        let inner = |account: &Value| {
            json!({"RawTransaction": {"TransactionType": "Payment", "Account": account, "Destination": tx["Destination"],
                   "Amount": "1000000", "Fee": "0", "Sequence": 1, "Flags": 0x4000_0000u32, "SigningPubKey": ""}})
        };
        let mut raw = vec![inner(&tx["Account"])];
        raw.extend(signers.iter().map(|s| inner(&s["BatchSigner"]["Account"])));
        tx["RawTransactions"] = json!(raw);
    }
}

// ---- catch-up 2 with XRPLF xrplf/quantum d3b91dc310..683bd971f0 (12-08): validator references ---------------
//
// Commit 10cb0bf: a validator may write `0xF2 ‖ SHA-512Half(0xF0 ‖ 0x02 ‖ its 1312-byte signing key)` (33 bytes) in
// place of that key, in a proposal's nodepubkey and a validation's sfSigningPubKey. A receiver resolves it through
// the manifests it holds; one it cannot resolve is dropped without a charge (PeerImp.cpp:1948-1956, :2554-2561).
// Synthetic: real ML-DSA-44 keys and signatures made here, the manifests and the list made by the builders above.

/// The reference rule, computed here apart from the engine's code (xrpld PublicKey.cpp:243-253;
/// PQPublicKey.cpp:78-86, :99-107).
fn f2(pk: &[u8]) -> Vec<u8> {
    let mut form = vec![0xF0, 0x02];
    form.extend_from_slice(pk);
    [&[0xF2u8][..], &sha512_half(&form)].concat()
}

/// A validation that names its ML-DSA-44 key by reference. The reference sits in sfSigningPubKey, so the signing
/// hash covers it as written (STValidation.h:93-97, :299-302), and the key it names signs that hash.
fn ref_val(k: &Mldsa, seq: u32, hash: [u8; 32]) -> Vec<u8> {
    val_blob(&f2(&k.pk), seq, hash, |pre| k.sign(&sha512_half(pre)))
}

/// A validator's signing key in the list fixture.
enum Sk<'a> {
    Pq(&'a Mldsa),
    Secp(&'a (Vec<u8>, Vec<u8>)),
}

/// A validator list as a publisher serves it, verified as the engine verifies a fetched list (unl_verify), and the
/// entries the engine takes from it: the manifests we hold. The publisher signs with secp256k1, so the list itself
/// verifies with or without Quantum. Each validator: (ed25519 master seed byte, manifest sequence, signing key).
fn list_entries(validators: &[(u8, u32, Sk)]) -> (Vec<UnlEntry>, u32) {
    let (pub_msk, pub_mpk) = ed25519::derive_keypair(&[90u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    let (pub_ssk, pub_spk) = secp256k1::derive_keypair(&[91u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    let pub_manifest = manifest(
        1,
        &pub_mpk,
        &pub_spk,
        |m| ed25519::sign(&pub_msk, m).unwrap(),
        |m| secp256k1::sign(&pub_ssk, &sha512_half(m)).unwrap(),
    );
    let vals: Vec<Value> = validators
        .iter()
        .map(|(i, seq, sk)| {
            let (msk, mpk) = ed25519::derive_keypair(&[*i; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
            let m = match sk {
                Sk::Pq(k) => manifest(*seq, &mpk, &k.pk, |p| ed25519::sign(&msk, p).unwrap(), |p| k.sign(p)),
                Sk::Secp((ssk, spk)) => manifest(*seq, &mpk, spk, |p| ed25519::sign(&msk, p).unwrap(), |p| {
                    secp256k1::sign(ssk, &sha512_half(p)).unwrap()
                }),
            };
            json!({"validation_public_key": hex::encode_upper(&mpk), "manifest": b64(&m)})
        })
        .collect();
    let blob = serde_json::to_vec(&json!({"sequence": 1, "expiration": 900_000_000u64, "validators": vals})).unwrap();
    let body = json!({
        "public_key": hex::encode_upper(&pub_mpk),
        "manifest": b64(&pub_manifest),
        "blob": b64(&blob),
        "signature": hex::encode_upper(secp256k1::sign(&pub_ssk, &sha512_half(&blob)).unwrap()),
    });
    let ok = verify_vl_at(&body, Some(&hex::encode_upper(&pub_mpk)), 800_000_000).expect("the list verifies");
    (ok.entries, ok.manifests_rejected)
}

fn tally_of(entries: &[UnlEntry]) -> Tally {
    let mut t = Tally::default();
    t.set_unl(&entries.iter().map(|e| (e.public_key.clone(), e.signing_key.clone())).collect::<Vec<_>>());
    t
}

const PREV: [u8; 32] = [0x31; 32];
const SET: [u8; 32] = [0x32; 32];

/// A proposal's signing hash does not include the key (RCLConsensus.cpp:249-255): signed as with the full key.
fn prop_sig(k: &Mldsa) -> Vec<u8> {
    k.sign(&proposal_signing_hash(9, 800_000_000, &PREV, &SET))
}

fn prop(key: &[u8], sig: &[u8]) -> SigOutcome {
    verify_proposal(key, sig, 9, 800_000_000, &PREV, &SET)
}

#[test]
fn validator_references_resolve_through_the_manifests_we_hold() {
    let _g = serial();
    let pqk: Vec<Mldsa> = (0..3).map(|i| mldsa(150 + i)).collect();
    let secp = secp256k1::derive_keypair(&[160u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    pq::force_quantum(Some(true));
    let (entries, rejected) =
        list_entries(&[(1, 1, Sk::Pq(&pqk[0])), (2, 1, Sk::Pq(&pqk[1])), (3, 1, Sk::Pq(&pqk[2])), (4, 1, Sk::Secp(&secp))]);
    assert_eq!(rejected, 0);

    // The byte rule: 33 bytes, 0xF2 ‖ SHA-512Half of the 1314-byte key form; the engine's helper agrees.
    for k in &pqk {
        let r = f2(&k.pk);
        assert_eq!((r.len(), r[0]), (33, 0xF2));
        assert_eq!(pq::key_form(&k.pk).map(|f| (f.len(), f[0], f[1])), Some((1314, 0xF0, 0x02)));
        assert_eq!(pq::validator_reference(&k.pk).map(|x| x.to_vec()), Some(r));
    }
    assert_eq!(pq::validator_reference(&secp.1), None, "only an ML-DSA-44 key has a reference");

    // The manifests we hold: the list's three ML-DSA-44 signing keys have references; the secp256k1 one has none.
    assert_eq!(pq::note_validator_list(&entries), 3);
    for k in &pqk {
        assert_eq!(pq::resolve_validator_reference(&f2(&k.pk)), Some(k.pk.clone()));
    }

    // Proposals: the reference in nodepubkey; verified with the key it names (RCLConsensus.cpp:253).
    for (i, k) in pqk.iter().enumerate() {
        let (r, sig) = (f2(&k.pk), prop_sig(k));
        assert_eq!(prop(&r, &sig), SigOutcome::Valid);
        assert_eq!(prop(&r, &flip(&sig, 1000)), SigOutcome::Invalid, "a flipped signature byte");
        assert_eq!(verify_proposal(&r, &sig, 10, 800_000_000, &PREV, &SET), SigOutcome::Invalid, "another sequence");
        assert_eq!(prop(&f2(&pqk[(i + 1) % 3].pk), &sig), SigOutcome::Invalid, "another validator's reference");
    }

    // Validations: hashed as received, the 33-byte reference included; counted for the validator's master key.
    let mut t = tally_of(&entries);
    for k in &pqk {
        let (blob, r) = (ref_val(k, SEQ, HASH), f2(&k.pk));
        assert_eq!(split_validation_blob(&blob).unwrap().signing_pub_key, r, "the blob carries the reference");
        assert_eq!(gate(&mut t, &blob), SigOutcome::Valid);
        // xrpld's getSignerPublic(): the key the reference names (STValidation.h:237-253).
        assert_eq!(parse_validation(&blob, 0).unwrap().signing_key, k.pk);
        let sig_at = blob.len() - 100;
        let hash_at = blob.windows(32).position(|w| w == HASH).unwrap();
        let ref_at = blob.windows(33).position(|w| w == r.as_slice()).unwrap();
        assert_eq!(verify_validation_blob(&flip(&blob, sig_at)), SigOutcome::Invalid, "a flipped signature byte");
        assert_eq!(verify_validation_blob(&flip(&blob, hash_at + 3)), SigOutcome::Invalid, "a flipped ledger hash byte");
        // One byte of the reference changed: it names no key we hold, so it is dropped unverified, not a forgery.
        assert_eq!(verify_validation_blob(&flip(&blob, ref_at + 5)), SigOutcome::Unsupported);
        // Signed over the preimage with the full key in sfSigningPubKey, then sent with the reference: not the hash
        // xrpld checks.
        let full = split_validation_blob(&mldsa_val(k, SEQ, HASH)).unwrap().signing_preimage;
        let wrong = val_blob(&r, SEQ, HASH, |_| k.sign(&sha512_half(&full)));
        assert_eq!(verify_validation_blob(&wrong), SigOutcome::Invalid, "the signing hash covers the reference");
    }
    // The secp256k1 validator signs with its full key, as before.
    let classic = val_blob(&secp.1, SEQ, HASH, |m| secp256k1::sign(&secp.0, &sha512_half(m)).unwrap());
    assert_eq!(gate(&mut t, &classic), SigOutcome::Valid);
    assert_eq!(t.count(SEQ, &HASH), 4, "all four count: three by reference, one by its full key");
    assert_eq!(t.newest_quorum(), Some((SEQ, HASH)));
    pq::force_quantum(None);
    println!("validator references: 3 ML-DSA-44 validators resolved through the list's manifests; proposals and validations by reference Valid and counted; flipped signature, sequence, ledger hash, wrong reference, full-key preimage Invalid; a flipped reference byte Unsupported");
}

#[test]
fn an_unresolved_validator_reference_is_unsupported_never_invalid() {
    let _g = serial();
    pq::force_quantum(Some(true));
    let (held, stranger) = (mldsa(170), mldsa(171));
    let (entries, _) = list_entries(&[(5, 1, Sk::Pq(&held))]);
    assert_eq!(pq::note_validator_list(&entries), 1);
    let mut t = tally_of(&entries);

    let mut any = vec![0xF2u8];
    any.extend([7u8; 32]);
    let (v0, p0) = (VALIDATION_SIG.snapshot(), PROPOSAL_SIG.snapshot());
    // Signed by a key whose manifest we do not hold, well or badly, and a reference that is the hash of nothing.
    let vals = [
        ref_val(&stranger, SEQ, HASH),
        val_blob(&f2(&stranger.pk), SEQ, HASH, |_| vec![0xA5; pq::SIGNATURE_LEN]),
        val_blob(&any, SEQ, HASH, |_| vec![0xA5; pq::SIGNATURE_LEN]),
    ];
    for v in &vals {
        assert_eq!(gate(&mut t, v), SigOutcome::Unsupported);
        assert!(parse_validation(v, 0).is_none(), "no signer: xrpld never builds the STValidation");
    }
    let props = [(f2(&stranger.pk), prop_sig(&stranger)), (f2(&stranger.pk), vec![0xA5; pq::SIGNATURE_LEN]), (any.clone(), prop_sig(&stranger))];
    for (key, sig) in &props {
        assert_eq!(prop(key, sig), SigOutcome::Unsupported);
    }
    let (v1, p1) = (VALIDATION_SIG.snapshot(), PROPOSAL_SIG.snapshot());
    assert_eq!((v1.0 - v0.0, v1.1 - v0.1, v1.2 - v0.2), (0, 0, 3), "validations: ok, fail, unsupported");
    assert_eq!((p1.0 - p0.0, p1.1 - p0.1, p1.2 - p0.2), (0, 0, 3), "proposals: ok, fail, unsupported");
    assert_eq!(t.count(SEQ, &HASH), 0);

    // A rotation: the list's newer manifest gives the validator a new key. The old reference stops resolving, as
    // xrpld erases it (Manifest.cpp:841-846); the new one resolves.
    let rotated = mldsa(172);
    let (entries2, _) = list_entries(&[(5, 2, Sk::Pq(&rotated))]);
    assert_eq!(pq::note_validator_list(&entries2), 1);
    assert_eq!(verify_validation_blob(&ref_val(&held, SEQ, HASH)), SigOutcome::Unsupported);
    assert_eq!(prop(&f2(&held.pk), &prop_sig(&held)), SigOutcome::Unsupported);
    let mut t2 = tally_of(&entries2);
    assert_eq!(gate(&mut t2, &ref_val(&rotated, SEQ, HASH)), SigOutcome::Valid);
    assert_eq!(prop(&f2(&rotated.pk), &prop_sig(&rotated)), SigOutcome::Valid);
    assert_eq!(t2.count(SEQ, &HASH), 1);
    pq::force_quantum(None);
    println!("unresolved references: 3 validations + 3 proposals Unsupported (fail counter +0), none counted; after a rotation the old reference is Unsupported and the new one Valid");
}

#[test]
fn validator_references_wait_for_quantum_and_nothing_else() {
    let _g = serial();
    let k = mldsa(180);
    let (blob, r, sig) = (ref_val(&k, SEQ, HASH), f2(&k.pk), prop_sig(&k));

    // Quantum off when the list loads: unl_verify refuses the ML-DSA-44 manifest, as xrpld refuses it before
    // Quantum (OverlayImpl.cpp:681-690; ValidatorList.cpp:65-81). We hold no reference: unresolved, Unsupported.
    pq::force_quantum(Some(false));
    let (entries, rejected) = list_entries(&[(6, 1, Sk::Pq(&k))]);
    assert_eq!((rejected, entries[0].signing_key.clone()), (1, None));
    assert_eq!(pq::note_validator_list(&entries), 0);
    assert_eq!(verify_validation_blob(&blob), SigOutcome::Unsupported);
    assert_eq!(prop(&r, &sig), SigOutcome::Unsupported);

    // A reference we hold, read while Quantum is off: the key it names is ML-DSA-44, which waits for Quantum
    // (PeerImp.cpp:2569-2577 validations, :1958-1965 proposals). Unsupported, as for the same key written in full.
    assert_eq!(pq::set_validator_references([&k.pk]), 1);
    assert_eq!(verify_validation_blob(&blob), SigOutcome::Unsupported);
    assert_eq!(prop(&r, &sig), SigOutcome::Unsupported);
    assert_eq!(verify_validation_blob(&mldsa_val(&k, SEQ, HASH)), SigOutcome::Unsupported);
    assert_eq!(prop(&k.pk, &sig), SigOutcome::Unsupported);

    // Quantum enabled in the ledger's Amendments object, OnChainManifests not: a receiver checks no other amendment
    // (OnChainManifests gates only the sender, OnChainManifests.cpp:61-87), so the reference resolves and verifies.
    pq::force_quantum(None);
    let on = json!({"Amendments": [hex::encode_upper(pq::QUANTUM_ID)]}).to_string();
    xrpl_node::amendment_guard::observe(1, Some(on.as_bytes()));
    assert!(pq::quantum_enabled());
    assert_eq!(verify_validation_blob(&blob), SigOutcome::Valid);
    assert_eq!(prop(&r, &sig), SigOutcome::Valid);
    // And off again.
    xrpl_node::amendment_guard::observe(2, Some(br#"{"Amendments": []}"#));
    assert!(!pq::quantum_enabled());
    assert_eq!(verify_validation_blob(&blob), SigOutcome::Unsupported);
    assert_eq!(prop(&r, &sig), SigOutcome::Unsupported);
    println!("before Quantum: no reference held (manifest refused) or the named key waits: Unsupported; Quantum alone in the ledger's Amendments (no OnChainManifests): Valid");
}

// ---- engine item 3 (12-08): account references (F1), PQKeySet and the SetManifest envelope in the mempool ------
//
// Real data: tests/vectors/pq_references_683bd97.json, transactions an xrpld of xrplf/quantum @683bd971f0 applied
// (the SDK's referee run, checks f, g, i, k). The PQPublicKey entries are rebuilt as xrpld stores them: the fields
// its metadata gives (Owner, PQPublicKeyType 2, at the LedgerIndex it reports) and the raw key the PQKeySet carried.

use xrpl_node::mempool::pq_tx::{BEFORE_QUANTUM, F2_SIGNS_NOTHING, HELD_NO_PQ_KEY};
use xrpl_node::mempool::validate::validate_transaction_with_state;

fn refs() -> Value {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/pq_references_683bd97.json");
    serde_json::from_str(&std::fs::read_to_string(p).expect("reference vectors")).expect("json")
}

fn named(v: &Value, name: &str) -> Value {
    v["transactions"].as_array().unwrap().iter().find(|t| t["name"] == name).cloned().unwrap_or_else(|| panic!("{name}"))
}

fn blob(v: &Value, name: &str) -> Vec<u8> {
    hex::decode(named(v, name)["tx_blob"].as_str().unwrap()).unwrap()
}

fn h32(s: &str) -> [u8; 32] {
    hex::decode(s).unwrap().try_into().unwrap()
}

fn h20(s: &str) -> [u8; 20] {
    hex::decode(s).unwrap().try_into().unwrap()
}

/// The raw key of the key form a PQKeySet carries: PQPublicKey (VL 52, `70 34`), 1314 bytes (`C5 61`), `F0 02`.
fn published_key(tx: &[u8]) -> Vec<u8> {
    let at = tx.windows(6).position(|w| w == [0x70, 0x34, 0xC5, 0x61, 0xF0, 0x02]).expect("a key form") + 6;
    tx[at..at + pq::PUBLIC_KEY_LEN].to_vec()
}

fn amount(drops: u64) -> [u8; 8] {
    (0x4000_0000_0000_0000u64 | drops).to_be_bytes()
}

/// A PQPublicKey entry (0x0092), fields in canonical order: LedgerEntryType, Flags, PreviousTxnLgrSeq, OwnerNode,
/// PreviousTxnID, PQPublicKeyData (VL 51), Owner, PQPublicKeyType (UInt8 23).
fn pq_entry(entry_type: u16, kind: u8, key: &[u8], owner: &[u8; 20], prev_txn: &[u8; 32], prev_seq: u32) -> Vec<u8> {
    let mut e = vec![0x11];
    e.extend_from_slice(&entry_type.to_be_bytes());
    e.extend_from_slice(&[0x22, 0, 0, 0, 0, 0x25]);
    e.extend_from_slice(&prev_seq.to_be_bytes());
    e.extend_from_slice(&[0x34, 0, 0, 0, 0, 0, 0, 0, 0, 0x55]);
    e.extend_from_slice(prev_txn);
    e.extend_from_slice(&[0x70, 0x33]);
    e.extend(vl(key.len()));
    e.extend_from_slice(key);
    e.extend_from_slice(&[0x82, 0x14]);
    e.extend_from_slice(owner);
    e.extend_from_slice(&[0x00, 0x10, 0x17, kind]);
    e
}

/// FeeSettings (0x0073): with XRPFees, BaseFeeDrops (Amount 22) and the reserves; without, BaseFee (UInt64 5).
fn fee_settings(base: u64, xrp_fees: bool) -> Vec<u8> {
    let mut e = vec![0x11, 0x00, 0x73, 0x22, 0, 0, 0, 0];
    if xrp_fees {
        for (f, d) in [(0x16, base), (0x17, 1_000_000), (0x18, 200_000)] {
            e.extend_from_slice(&[0x60, f]);
            e.extend_from_slice(&amount(d));
        }
    } else {
        e.extend_from_slice(&[0x20, 0x1E, 0, 0, 0, 10, 0x20, 0x1F, 0, 0x0F, 0x42, 0x40, 0x20, 0x20, 0, 0x03, 0x0D, 0x40, 0x35]);
        e.extend_from_slice(&base.to_be_bytes());
    }
    e
}

/// AccountRoot (0x0061): LedgerEntryType, Flags, Sequence, OwnerCount, Balance, Account.
fn account_root(account: &[u8; 20], sequence: u32) -> Vec<u8> {
    let mut e = vec![0x11, 0x00, 0x61, 0x22, 0, 0, 0, 0, 0x24];
    e.extend_from_slice(&sequence.to_be_bytes());
    e.extend_from_slice(&[0x20, 0x13, 0, 0, 0, 0, 0x62]);
    e.extend_from_slice(&amount(100_000_000));
    e.extend_from_slice(&[0x81, 0x14]);
    e.extend_from_slice(account);
    e
}

/// Keylets, written out here apart from the engine's code: SHA-512Half(space ‖ id).
fn keylet(space: u8, id: &[u8]) -> [u8; 32] {
    sha512_half(&[&[0x00, space][..], id].concat())
}

type State = std::collections::HashMap<[u8; 32], Vec<u8>>;

fn judge(tx: &[u8], state: &State) -> ValidationResult {
    validate_transaction_with_state(tx, &|k: &[u8; 32]| state.get(k).cloned()).0
}

/// The two keys the referee's run published, as entries at xrpld's own LedgerIndex.
fn published(v: &Value) -> (State, Vec<([u8; 20], Vec<u8>)>) {
    let mut state = State::new();
    let mut keys = Vec::new();
    for e in v["pq_public_key_entries"].as_array().unwrap() {
        let by = v["transactions"].as_array().unwrap().iter().find(|t| t["hash"] == e["published_by"]).unwrap();
        let key = published_key(&hex::decode(by["tx_blob"].as_str().unwrap()).unwrap());
        let id = h20(e["key_id"].as_str().unwrap());
        assert_eq!(xrpl_core::crypto::signing::public_key_to_account_id(&key), id, "key id = RIPEMD-160(SHA-256(key))");
        assert_eq!(keylet(0x6B, &id), h32(e["xrpld_ledger_index_key"].as_str().unwrap()), "SHA-512Half(00 6B ‖ key id) is xrpld's LedgerIndex");
        assert_eq!(pq::pq_public_key_keylet(&id), keylet(0x6B, &id));
        let owner = h20(e["owner"].as_str().unwrap());
        let prev = h32(e["published_by"].as_str().unwrap());
        state.insert(keylet(0x6B, &id), pq_entry(0x0092, 2, &key, &owner, &prev, e["ledger_index"].as_u64().unwrap() as u32));
        keys.push((id, key));
    }
    (state, keys)
}

/// `at` is the first byte of the value of the field whose header (and VL length) is `head`.
fn value_at(tx: &[u8], head: &[u8]) -> usize {
    tx.windows(head.len()).position(|w| w == head).expect("field") + head.len()
}

fn held() -> ValidationResult {
    ValidationResult::Held(HELD_NO_PQ_KEY.into())
}

fn gated() -> ValidationResult {
    ValidationResult::Invalid(BEFORE_QUANTUM.into())
}

fn is_invalid(r: &ValidationResult, starts: &str) -> bool {
    matches!(r, ValidationResult::Invalid(m) if m.starts_with(starts))
}

#[test]
fn account_references_resolve_in_current_state() {
    let _g = serial();
    let v = refs();
    let (state, keys) = published(&v);
    let ((ida, ka), (idb, kb)) = (keys[0].clone(), keys[1].clone());
    pq::force_quantum(Some(true));
    for (name, id, other) in [("payment_f1_master", ida, &kb), ("payment_f1_regular_key", idb, &ka)] {
        let tx = blob(&v, name);
        assert_eq!(judge(&tx, &state), ValidationResult::Valid, "{name}: signed by reference, the entry in state");
        let (r, h, f) = validate_transaction_with_state(&tx, &|k: &[u8; 32]| state.get(k).cloned());
        assert_eq!((hex::encode_upper(h.0), r), (named(&v, name)["hash"].as_str().unwrap().to_string(), ValidationResult::Valid));
        assert!(f.is_some());
        // TxnSignature (VL 4, 2420 bytes: `74 C9 B3`): one byte flipped.
        let sig = value_at(&tx, &[0x74, 0xC9, 0xB3]);
        assert!(is_invalid(&judge(&flip(&tx, sig + 100), &state), "signature verification failed"), "{name}: forged");
        // No entry: held, not refused (xrpld: not applied, not relayed; submit says terNO_PQ_KEY).
        assert_eq!(judge(&tx, &State::new()), held(), "{name}: no entry");
        // An entry that does not hold the key its id names, or of another key type: the signature is bad.
        let mut wrong = State::new();
        wrong.insert(keylet(0x6B, &id), pq_entry(0x0092, 2, other, &id, &[0; 32], 1));
        assert!(is_invalid(&judge(&tx, &wrong), "signature verification failed"), "{name}: another key at the keylet");
        let right_key = if id == ida { &ka } else { &kb };
        wrong.insert(keylet(0x6B, &id), pq_entry(0x0092, 1, right_key, &id, &[0; 32], 1));
        assert!(is_invalid(&judge(&tx, &wrong), "signature verification failed"), "{name}: type 1");
        // An entry of another ledger type at the keylet is not a PQPublicKey entry (xrpld's read returns nothing).
        wrong.insert(keylet(0x6B, &id), pq_entry(0x0061, 2, right_key, &id, &[0; 32], 1));
        assert_eq!(judge(&tx, &wrong), held(), "{name}: another ledger type");
    }
    pq::force_quantum(Some(false));
    for name in ["payment_f1_master", "payment_f1_regular_key"] {
        assert_eq!(judge(&blob(&v, name), &state), gated(), "{name}: before Quantum");
    }
    pq::force_quantum(None);
    println!("F1 payments (xrpld-applied, as master key and as regular key): Valid with the entry, Held without, Invalid with a flipped signature or an entry that does not bind; refused before Quantum");
}

#[test]
fn pq_key_set_proofs_verify_from_the_bytes() {
    let _g = serial();
    let v = refs();
    let (state, _) = published(&v);
    let none = State::new();
    pq::force_quantum(Some(true));
    // Proof (a): signed by its own reference, so no entry is needed. Proof (b): PQKeySignature. The two deletes.
    for name in ["pqkeyset_self_reference", "pqkeyset_pq_key_signature", "pqkeyset_delete_by_mldsa", "pqkeyset_delete_by_secp"] {
        assert_eq!(judge(&blob(&v, name), &none), ValidationResult::Valid, "{name}");
    }
    let a = blob(&v, "pqkeyset_self_reference");
    let (_, _, f) = validate_transaction_with_state(&a, &|_: &[u8; 32]| None);
    let f = f.expect("fields");
    assert_eq!(f.fee, 1324, "base + floor(base x 1314 / 10) at the 10-drop base");
    assert_eq!(xrpl_core::address::decode_account_id(&f.account).unwrap(), h20("8EE16E55C3CAD11349301C355A119A37244346FF"));
    // A flipped TxnSignature byte; a flipped PQKeySignature byte (`70 35 C9 B3`).
    assert!(is_invalid(&judge(&flip(&a, value_at(&a, &[0x74, 0xC9, 0xB3]) + 100), &none), "signature verification failed"));
    let b = blob(&v, "pqkeyset_pq_key_signature");
    assert_eq!(judge(&flip(&b, value_at(&b, &[0x70, 0x35, 0xC9, 0xB3]) + 50), &none), ValidationResult::Invalid("PQKeySignature: Invalid signature.".into()));
    // A byte of the published key flipped: the key id changes, so the reference no longer names the key the
    // transaction carries. With no entry it is held; with the entry of the old key, that key's signature no longer
    // covers the transaction.
    // With no entry the old reference is not verified (deferred), and preflight then finds a PQKeySet without
    // PQKeySignature that its own key does not sign (`PQKeySet::preflight`, xrplf/quantum PQKeySet.cpp:62-104):
    // temMALFORMED, as xrpld (before 2026-12-09, with no preflight: held).
    let changed = flip(&a, value_at(&a, &[0x70, 0x34, 0xC5, 0x61, 0xF0, 0x02]) + 500);
    assert!(is_invalid(&judge(&changed, &none), "temMALFORMED"));
    assert!(is_invalid(&judge(&changed, &state), "signature verification failed"));
    // Before Quantum: a reference or a 1312-byte key is refused at once. Proof (b) is signed by secp256k1 and passes
    // the signature checks, as in xrpld's checkValidity; preflight then refuses PQKeySet itself, temDISABLED
    // (transactions.macro: featureQuantum), as the mempool does since 2026-12-09 (before: Valid).
    pq::force_quantum(Some(false));
    assert_eq!(judge(&a, &none), gated());
    assert_eq!(judge(&blob(&v, "pqkeyset_delete_by_mldsa"), &none), gated());
    assert!(is_invalid(&judge(&b, &none), "temDISABLED"));
    pq::force_quantum(None);
    println!("PQKeySet (xrpld-applied): self-reference, PQKeySignature and both deletes Valid; flipped TxnSignature or PQKeySignature Invalid; a changed key temMALFORMED or Invalid; before Quantum the reference and the 1312-byte key refused, proof (b) temDISABLED");
}

#[test]
fn a_multisigned_reference_signer_resolves_or_is_held() {
    let _g = serial();
    let v = refs();
    let (state, keys) = published(&v);
    let tx = blob(&v, "payment_multisigned_f1_signer");
    pq::force_quantum(Some(true));
    assert_eq!(judge(&tx, &state), ValidationResult::Valid);
    assert_eq!(judge(&tx, &State::new()), held());
    // Another key at the keylet: since 2026-12-09 the multi-signer's signature is verified, in xrpld's words
    // (`verifyAnyKey`, STTx.cpp:527-531; `multiSignHelper`, :757-766).
    let mut wrong = State::new();
    wrong.insert(keylet(0x6B, &keys[0].0), pq_entry(0x0092, 2, &keys[1].1, &keys[0].0, &[0; 32], 1));
    assert!(is_invalid(&judge(&tx, &wrong), "PQ key reference does not match key. Account"));
    // A flipped byte in the multi-signer's signature (2,420 bytes: `74 C9 B3`).
    let sig = value_at(&tx, &[0x74, 0xC9, 0xB3]);
    assert!(is_invalid(&judge(&flip(&tx, sig + 900), &state), "Invalid signature on account"));
    pq::force_quantum(Some(false));
    assert_eq!(judge(&tx, &state), gated());
    pq::force_quantum(None);
    println!("multi-signed by a reference (xrpld-applied): Valid with the entry, Held without, Invalid with a wrong entry or a forged signer, refused before Quantum");
}

#[test]
fn the_set_manifest_envelope_is_recognised() {
    let _g = serial();
    let v = refs();
    let tx = blob(&v, "set_manifest_envelope");
    let s = &v["set_manifest_state"];
    let (base, seq) = (s["base_fee_drops"].as_u64().unwrap(), s["account_sequence"].as_u64().unwrap() as u32);
    // The envelope's Account follows its empty SigningPubKey and TxnSignature: `73 00 74 00 81 14`.
    let acct: [u8; 20] = tx[value_at(&tx, &[0x73, 0x00, 0x74, 0x00, 0x81, 0x14])..][..20].try_into().unwrap();
    let state_with = |fees: Option<Vec<u8>>, account_seq: Option<u32>| {
        let mut st = State::new();
        if let Some(f) = fees {
            st.insert(keylet(0x65, &[]), f);
        }
        if let Some(n) = account_seq {
            st.insert(keylet(0x61, &acct), account_root(&acct, n));
        }
        st
    };
    let good = state_with(Some(fee_settings(base, true)), Some(seq));
    pq::set_network_id(0);
    pq::force_quantum(Some(true));
    pq::force_on_chain_manifests(Some(true));
    let (r, _, f) = validate_transaction_with_state(&tx, &|k: &[u8; 32]| good.get(k).cloned());
    assert_eq!(r, ValidationResult::Valid, "the canonical envelope, its manifest's two ML-DSA-44 signatures good");
    let f = f.expect("fields");
    assert_eq!((f.fee, f.sequence), (749_200, 27), "base x (100 + 10 x 7,482)");
    assert_eq!(judge(&tx, &state_with(Some(fee_settings(base, false)), Some(seq))), ValidationResult::Valid, "BaseFee, before XRPFees");
    // Not final: no ledger to price it, another fee, another sequence (no account: 0).
    let held_for = |st: &State| matches!(judge(&tx, st), ValidationResult::Held(_));
    assert!(held_for(&State::new()));
    assert!(held_for(&state_with(Some(fee_settings(base + 2, true)), Some(seq))));
    assert!(held_for(&state_with(Some(fee_settings(base, true)), Some(seq - 1))));
    assert!(held_for(&state_with(Some(fee_settings(base, true)), None)));
    // Final: the manifest's master signature (its last field) forged; a changed Account; another network's shape.
    assert_eq!(judge(&flip(&tx, tx.len() - 50), &good), ValidationResult::Invalid("Manifest signature is bad".into()));
    let acct_at = value_at(&tx, &[0x73, 0x00, 0x74, 0x00, 0x81, 0x14]);
    assert_eq!(judge(&flip(&tx, acct_at + 3), &good), ValidationResult::Invalid("Manifest-authorized envelope is not canonical".into()));
    pq::set_network_id(21_337);
    assert_eq!(judge(&tx, &good), ValidationResult::Invalid("Manifest-authorized envelope is not canonical".into()), "NetworkID missing above 1024");
    pq::set_network_id(0);
    // OnChainManifests off: the canonical envelope is refused for now; anything else is a bad empty signature.
    pq::force_on_chain_manifests(Some(false));
    assert_eq!(judge(&tx, &good), ValidationResult::Held("OnChainManifests is not enabled.".into()));
    assert_eq!(judge(&flip(&tx, acct_at + 3), &good), ValidationResult::Invalid("Empty SigningPubKey.".into()));
    pq::force_on_chain_manifests(None);
    pq::force_quantum(None);
    println!("SetManifest envelope (xrpld-applied, 7,482-byte manifest): Valid; held without a ledger, at another fee or sequence, or before OnChainManifests; a forged manifest, a changed Account or a missing NetworkID Invalid");
}

#[test]
fn references_count_for_the_quantum_gate_and_a_validator_reference_signs_nothing() {
    let _g = serial();
    let v = refs();
    let (state, keys) = published(&v);
    let none = State::new();
    let secp_payment = blob(&v, "payment_secp");
    let base = xrpl_core::codec::decode_transaction_binary(&secp_payment).expect("decode");
    let f1 = |id: &[u8; 20]| hex::encode_upper([&[0xF1u8][..], id].concat());
    let with = |field: &str, val: Value| {
        let mut t = base.clone();
        t.as_object_mut().unwrap().insert(field.into(), val);
        xrpl_core::codec::encode_transaction_json(&t).expect("encode")
    };
    // A counterparty or batch signer object: the transaction retyped to the one that carries it (a LoanSet, a Batch)
    // and signed again by a secp256k1 key made here, so its own signature is good and the object is what is judged.
    let (sk, pk) = secp256k1::derive_keypair(&[0x5A; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    let with_role = |field: &str, val: Value| {
        let mut t = base.clone();
        t.as_object_mut().unwrap().insert(field.into(), val);
        as_its_type(&mut t);
        t["SigningPubKey"] = json!(hex::encode_upper(&pk));
        t.as_object_mut().unwrap().remove("TxnSignature");
        let data = xrpl_core::codec::encode_for_signing(&t).expect("encode");
        t["TxnSignature"] = json!(hex::encode_upper(secp256k1::sign(&sk, &sha512_half(&data)).unwrap()));
        xrpl_core::codec::encode_transaction_json(&t).expect("encode")
    };
    let junk = hex::encode_upper(vec![0xA5u8; pq::SIGNATURE_LEN]);
    let f2_key = hex::encode_upper(pq::validator_reference(&keys[0].1).unwrap());
    let f2 = with("SigningPubKey", json!(f2_key));
    let f1_missing = with("SigningPubKey", json!(f1(&[0x77; 20])));
    let form = with("SigningPubKey", json!(hex::encode_upper([&[0xF0u8, 0x02][..], &keys[0].1].concat())));
    let counterparty = with_role("CounterpartySignature", json!({"SigningPubKey": f1(&keys[0].0), "TxnSignature": junk}));
    let batch = with_role(
        "BatchSigners",
        json!([{"BatchSigner": {"Account": "rU6JPyxc6JJfEVCvSrp7xdhPSCv1crZz6a", "SigningPubKey": f1(&keys[1].0), "TxnSignature": junk}}]),
    );
    pq::force_quantum(Some(true));
    assert_eq!(judge(&f2, &state), ValidationResult::Invalid(F2_SIGNS_NOTHING.into()));
    assert_eq!(judge(&f1_missing, &state), held());
    assert!(is_invalid(&judge(&form, &state), "signature verification failed"), "a 1314-byte key form is no SigningPubKey");
    // A reference in the counterparty's or a batch signer's object: since 2026-12-09 resolved and verified, so with the
    // entry in state the junk signature is refused in xrpld's words; with no entry it is not verified, and held.
    xrpl_node::mempool::context::force_amendments(Some(
        ["LendingProtocol", "BatchV1_1", "fixBatchV1_2"].iter().map(|n| xrpl_node::mempool::context::amendment_id(n)).collect(),
    ));
    assert_eq!(judge(&counterparty, &state), ValidationResult::Invalid("Counterparty: Invalid signature.".into()));
    assert_eq!(judge(&batch, &state), ValidationResult::Invalid("Invalid signature.".into()));
    for (label, tx) in [("counterparty", &counterparty), ("batch signer", &batch)] {
        assert_eq!(judge(tx, &none), held(), "{label}: no entry");
    }
    xrpl_node::mempool::context::force_amendments(None);
    assert_eq!(judge(&secp_payment, &none), ValidationResult::Valid, "control: secp256k1");
    assert_eq!(judge(&blob(&v, "payment_mldsa"), &none), ValidationResult::Valid, "control: a 1312-byte key");
    // Before Quantum, xrpld's rules-free publicKeyType calls an F1 or F2 key Dilithium, so the gate refuses them all.
    pq::force_quantum(Some(false));
    for (label, tx) in [("F2", &f2), ("F1", &f1_missing), ("counterparty F1", &counterparty), ("batch signer F1", &batch)] {
        assert_eq!(judge(tx, &state), gated(), "{label}");
    }
    assert_eq!(judge(&secp_payment, &none), ValidationResult::Valid, "control: secp256k1");
    pq::force_quantum(None);
    println!("F2 as SigningPubKey: temBAD_SIGNATURE; F1 to an unpublished key: held; a key form: Invalid; F1 in a counterparty or batch signer object: verified (a junk signature refused) or held; before Quantum every F1/F2 refused");
}
