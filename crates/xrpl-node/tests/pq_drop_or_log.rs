//! Post-quantum Phase 1: "an uncheckable trusted validation: dropped from the count or only logged?"
//!
//! Offline. Runs against xrpl-node's public API and copies the live gate from bin/live_viewer.rs:2653-2669 exactly
//! (verify → only `Valid` reaches `own_validated`). Validator `main` 06e348b.
//!   cargo test -p xrpl-node --test pq_drop_or_log -- --nocapture
//! Optional: PQ_CAPTURE=<privnet-capture-*.json> also feeds real ML-DSA-44 validations signed by XRPLF's xrpld.
//! This is the engine WITHOUT the `pq` feature (today's behaviour); `pq_verify.rs` covers the feature.
#![cfg(not(feature = "pq"))]

use xrpl_core::crypto::{ed25519, secp256k1, signing::sha512_half};
use xrpl_node::consensus::sig_verify::{split_validation_blob, verify_validation_blob, SigOutcome, VALIDATION_SIG};
use xrpl_node::consensus_record::parse_validation;
use xrpl_node::own_validated::Tally;
use xrpl_node::unl_verify::verify_manifest;

const SEQ: u32 = 100_000_000;
const HASH: [u8; 32] = [0x42; 32];
const UNL: usize = 35;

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

/// A full validation in canonical field order, signed over 'VAL\0' ‖ fields-minus-signature.
fn val_blob(key: &[u8], seq: u32, hash: [u8; 32], sign: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
    let mut f = vec![0x22];
    f.extend_from_slice(&0x8000_0001_u32.to_be_bytes()); // Flags: full
    f.push(0x26);
    f.extend_from_slice(&seq.to_be_bytes()); // LedgerSequence
    f.push(0x29);
    f.extend_from_slice(&800_000_123_u32.to_be_bytes()); // SigningTime
    f.push(0x51);
    f.extend_from_slice(&hash); // LedgerHash
    f.push(0x73);
    f.extend(vl(key.len()));
    f.extend_from_slice(key); // SigningPubKey
    let mut pre = b"VAL\0".to_vec();
    pre.extend_from_slice(&f);
    let sig = sign(&pre);
    f.push(0x76);
    f.extend(vl(sig.len()));
    f.extend_from_slice(&sig); // Signature
    f
}

/// A post-quantum-shaped validation: key and signature of the given sizes (the engine judges length first).
fn pq_blob(key: &[u8], sig_len: usize, seq: u32, hash: [u8; 32]) -> Vec<u8> {
    val_blob(key, seq, hash, |_| (0..sig_len).map(|i| (i * 7 + 3) as u8).collect())
}

fn mldsa_key(i: usize) -> Vec<u8> {
    let mut k: Vec<u8> = (0..1312).map(|j| (j * 31 + i * 17) as u8).collect();
    k[0] = 0x5A; // not 0xED/0x02/0x03
    k
}

struct Val {
    master: Vec<u8>,
    sk_priv: Vec<u8>,
    sk_pub: Vec<u8>,
}

fn unl() -> Vec<Val> {
    (0..UNL)
        .map(|i| {
            let (_, master) = ed25519::derive_keypair(&[i as u8; 16]).map(|(s, p)| (s.to_vec(), p)).expect("ed25519");
            let (sk_priv, sk_pub) = secp256k1::derive_keypair(&[100 + i as u8; 16]).map(|(s, p)| (s.to_vec(), p)).expect("secp256k1");
            Val { master, sk_priv, sk_pub }
        })
        .collect()
}

fn tally(vals: &[Val]) -> Tally {
    let mut t = Tally::default();
    let entries: Vec<(String, Option<String>)> =
        vals.iter().map(|v| (hex::encode(&v.master), Some(hex::encode(&v.sk_pub)))).collect();
    t.set_unl(&entries);
    t
}

/// The live gate, copied from bin/live_viewer.rs:2653-2669.
fn gate(t: &mut Tally, blob: &[u8]) -> SigOutcome {
    let outcome = verify_validation_blob(blob);
    if outcome == SigOutcome::Valid {
        let v = parse_validation(blob, 0).expect("a Valid blob parses");
        t.vote(&v.signing_key, v.ledger_seq, v.ledger_hash, v.full, 0);
    }
    outcome
}

