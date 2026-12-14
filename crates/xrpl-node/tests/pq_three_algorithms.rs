//! Branch `pq/algorithms`, 2026-12-14: ML-DSA-65 (`QuantumMLDSA65`), SLH-DSA-SHA2-128s (`QuantumSphincs`) and SHRINCS
//! (`QuantumShrincs`) at every signature site of the engine, by the rules of the xrpld AlphaNet runs since 2026-12-13
//! (XRPLF/rippled @5f17c293ab, `3.5.0-alphanet.3+5f17c29`). The mapping, written before any run:
//! `docs/post-quantum/three-algorithms-2026-12-14.md`.
//!   cargo test -p xrpl-node --features pq --test pq_three_algorithms -- --nocapture
//!
//! Real data:
//! - `tests/vectors/pq_alphanet_three_2026-12-14.json`: the 102 transactions of the lab's three AlphaNet drills
//!   (2026-12-13/14), each with xrpld's answer, and xrpl.js's SLH-DSA payment fixture (signed by xrpl.js);
//! - `tests/vectors/alphanet_vl_2026-12-14.json`: AlphaNet's validator list as fetched once (a SHRINCS publisher and
//!   six SHRINCS validators: 15 signatures).
//!
//! Made here: SLH-DSA keys and signatures from RustCrypto `slh-dsa` (the crate the engine verifies with) and SHRINCS
//! ones from `halcyon-xrpl-shrincs` (AppliedPQC's shrincs-rs at the commit xrpld pins), over exactly what xrpld signs.
#![cfg(feature = "pq")]

use std::collections::BTreeMap;
use std::sync::Mutex;

use serde_json::Value;
use slh_dsa::{Sha2_128s, SigningKey};
use xrpl_core::crypto::signing::sha512_half;
use xrpl_node::consensus::sig_verify::{proposal_signing_hash, verify_proposal, verify_validation_blob, SigOutcome};
use xrpl_node::mempool::validate::{transaction_hash, validate_transaction_with_state, ValidationResult, BAD_SIGNATURE};
use xrpl_node::pq::{self, Algo};
use xrpl_node::unl_verify::{decode_b64, verify_manifest, verify_vl_at};

/// The amendment switches are process-wide and the tests run on several threads: one at a time.
static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    alphanet();
    g
}

/// AlphaNet's profile, network ID and every post-quantum amendment it has enabled (the drills' `pq_amendments_enabled`).
fn alphanet() {
    pq::force_profile(Some(pq::Profile::AlphaNet));
    pq::set_network_id(24_100);
    pq::force_quantum(Some(true));
    pq::force_quantum_falcon(Some(true));
    pq::force_quantum_uov(Some(true));
    pq::force_on_chain_manifests(Some(true));
    three(Some(true));
}

/// The three switches at once.
fn three(on: Option<bool>) {
    pq::force_quantum_mldsa65(on);
    pq::force_quantum_sphincs(on);
    pq::force_quantum_shrincs(on);
}

/// One amendment of the three, by its algorithm.
fn switch(a: Algo, on: Option<bool>) {
    match a {
        Algo::MlDsa65 => pq::force_quantum_mldsa65(on),
        Algo::SlhDsa => pq::force_quantum_sphincs(on),
        Algo::Shrincs => pq::force_quantum_shrincs(on),
    }
}

