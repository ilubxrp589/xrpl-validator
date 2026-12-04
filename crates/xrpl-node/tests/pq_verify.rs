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
    proposal_signing_hash, split_validation_blob, verify_proposal, verify_validation_blob, SigOutcome,
};
use xrpl_node::consensus_record::parse_validation;
use xrpl_node::mempool::validate::{validate_transaction, ValidationResult};
use xrpl_node::own_validated::Tally;
use xrpl_node::pq;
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

#[test]
fn real_dilithium_transactions_verify() {
    let _g = serial();
    let v = vectors();
    pq::force_quantum(Some(true));
    let (mut ok, mut forged) = (0, 0);
    for t in v["transactions"].as_array().unwrap() {
        let blob = hex::decode(t["tx_blob"].as_str().unwrap()).unwrap();
        let (r, _, _) = validate_transaction(&blob);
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
        let (r, _, _) = validate_transaction(&hex::decode(t["tx_blob"].as_str().unwrap()).unwrap());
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
    let masters: Vec<Vec<u8>> = (0..35).map(|i| ed25519::derive_keypair(&[i as u8; 16]).unwrap().1).collect();
    let secp: Vec<(Vec<u8>, Vec<u8>)> = (0..35).map(|i| secp256k1::derive_keypair(&[100 + i as u8; 16]).unwrap()).collect();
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
    let (pub_msk, pub_mpk) = ed25519::derive_keypair(&[77u8; 16]).unwrap();
    let pub_sk = mldsa(77);
    let pub_manifest = manifest(1, &pub_mpk, &pub_sk.pk, |m| ed25519::sign(&pub_msk, m).unwrap(), |m| pub_sk.sign(m));
    let mut validators = Vec::new();
    let mut expect_signing = Vec::new();
    for i in 0..35u8 {
        let (msk, mpk) = ed25519::derive_keypair(&[i; 16]).unwrap();
        let m = if i < 10 {
            let k = mldsa(i);
            expect_signing.push(hex::encode_upper(&k.pk));
            manifest(1, &mpk, &k.pk, |p| ed25519::sign(&msk, p).unwrap(), |p| k.sign(p))
        } else {
            let (ssk, spk) = secp256k1::derive_keypair(&[100 + i; 16]).unwrap();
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
    // The mempool does not check multi-signatures for any key type (pre-existing); with Quantum on it passes.
    assert_eq!(validate_transaction(&blob).0, ValidationResult::Valid, "judged again once Quantum is on");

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
            xrpl_core::codec::encode_transaction_json(&tx, false).unwrap_or_else(|e| panic!("{label}: encode: {e}"))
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