fn secp_val(v: &Val) -> Vec<u8> {
    val_blob(&v.sk_pub, SEQ, HASH, |m| secp256k1::sign(&v.sk_priv, &sha512_half(m)).expect("sign"))
}

#[test]
fn pq_validation_parses_but_is_invalid() {
    let (_, fail0, unsup0) = VALIDATION_SIG.snapshot();
    let b = pq_blob(&mldsa_key(1), 2420, SEQ, HASH);
    let s = split_validation_blob(&b).expect("a 1312-byte key + 2420-byte signature parse");
    assert_eq!((s.signing_pub_key.len(), s.signature.len()), (1312, 2420));
    assert_eq!(verify_validation_blob(&b), SigOutcome::Invalid, "ML-DSA-44 validation");
    // UOV references (F1 21 bytes / F2 33 bytes) with a 135-byte signature
    let mut f1 = vec![0xF1];
    f1.extend([7u8; 20]);
    let mut f2 = vec![0xF2];
    f2.extend([7u8; 32]);
    for (name, key) in [("UOV F1 21-byte", f1), ("UOV F2 33-byte", f2)] {
        let b = pq_blob(&key, 135, SEQ, HASH);
        assert!(split_validation_blob(&b).is_some(), "{name} parses");
        assert_eq!(verify_validation_blob(&b), SigOutcome::Invalid, "{name}");
    }
    let (_, fail1, unsup1) = VALIDATION_SIG.snapshot();
    assert!(fail1 >= fail0 + 3, "counted as signature FAILURES (fail {fail0}→{fail1})");
    assert_eq!(unsup0, unsup1, "the 'unsupported' counter never moves: a PQ validator looks like a forger");
    println!("PQ validations: parse OK, verify = Invalid, fail counter +{}, unsupported +0", fail1 - fail0);
}

#[test]
fn trusted_pq_validations_never_reach_the_tally() {
    let vals = unl();
    // a genuine secp256k1 validation passes the gate (the harness itself works)
    let mut t0 = tally(&vals);
    assert_eq!(t0.quorum(), 28, "35 validators → quorum 28");
    assert_eq!(gate(&mut t0, &secp_val(&vals[0])), SigOutcome::Valid);
    assert_eq!(t0.count(SEQ, &HASH), 1);

    println!("switched | counted | quorum | validated?   (35 on the UNL, none on the negative UNL)");
    for k in 0..=10 {
        let mut t = tally(&vals);
        for (i, v) in vals.iter().enumerate() {
            let b = if i < k { pq_blob(&mldsa_key(i), 2420, SEQ, HASH) } else { secp_val(v) };
            gate(&mut t, &b);
        }
        assert_eq!(t.unl_size(), 35, "switched validators stay in the UNL size");
        assert_eq!(t.count(SEQ, &HASH), UNL - k, "exactly the {k} switched validators are missing");
        let reached = t.newest_quorum() == Some((SEQ, HASH));
        println!("{k:>8} | {:>7} | {:>6} | {}", UNL - k, t.quorum(), if reached { "yes" } else { "NO" });
        assert_eq!(reached, k <= 7, "k={k}");
    }

    println!("with one unswitched validator on the negative UNL:");
    for k in 5..=8 {
        let mut t = tally(&vals);
        t.set_negative_unl(vec![vals[34].master.clone()]);
        assert_eq!(t.quorum(), 28);
        for (i, v) in vals.iter().enumerate() {
            let b = if i < k { pq_blob(&mldsa_key(i), 2420, SEQ, HASH) } else { secp_val(v) };
            gate(&mut t, &b);
        }
        let reached = t.newest_quorum() == Some((SEQ, HASH));
        println!("{k:>8} | {:>7} | {:>6} | {}", t.count(SEQ, &HASH), t.quorum(), if reached { "yes" } else { "NO" });
        assert_eq!(reached, k <= 6, "negative UNL, k={k}");
    }

    // Bypassing the signature gate does not help either: the PQ key is not in the trust map.
    let mut t = tally(&vals);
    t.vote(&mldsa_key(0), SEQ, HASH, true, 0);
    assert_eq!(t.count(SEQ, &HASH), 0, "an unknown signing key counts as untrusted");
}