fn json(name: &str) -> Value {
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

// ---- keys made here -------------------------------------------------------------------------------------

/// A SLH-DSA-SHA2-128s key from FIPS 205 `slh_keygen_internal` of three 16-byte seeds, and its 33-byte XRPL key.
struct Slh {
    sk: SigningKey<Sha2_128s>,
    pk: Vec<u8>,
}

fn slh(seed: u8) -> Slh {
    let sk = SigningKey::<Sha2_128s>::slh_keygen_internal(&[seed; 16], &[seed ^ 0x5A; 16], &[seed ^ 0xA5; 16]);
    let vk: &slh_dsa::VerifyingKey<Sha2_128s> = sk.as_ref();
    let mut pk = vec![0xF5];
    pk.extend_from_slice(&vk.to_bytes());
    Slh { sk, pk }
}

impl Slh {
    /// Pure SLH-DSA, empty context, deterministic (as xrpld's `sphincsVerify` checks it).
    fn sign(&self, m: &[u8]) -> Vec<u8> {
        self.sk.try_sign_with_context(m, &[], None).expect("sign").to_bytes().to_vec()
    }
}

/// A SHRINCS key, `F7` ‖ its 48 bytes, from `shrincs_keygen` of a 48-byte seed in a left-leaning tree of `depth`.
struct Shr {
    sk: xrpl_shrincs::SecretKey,
    pk: Vec<u8>,
}

fn shr(seed: u8, depth: u8) -> Shr {
    let (sk, raw) = xrpl_shrincs::keygen(&[seed; 48], xrpl_shrincs::Structure::unbalanced(depth)).expect("keygen");
    let mut pk = vec![0xF7];
    pk.extend_from_slice(&raw);
    Shr { sk, pk }
}

impl Shr {
    /// A stateless signature (5777 bytes): what a validator's signing key makes.
    fn sign(&self, m: &[u8]) -> Vec<u8> {
        xrpl_shrincs::sign(m, b"", &self.sk, None, None).expect("sign")
    }
    /// A stateful signature at leaf `ctr` (548 bytes and up).
    fn sign_at(&self, m: &[u8], ctr: u64) -> Vec<u8> {
        xrpl_shrincs::sign(m, b"", &self.sk, Some(ctr), None).expect("sign")
    }
}

/// A stateful SHRINCS signature with its leaf index changed (the last index byte's low bit), as the lab's drill forged
/// it: byte 0 is the height (255 − depth), the index ends at byte 17 + ⌈min(depth, 64) / 8⌉ − 1.
fn leaf_index_changed(sig: &[u8]) -> Vec<u8> {
    let depth = 255 - usize::from(sig[0]);
    let at = 17 + (depth.min(64) + 7) / 8 - 1;
    assert!(at >= 17, "a signature with an index");
    flip(sig, at)
}

// ---- recorded AlphaNet transactions: the engine against xrpld -----------------------------------------------

/// Whether a mempool reason is a refusal at or before the signatures (decoding, a gate, a signature that does not
/// verify, a claim key or signature): what a transaction xrpld accepted must never get, and a forgery must.
fn refused_by_signature(reason: &str) -> bool {
    reason == BAD_SIGNATURE
        || reason.contains("Invalid signature")
        || reason.starts_with("temBAD_SIGNATURE")
        || reason.starts_with("temMALFORMED")
        || reason.contains(" before Quantum")
        || reason.starts_with("decode failed")
        || reason.contains("Unknown field")
}

fn reason_of(r: &ValidationResult) -> String {
    match r {
        ValidationResult::Valid => "Valid".into(),
        ValidationResult::Invalid(s) => format!("Invalid: {s}"),
        ValidationResult::Held(s) => format!("Held: {s}"),
    }
}

/// Judged with no ledger state. Decoding, the gates, every signature, the local checks and preflight need none; with
/// no `FeeSettings` entry the engine skips its state checks (preclaim: the account, its sequence, the fee floor and the
/// balance), so a transaction whose signatures are good is `Valid` here, and one whose signature is bad is refused
/// there.
fn judge(blob: &[u8]) -> ValidationResult {
    validate_transaction_with_state(blob, &|_k: &[u8; 32]| None).0
}

fn text(r: &ValidationResult) -> &str {
    match r {
        ValidationResult::Valid => "",
        ValidationResult::Invalid(s) | ValidationResult::Held(s) => s,
    }
}

/// The keys of a decoded transaction's signature objects, as xrpld's `forEachSigningPubKey` reads them (the transaction,
/// its `Signers`, `CounterpartySignature` and `SponsorSignature` with theirs, each `BatchSigner` with its `Signers`).
fn signature_keys(tx: &Value) -> Vec<Vec<u8>> {
    fn of(o: &Value, out: &mut Vec<Vec<u8>>) {
        if let Some(k) = o.get("SigningPubKey").and_then(Value::as_str) {
            out.push(hex::decode(k).unwrap());
        }
        for s in o.get("Signers").and_then(Value::as_array).into_iter().flatten() {
            of(s.get("Signer").unwrap_or(s), out);
        }
    }
    let mut out = Vec::new();
    of(tx, &mut out);
    for f in ["CounterpartySignature", "SponsorSignature"] {
        if let Some(o) = tx.get(f) {
            of(o, &mut out);
        }
    }
    for b in tx.get("BatchSigners").and_then(Value::as_array).into_iter().flatten() {
        of(b.get("BatchSigner").unwrap_or(b), &mut out);
    }
    out.retain(|k| !k.is_empty());
    out
}

#[test]
fn recorded_alphanet_transactions_engine_against_xrpld() {
    let _g = serial();
    let v = json("pq_alphanet_three_2026-12-14.json");
    assert_eq!(v["server"], "3.5.0-alphanet.3+5f17c29");
    let txs = v["transactions"].as_array().unwrap();
    assert_eq!(txs.len(), 102);
    let mut tally: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_algo: BTreeMap<&str, usize> = BTreeMap::new();
    for t in txs {
        let name = format!("{} {} ({})", t["drill"].as_str().unwrap(), t["id"].as_str().unwrap(), t["intent"].as_str().unwrap());
        let blob = hx(&t["blob"]);
        assert_eq!(hex::encode_upper(transaction_hash(&blob).0), t["hash"].as_str().unwrap(), "{name}: the hash");
        let decoded = xrpl_node::numbering::decode(xrpl_node::numbering::alphanet(), &blob).expect("decodes");
        for k in signature_keys(&decoded) {
            if let Some(a) = Algo::of(&k) {
                *by_algo.entry(a.name()).or_default() += 1;
            }
        }
        let r = judge(&blob);
        let xrpld = t["xrpld_prelim"].as_str().unwrap();
        match xrpld {
            "tesSUCCESS" => {
                assert!(!refused_by_signature(text(&r)), "{name}: xrpld applied it, the engine says {}", reason_of(&r));
                assert_eq!(r, ValidationResult::Valid, "{name}: every check that needs no ledger state passes");
            }
            "invalidTransaction" => assert_eq!(text(&r), BAD_SIGNATURE, "{name}: xrpld refused its signature"),
            "temBAD_SIGNATURE" => assert!(text(&r).starts_with("temBAD_SIGNATURE"), "{name}: {}", reason_of(&r)),
            other => panic!("{name}: an answer this test does not know: {other}"),
        }
        *tally.entry(format!("xrpld {xrpld} → engine {}", reason_of(&r))).or_default() += 1;
    }
    println!("102 recorded AlphaNet transactions, every post-quantum amendment on:");
    for (k, n) in &tally {
        println!("  {n:3} × {k}");
    }
    println!("signature objects by key type: {by_algo:?}");
    assert!(by_algo.len() == 3, "all three algorithms sign among them");

    // xrpl.js's SLH-DSA payment (signed by xrpl.js, not by our SDK): the hash xrpld gives it, and a good signature.
    let x = &v["xrpljs_slhdsa_payment"];
    let blob = hx(&x["blob"]);
    assert_eq!(hex::encode_upper(transaction_hash(&blob).0), x["hash"].as_str().unwrap());
    let r = judge(&blob);
    assert!(!refused_by_signature(text(&r)), "xrpl.js's SLH-DSA payment: {}", reason_of(&r));
    // It carries no NetworkID (an xrpl.js fixture, not an AlphaNet transaction): its signatures pass, then network
    // 24100 needs one, as xrpld answers (`telREQUIRES_NETWORK_ID`, held: local, not final).
    assert!(matches!(&r, ValidationResult::Held(s) if s.starts_with("telREQUIRES_NETWORK_ID")), "{}", reason_of(&r));
    println!("xrpl.js SLH-DSA payment → engine {}", reason_of(&r));
    three(Some(true));
}

/// Each amendment off alone, the others on: every transaction with a key of that type in a signature object is refused
/// by its gate, before any signature is read (xrpld: "Invalid signature.", `apply.cpp:160-169`); a channel whose key is
/// of that type is malformed (`PaymentChannelCreate.cpp:96-97`; the claim, `PaymentChannelClaim.cpp:102-103`); every
/// other transaction is judged as with the amendment on.
#[test]
fn recorded_transactions_with_each_amendment_off() {
    let _g = serial();
    let v = json("pq_alphanet_three_2026-12-14.json");
    let txs = v["transactions"].as_array().unwrap();
    let on: Vec<ValidationResult> = txs.iter().map(|t| judge(&hx(&t["blob"]))).collect();
    for a in [Algo::MlDsa65, Algo::SlhDsa, Algo::Shrincs] {
        switch(a, Some(false));
        let (mut gated, mut malformed, mut same) = (0, 0, 0);
        for (t, before) in txs.iter().zip(&on) {
            let name = format!("{} {}", t["drill"].as_str().unwrap(), t["id"].as_str().unwrap());
            let blob = hx(&t["blob"]);
            let decoded = xrpl_node::numbering::decode(xrpl_node::numbering::alphanet(), &blob).unwrap();
            let r = judge(&blob);
            let channel_key = decoded.get("PublicKey").and_then(Value::as_str).map(|k| hex::decode(k).unwrap());
            let claim_or_create = match decoded["TransactionType"].as_str() {
                Some("PaymentChannelCreate") => true,
                Some("PaymentChannelClaim") => decoded.get("Signature").is_some(),
                _ => false,
            };
            if signature_keys(&decoded).iter().any(|k| Algo::of(k) == Some(a)) {
                assert_eq!(text(&r), a.before(), "{name}: gated");
                gated += 1;
            } else if claim_or_create && channel_key.as_deref().and_then(Algo::of) == Some(a) {
                assert!(text(&r).starts_with("temMALFORMED"), "{name}: {}", reason_of(&r));
                malformed += 1;
            } else {
                assert_eq!(&r, before, "{name}: unchanged");
                same += 1;
            }
        }
        println!("{} off: {gated} gated, {malformed} channel keys malformed, {same} unchanged", a.name());
        assert!(gated > 0);
        switch(a, Some(true));
    }
    three(Some(true));
}

// ---- AlphaNet's validator list: 15 SHRINCS signatures ------------------------------------------------------

/// When the list was fetched (`fetched_at`), in seconds since the Ripple epoch.
const VL_FETCHED: u64 = 850_572_847;

#[test]
fn alphanet_live_list_fifteen_shrincs_signatures() {
    let _g = serial();
    let v = json("alphanet_vl_2026-12-14.json");
    let body = v["body"].clone();
    let publisher = body["public_key"].as_str().unwrap().to_string();
    assert!(publisher.starts_with("F7") && publisher.len() == 98, "a SHRINCS publisher");

    // The 2 + 12 manifest signatures one by one, then the blob's inside the whole check.
    let pm = decode_b64(body["manifest"].as_str().unwrap()).unwrap();
    verify_manifest(&pm).expect("the publisher's manifest: master and signing signatures");
    let blob: Value = serde_json::from_slice(&decode_b64(body["blob"].as_str().unwrap()).unwrap()).unwrap();
    let vals = blob["validators"].as_array().unwrap();
    assert_eq!(vals.len(), 6);
    let mut manifests = Vec::new();
    for val in vals {
        let m = decode_b64(val["manifest"].as_str().unwrap()).unwrap();
        let sm = verify_manifest(&m).expect("a validator's manifest");
        assert!(pq::is_shrincs_key(&sm.master_key) && sm.signing_key.as_deref().is_some_and(pq::is_shrincs_key));
        manifests.push(m);
    }
    let unl = verify_vl_at(&body, Some(&publisher), VL_FETCHED).expect("the whole list");
    assert_eq!(unl.entries.len(), 6);
    assert!(unl.entries.iter().all(|e| e.signing_key.is_some()));
    assert_eq!((unl.manifests_rejected, unl.masters_waiting), (0, 0));
    println!("AlphaNet's list: 15/15 SHRINCS signatures verify (publisher 2, blob 1, validators 12)");

    // Tampered: the blob's signature flipped, or one byte short; a validator's manifest flipped; the publisher's key
    // with another header.
    let mut b = body.clone();
    let sig = hex::decode(body["signature"].as_str().unwrap()).unwrap();
    b["signature"] = Value::from(hex::encode_upper(flip(&sig, sig.len() / 2)));
    assert!(verify_vl_at(&b, Some(&publisher), VL_FETCHED).unwrap_err().contains("blob signature invalid"));
    b["signature"] = Value::from(hex::encode_upper(&sig[..sig.len() - 1]));
    assert!(verify_vl_at(&b, Some(&publisher), VL_FETCHED).is_err());
    let mut pm2 = pm.clone();
    let last = pm2.len() - 1;
    pm2[last] ^= 1;
    assert!(verify_manifest(&pm2).is_err(), "the publisher's master signature flipped");
    for m in &manifests {
        assert!(verify_manifest(&flip(m, m.len() - 10)).is_err(), "a validator's master signature flipped");
    }
    let mut b = body.clone();
    b["public_key"] = Value::from(format!("F6{}", &publisher[2..]));
    assert!(verify_vl_at(&b, None, VL_FETCHED).is_err(), "another header names no SHRINCS publisher");

    // Before QuantumShrincs: nothing of it counts, so the list is refused (xrpld keeps it unapplied until then).
    pq::force_quantum_shrincs(Some(false));
    assert!(verify_vl_at(&body, Some(&publisher), VL_FETCHED).is_err());
    assert!(verify_manifest(&manifests[0]).is_err());
    assert!(vals.iter().all(|val| pq::master_key_waits(&hx(&val["validation_public_key"]))));
    pq::force_quantum_shrincs(Some(true));
    // The bound of a listed manifest (Manifest.h:386-399): AlphaNet's 6,511-byte manifests fit 11,802.
    pq::force_quantum_sphincs(Some(false));
    assert_eq!(pq::max_listed_validator_manifest_bytes(), 11_802);
    pq::force_quantum_sphincs(Some(true));
    assert_eq!(pq::max_listed_validator_manifest_bytes(), 15_928);
    assert!(manifests.iter().all(|m| m.len() == 6_511));
    three(Some(true));
}

// ---- proposals and validations ---------------------------------------------------------------------------

const PREV: [u8; 32] = [0x11; 32];
const SET: [u8; 32] = [0x22; 32];

fn prop(key: &[u8], sig: &[u8], seq: u32) -> SigOutcome {
    verify_proposal(key, sig, seq, 800_000_000, &PREV, &SET)
}

/// xrpld 5f17c29: `proposalKeyAndSignatureValid` (PeerImp.cpp:119-143), then `verifyDigest` over the signing hash.
#[test]
fn proposals_of_the_three() {
    let _g = serial();
    let digest = proposal_signing_hash(7, 800_000_000, &PREV, &SET);
    let s = slh(1);
    let sig = s.sign(&digest);
    assert_eq!(sig.len(), 7856);
    assert_eq!(prop(&s.pk, &sig, 7), SigOutcome::Valid);
    assert_eq!(prop(&s.pk, &sig, 8), SigOutcome::Invalid, "another sequence");
    assert_eq!(prop(&s.pk, &flip(&sig, 4000), 7), SigOutcome::Invalid, "a flipped byte");
    assert_eq!(prop(&s.pk, &sig[..7855], 7), SigOutcome::Invalid, "cut");
    assert_eq!(prop(&s.pk, &[sig.clone(), vec![0]].concat(), 7), SigOutcome::Invalid, "a byte too many");
    assert_eq!(prop(&slh(2).pk, &sig, 7), SigOutcome::Invalid, "another key");
    let mut other = s.pk.clone();
    other[0] = 0xF7;
    assert_eq!(prop(&other, &sig, 7), SigOutcome::Invalid, "another header: no key");
    assert_eq!(prop(&s.pk, &s.sign(&sha512_half(&digest)), 7), SigOutcome::Invalid, "the digest is the message");

    let h = shr(3, 0);
    let sig = h.sign(&digest);
    assert_eq!(sig.len(), 5777);
    assert_eq!(prop(&h.pk, &sig, 7), SigOutcome::Valid);
    assert_eq!(prop(&h.pk, &flip(&sig, 3000), 7), SigOutcome::Invalid);
    assert_eq!(prop(&h.pk, &sig[..5776], 7), SigOutcome::Invalid);
    assert_eq!(prop(&h.pk, &shr(3, 0).sign(&sha512_half(&digest)), 7), SigOutcome::Invalid, "the digest is the message");
    // Stateful signatures are taken in proposals too (548..=4619 bytes).
    let l = shr(4, 4);
    let st = l.sign_at(&digest, 2);
    assert!((548..=4619).contains(&st.len()), "{}", st.len());
    assert_eq!(prop(&l.pk, &st, 7), SigOutcome::Valid);
    assert_eq!(prop(&l.pk, &leaf_index_changed(&st), 7), SigOutcome::Invalid, "the leaf index changed");
    assert_eq!(prop(&l.pk, &flip(&st, st.len() - 5), 7), SigOutcome::Invalid);

    // Before its amendment: not checked, not a forgery (Unsupported), genuine or not.
    pq::force_quantum_sphincs(Some(false));
    assert_eq!(prop(&s.pk, &s.sign(&digest), 7), SigOutcome::Unsupported);
    assert_eq!(prop(&h.pk, &h.sign(&digest), 7), SigOutcome::Valid, "the other amendment is its own");
    pq::force_quantum_shrincs(Some(false));
    assert_eq!(prop(&h.pk, &h.sign(&digest), 7), SigOutcome::Unsupported);
    assert_eq!(prop(&h.pk, &flip(&sig, 3000), 7), SigOutcome::Unsupported);
    // ML-DSA-65 never signs a proposal: Invalid under every rule set.
    for on in [false, true] {
        three(Some(on));
        assert_eq!(prop(&[0x33; 1952], &[0x44; 3309], 7), SigOutcome::Invalid);
    }
    three(Some(true));
}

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

/// A full validation signed over the SHA-512Half of its 'VAL\0' ‖ fields preimage by `sign`.
fn val_blob(key: &[u8], sign: impl Fn(&[u8; 32]) -> Vec<u8>) -> Vec<u8> {
    let mut f = vec![0x22];
    f.extend_from_slice(&0x8000_0001_u32.to_be_bytes());
    f.push(0x26);
    f.extend_from_slice(&100_000_000_u32.to_be_bytes());
    f.push(0x29);
    f.extend_from_slice(&800_000_123_u32.to_be_bytes());
    f.push(0x51);
    f.extend_from_slice(&[0x42; 32]);
    f.push(0x73);
    f.extend(vl(key.len()));
    f.extend_from_slice(key);
    let mut pre = b"VAL\0".to_vec();
    pre.extend_from_slice(&f);
    let sig = sign(&sha512_half(&pre));
    f.push(0x76);
    f.extend(vl(sig.len()));
    f.extend_from_slice(&sig);
    f
}

/// xrpld 5f17c29: `STValidation` takes a SHRINCS or SLH-DSA key and throws for ML-DSA-65; `isValid` → `verifyDigest`.
#[test]
fn validations_of_the_three() {
    let _g = serial();
    let s = slh(5);
    let h = shr(6, 0);
    let vs = val_blob(&s.pk, |d| s.sign(d));
    let vh = val_blob(&h.pk, |d| h.sign(d));
    assert_eq!(verify_validation_blob(&vs), SigOutcome::Valid);
    assert_eq!(verify_validation_blob(&vh), SigOutcome::Valid);
    assert_eq!(verify_validation_blob(&flip(&vs, vs.len() - 100)), SigOutcome::Invalid);
    assert_eq!(verify_validation_blob(&flip(&vh, vh.len() - 100)), SigOutcome::Invalid);
    assert_eq!(verify_validation_blob(&val_blob(&s.pk, |d| s.sign(&d[..31]))), SigOutcome::Invalid, "not the hash");
    assert_eq!(verify_validation_blob(&val_blob(&h.pk, |d| h.sign(&sha512_half(d)))), SigOutcome::Invalid, "hashed twice");
    let l = shr(7, 4);
    assert_eq!(verify_validation_blob(&val_blob(&l.pk, |d| l.sign_at(d, 1))), SigOutcome::Valid, "stateful");
    three(Some(false));
    assert_eq!(verify_validation_blob(&vs), SigOutcome::Unsupported);
    assert_eq!(verify_validation_blob(&vh), SigOutcome::Unsupported);
    for on in [false, true] {
        three(Some(on));
        assert_eq!(verify_validation_blob(&val_blob(&[0x33; 1952], |_| vec![0x44; 3309])), SigOutcome::Invalid, "ML-DSA-65");
    }
    three(Some(true));
}

// ---- manifests -----------------------------------------------------------------------------------------

/// A manifest: master `master_pk` (signed by `msign`) binding ephemeral `spk` (signed by `esign`), no Domain.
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

/// xrpld 5f17c29 `Manifest::verify` → `verify`: SHRINCS over SHA-512Half('MAN\0' ‖ fields), SLH-DSA over the bytes;
/// each key needs its amendment (`manifestKeysEnabled`); ML-DSA-65 is no manifest key.
#[test]
fn manifests_of_the_three() {
    let _g = serial();
    let master = shr(8, 4);
    let signing = shr(9, 0);
    let s = slh(10);
    let m = manifest(1, &master.pk, &signing.pk, |p| master.sign_at(&sha512_half(p), 0), |p| signing.sign(&sha512_half(p)));
    verify_manifest(&m).expect("SHRINCS master (stateful) and SHRINCS signing key");
    let raw = manifest(1, &master.pk, &signing.pk, |p| master.sign_at(p, 0), |p| signing.sign(p));
    assert!(verify_manifest(&raw).is_err(), "SHRINCS signs the SHA-512Half, not the bytes");
    let ms = manifest(2, &s.pk, &signing.pk, |p| s.sign(p), |p| signing.sign(&sha512_half(p)));
    verify_manifest(&ms).expect("SLH-DSA master, SHRINCS signing key");
    let mh = manifest(2, &s.pk, &signing.pk, |p| s.sign(&sha512_half(p)), |p| signing.sign(&sha512_half(p)));
    assert!(verify_manifest(&mh).is_err(), "SLH-DSA signs the bytes");
    assert!(m.len() <= 11_802 && ms.len() <= 15_928, "{} {}", m.len(), ms.len());

    pq::force_quantum_sphincs(Some(false));
    assert!(verify_manifest(&ms).is_err(), "a SLH-DSA master waits for QuantumSphincs");
    verify_manifest(&m).expect("a SHRINCS-only manifest does not");
    pq::force_quantum_shrincs(Some(false));
    assert!(verify_manifest(&m).is_err());
    three(Some(true));

    // ML-DSA-65: never a manifest key, whatever the signatures.
    let mm = manifest(3, &[0x33; 1952], &signing.pk, |_| vec![0x44; 3309], |p| signing.sign(&sha512_half(p)));
    assert!(verify_manifest(&mm).is_err());
    assert!(pq::master_key_never(&[0x33; 1952]));
    three(Some(true));
}

// ---- SetManifest envelopes -----------------------------------------------------------------------------

/// The canonical `SetManifest` envelope of `manifest` on AlphaNet's numbers (253), written out here apart from the
/// engine's code: TransactionType, NetworkID, Sequence 0, the fee, empty SigningPubKey and TxnSignature, the account of
/// the master's name, the manifest (`canonicalSetManifest`, xrpld 5f17c29 `SetManifest.cpp`).
fn envelope(manifest: &[u8], master: &[u8], fee: u64) -> Vec<u8> {
    let mut e = vec![0x12, 0x00, 0xFD, 0x21];
    e.extend_from_slice(&24_100u32.to_be_bytes());
    e.extend_from_slice(&[0x24, 0, 0, 0, 0, 0x68]);
    e.extend_from_slice(&(0x4000_0000_0000_0000u64 | fee).to_be_bytes());
    e.extend_from_slice(&[0x73, 0x00, 0x74, 0x00, 0x81, 0x14]);
    e.extend_from_slice(&pq::key_id(master));
    e.extend_from_slice(&[0xE0, 0xF0]);
    e.extend_from_slice(manifest);
    e.push(0xE1);
    e
}

/// FeeSettings (base fee 10 drops) and the master's AccountRoot with 1,000 XRP, keyed SHA-512Half(0x00 ‖ space ‖ id).
fn envelope_state(master: &[u8]) -> BTreeMap<[u8; 32], Vec<u8>> {
    let amount = |d: u64| (0x4000_0000_0000_0000u64 | d).to_be_bytes();
    let mut fees = vec![0x11, 0x00, 0x73, 0x22, 0, 0, 0, 0];
    for (f, d) in [(0x16, 10), (0x17, 1_000_000), (0x18, 200_000)] {
        fees.extend_from_slice(&[0x60, f]);
        fees.extend_from_slice(&amount(d));
    }
    let account = pq::key_id(master);
    let mut root = vec![0x11, 0x00, 0x61, 0x22, 0, 0, 0, 0, 0x24, 0, 0, 0, 0, 0x20, 0x13, 0, 0, 0, 0, 0x62];
    root.extend_from_slice(&amount(1_000_000_000));
    root.extend_from_slice(&[0x81, 0x14]);
    root.extend_from_slice(&account);
    let mut s = BTreeMap::new();
    s.insert(xrpl_ledger::ledger::keylet::fee_settings_key().0, fees);
    s.insert(sha512_half(&[&[0x00, 0x61][..], &account].concat()), root);
    s
}

/// xrpld 5f17c29 `SetManifest::preflight` (`SetManifest.cpp:244-260`): after the envelope's shape, the manifest must be
/// within `maxManifestBytes` (96,000 with QuantumUOV, else 7,616 with Quantum, else 358; none of the three changes it)
/// and its keys of types these rules enable (`validatorKeysEnabled`), else temMALFORMED. Found reading xrpld for the
/// private-network drill (2026-12-14): before it the engine took such an envelope whenever its signatures verified.
#[test]
fn set_manifest_envelopes_of_the_three() {
    let _g = serial();
    let master = shr(11, 4);
    let signing = shr(12, 0);
    let s = slh(13);
    let m = manifest(1, &master.pk, &signing.pk, |p| master.sign_at(&sha512_half(p), 0), |p| signing.sign(&sha512_half(p)));
    let ms = manifest(1, &s.pk, &signing.pk, |p| s.sign(p), |p| signing.sign(&sha512_half(p)));
    assert!(m.len() <= 7_616 && ms.len() > 7_616, "{} {}", m.len(), ms.len());
    let run = |man: &[u8], master_pk: &[u8]| {
        let blob = envelope(man, master_pk, 10 * (100 + 10 * man.len() as u64));
        let state = envelope_state(master_pk);
        validate_transaction_with_state(&blob, &|k: &[u8; 32]| state.get(k).cloned()).0
    };
    let keys = |r: ValidationResult| assert_eq!(text(&r), "temMALFORMED: the manifest's keys are not accepted under these rules");
    let bound = |r: ValidationResult| {
        assert_eq!(text(&r), "temMALFORMED: the manifest is over the bound of a manifest from a peer under these rules")
    };

    // AlphaNet's rules: both envelopes pass, as xrpld applied the lab's SHRINCS and SLH-DSA SetManifests.
    assert_eq!(run(&m, &master.pk), ValidationResult::Valid, "SHRINCS master and signing key");
    assert_eq!(run(&ms, &s.pk), ValidationResult::Valid, "SLH-DSA master, SHRINCS signing key");

    // Each key waits for its own amendment.
    pq::force_quantum_sphincs(Some(false));
    keys(run(&ms, &s.pk));
    assert_eq!(run(&m, &master.pk), ValidationResult::Valid, "no SLH-DSA key in it");
    pq::force_quantum_shrincs(Some(false));
    keys(run(&m, &master.pk));
    pq::force_quantum_sphincs(Some(true));
    keys(run(&ms, &s.pk));
    pq::force_quantum_shrincs(Some(true));

    // Without QuantumUOV the bound is Quantum's 7,616 bytes, whatever the three say; without Quantum too, 358.
    pq::force_quantum_uov(Some(false));
    assert_eq!(run(&m, &master.pk), ValidationResult::Valid, "{} bytes fit in 7,616", m.len());
    bound(run(&ms, &s.pk));
    pq::force_quantum(Some(false));
    bound(run(&m, &master.pk));
    alphanet();
}
