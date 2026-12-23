//! Branch `pq/algorithms`: UOV (OV-Ip with a compressed public key, amendment `QuantumUOV`) at every signature site of
//! the engine, by the rules of XRPLF's `xrplf/alphanet-uov-falcon` @8b755aec22 ("AUF", the post-quantum code the
//! AlphaNet test network runs), under the engine's AlphaNet profile (`pq::Profile::AlphaNet`).
//!   cargo test -p xrpl-node --features pq --test pq_uov -- --nocapture
//! Real data (`tests/vectors/pq_uov_2026-12-08.json`): xrpld's own three UOV vectors (from its source); the
//! transactions an xrpld of AUF applied or refused in the lab's referee run on AlphaNet's numbers (UOV `PQKeySet`s,
//! payments, a multi-signature, a `Batch` and `SetManifest` envelopes signed by `F1` references, with the
//! `PQPublicKey` entries xrpld reported); and the UOV proposals and validations the engine received from a private
//! network of AUF xrpld validators whose signing keys are UOV (`privnet`).
//! Made here: keys and signatures from the crate `halcyon-xrpl-uov` (a port of pqov `fac2ec1`, the code xrpld builds),
//! over exactly what xrpld signs.
#![cfg(feature = "pq")]

use std::collections::HashMap;
use std::sync::Mutex;

use ml_dsa::{ExpandedSigningKey, MlDsa44, B32};
use serde_json::{json, Value};
use sha2::{Digest, Sha256, Sha512};
use xrpl_core::crypto::{ed25519, secp256k1, signing::sha512_half};
use xrpl_node::consensus::sig_verify::{
    proposal_signing_hash, split_validation_blob, verify_proposal, verify_validation_blob, SigOutcome, PROPOSAL_SIG,
    VALIDATION_SIG,
};
use xrpl_node::consensus_record::parse_validation;
use xrpl_node::mempool::pq_tx::{BEFORE_QUANTUM, F2_SIGNS_NOTHING, HELD_NO_UOV_KEY};
use xrpl_node::mempool::validate::{transaction_hash, validate_transaction_with_state, ValidationResult};
use xrpl_node::own_validated::Tally;
use xrpl_node::pq::{self, Profile};
use xrpl_node::unl_verify::{verify_manifest, verify_set_manifest_manifest, verify_vl_at};

/// The switches are process-wide and the tests run on several threads: one at a time.
static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    reset();
    g
}

/// QuantumUOV, Quantum and QuantumFalcon: `Some(b)` forces, `None` follows the ledger again.
fn rules(uov: Option<bool>, quantum: Option<bool>, falcon: Option<bool>) {
    pq::force_quantum_uov(uov);
    pq::force_quantum(quantum);
    pq::force_quantum_falcon(falcon);
}

fn profile(p: Profile) {
    pq::force_profile(Some(p));
}

fn reset() {
    // The Amendments object a test recorded (`amendment_guard::observe`) would outlive it.
    xrpl_node::amendment_guard::forget();
    rules(None, None, None);
    pq::force_profile(None);
    pq::force_on_chain_manifests(None);
    pq::set_network_id(0);
    pq::set_validator_references(Vec::<Vec<u8>>::new());
}

fn vectors() -> Value {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/pq_uov_2026-12-08.json");
    serde_json::from_str(&std::fs::read_to_string(p).expect("vectors")).expect("json")
}