#[test]
fn pq_ephemeral_manifest_keeps_master_drops_signing_key() {
    let (m_priv, m_pub) = ed25519::derive_keypair(&[9u8; 16]).map(|(s, p)| (s.to_vec(), p)).expect("ed25519");
    let pq = mldsa_key(9);
    let mut f = vec![0x24];
    f.extend_from_slice(&1u32.to_be_bytes()); // Sequence
    f.push(0x71);
    f.extend(vl(m_pub.len()));
    f.extend_from_slice(&m_pub); // PublicKey (master)
    f.push(0x73);
    f.extend(vl(pq.len()));
    f.extend_from_slice(&pq); // SigningPubKey: ML-DSA-44
    let mut pre = b"MAN\0".to_vec();
    pre.extend_from_slice(&f);
    let msig = ed25519::sign(&m_priv, &pre).expect("sign");
    let mut m = f.clone();
    m.push(0x76);
    m.extend(vl(2420));
    m.extend((0..2420).map(|i| i as u8)); // Signature (ephemeral)
    m.extend([0x70, 0x12]);
    m.extend(vl(msig.len()));
    m.extend_from_slice(&msig); // MasterSignature
    let err = verify_manifest(&m).err().expect("a PQ ephemeral key cannot verify today");
    println!("manifest with an ML-DSA-44 signing key: {err}");
    assert!(err.contains("ephemeral signature invalid"), "{err}");
}

#[test]
fn real_xrpld_mldsa_validations_from_the_private_network() {
    let Ok(path) = std::env::var("PQ_CAPTURE") else {
        println!("PQ_CAPTURE not set: skipped");
        return;
    };
    let rec: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).expect("read")).expect("json");
    let vals = rec["validations"].as_array().expect("validations");
    assert!(!vals.is_empty());
    let mut n = 0;
    for v in vals {
        let blob = hex::decode(v["data"].as_str().expect("data")).expect("hex");
        let s = split_validation_blob(&blob).expect("XRPLF's ML-DSA validation parses");
        assert_eq!((s.signing_pub_key.len(), s.signature.len()), (1312, 2420));
        let p = parse_validation(&blob, 0).expect("parse_validation");
        // the stream gives ledger_index as a string (API v1) or a number (v2+)
        let seq = v["ledger_index"].as_u64().or_else(|| v["ledger_index"].as_str().and_then(|s| s.parse().ok()));
        assert_eq!(Some(p.ledger_seq as u64), seq);
        assert_eq!(hex::encode_upper(p.ledger_hash), v["ledger_hash"].as_str().expect("hash"));
        assert_eq!(verify_validation_blob(&blob), SigOutcome::Invalid, "our engine cannot check it today");
        n += 1;
    }
    println!("{n} real ML-DSA-44 validations from XRPLF's xrpld: all parse, all judged Invalid by our engine today");
}

/// Branch `pq/algorithms`: without `pq`, Falcon-512 changes nothing. Real Falcon data from
/// `tests/vectors/pq_falcon_2026-12-08.json` is judged exactly as any key of no known type was before: AlphaNet's
/// live list (a Falcon publisher) is refused, xrpld's Falcon-signed Payments fail their signature check, and the real
/// Falcon validations from the private network are `Invalid` and never counted.
#[test]
fn falcon_without_pq_is_judged_as_before() {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/pq_falcon_2026-12-08.json");
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p).expect("vectors")).expect("json");
    let body = &v["alphanet"]["vl"];
    let err = xrpl_node::unl_verify::verify_vl_at(body, body["public_key"].as_str(), 850_059_900)
        .expect_err("AlphaNet's Falcon list is refused without pq");
    assert!(err.contains("vl publisher manifest"), "{err}");
    let mut n = 0;
    for k in v["xrpld"]["keys"].as_array().expect("keys") {
        let blob = hex::decode(k["payment"]["tx_blob"].as_str().expect("blob")).expect("hex");
        let (r, _, _) = xrpl_node::mempool::validate::validate_transaction(&blob);
        assert_eq!(r, xrpl_node::mempool::validate::ValidationResult::Invalid("signature verification failed".into()));
        n += 1;
    }
    let mut vals = 0;
    {
        let net = v.get("privnet").expect("the live run's messages");
        let mut t = Tally::default();
        let unl: Vec<(String, Option<String>)> =
            net["validators"].as_array().expect("validators").iter().map(|k| (k["public_key"].as_str().unwrap().to_string(), None)).collect();
        t.set_unl(&unl);
        for x in net["validations"].as_array().expect("validations") {
            let blob = hex::decode(x["data"].as_str().expect("data")).expect("hex");
            let s = split_validation_blob(&blob).expect("a Falcon validation parses");
            assert_eq!((s.signing_pub_key.len(), s.signature.len()), (897, 666));
            assert_eq!(verify_validation_blob(&blob), SigOutcome::Invalid);
            assert_eq!(gate(&mut t, &blob), SigOutcome::Invalid);
            vals += 1;
        }
        for l in net["validated_ledgers"].as_array().expect("ledgers") {
            let hash: [u8; 32] = hex::decode(l["ledger_hash"].as_str().unwrap()).unwrap().try_into().unwrap();
            assert_eq!(t.count(l["ledger_index"].as_u64().unwrap() as u32, &hash), 0);
        }
    }
    assert_eq!((n, vals), (8, 30));
    println!("without pq: AlphaNet's Falcon list refused, {n} xrpld Falcon Payments Invalid, {vals} real Falcon validations Invalid and never counted");
}

/// Branch `pq/algorithms`: without `pq`, UOV changes nothing. Real UOV data from `tests/vectors/pq_uov_2026-12-08.json`
/// is judged as any key of no known type was before: the validations and proposals that xrpld validators with UOV signing
/// keys sent on the private network (by their 33-byte F2 references) are `Invalid` and never counted, a payment xrpld
/// applied on AlphaNet's numbers (signed by a UOV F1 reference) fails its signature check, and the `PQKeySet` 242 and
/// `SetManifest` 253 xrpld applied are refused.
#[test]
fn uov_without_pq_is_judged_as_before() {
    use xrpl_node::mempool::validate::{validate_transaction, ValidationResult};
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/pq_uov_2026-12-08.json");
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(p).expect("vectors")).expect("json");
    let hx = |x: &serde_json::Value| hex::decode(x.as_str().expect("hex")).expect("hex");
    let net = &v["privnet"];
    let mut t = Tally::default();
    let unl: Vec<(String, Option<String>)> =
        net["validators"].as_array().expect("validators").iter().map(|x| (x["master_name"].as_str().unwrap().to_string(), None)).collect();
    t.set_unl(&unl);
    let mut vals = 0;
    for x in net["validations"].as_array().expect("validations") {
        let blob = hx(&x["data"]);
        let s = split_validation_blob(&blob).expect("a UOV validation parses");
        assert_eq!((s.signing_pub_key.len(), s.signing_pub_key[0], s.signature.len()), (33, 0xF2, 135));
        assert_eq!(verify_validation_blob(&blob), SigOutcome::Invalid);
        assert_eq!(gate(&mut t, &blob), SigOutcome::Invalid);
        vals += 1;
    }
    for l in net["validated_ledgers"].as_array().expect("ledgers") {
        let hash: [u8; 32] = hx(&l["ledger_hash"]).try_into().unwrap();
        assert_eq!(t.count(l["ledger_index"].as_u64().unwrap() as u32, &hash), 0);
    }
    let mut props = 0;
    for x in net["proposals"].as_array().expect("proposals") {
        let o = xrpl_node::consensus::sig_verify::verify_proposal(
            &hx(&x["node_pub_key"]),
            &hx(&x["signature"]),
            x["propose_seq"].as_u64().unwrap() as u32,
            x["close_time"].as_u64().unwrap() as u32,
            &hx(&x["previous_ledger"]),
            &hx(&x["tx_set_hash"]),
        );
        assert_eq!(o, SigOutcome::Invalid);
        props += 1;
    }
    let tx = |name: &str| hx(&v["referee"]["transactions"][name]["tx_blob"]);
    assert_eq!(
        validate_transaction(&tx("payment_master")).0,
        ValidationResult::Invalid("signature verification failed".into())
    );
    for name in ["pqkeyset_a", "setmanifest_uov_uov"] {
        let r = validate_transaction(&tx(name)).0;
        println!("without pq, {name}: {r:?}");
        assert!(matches!(r, ValidationResult::Invalid(_)), "{name}: {r:?}");
    }
    for x in net["validators"].as_array().expect("validators") {
        assert!(matches!(validate_transaction(&hx(&x["set_manifest"]["tx_blob"])).0, ValidationResult::Invalid(_)));
    }
    assert_eq!((vals, props), (30, 30));
    println!("without pq: {vals} real UOV validations and {props} proposals Invalid and never counted; a UOV F1-signed payment, a PQKeySet 242 and SetManifest 253 envelopes refused");
}