fn hx(v: &Value) -> Vec<u8> {
    hex::decode(v.as_str().expect("a hex string")).expect("hex")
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

/// A UOV key from a 32-byte seed (`seed` repeated), with its key form, as xrpld's `validation_create` gives one.
struct Uov {
    secret: xrpl_uov::SecretKey,
    form: Vec<u8>,
}

fn uov(seed: u8) -> Uov {
    let (pk, secret) = xrpl_uov::keypair(&[seed; 32]);
    let form = xrpl_uov::key_form(&pk).expect("a 46,591-byte key");
    assert!(pq::is_uov_key_form(&form));
    Uov { secret, form }
}

impl Uov {
    /// pqov's `ov_sign` over `msg`. xrpld draws the 16-byte salt from OpenSSL; here it is the first 16 bytes of
    /// SHA-512 of the message, so each message gets its own and the fixtures are reproducible.
    fn sign(&self, msg: &[u8]) -> Vec<u8> {
        let h = Sha512::digest([b"uov salt ".as_slice(), msg].concat());
        let salt: [u8; 16] = h[..16].try_into().unwrap();
        let s = self.secret.sign_with_salt(msg, &salt).expect("sign");
        assert_eq!(s.len(), pq::UOV_SIGNATURE_LEN);
        s
    }
    /// Its validator reference: `F2 ‖ SHA-512Half(key form)`, computed here apart from the engine.
    fn reference(&self) -> Vec<u8> {
        [&[0xF2][..], &sha512_half(&self.form)].concat()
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

/// A key of any algorithm a manifest may carry, signing as xrpld signs with it: secp256k1 over SHA-512Half of the
/// message, every other algorithm over the message itself.
enum Key {
    Uov(Uov),
    Secp(Vec<u8>, Vec<u8>),
    Ed(Vec<u8>, Vec<u8>),
    Ml(Mldsa),
    Falcon(xrpl_falcon::Keypair, Vec<u8>),
}

impl Key {
    /// The key as a manifest carries it (a UOV key as its key form).
    fn pk(&self) -> &[u8] {
        match self {
            Key::Uov(k) => &k.form,
            Key::Secp(_, pk) | Key::Ed(_, pk) | Key::Falcon(_, pk) => pk,
            Key::Ml(k) => &k.pk,
        }
    }
    /// The name a list or a SetManifest gives it (a UOV key by its reference).
    fn name(&self) -> Vec<u8> {
        match self {
            Key::Uov(k) => k.reference(),
            _ => self.pk().to_vec(),
        }
    }
    fn sign(&self, msg: &[u8]) -> Vec<u8> {
        match self {
            Key::Uov(k) => k.sign(msg),
            Key::Secp(sk, _) => secp256k1::sign(sk, &sha512_half(msg)).unwrap(),
            Key::Ed(sk, _) => ed25519::sign(sk, msg).unwrap(),
            Key::Ml(k) => k.sk.sign_deterministic(msg, &[]).unwrap().encode().to_vec(),
            Key::Falcon(pair, _) => {
                let h = Sha512::digest([b"falcon ".as_slice(), msg].concat());
                xrpl_falcon::sign(&*pair.0, msg, &h[..40].try_into().unwrap(), &[7; 48]).unwrap().to_vec()
            }
        }
    }
    fn algo(&self) -> &'static str {
        match self {
            Key::Uov(_) => "UOV",
            Key::Secp(..) => "secp256k1",
            Key::Ed(..) => "Ed25519",
            Key::Ml(_) => "ML-DSA-44",
            Key::Falcon(..) => "Falcon-512",
        }
    }
}

fn secp(seed: u8) -> Key {
    let (sk, pk) = secp256k1::derive_keypair(&[seed; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    Key::Secp(sk, pk)
}

fn ed(seed: u8) -> Key {
    let (sk, pk) = ed25519::derive_keypair(&[seed; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    Key::Ed(sk, pk)
}

fn falcon(seed: u8) -> Key {
    let pair = xrpl_falcon::keypair_from_xrpl_seed(&[seed; 16]).unwrap();
    let pk = pair.1.to_vec();
    Key::Falcon(pair, pk)
}

const SEQ: u32 = 100_000_000;
const HASH: [u8; 32] = [0x42; 32];

/// A full validation, signed over its 'VAL\0' ‖ fields preimage by `sign`. The signature is the last field.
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

/// What xrpld signs for a UOV validation: the validation keeps the 33-byte reference in `sfSigningPubKey`, and the
/// key signs the 32-byte SHA-512Half of the preimage, as the message (STValidation.cpp:133-140).
fn uov_val(k: &Uov, seq: u32, hash: [u8; 32]) -> Vec<u8> {
    val_blob(&k.reference(), seq, hash, |pre| k.sign(&sha512_half(pre)))
}

/// A manifest: master `master` binding ephemeral `signing` (each as a manifest carries it), no Domain.
fn key_manifest(seq: u32, master: &Key, signing: &Key) -> Vec<u8> {
    let mut f = vec![0x24];
    f.extend_from_slice(&seq.to_be_bytes());
    f.push(0x71);
    f.extend(vl(master.pk().len()));
    f.extend_from_slice(master.pk());
    f.push(0x73);
    f.extend(vl(signing.pk().len()));
    f.extend_from_slice(signing.pk());
    let mut pre = b"MAN\0".to_vec();
    pre.extend_from_slice(&f);
    let (es, ms) = (signing.sign(&pre), master.sign(&pre));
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

/// The live gate, copied from bin/live_viewer.rs: only `Valid` reaches the tally.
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

/// Where `needle` starts in `hay`.
fn at(hay: &[u8], needle: &[u8]) -> usize {
    hay.windows(needle.len()).position(|w| w == needle).expect("present")
}

const PREV: [u8; 32] = [0x11; 32];
const SET: [u8; 32] = [0x22; 32];

fn prop(key: &[u8], sig: &[u8], seq: u32) -> SigOutcome {
    verify_proposal(key, sig, seq, 800_000_000, &PREV, &SET)
}

fn prop_sig(k: &Uov, seq: u32) -> Vec<u8> {
    k.sign(&proposal_signing_hash(seq, 800_000_000, &PREV, &SET))
}

// ---- the byte rules, the profiles and the amendment --------------------------------------------------------

#[test]
fn uov_byte_rules_profiles_and_the_amendment() {
    let _g = serial();
    let k = uov(1);
    assert_eq!((k.form.len(), k.form[0], k.form[1]), (46_593, 0xF0, 0x01));
    assert_eq!(pq::QUANTUM_UOV_ID, sha512_half(b"QuantumUOV"));
    assert_eq!(hex::encode_upper(pq::QUANTUM_UOV_ID), "B397C96A6B1C48824278F0D850D0A8C28CFDCFB0C6CB1225E29B2853674D542C");
    // The VL prefixes: a key form F1 85 40, a reference 21, a signature 87.
    assert_eq!((vl(46_593), vl(33), vl(135)), (vec![0xF1, 0x85, 0x40], vec![0x21], vec![0x87]));
    let blob = uov_val(&k, SEQ, HASH);
    let key_field = [&[0x73, 0x21][..], &k.reference()].concat();
    assert_eq!(at(&blob, &key_field), 1 + 4 + 1 + 4 + 1 + 4 + 1 + 32);
    let s = split_validation_blob(&blob).expect("splits");
    assert_eq!((s.signing_pub_key.clone(), s.signature.len()), (k.reference(), 135));
    assert_eq!(&blob[blob.len() - 137..blob.len() - 135], &[0x76, 0x87]);
    assert_eq!(pq::validator_reference(&k.form).map(|r| r.to_vec()), Some(k.reference()));

    // The profile: forced, else the environment (unset here), else AlphaNet's network ID, else Quantum.
    pq::force_profile(None);
    assert_eq!(pq::profile(), Profile::Quantum, "no network ID");
    pq::set_network_id(24_199);
    assert_eq!(pq::profile(), Profile::Quantum, "a private network says nothing about its build");
    pq::set_network_id(24_100);
    assert_eq!((pq::profile(), pq::numbers()), (Profile::AlphaNet, &pq::ALPHANET_NUMBERS), "AlphaNet's network ID");
    profile(Profile::Quantum);
    assert_eq!((pq::profile(), pq::numbers()), (Profile::Quantum, &pq::QUANTUM_NUMBERS), "forced");
    pq::set_network_id(24_199);
    profile(Profile::AlphaNet);
    assert_eq!(pq::profile(), Profile::AlphaNet, "forced, as the listener's --profile and XRPL_PQ_PROFILE do");
    pq::set_network_id(0);

    // The three amendments are independent: none enables another's keys.
    let m = mldsa(1);
    let mblob = val_blob(&m.pk, SEQ, HASH, |pre| Key::Ml(mldsa(1)).sign(&sha512_half(pre)));
    assert_eq!(pq::set_validator_references([&k.form]), 1);
    rules(Some(false), Some(true), Some(true));
    assert_eq!(verify_validation_blob(&blob), SigOutcome::Unsupported, "Quantum and QuantumFalcon without QuantumUOV");
    assert_eq!(verify_validation_blob(&mblob), SigOutcome::Valid);
    rules(Some(true), Some(false), Some(false));
    assert_eq!(verify_validation_blob(&blob), SigOutcome::Valid);
    assert_eq!(verify_validation_blob(&mblob), SigOutcome::Unsupported, "QuantumUOV alone");

    // Not forced: the Amendments object the native shadow read last decides, as xrpld's validated rules.
    rules(None, None, None);
    let observe = |seq: u32, ids: &[[u8; 32]]| {
        let sle = json!({"Amendments": ids.iter().map(hex::encode_upper).collect::<Vec<_>>()}).to_string();
        xrpl_node::amendment_guard::observe(seq, Some(sle.as_bytes()));
    };
    observe(1, &[pq::QUANTUM_UOV_ID]);
    assert!(pq::quantum_uov_enabled() && !pq::quantum_enabled() && !pq::quantum_falcon_enabled());
    assert_eq!((verify_validation_blob(&blob), verify_validation_blob(&mblob)), (SigOutcome::Valid, SigOutcome::Unsupported));
    observe(2, &[]);
    assert_eq!(verify_validation_blob(&blob), SigOutcome::Unsupported);
    observe(3, &[pq::QUANTUM_ID, pq::QUANTUM_FALCON_ID]);
    assert_eq!((verify_validation_blob(&blob), verify_validation_blob(&mblob)), (SigOutcome::Unsupported, SigOutcome::Valid));
    observe(4, &[pq::QUANTUM_ID, pq::QUANTUM_FALCON_ID, pq::QUANTUM_UOV_ID]);
    assert_eq!((verify_validation_blob(&blob), verify_validation_blob(&mblob)), (SigOutcome::Valid, SigOutcome::Valid));
    // Under xrplf/quantum's rules an F2 reference names an ML-DSA-44 key, so a UOV key form never resolves.
    profile(Profile::Quantum);
    assert_eq!(verify_validation_blob(&blob), SigOutcome::Unsupported, "the quantum profile");
    observe(5, &[]);
    println!("UOV: 46,593-byte key forms (F0 01, VL F1 85 40), 33-byte F2 references (VL 21), 135-byte signatures (VL 87); QuantumUOV B397C96A…542C, independent of Quantum and QuantumFalcon, read from the ledger's Amendments object; the profile: forced, else XRPL_PQ_PROFILE, else network 24100 = AlphaNet, else Quantum");
}

/// xrpld's own three UOV vectors (AUF `src/tests/libxrpl/protocol/UOV.cpp:53-96`): the key form of each seed, its key
/// id, its account and validator references, and xrpld's signature over a message, checked by the engine's functions.
#[test]
fn xrpld_uov_vectors() {
    let _g = serial();
    let v = vectors();
    let vs = v["xrpld_vectors"]["vectors"].as_array().unwrap();
    assert_eq!(vs.len(), 3);
    let forms: Vec<Vec<u8>> = vs.iter().map(|x| xrpl_uov::key_form(&xrpl_uov::public_key(&hx(&x["seed"])).unwrap()).unwrap()).collect();
    for (x, form) in vs.iter().zip(&forms) {
        assert_eq!(hex::encode_upper(Sha256::digest(form)), x["keyFormSha256"].as_str().unwrap());
        let id = pq::uov_key_id(form);
        assert_eq!(hex::encode_upper(id), x["keyID"].as_str().unwrap());
        assert_eq!(hex::encode_upper([&[0xF1][..], &id].concat()), x["accountReference"].as_str().unwrap());
        assert!(pq::is_account_reference(&hx(&x["accountReference"])));
        assert_eq!(hex::encode_upper(sha512_half(form)), x["keyHash"].as_str().unwrap());
        let r = pq::validator_reference(form).unwrap();
        assert_eq!(hex::encode_upper(r), x["validatorReference"].as_str().unwrap());
        assert_eq!(pq::manifest_key_name(form), r.to_vec());
        let (msg, sig) = (hx(&x["message"]), hx(&x["signature"]));
        assert_eq!((msg.len(), sig.len()), (32, 135));
        assert!(pq::uov_verify(form, &msg, &sig), "xrpld's signature verifies");
        for a in [0, 60, 118, 119, 134] {
            assert!(!pq::uov_verify(form, &msg, &flip(&sig, a)), "signature byte {a} flipped (119.. is the salt)");
        }
        assert!(!pq::uov_verify(form, &flip(&msg, 5), &sig), "another message");
        assert!(!pq::uov_verify(&form[2..], &msg, &sig), "the raw key is no key form");
    }
    // Each signature is its own key's.
    assert!(!pq::uov_verify(&forms[1], &hx(&vs[0]["message"]), &hx(&vs[0]["signature"])));
    println!("xrpld's 3 UOV vectors: key form SHA-256, key id, F1, key hash, F2 and xrpld's signatures as its source gives them; flipped bytes refused");
}

// ---- proposals and validations: the 32-byte digest is the UOV message --------------------------------------

#[test]
fn uov_proposals_sign_the_digest() {
    let _g = serial();
    profile(Profile::AlphaNet);
    let (k, other) = (uov(2), uov(3));
    let (r, sig) = (k.reference(), prop_sig(&k, 7));
    assert_eq!(pq::set_validator_references([&k.form, &other.form]), 2);
    rules(Some(true), Some(false), Some(false));
    assert_eq!(prop(&r, &sig, 7), SigOutcome::Valid);
    assert_eq!(prop(&r, &sig, 8), SigOutcome::Invalid, "another sequence");
    assert_eq!(prop(&r, &flip(&sig, 60), 7), SigOutcome::Invalid, "a flipped signature byte");
    assert_eq!(prop(&r, &flip(&sig, 130), 7), SigOutcome::Invalid, "a flipped salt byte");
    assert_eq!(prop(&r, &sig[..134], 7), SigOutcome::Invalid, "134 bytes: malformed, charged (PeerImp.cpp:118-135)");
    assert_eq!(prop(&r, &[sig.clone(), vec![0]].concat(), 7), SigOutcome::Invalid, "136 bytes");
    assert_eq!(prop(&other.reference(), &sig, 7), SigOutcome::Invalid, "another validator's reference");
    // The 76-byte preimage signed instead of its digest is not what xrpld checks.
    let mut pre = vec![0x50, 0x52, 0x50, 0x00];
    pre.extend_from_slice(&7u32.to_be_bytes());
    pre.extend_from_slice(&800_000_000u32.to_be_bytes());
    pre.extend_from_slice(&PREV);
    pre.extend_from_slice(&SET);
    assert_eq!(sha512_half(&pre), proposal_signing_hash(7, 800_000_000, &PREV, &SET));
    assert_eq!(prop(&r, &k.sign(&pre), 7), SigOutcome::Invalid);
    // The key form written in full is no key (publicKeyType refuses it, PublicKey.cpp:270-296): malformed.
    assert_eq!(prop(&k.form, &sig, 7), SigOutcome::Invalid);
    // A reference no manifest we hold names: dropped without a charge, never a forgery; a malformed signature is
    // still malformed (checked first, PeerImp.cpp:1973-1980).
    let (before_fail, before_unsup) = (PROPOSAL_SIG.snapshot().1, PROPOSAL_SIG.snapshot().2);
    assert_eq!(prop(&flip(&r, 5), &sig, 7), SigOutcome::Unsupported, "a flipped reference byte");
    pq::set_validator_references([&other.form]);
    assert_eq!(prop(&r, &sig, 7), SigOutcome::Unsupported, "its manifest left out");
    assert_eq!(prop(&r, &flip(&sig, 60), 7), SigOutcome::Unsupported, "a forged one too: never read");
    assert!(PROPOSAL_SIG.snapshot().2 >= before_unsup + 3 && PROPOSAL_SIG.snapshot().1 >= before_fail);
    assert_eq!(prop(&r, &sig[..134], 7), SigOutcome::Invalid, "malformed before resolving");
    pq::set_validator_references([&k.form, &other.form]);
    // Before QuantumUOV xrpld calls it malformed without reading it (PeerImp.cpp:118-135, 1973-1980): not counted, not
    // a forgery; a forged or cut one gets the same answer.
    rules(Some(false), Some(true), Some(true));
    for s in [&sig[..], &flip(&sig, 60)[..], &sig[..134]] {
        assert_eq!(prop(&r, s, 7), SigOutcome::Unsupported);
    }
    // Under xrplf/quantum's rules the reference names an ML-DSA-44 key, so this one names none.
    rules(Some(true), Some(true), Some(true));
    profile(Profile::Quantum);
    assert_eq!(prop(&r, &sig, 7), SigOutcome::Unsupported);
    println!("UOV proposals: by F2 reference, over the 32-byte signing hash, Valid; another sequence, flipped signature or salt bytes, 134 or 136 bytes, another validator's reference, the preimage, the key form in full: Invalid; unresolved or before QuantumUOV: Unsupported");
}

#[test]
fn uov_validations_sign_the_digest_and_count() {
    let _g = serial();
    profile(Profile::AlphaNet);
    // Two validators: an Ed25519 master with a UOV signing key, and a UOV master (named by its reference, the
    // validator's identity on AlphaNet) with a UOV signing key. Their manifests are the manifests we hold.
    let (ma, ka) = (ed(10), Key::Uov(uov(4)));
    let (mb, kb) = (Key::Uov(uov(5)), Key::Uov(uov(6)));
    rules(Some(true), Some(false), Some(false));
    let held: Vec<Vec<u8>> = [(&ma, &ka), (&mb, &kb)]
        .iter()
        .map(|(m, s)| verify_manifest(&key_manifest(1, m, s)).expect("verifies with QuantumUOV").signing_key.unwrap())
        .collect();
    assert_eq!(held, vec![ka.pk().to_vec(), kb.pk().to_vec()], "the signing keys are the key forms");
    assert_eq!(pq::set_validator_references(&held), 2);
    let (Key::Uov(a), Key::Uov(b)) = (&ka, &kb) else { unreachable!() };
    let (va, vb) = (uov_val(a, SEQ, HASH), uov_val(b, SEQ, HASH));
    let unl = [(hex::encode(ma.name()), Some(hex::encode(ka.pk()))), (hex::encode(mb.name()), Some(hex::encode(kb.pk())))];
    assert_eq!(unl[1].0.len(), 66, "a UOV master is listed by its 33-byte reference");
    let mut t = Tally::default();
    t.set_unl(&unl);
    assert_eq!((gate(&mut t, &va), gate(&mut t, &vb)), (SigOutcome::Valid, SigOutcome::Valid));
    assert_eq!(t.count(SEQ, &HASH), 2, "both counted");
    assert_eq!(parse_validation(&va, 0).expect("parses").signing_key, a.form, "the reference resolves to the key form");
    // The preimage signed instead of its digest; one byte of the signature, of the ledger hash: Invalid.
    assert_eq!(verify_validation_blob(&val_blob(&a.reference(), SEQ, HASH, |pre| a.sign(pre))), SigOutcome::Invalid);
    for x in [va.len() - 70, at(&va, &HASH) + 5] {
        assert_eq!(verify_validation_blob(&flip(&va, x)), SigOutcome::Invalid, "flipped byte {x}");
    }
    // One byte of the reference: it names no manifest we hold, so dropped without a charge (PeerImp.cpp:2624-2631);
    // the same for a validator whose manifest we lack. Never counted, never a failure.
    let fail = VALIDATION_SIG.snapshot().1;
    let mut t2 = Tally::default();
    t2.set_unl(&unl);
    assert_eq!(gate(&mut t2, &flip(&va, at(&va, &a.reference()) + 5)), SigOutcome::Unsupported);
    pq::set_validator_references([&b.form]);
    assert_eq!(gate(&mut t2, &va), SigOutcome::Unsupported);
    assert!(parse_validation(&va, 0).is_none(), "no validation is built from an unresolved reference");
    assert_eq!((t2.count(SEQ, &HASH), VALIDATION_SIG.snapshot().1), (0, fail));
    pq::set_validator_references(&held);
    // Before QuantumUOV: dropped unverified and charged (PeerImp.cpp:2616-2622): Unsupported, never counted.
    rules(Some(false), Some(true), Some(true));
    let mut t3 = Tally::default();
    t3.set_unl(&unl);
    assert_eq!((gate(&mut t3, &va), gate(&mut t3, &vb)), (SigOutcome::Unsupported, SigOutcome::Unsupported));
    assert_eq!(verify_validation_blob(&flip(&va, va.len() - 70)), SigOutcome::Unsupported);
    assert_eq!(t3.count(SEQ, &HASH), 0);
    // The key form written in full as sfSigningPubKey: "Invalid public key in validation" (STValidation.h:274-278).
    rules(Some(true), Some(true), Some(true));
    assert_eq!(verify_validation_blob(&val_blob(&a.form, SEQ, HASH, |pre| a.sign(&sha512_half(pre)))), SigOutcome::Invalid);
    println!("UOV validations: by F2 reference, Valid and counted for an Ed25519 and a UOV master; the preimage, flipped signature or ledger-hash bytes Invalid; a flipped reference byte or a manifest we lack Unsupported and uncounted; before QuantumUOV Unsupported");
}

/// The 35-validator UNL of `pq_verify.rs`, with validators switching their signing keys to UOV. Before QuantumUOV
/// xrpld drops their validations (PeerImp.cpp:2616-2622), so the Ed25519 masters stay listed and their UOV
/// validations do not count: the quorum stays 28 of 35.
#[test]
fn switched_validators_count_again() {
    let _g = serial();
    profile(Profile::AlphaNet);
    let masters: Vec<Vec<u8>> = (0..35).map(|i| ed25519::derive_keypair(&[i as u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap().1).collect();
    let secp_keys: Vec<(Vec<u8>, Vec<u8>)> = (0..35).map(|i| secp256k1::derive_keypair(&[100 + i as u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap()).collect();
    let uk: Vec<Uov> = (0..35).map(|i| uov(150 + i as u8)).collect();
    let secp_vals: Vec<Vec<u8>> =
        secp_keys.iter().map(|(sk, pk)| val_blob(pk, SEQ, HASH, |m| secp256k1::sign(sk, &sha512_half(m)).unwrap())).collect();
    let u_vals: Vec<Vec<u8>> = uk.iter().map(|k| uov_val(k, SEQ, HASH)).collect();
    pq::set_validator_references(uk.iter().map(|k| &k.form));
    let run = |k: usize| -> (usize, usize, bool) {
        let mut t = Tally::default();
        let entries: Vec<(String, Option<String>)> = (0..35)
            .map(|i| (hex::encode(&masters[i]), Some(hex::encode(if i < k { &uk[i].form } else { &secp_keys[i].1 }))))
            .collect();
        t.set_unl(&entries);
        for i in 0..35 {
            gate(&mut t, if i < k { &u_vals[i] } else { &secp_vals[i] });
        }
        (t.count(SEQ, &HASH), t.quorum(), t.newest_quorum() == Some((SEQ, HASH)))
    };
    println!("switched to UOV | QuantumUOV on: counted, validated? | off: counted, validated?");
    for k in [0, 1, 7, 8, 20, 35] {
        rules(Some(true), Some(false), Some(false));
        let on = run(k);
        rules(Some(false), Some(false), Some(false));
        let off = run(k);
        println!("{k:>15} | {:>2} {:<3} | {:>2} {}", on.0, if on.2 { "yes" } else { "NO" }, off.0, if off.2 { "yes" } else { "NO" });
        assert_eq!(on, (35, 28, true), "QuantumUOV on, k={k}");
        assert_eq!(off, (35 - k, 28, k <= 7), "QuantumUOV off, k={k}");
    }
}

// ---- manifests and validator lists: the raw data is the UOV message ----------------------------------------

/// Every pairing with a UOV key on either side, by xrpld's `manifestKeysEnabled` (AUF `Manifest.cpp:212-237`): a UOV
/// master signs only for a UOV signing key; a secp256k1, Ed25519, ML-DSA-44 or Falcon-512 master may sign for a UOV
/// signing key. Each key needs its amendment: UOV QuantumUOV, ML-DSA-44 Quantum, Falcon-512 QuantumFalcon.
#[test]
fn uov_manifests_with_every_key_pair() {
    let _g = serial();
    profile(Profile::AlphaNet);
    let pairs: Vec<(Key, Key)> = vec![
        (Key::Uov(uov(20)), Key::Uov(uov(21))),
        (secp(22), Key::Uov(uov(23))),
        (ed(24), Key::Uov(uov(25))),
        (Key::Ml(mldsa(26)), Key::Uov(uov(27))),
        (falcon(28), Key::Uov(uov(29))),
        (Key::Uov(uov(30)), secp(31)),
        (Key::Uov(uov(32)), ed(33)),
        (Key::Uov(uov(34)), Key::Ml(mldsa(35))),
        (Key::Uov(uov(36)), falcon(37)),
        (ed(38), secp(39)), // a control with no post-quantum key
    ];
    let has = |p: &(Key, Key), a: &str| p.0.algo() == a || p.1.algo() == a;
    for p in &pairs {
        let m = key_manifest(1, &p.0, &p.1);
        let what = format!("{} master, {} signing key ({} bytes)", p.0.algo(), p.1.algo(), m.len());
        // The sizes of the spec (rippled-uov-spec F4, the SDK's uov-2026-12-08.md): UOV + UOV 93,474; Ed25519 + UOV
        // 46,841; secp256k1 + UOV 46,847-46,849; Falcon + UOV 48,309.
        match (p.0.algo(), p.1.algo()) {
            ("UOV", "UOV") => assert_eq!(m.len(), 93_474),
            ("Ed25519", "UOV") => assert_eq!(m.len(), 46_841),
            ("secp256k1", "UOV") => assert!((46_847..=46_849).contains(&m.len()), "{what}"),
            ("Falcon-512", "UOV") => assert_eq!(m.len(), 48_309),
            _ => {}
        }
        let uov_master_alone = p.0.algo() == "UOV" && p.1.algo() != "UOV";
        for (u, q, f) in [(true, true, true), (true, false, false), (false, true, true), (true, true, false), (true, false, true), (false, false, false)] {
            rules(Some(u), Some(q), Some(f));
            let want = !uov_master_alone
                && (u || !has(p, "UOV"))
                && (q || !has(p, "ML-DSA-44"))
                && (f || !has(p, "Falcon-512"));
            let got = verify_manifest(&m);
            assert_eq!(got.is_ok(), want, "{what}, QuantumUOV {u}, Quantum {q}, QuantumFalcon {f}: {:?}", got.as_ref().err());
            if let Ok(v) = got {
                assert_eq!((v.master_key.as_slice(), v.signing_key.as_deref(), v.sequence), (p.0.pk(), Some(p.1.pk()), 1));
            }
        }
        rules(Some(true), Some(true), Some(true));
        if uov_master_alone {
            assert!(verify_manifest(&m).err().unwrap_or_default().contains("a UOV master key signs only for a UOV signing key"), "{what}");
        } else {
            // One byte of the master signature (the last field), or of the ephemeral signature: refused.
            assert!(verify_manifest(&flip(&m, m.len() - 20)).is_err(), "{what}: master signature");
            let eph_at = at(&m, p.1.pk()) + p.1.pk().len() + 3 + 10;
            assert!(verify_manifest(&flip(&m, eph_at)).is_err(), "{what}: ephemeral signature");
        }
        // A SetManifest's manifest is checked with every compiled algorithm and no amendment (checkManifestAuthority,
        // apply.cpp:102-114): on AlphaNet's rules UOV and Falcon-512 are compiled, so every pairing verifies there
        // (the key-pair rule is preflight's, temMALFORMED, which the mempool does not run).
        rules(Some(false), Some(false), Some(false));
        assert!(verify_set_manifest_manifest(&m).is_ok(), "{what}: SetManifest, AlphaNet");
        assert!(verify_set_manifest_manifest(&flip(&m, m.len() - 20)).is_err(), "{what}: SetManifest, forged");
        // xrplf/quantum compiles neither: refused there, and so is any UOV manifest by its lists.
        profile(Profile::Quantum);
        let compiled_in_quantum = !has(p, "UOV") && !has(p, "Falcon-512");
        assert_eq!(verify_set_manifest_manifest(&m).is_ok(), compiled_in_quantum, "{what}: SetManifest, quantum profile");
        rules(Some(true), Some(true), Some(true));
        assert_eq!(verify_manifest(&m).is_ok(), !has(p, "UOV"), "{what}: quantum profile");
        profile(Profile::AlphaNet);
        println!("manifest: {what}: {}", if uov_master_alone { "never (a UOV master needs a UOV signing key)" } else { "verifies with its amendments, refused without" });
    }
}

/// A list whose publisher signs with UOV (a UOV master named by its reference, a UOV signing key), and UOV validators
/// in a list under a classic publisher, before and after the amendments. Correction (a) shows here too: an ML-DSA-44
/// master is left out before Quantum.
#[test]
fn uov_in_validator_lists() {
    let _g = serial();
    profile(Profile::AlphaNet);
    let classic_validator = (ed(40), secp(41));
    let one = vec![json!({"validation_public_key": hex::encode_upper(classic_validator.0.pk()), "manifest": b64(&key_manifest(1, &classic_validator.0, &classic_validator.1))})];
    let blob = serde_json::to_vec(&json!({"sequence": 3, "expiration": 900_000_000u64, "validators": one})).unwrap();
    let body_of = |name: &[u8], master: &Key, signing: &Key, blob: &[u8]| {
        json!({
            "public_key": hex::encode_upper(name),
            "manifest": b64(&key_manifest(1, master, signing)),
            "blob": b64(blob),
            "signature": hex::encode_upper(signing.sign(blob)),
        })
    };

    // A UOV publisher: its list names it by its 33-byte reference (manifestKey, Manifest.cpp:71-86).
    let (pm, ps) = (Key::Uov(uov(42)), Key::Uov(uov(43)));
    let body = body_of(&pm.name(), &pm, &ps, &blob);
    let pin = hex::encode_upper(pm.name());
    assert_eq!(pin.len(), 66);
    rules(Some(true), Some(false), Some(false));
    let ok = verify_vl_at(&body, Some(&pin), 800_000_000).expect("a UOV-signed list verifies with QuantumUOV");
    assert_eq!((ok.publisher.as_str(), ok.entries.len(), ok.manifests_rejected, ok.masters_waiting), (pin.as_str(), 1, 0, 0));
    let mut forged = body.clone();
    forged["blob"] = json!(b64(&flip(&blob, 30)));
    assert!(verify_vl_at(&forged, Some(&pin), 800_000_000).unwrap_err().contains("blob signature"));
    let mut forged = body.clone();
    forged["signature"] = json!(hex::encode_upper(&hex::decode(body["signature"].as_str().unwrap()).unwrap()[..134]));
    assert!(verify_vl_at(&forged, Some(&pin), 800_000_000).unwrap_err().contains("blob signature"), "134 bytes");
    // Named by its key form instead of its reference: not the publisher the manifest names.
    let by_form = body_of(pm.pk(), &pm, &ps, &blob);
    assert!(verify_vl_at(&by_form, None, 800_000_000).unwrap_err().contains("not the publisher key"));
    // Before QuantumUOV xrpld keeps it unapplied (ValidatorList.cpp:1168-1203); the engine refuses it until then.
    rules(Some(false), Some(true), Some(true));
    assert!(verify_vl_at(&body, Some(&pin), 800_000_000).unwrap_err().contains("vl publisher manifest"));
    rules(Some(true), Some(true), Some(true));
    profile(Profile::Quantum);
    assert!(verify_vl_at(&body, Some(&pin), 800_000_000).is_err(), "xrplf/quantum has no UOV");
    profile(Profile::AlphaNet);

    // A classic publisher listing: a UOV master (by its reference) and an Ed25519 master, both with UOV manifests;
    // an ML-DSA-44 master with a secp256k1 signing key; a classic validator.
    let v1 = (Key::Uov(uov(44)), Key::Uov(uov(45)));
    let v2 = (ed(46), Key::Uov(uov(47)));
    let v3 = (Key::Ml(mldsa(48)), secp(49));
    let v4 = (ed(50), secp(51));
    let listed: Vec<Value> = [&v1, &v2, &v3, &v4]
        .iter()
        .map(|(m, s)| json!({"validation_public_key": hex::encode_upper(m.name()), "manifest": b64(&key_manifest(1, m, s))}))
        .collect();
    let blob = serde_json::to_vec(&json!({"sequence": 4, "expiration": 900_000_000u64, "validators": listed})).unwrap();
    let (cm, cs) = (ed(52), secp(53));
    let classic = body_of(cm.pk(), &cm, &cs, &blob);
    let cpin = hex::encode_upper(cm.pk());
    let names = |entries: &[xrpl_node::unl_fetch::UnlEntry]| -> Vec<(String, bool)> {
        entries.iter().map(|e| (e.public_key.clone(), e.signing_key.is_some())).collect()
    };
    let n = |k: &Key| hex::encode_upper(k.name());
    // (QuantumUOV, Quantum) -> the entries (name, signing key given?), masters left out, manifests refused.
    let cases = [
        // Both on: all four listed; no list carries a UOV manifest (Manifest.h:307), so v1's and v2's are refused.
        ((true, true), vec![(n(&v1.0), false), (n(&v2.0), false), (n(&v3.0), true), (n(&v4.0), true)], 0, 2),
        // Before QuantumUOV the UOV master waits; v2's Ed25519 master stays, its UOV manifest refused.
        ((false, true), vec![(n(&v2.0), false), (n(&v3.0), true), (n(&v4.0), true)], 1, 1),
        // Before Quantum the ML-DSA-44 master waits too (correction (a), ValidatorList.cpp:82-110).
        ((true, false), vec![(n(&v1.0), false), (n(&v2.0), false), (n(&v4.0), true)], 1, 2),
        ((false, false), vec![(n(&v2.0), false), (n(&v4.0), true)], 2, 1),
    ];
    for ((u, q), want, waiting, rejected) in cases {
        rules(Some(u), Some(q), Some(false));
        let got = verify_vl_at(&classic, Some(&cpin), 800_000_000).expect("a classic list verifies");
        assert_eq!((names(&got.entries), got.masters_waiting, got.manifests_rejected), (want, waiting, rejected), "QuantumUOV {u}, Quantum {q}");
    }
    println!("validator lists: a UOV publisher (named by F2) verifies with QuantumUOV, forged or cut signatures refused, refused before QuantumUOV and on the quantum profile; listed UOV masters wait for QuantumUOV, ML-DSA-44 masters for Quantum; no list carries a UOV manifest");
}

// ---- transactions: the referee's run against xrpld (real) --------------------------------------------------

type State = HashMap<[u8; 32], Vec<u8>>;

fn judge(tx: &[u8], state: &State) -> ValidationResult {
    validate_transaction_with_state(tx, &|k: &[u8; 32]| state.get(k).cloned()).0
}

fn amount(drops: u64) -> [u8; 8] {
    (0x4000_0000_0000_0000u64 | drops).to_be_bytes()
}

/// A `PQPublicKey` entry on AlphaNet's numbers (0x0214), fields in canonical order: LedgerEntryType, Flags,
/// PreviousTxnLgrSeq, OwnerNode, PreviousTxnID, PQPublicKeyData (VL 245, `70 F5`), Owner, PQPublicKeyType (UInt8 247,
/// `00 10 F7`).
fn uov_entry(kind: u8, data: &[u8], owner: &[u8; 20], prev_txn: &[u8; 32], prev_seq: u32) -> Vec<u8> {
    let mut e = vec![0x11, 0x02, 0x14, 0x22, 0, 0, 0, 0, 0x25];
    e.extend_from_slice(&prev_seq.to_be_bytes());
    e.extend_from_slice(&[0x34, 0, 0, 0, 0, 0, 0, 0, 0, 0x55]);
    e.extend_from_slice(prev_txn);
    e.extend_from_slice(&[0x70, 0xF5]);
    e.extend(vl(data.len()));
    e.extend_from_slice(data);
    e.extend_from_slice(&[0x82, 0x14]);
    e.extend_from_slice(owner);
    e.extend_from_slice(&[0x00, 0x10, 0xF7, kind]);
    e
}

/// FeeSettings (0x0073) with XRPFees: BaseFeeDrops (Amount 22) and the reserves.
fn fee_settings(base: u64) -> Vec<u8> {
    let mut e = vec![0x11, 0x00, 0x73, 0x22, 0, 0, 0, 0];
    for (f, d) in [(0x16, base), (0x17, 1_000_000), (0x18, 200_000)] {
        e.extend_from_slice(&[0x60, f]);
        e.extend_from_slice(&amount(d));
    }
    e
}

/// An AccountRoot (0x0061) with 1,000 XRP for the account of a `SetManifest` envelope (its Account follows the empty
/// SigningPubKey and TxnSignature, `73 00 74 00 81 14`), so the account check xrpld runs at preclaim finds it.
fn envelope_account(state: &mut State, envelope: &[u8]) {
    let at = at(envelope, &[0x73, 0x00, 0x74, 0x00, 0x81, 0x14]) + 6;
    let account: [u8; 20] = envelope[at..at + 20].try_into().unwrap();
    let mut e = vec![0x11, 0x00, 0x61, 0x22, 0, 0, 0, 0, 0x24, 0, 0, 0, 0, 0x20, 0x13, 0, 0, 0, 0, 0x62];
    e.extend_from_slice(&amount(1_000_000_000));
    e.extend_from_slice(&[0x81, 0x14]);
    e.extend_from_slice(&account);
    state.insert(keylet(0x61, &account), e);
}

/// The UOV key form a `PQKeySet` 242 carries in `PQPublicKey` (VL 246, `70 F6`, 46,593 bytes: `F1 85 40`).
fn published_form(tx: &[u8]) -> Vec<u8> {
    let at = at(tx, &[0x70, 0xF6, 0xF1, 0x85, 0x40, 0xF0, 0x01]) + 5;
    tx[at..at + pq::UOV_KEY_FORM_LEN].to_vec()
}

/// Keylets, written out here apart from the engine's code: SHA-512Half(0x00 ‖ space ‖ id).
fn keylet(space: u8, id: &[u8]) -> [u8; 32] {
    sha512_half(&[&[0x00, space][..], id].concat())
}

/// The referee's three `PQPublicKey` entries, rebuilt as xrpld stores them on AlphaNet's numbers from the fields its
/// `ledger_entry` gave and the key form each `PQKeySet` carried; and each key's id → form.
fn referee_state(v: &Value) -> (State, HashMap<String, Vec<u8>>) {
    let r = &v["referee"];
    let mut state = State::new();
    let mut forms = HashMap::new();
    for (tx, id) in [
        ("pqkeyset_a", "715132F10565A46E725933CD0E0DF2A094C04FFE"),
        ("pqkeyset_b", "DCF2446C913E2B1DF3E930EAC35285BD33C4D31C"),
        ("pqkeyset_xrpld_wallet", "D7D1ADD34254BB80FC1DCC85D124936D8213B175"),
    ] {
        let form = published_form(&hx(&r["transactions"][tx]["tx_blob"]));
        assert_eq!(hex::encode_upper(pq::uov_key_id(&form)), id, "the key id is RIPEMD-160(SHA-256(key form))");
        let e = &r["entries"][id];
        assert_eq!(hex::encode_upper(Sha256::digest(&form[2..])), e["data_sha256"].as_str().unwrap(), "xrpld's entry holds this key");
        assert_eq!(e["PQPublicKeyType"].as_u64(), Some(1));
        let kid: [u8; 20] = hex::decode(id).unwrap().try_into().unwrap();
        // The keylet: space '8' (0x38) on AlphaNet's numbers, as xrpld reported the entry's index.
        assert_eq!(hex::encode_upper(keylet(0x38, &kid)), e["index"].as_str().unwrap());
        assert_eq!(pq::pq_public_key_keylet(&kid), keylet(0x38, &kid));
        let owner: [u8; 20] = hx(&e["owner_id"]).try_into().unwrap();
        let prev: [u8; 32] = hx(&e["PreviousTxnID"]).try_into().unwrap();
        state.insert(keylet(0x38, &kid), uov_entry(1, &form[2..], &owner, &prev, e["PreviousTxnLgrSeq"].as_u64().unwrap() as u32));
        forms.insert(id.to_string(), form);
    }
    (state, forms)
}

#[test]
fn referee_uov_transactions_from_xrpld() {
    let _g = serial();
    let v = vectors();
    let r = &v["referee"];
    let tx = |name: &str| hx(&r["transactions"][name]["tx_blob"]);
    for (name, t) in r["transactions"].as_object().unwrap() {
        assert_eq!(hex::encode_upper(transaction_hash(&hx(&t["tx_blob"])).0), t["hash"].as_str().unwrap(), "{name}");
    }
    profile(Profile::AlphaNet);
    pq::set_network_id(24_100);
    let (state, forms) = referee_state(&v);
    let none = State::new();
    let valid = ValidationResult::Valid;
    let held = ValidationResult::Held(HELD_NO_UOV_KEY.into());
    let bad_sig = ValidationResult::Invalid("signature verification failed".into());
    let gated = ValidationResult::Invalid(pq::BEFORE_QUANTUM_UOV.into());
    // As in the referee's run: every post-quantum amendment on.
    rules(Some(true), Some(true), Some(true));
    pq::force_on_chain_manifests(Some(true));

    // PQKeySet 242, proof (a): signed by its own reference, verified with the key it carries; no entry needed.
    let a = tx("pqkeyset_a");
    let (res, _, f) = validate_transaction_with_state(&a, &|k: &[u8; 32]| none.get(k).cloned());
    assert_eq!((res, f.expect("fields").fee), (valid.clone(), 46_603), "10 drops + 1 per byte of the key form");
    let sig_at = at(&a, &[0x74, 0x87]) + 2;
    assert_eq!(judge(&flip(&a, sig_at + 60), &none), bad_sig);
    // Proof (b): the account's secp256k1 key signs, and the published key signs SMT\0 ‖ fields ‖ Account (135 bytes).
    let b = tx("pqkeyset_b");
    assert_eq!(judge(&b, &none), valid);
    let pks_at = at(&b, &[0x70, 0xF7, 0x87]) + 3;
    assert_eq!(judge(&flip(&b, pks_at + 60), &none), ValidationResult::Invalid("PQKeySignature: Invalid signature.".into()));
    assert_eq!(judge(&tx("pqkeyset_xrpld_wallet"), &none), valid);

    // Payments signed by F1 references, resolved in the state.
    for name in ["payment_master", "payment_regular_key", "payment_multisigned", "payment_xrpld_sign", "batch"] {
        assert_eq!(judge(&tx(name), &state), valid, "{name}");
        assert_eq!(judge(&tx(name), &none), held, "{name}: no entry, held (terNO_PQ_KEY, -1 on AlphaNet's numbers)");
    }
    let pay = tx("payment_master");
    let sig_at = at(&pay, &[0x74, 0x87]) + 2;
    assert_eq!(judge(&flip(&pay, sig_at + 60), &state), bad_sig);
    // xrpld refused or held these (check U4), and so does the engine.
    let refused = &r["refused"];
    assert_eq!(judge(&hx(&refused["payment_signature_flipped"]["tx_blob"]), &state), bad_sig);
    assert_eq!(judge(&hx(&refused["payment_signature_under_another_reference"]["tx_blob"]), &state), bad_sig);
    assert_eq!(judge(&hx(&refused["payment_unpublished_key"]["tx_blob"]), &state), held);
    assert!(refused["payment_unpublished_key"]["xrpld"].as_str().unwrap().starts_with("terNO_PQ_KEY (-1)"));

    // What sits at K1's keylet decides: K2's key there does not bind K1's id ("PQ key reference does not match key.",
    // STTx.cpp:528-531): Invalid. An unknown type byte, or another ledger entry type, is no entry: held.
    let k1: [u8; 20] = hex::decode("715132F10565A46E725933CD0E0DF2A094C04FFE").unwrap().try_into().unwrap();
    let k2 = &forms["DCF2446C913E2B1DF3E930EAC35285BD33C4D31C"];
    let k1_form = &forms["715132F10565A46E725933CD0E0DF2A094C04FFE"];
    let with_at_k1 = |entry: Vec<u8>| {
        let mut s = state.clone();
        s.insert(keylet(0x38, &k1), entry);
        s
    };
    assert_eq!(judge(&pay, &with_at_k1(uov_entry(1, &k2[2..], &k1, &[0; 32], 1))), bad_sig);
    assert_eq!(judge(&pay, &with_at_k1(uov_entry(2, &k1_form[2..], &k1, &[0; 32], 1))), held, "type 2 is no UOV key");
    assert_eq!(judge(&pay, &with_at_k1(fee_settings(10))), held, "another ledger entry type");
    // In space 'k' (xrplf/quantum's), the entry is not found.
    let mut wrong_space = State::new();
    wrong_space.insert(keylet(0x6B, &k1), uov_entry(1, &k1_form[2..], &k1, &[0; 32], 1));
    assert_eq!(judge(&pay, &wrong_space), held);

    // The gates. QuantumUOV off: refused unverified, held or not, forged or not (apply.cpp:177-186). Quantum off
    // changes nothing for a reference on AlphaNet's rules (apply.cpp:263-297 counts only a 1312-byte key).
    rules(Some(false), Some(true), Some(true));
    for name in ["pqkeyset_a", "payment_master", "payment_multisigned", "batch"] {
        assert_eq!(judge(&tx(name), &state), gated, "{name}");
    }
    assert_eq!(judge(&flip(&pay, sig_at + 60), &state), gated);
    // Proof (b) signs with secp256k1: no reference, no gate; preflight then refuses PQKeySet before QuantumUOV,
    // temDISABLED (PQKeySet.cpp:43-47), which the mempool runs since 2026-12-09 (before: Valid).
    assert!(matches!(judge(&b, &none), ValidationResult::Invalid(ref m) if m.starts_with("temDISABLED")));
    rules(Some(true), Some(false), Some(false));
    assert_eq!(judge(&pay, &state), valid, "Quantum off, QuantumUOV on");

    // The same bytes under xrplf/quantum's rules. 242 is not PQKeySet there (96 is), and no transaction type at all,
    // and its PQPublicKey (VL 246 on AlphaNet's numbers) is no field there: xrpld cannot build it, and the field comes
    // first ("Unknown field", `STTx::readFields`, STTx.cpp:98-110: `set(sit)` before `getTxFormat`'s "Invalid
    // transaction type", :57-69). Since the AlphaNet soak's finding 2 (2026-12-09) the mempool refuses a field it
    // cannot read the same way, first; before that, b9da35c1's preflight said "Invalid transaction type 242" (and
    // before that, its codec decoded the fields by number and the F1 reference, found nowhere, held it; never Valid
    // either way). An F1 reference names an ML-DSA-44 key there, gated on Quantum.
    profile(Profile::Quantum);
    rules(Some(true), Some(true), Some(true));
    let as_quantum = judge(&a, &none);
    println!("PQKeySet 242 judged under the quantum profile: {as_quantum:?}");
    assert_eq!(as_quantum, ValidationResult::Invalid("invalidTransaction: Unknown field (type 7, field 246)".into()));
    assert_eq!(judge(&pay, &state), ValidationResult::Held(xrpl_node::mempool::pq_tx::HELD_NO_PQ_KEY.into()));
    rules(Some(true), Some(false), Some(true));
    assert_eq!(judge(&pay, &state), ValidationResult::Invalid(BEFORE_QUANTUM.into()));
    profile(Profile::AlphaNet);
    rules(Some(true), Some(true), Some(true));

    // SetManifest 253: the envelopes xrpld built from submitted manifests (UOV + UOV, its revocation, Ed25519 + UOV,
    // secp256k1 + UOV), each its canonical envelope byte for byte, priced at base 10.
    let mut fees = State::new();
    fees.insert(xrpl_ledger::ledger::keylet::fee_settings_key().0, fee_settings(10));
    let envelopes = ["setmanifest_uov_uov", "setmanifest_uov_revocation", "setmanifest_ed25519_uov", "setmanifest_secp256k1_uov"];
    // Since 2026-12-09 the mempool runs preclaim's account check: each envelope's account exists, as it did in xrpld.
    for name in envelopes {
        envelope_account(&mut fees, &tx(name));
    }
    let before = ValidationResult::Held("An amendment this SetManifest needs is not enabled.".into());
    for name in envelopes {
        let e = tx(name);
        assert_eq!(&e[..3], &[0x12, 0x00, 0xFD], "{name}: type 253");
        let (res, _, f) = validate_transaction_with_state(&e, &|k: &[u8; 32]| fees.get(k).cloned());
        assert_eq!(res, valid, "{name}");
        if name == "setmanifest_uov_uov" {
            assert_eq!(f.unwrap().fee, 9_348_400, "10 × (100 + 10 × 93,474)");
        }
        // Not before OnChainManifests, nor (a UOV key form inside) before QuantumUOV: held, not refused.
        pq::force_on_chain_manifests(Some(false));
        assert_eq!(judge(&e, &fees), before, "{name}: OnChainManifests off");
        pq::force_on_chain_manifests(Some(true));
        rules(Some(false), Some(true), Some(true));
        assert_eq!(judge(&e, &fees), before, "{name}: QuantumUOV off");
        rules(Some(true), Some(true), Some(true));
        // Priced for another base fee, or with no ledger: held.
        let mut other = State::new();
        other.insert(xrpl_ledger::ledger::keylet::fee_settings_key().0, fee_settings(11));
        assert!(matches!(judge(&e, &other), ValidationResult::Held(ref m) if m.starts_with("Fee is not")), "{name}");
        assert!(matches!(judge(&e, &none), ValidationResult::Held(_)), "{name}");
        // A forged manifest signature (the master signature is the manifest's last field): refused.
        assert_eq!(judge(&flip(&e, e.len() - 20), &fees), ValidationResult::Invalid("Manifest signature is bad".into()), "{name}");
        // Not canonical: Sequence 1 (AlphaNet's envelope has Sequence 0), or another network's NetworkID.
        let seq_at = at(&e, &[0x24, 0, 0, 0, 0, 0x68]);
        let not_canonical = ValidationResult::Invalid("Manifest-authorized envelope is not canonical".into());
        assert_eq!(judge(&flip(&e, seq_at + 4), &fees), not_canonical, "{name}: Sequence 1");
        pq::set_network_id(24_199);
        profile(Profile::AlphaNet);
        assert_eq!(judge(&e, &fees), not_canonical, "{name}: NetworkID 24100 on network 24199");
        pq::set_network_id(24_100);
    }
    // The Account of a UOV master's envelope is the account of its reference (calcAccountID(F2), SetManifest.cpp:
    // 110-118), the same 20 bytes as the validator's NodeID: the canonical shape above compared it.
    // Under xrplf/quantum's rules 253 is not SetManifest (97 is): never Valid.
    profile(Profile::Quantum);
    let as_quantum = judge(&tx("setmanifest_uov_uov"), &fees);
    println!("SetManifest 253 judged under the quantum profile: {as_quantum:?}");
    assert!(matches!(as_quantum, ValidationResult::Invalid(_)), "{as_quantum:?}");
    println!("the referee's UOV run, judged by the engine on AlphaNet's numbers: 3 PQKeySets (both proofs, xrpld's wallet key), 4 payments and a Batch by F1 references Valid with xrpld's entries and held without; xrpld's refusals refused or held; 4 SetManifest envelopes Valid, held before OnChainManifests or QuantumUOV or at another fee; forged or non-canonical refused");
}

/// AlphaNet's gates over every signature object (AUF `checkValidity`, `apply.cpp:142-198`), made from one of the
/// referee's payments: an `F1` reference in a multi-signer, a counterparty or a batch signer waits for QuantumUOV; a
/// validator reference or a key form signs nothing; a raw ML-DSA-44 key still waits for Quantum.
#[test]
fn uov_gates_every_signature_object_and_what_signs_nothing() {
    let _g = serial();
    let v = vectors();
    profile(Profile::AlphaNet);
    pq::set_network_id(24_100);
    let pay = hx(&v["referee"]["transactions"]["payment_master"]["tx_blob"]);
    // AlphaNet's transaction, read and written with AlphaNet's numbering (the SDK's codec refuses its NetworkID 24100
    // under the develop numbering).
    let an = xrpl_node::numbering::alphanet();
    let mut base = an.decode(&pay).expect("decode");
    let account = base["Account"].as_str().unwrap().to_string();
    let f1 = base["SigningPubKey"].as_str().unwrap().to_string();
    assert_eq!((f1.len(), &f1[..2]), (42, "F1"));
    let uov_sig = hex::encode_upper(vec![0xA5u8; 135]);
    let secp_key = "02".to_owned() + &"11".repeat(32);
    base["SigningPubKey"] = json!(secp_key);
    base["TxnSignature"] = json!("00");
    let signer = |key: &str| json!({"Account": account, "SigningPubKey": key, "TxnSignature": uov_sig});
    let gated = ValidationResult::Invalid(pq::BEFORE_QUANTUM_UOV.into());
    let with = |patch: &Value| {
        let mut tx = base.clone();
        for (f, x) in patch.as_object().unwrap() {
            if x.is_null() {
                tx.as_object_mut().unwrap().remove(f);
            } else {
                tx[f] = x.clone();
            }
        }
        as_its_type(&mut tx);
        an.encode(&tx).expect("encodes")
    };
    let cases: Vec<(&str, Value)> = vec![
        ("the transaction, multi-signed", json!({"SigningPubKey": "", "TxnSignature": null, "Signers": [{"Signer": signer(&f1)}]})),
        ("CounterpartySignature, own key", json!({"CounterpartySignature": {"SigningPubKey": f1, "TxnSignature": uov_sig}})),
        ("CounterpartySignature, a multi-signer", json!({"CounterpartySignature": {"SigningPubKey": "", "Signers": [{"Signer": signer(&f1)}]}})),
        ("BatchSigner, own key", json!({"BatchSigners": [{"BatchSigner": signer(&f1)}]})),
        ("BatchSigner, a multi-signer", json!({"BatchSigners": [{"BatchSigner": {"Account": account, "SigningPubKey": "", "Signers": [{"Signer": signer(&f1)}]}}]})),
    ];
    let none = State::new();
    for (label, patch) in &cases {
        let reference_tx = with(patch);
        let control = with(&serde_json::from_str(&patch.to_string().replace(&f1, &secp_key)).unwrap());
        rules(Some(false), Some(true), Some(true));
        assert_eq!(judge(&reference_tx, &none), gated, "{label}: refused before QuantumUOV");
        assert_ne!(judge(&control, &none), gated, "{label}: a secp256k1 key is not gated");
        rules(Some(true), Some(false), Some(false));
        assert_ne!(judge(&reference_tx, &none), gated, "{label}: not gated once QuantumUOV is on, Quantum or not");
        assert_ne!(judge(&reference_tx, &none), ValidationResult::Invalid(BEFORE_QUANTUM.into()), "{label}: no Quantum gate for a UOV reference");
    }
    // A validator reference as a transaction's SigningPubKey signs nothing ("Invalid signature.": no signer, AUF
    // PQPublicKey.cpp:402-412, STTx.cpp:505-508), with QuantumUOV or without; so neither does a key form.
    let f2 = hex::encode_upper(uov(60).reference());
    let form = hex::encode_upper(&uov(60).form);
    for u in [true, false] {
        rules(Some(u), Some(true), Some(true));
        assert_eq!(judge(&with(&json!({"SigningPubKey": f2, "TxnSignature": uov_sig})), &none), ValidationResult::Invalid(F2_SIGNS_NOTHING.into()));
        assert_eq!(
            judge(&with(&json!({"SigningPubKey": form, "TxnSignature": uov_sig})), &none),
            ValidationResult::Invalid("signature verification failed".into())
        );
    }
    // A raw 1312-byte ML-DSA-44 key still waits for Quantum on AlphaNet's rules.
    rules(Some(true), Some(false), Some(true));
    let ml = hex::encode_upper(&mldsa(61).pk);
    assert_eq!(judge(&with(&json!({"SigningPubKey": ml, "TxnSignature": "00"})), &none), ValidationResult::Invalid(BEFORE_QUANTUM.into()));
    println!("UOV gate: an F1 reference in each of {} signature objects refused before QuantumUOV, its secp256k1 twin not, none after (Quantum or not); F2 and the key form sign nothing; a raw ML-DSA-44 key waits for Quantum", cases.len());
}

/// Since 2026-12-09 the mempool refuses what xrpld cannot build (its template): a CounterpartySignature belongs to a
/// LoanSet, BatchSigners to a Batch (with RawTransactions). A made transaction carrying one is retyped so the object
/// under test reaches the gates: a LoanSet, or a Batch of inner Payments from the account and each batch signer.
fn as_its_type(tx: &mut Value) {
    if tx.get("CounterpartySignature").is_some() {
        tx["TransactionType"] = json!("LoanSet");
        tx["LoanBrokerID"] = json!("07".repeat(32));
        tx["PrincipalRequested"] = json!("5");
        for f in ["Destination", "Amount"] {
            tx.as_object_mut().unwrap().remove(f);
        }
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
        for f in ["Destination", "Amount"] {
            tx.as_object_mut().unwrap().remove(f);
        }
    }
}

// ---- the live run: a private network of xrpld validators whose signing keys are UOV (real) -----------------

/// The manifest a `SetManifest` 253 envelope carries on network 24199: the fixed fields are 48 bytes (TransactionType,
/// NetworkID, Sequence 0, Fee, the empty SigningPubKey and TxnSignature, Account), then the `Manifest` object (`E0 F0`)
/// to its end marker.
fn envelope_manifest(blob: &[u8]) -> Vec<u8> {
    assert_eq!((&blob[..3], &blob[8..13], &blob[22..28], &blob[46..50]), (
        &[0x12, 0x00, 0xFD][..],
        &[0x24, 0, 0, 0, 0][..],
        &[0x73, 0x00, 0x74, 0x00, 0x81, 0x14][..],
        &[blob[46], blob[47], 0xE0, 0xF0][..]
    ));
    assert_eq!(blob.last(), Some(&0xE1));
    blob[50..blob.len() - 1].to_vec()
}

/// What the engine's own peer code received from three XRPLF xrpld validators of `xrplf/alphanet-uov-falcon`
/// @8b755aec22 whose signing keys are UOV (validator tokens; n1's master key is UOV too, n2's Ed25519, n3's secp256k1),
/// on a private network (`privnet` in the vectors), and the `SetManifest` envelopes xrpld built when their manifests were
/// put on that ledger.
#[test]
fn real_xrpld_uov_proposals_validations_and_manifests() {
    let _g = serial();
    let v = vectors();
    let net = &v["privnet"];
    profile(Profile::AlphaNet);
    pq::set_network_id(24_199);
    rules(Some(true), Some(true), Some(true));
    pq::force_on_chain_manifests(Some(true));
    let mut fees = State::new();
    fees.insert(xrpl_ledger::ledger::keylet::fee_settings_key().0, fee_settings(10));
    for x in net["validators"].as_array().unwrap() {
        envelope_account(&mut fees, &hx(&x["set_manifest"]["tx_blob"]));
    }
    // The three envelopes: Valid in the mempool on network 24199; the manifests they carry are the manifests we hold.
    let (mut signing_keys, mut unl, mut references) = (Vec::new(), Vec::new(), Vec::new());
    for x in net["validators"].as_array().unwrap() {
        let blob = hx(&x["set_manifest"]["tx_blob"]);
        assert_eq!(hex::encode_upper(transaction_hash(&blob).0), x["set_manifest"]["hash"].as_str().unwrap());
        assert_eq!(judge(&blob, &fees), ValidationResult::Valid, "{}'s SetManifest envelope", x["name"]);
        let manifest = envelope_manifest(&blob);
        assert_eq!(manifest.len() as u64, x["manifest_len"].as_u64().unwrap());
        let m = verify_manifest(&manifest).expect("the manifest verifies with QuantumUOV");
        assert_eq!(hex::encode_upper(pq::manifest_key_name(&m.master_key)), x["master_name"].as_str().unwrap());
        let signing = m.signing_key.clone().unwrap();
        let r = pq::validator_reference(&signing).expect("a UOV signing key");
        assert_eq!(hex::encode_upper(r), x["signing_reference"].as_str().unwrap());
        unl.push((x["master_name"].as_str().unwrap().to_string(), Some(hex::encode(&signing))));
        references.push(r.to_vec());
        signing_keys.push(signing);
    }
    assert_eq!(pq::set_validator_references(&signing_keys), 3);
    let vals = net["validations"].as_array().unwrap();
    let props = net["proposals"].as_array().unwrap();
    assert_eq!((vals.len(), props.len()), (30, 30));
    for x in vals {
        let blob = hx(&x["data"]);
        let s = split_validation_blob(&blob).unwrap();
        assert!(references.contains(&s.signing_pub_key) && s.signature.len() == 135, "by a validator's F2, 135 bytes");
        assert_eq!(verify_validation_blob(&blob), SigOutcome::Valid);
        let sig_at = at(&blob, &s.signature);
        let hash_at = at(&blob, &parse_validation(&blob, 0).expect("parses").ledger_hash);
        for a in [sig_at + 60, sig_at + 130, hash_at + 5] {
            assert_eq!(verify_validation_blob(&flip(&blob, a)), SigOutcome::Invalid, "flipped byte {a} (signature, salt, ledger hash)");
        }
        assert_eq!(verify_validation_blob(&flip(&blob, at(&blob, &s.signing_pub_key) + 9)), SigOutcome::Unsupported, "a flipped reference byte");
    }
    let p_of = |p: &Value| {
        (hx(&p["node_pub_key"]), hx(&p["signature"]), p["propose_seq"].as_u64().unwrap() as u32, p["close_time"].as_u64().unwrap() as u32, hx(&p["previous_ledger"]), hx(&p["tx_set_hash"]))
    };
    for p in props {
        let (key, sig, seq, ct, prev, set) = p_of(p);
        assert!(references.contains(&key) && sig.len() == 135);
        assert_eq!(verify_proposal(&key, &sig, seq, ct, &prev, &set), SigOutcome::Valid);
        assert_eq!(verify_proposal(&key, &flip(&sig, 60), seq, ct, &prev, &set), SigOutcome::Invalid);
        assert_eq!(verify_proposal(&key, &sig[..134], seq, ct, &prev, &set), SigOutcome::Invalid);
        assert_eq!(verify_proposal(&key, &sig, seq + 1, ct, &prev, &set), SigOutcome::Invalid);
    }
    // The quorum: every validator counted under its master's name, through the signing key its manifest gives.
    let mut t = Tally::default();
    t.set_unl(&unl);
    for x in vals {
        assert_eq!(gate(&mut t, &hx(&x["data"])), SigOutcome::Valid);
    }
    let mut reached = 0;
    for l in net["validated_ledgers"].as_array().unwrap() {
        let hash: [u8; 32] = hx(&l["ledger_hash"]).try_into().unwrap();
        if t.count(l["ledger_index"].as_u64().unwrap() as u32, &hash) == 3 {
            reached += 1;
        }
    }
    assert_eq!(reached, net["expect"]["ledgers_with_every_validator"].as_u64().unwrap() as usize);
    // Before QuantumUOV, and under xrplf/quantum's rules: every one Unsupported, none a forgery.
    for setting in [(Profile::AlphaNet, false), (Profile::Quantum, true)] {
        profile(setting.0);
        rules(Some(setting.1), Some(true), Some(true));
        for x in vals {
            assert_eq!(verify_validation_blob(&hx(&x["data"])), SigOutcome::Unsupported, "{setting:?}");
        }
        for p in props {
            let (key, sig, seq, ct, prev, set) = p_of(p);
            assert_eq!(verify_proposal(&key, &sig, seq, ct, &prev, &set), SigOutcome::Unsupported, "{setting:?}");
        }
    }
    println!(
        "{} real UOV validations and {} proposals from XRPLF's xrpld (validators by F2 reference, from their manifests): all Valid; flipped signature, salt or sequence bytes and 134-byte signatures Invalid; a flipped reference byte Unsupported; before QuantumUOV or on the quantum profile all Unsupported; {reached} ledgers with every validator in our tally; the 3 live SetManifest envelopes Valid on network 24199",
        vals.len(),
        props.len()
    );
}
