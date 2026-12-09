//! Branch `pq/algorithms`: Falcon-512 ("falcon", amendment `QuantumFalcon`) at every signature site of the engine, by
//! the rules of XRPLF's `xrplf/alphanet-uov-falcon` @8b755aec22 (the branch the AlphaNet test network runs).
//!   cargo test -p xrpl-node --features pq --test pq_falcon -- --nocapture
//! Real data (`tests/vectors/pq_falcon_2026-12-08.json`): AlphaNet's live validator list (15 Falcon signatures its
//! xrpld made), 8 `validation_create` tokens and 8 Payments a real xrpld of that branch signed, and the Falcon proposals
//! and validations the engine received from a private network of XRPLF xrpld validators (`privnet`).
//! Made here: keys from xrpld's own seeded key generation and signatures from the C code xrpld compiles (the crate
//! `halcyon-xrpl-falcon`), over exactly what xrpld signs.
#![cfg(feature = "pq")]

use std::sync::Mutex;

use ml_dsa::{ExpandedSigningKey, MlDsa44, B32};
use serde_json::{json, Value};
use sha2::{Digest, Sha512};
use xrpl_core::crypto::{ed25519, secp256k1, signing::sha512_half};
use xrpl_node::consensus::sig_verify::{
    proposal_signing_hash, split_validation_blob, verify_proposal, verify_validation_blob, SigOutcome,
};
use xrpl_node::consensus_record::parse_validation;
use xrpl_node::mempool::validate::{transaction_hash, validate_transaction, ValidationResult};
use xrpl_node::own_validated::Tally;
use xrpl_node::pq;
use xrpl_node::unl_verify::{decode_b64, verify_manifest, verify_vl_at};

/// The amendment switches are process-wide and the tests run on several threads: one at a time.
static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// Both switches: `Some(b)` forces, `None` follows the ledger again.
fn rules(quantum_falcon: Option<bool>, quantum: Option<bool>) {
    pq::force_quantum_falcon(quantum_falcon);
    pq::force_quantum(quantum);
}

fn vectors() -> Value {
    let p = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/pq_falcon_2026-12-08.json");
    serde_json::from_str(&std::fs::read_to_string(p).expect("vectors")).expect("json")
}

/// When AlphaNet's list was fetched (2026-12-08T15:45Z), in seconds since the Ripple epoch.
const FETCHED: u64 = 850_059_900;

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

/// A Falcon-512 key pair from xrpld's seeded key generation (seed = 16 × `seed`).
struct Falcon {
    pair: xrpl_falcon::Keypair,
    pk: Vec<u8>,
}

fn falcon(seed: u8) -> Falcon {
    let pair = xrpl_falcon::keypair_from_xrpl_seed(&[seed; 16]).expect("keygen");
    let pk = pair.1.to_vec();
    assert!(pq::is_falcon_key(&pk));
    Falcon { pair, pk }
}

impl Falcon {
    /// PQClean's padded signature over `msg`. Its 88 random bytes (the nonce, then the sampler seed) come from SHA-512
    /// of the message, so each message gets its own and the fixtures are reproducible.
    fn sign(&self, msg: &[u8]) -> Vec<u8> {
        let h1 = Sha512::digest([b"falcon nonce ".as_slice(), msg].concat());
        let h2 = Sha512::digest([b"falcon sampler ".as_slice(), msg].concat());
        let nonce: [u8; 40] = h1[..40].try_into().unwrap();
        let sampler: [u8; 48] = h2[..48].try_into().unwrap();
        let s = xrpl_falcon::sign(&*self.pair.0, msg, &nonce, &sampler).expect("sign").to_vec();
        assert_eq!((s.len(), s[0]), (pq::FALCON_SIGNATURE_LEN, 0x39));
        s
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

/// A key of any algorithm a manifest may carry, signing as xrpld signs with it: secp256k1 over SHA-512Half of the
/// message, every other algorithm over the message itself.
enum Key {
    Falcon(Falcon),
    Secp(Vec<u8>, Vec<u8>),
    Ed(Vec<u8>, Vec<u8>),
    Ml(Mldsa),
}

impl Key {
    fn pk(&self) -> &[u8] {
        match self {
            Key::Falcon(k) => &k.pk,
            Key::Secp(_, pk) | Key::Ed(_, pk) => pk,
            Key::Ml(k) => &k.pk,
        }
    }
    fn sign(&self, msg: &[u8]) -> Vec<u8> {
        match self {
            Key::Falcon(k) => k.sign(msg),
            Key::Secp(sk, _) => secp256k1::sign(sk, &sha512_half(msg)).unwrap(),
            Key::Ed(sk, _) => ed25519::sign(sk, msg).unwrap(),
            Key::Ml(k) => k.sign(msg),
        }
    }
    fn name(&self) -> &'static str {
        match self {
            Key::Falcon(_) => "Falcon-512",
            Key::Secp(..) => "secp256k1",
            Key::Ed(..) => "Ed25519",
            Key::Ml(_) => "ML-DSA-44",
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

/// What xrpld signs for a Falcon validation: the 32-byte SHA-512Half of the preimage, as the message.
fn falcon_val(k: &Falcon, seq: u32, hash: [u8; 32]) -> Vec<u8> {
    val_blob(&k.pk, seq, hash, |pre| k.sign(&sha512_half(pre)))
}

fn mldsa_val(k: &Mldsa, seq: u32, hash: [u8; 32]) -> Vec<u8> {
    val_blob(&k.pk, seq, hash, |pre| k.sign(&sha512_half(pre)))
}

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

fn key_manifest(seq: u32, master: &Key, signing: &Key) -> Vec<u8> {
    manifest(seq, master.pk(), signing.pk(), |m| master.sign(m), |m| signing.sign(m))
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

/// The unpadded (compressed) form of a padded signature: its 666 bytes without the trailing zero padding. PQClean's
/// own verifier takes it; xrpld refuses it, as "a second encoding would let anyone change a transaction's ID".
fn compressed(sig: &[u8]) -> Vec<u8> {
    sig[..sig.iter().rposition(|&b| b != 0).unwrap() + 1].to_vec()
}

/// Where `needle` starts in `hay`.
fn at(hay: &[u8], needle: &[u8]) -> usize {
    hay.windows(needle.len()).position(|w| w == needle).expect("present")
}

// ---- the byte rules and the amendment -------------------------------------------------------------------

#[test]
fn falcon_byte_rules_and_the_amendment() {
    let _g = serial();
    let k = falcon(1);
    assert_eq!((k.pk.len(), k.pk[0]), (897, 0x09));
    assert_eq!(hex::encode_upper(pq::QUANTUM_FALCON_ID), "8D0892BD662880DCB4ADA5A4B5D42C8CB6773E9C2A88FBBE63CBAC55B8CDA72D");
    assert_eq!(pq::QUANTUM_FALCON_ID, sha512_half(b"QuantumFalcon"));
    // The VL prefixes a Falcon key and signature travel under.
    assert_eq!((vl(897), vl(666)), (vec![0xC3, 0xC0], vec![0xC2, 0xD9]));
    let blob = falcon_val(&k, SEQ, HASH);
    let key_field = [&[0x73, 0xC3, 0xC0][..], &k.pk].concat();
    assert_eq!(at(&blob, &key_field), 1 + 4 + 1 + 4 + 1 + 4 + 1 + 32);
    let s = split_validation_blob(&blob).expect("splits");
    assert_eq!((s.signing_pub_key.clone(), s.signature.len()), (k.pk.clone(), 666));
    assert_eq!(&blob[blob.len() - 669..blob.len() - 666], &[0x76, 0xC2, 0xD9]);

    // The two amendments are independent: neither enables the other's keys (PublicKey.cpp:299-308).
    let m = mldsa(1);
    let mblob = mldsa_val(&m, SEQ, HASH);
    rules(Some(false), Some(true));
    assert_eq!(verify_validation_blob(&blob), SigOutcome::Unsupported, "Quantum alone");
    assert_eq!(verify_validation_blob(&mblob), SigOutcome::Valid);
    rules(Some(true), Some(false));
    assert_eq!(verify_validation_blob(&blob), SigOutcome::Valid);
    assert_eq!(verify_validation_blob(&mblob), SigOutcome::Unsupported, "QuantumFalcon alone");

    // Not forced: the Amendments object the native shadow read last decides, as xrpld's validated rules.
    rules(None, None);
    let observe = |seq: u32, ids: &[[u8; 32]]| {
        let sle = json!({"Amendments": ids.iter().map(hex::encode_upper).collect::<Vec<_>>()}).to_string();
        xrpl_node::amendment_guard::observe(seq, Some(sle.as_bytes()));
    };
    observe(1, &[pq::QUANTUM_FALCON_ID]);
    assert!(pq::quantum_falcon_enabled() && !pq::quantum_enabled());
    assert_eq!((verify_validation_blob(&blob), verify_validation_blob(&mblob)), (SigOutcome::Valid, SigOutcome::Unsupported));
    observe(2, &[]);
    assert!(!pq::quantum_falcon_enabled());
    assert_eq!(verify_validation_blob(&blob), SigOutcome::Unsupported);
    observe(3, &[pq::QUANTUM_ID]);
    assert_eq!((verify_validation_blob(&blob), verify_validation_blob(&mblob)), (SigOutcome::Unsupported, SigOutcome::Valid));
    observe(4, &[pq::QUANTUM_ID, pq::QUANTUM_FALCON_ID]);
    assert_eq!((verify_validation_blob(&blob), verify_validation_blob(&mblob)), (SigOutcome::Valid, SigOutcome::Valid));
    observe(5, &[]);
    println!("Falcon-512: 897-byte keys (0x09, VL C3 C0), 666-byte signatures (0x39, VL C2 D9); QuantumFalcon 8D0892BD…A72D, independent of Quantum, read from the ledger's Amendments object");
}

// ---- proposals and validations: the 32-byte digest is the Falcon message ---------------------------------

#[test]
fn falcon_proposals_sign_the_digest() {
    let _g = serial();
    let k = falcon(2);
    let (prev, set) = ([0x11u8; 32], [0x22u8; 32]);
    let digest = proposal_signing_hash(7, 800_000_000, &prev, &set);
    let sig = k.sign(&digest);
    let prop = |key: &[u8], sig: &[u8], seq: u32| verify_proposal(key, sig, seq, 800_000_000, &prev, &set);
    rules(Some(true), Some(false));
    assert_eq!(prop(&k.pk, &sig, 7), SigOutcome::Valid);
    assert_eq!(prop(&k.pk, &sig, 8), SigOutcome::Invalid, "another sequence");
    assert_eq!(prop(&k.pk, &flip(&sig, 333), 7), SigOutcome::Invalid, "a flipped signature byte");
    assert_eq!(prop(&flip(&k.pk, 400), &sig, 7), SigOutcome::Invalid, "a flipped key byte");
    assert_eq!(prop(&falcon(3).pk, &sig, 7), SigOutcome::Invalid, "another validator's key");
    // The 76-byte preimage signed instead of its digest is not what xrpld checks.
    let mut pre = vec![0x50, 0x52, 0x50, 0x00];
    pre.extend_from_slice(&7u32.to_be_bytes());
    pre.extend_from_slice(&800_000_000u32.to_be_bytes());
    pre.extend_from_slice(&prev);
    pre.extend_from_slice(&set);
    assert_eq!(sha512_half(&pre), digest);
    assert_eq!(prop(&k.pk, &k.sign(&pre), 7), SigOutcome::Invalid);
    // Before QuantumFalcon xrpld calls it malformed without reading the signature (PeerImp.cpp:1974-1980): not
    // counted, and not called a forgery; a forged one gets the same answer.
    rules(Some(false), Some(true));
    assert_eq!(prop(&k.pk, &sig, 7), SigOutcome::Unsupported);
    assert_eq!(prop(&k.pk, &flip(&sig, 333), 7), SigOutcome::Unsupported);
    rules(None, None);
}

#[test]
fn falcon_validations_sign_the_digest_and_count() {
    let _g = serial();
    let k = falcon(4);
    let blob = falcon_val(&k, SEQ, HASH);
    let unl = [(hex::encode(&k.pk), None)];
    rules(Some(true), Some(false));
    let mut t = Tally::default();
    t.set_unl(&unl);
    assert_eq!(gate(&mut t, &blob), SigOutcome::Valid);
    assert_eq!(t.count(SEQ, &HASH), 1, "counted");
    assert_eq!(parse_validation(&blob, 0).expect("parses").signing_key, k.pk, "the 897-byte key signs it");
    // The preimage signed instead of its digest; one byte of the signature, of the ledger hash, of the key.
    assert_eq!(verify_validation_blob(&val_blob(&k.pk, SEQ, HASH, |pre| k.sign(pre))), SigOutcome::Invalid);
    let flips = [blob.len() - 300, at(&blob, &HASH) + 5, at(&blob, &k.pk) + 400];
    for a in flips {
        assert_eq!(verify_validation_blob(&flip(&blob, a)), SigOutcome::Invalid, "flipped byte {a}");
    }
    // Before QuantumFalcon: dropped unverified (PeerImp.cpp:2633-2637), never counted, never a forgery.
    rules(Some(false), Some(true));
    let mut t = Tally::default();
    t.set_unl(&unl);
    assert_eq!(gate(&mut t, &blob), SigOutcome::Unsupported);
    assert_eq!(t.count(SEQ, &HASH), 0);
    for a in flips {
        assert_eq!(verify_validation_blob(&flip(&blob, a)), SigOutcome::Unsupported, "flipped byte {a}");
    }
    rules(None, None);
}

/// xrpld takes a Falcon signature only as its padded 666 bytes (`verifyFalcon`, PublicKey.cpp:352-362), and a key
/// only as 897 bytes starting 0x09 (PublicKey.cpp:293-294). Every other form is refused at every site.
#[test]
fn only_the_padded_666_bytes_and_a_09_key_verify() {
    let _g = serial();
    let (k, e) = (falcon(5), falcon(6));
    let (prev, set) = ([0x33u8; 32], [0x44u8; 32]);
    let digest = proposal_signing_hash(3, 800_000_001, &prev, &set);
    let sig = k.sign(&digest);
    let prop = |key: &[u8], sig: &[u8]| verify_proposal(key, sig, 3, 800_000_001, &prev, &set);
    let comp = compressed(&sig);
    assert!(comp.len() < 666 && xrpl_falcon::test_support::pqclean_verify(&k.pk, &digest, &comp), "PQClean alone takes the compressed form");
    assert_eq!(sig[665], 0, "the last byte is padding");
    let mut dirty = sig.clone();
    dirty[665] = 0x01;
    let mut not_a_key = k.pk.clone();
    not_a_key[0] = 0x0A;
    let vblob_comp = val_blob(&k.pk, SEQ, HASH, |pre| compressed(&k.sign(&sha512_half(pre))));
    let vblob_dirty = val_blob(&k.pk, SEQ, HASH, |pre| {
        let mut s = k.sign(&sha512_half(pre));
        assert_eq!(s[665], 0);
        s[665] = 0x80;
        s
    });
    let vblob_not_a_key = val_blob(&not_a_key, SEQ, HASH, |pre| k.sign(&sha512_half(pre)));
    rules(Some(true), Some(true));
    assert_eq!(prop(&k.pk, &sig), SigOutcome::Valid);
    assert_eq!(prop(&k.pk, &comp), SigOutcome::Invalid, "the compressed form");
    assert_eq!(prop(&k.pk, &sig[..665]), SigOutcome::Invalid, "665 bytes");
    assert_eq!(prop(&k.pk, &[sig.clone(), vec![0]].concat()), SigOutcome::Invalid, "667 bytes");
    assert_eq!(prop(&k.pk, &dirty), SigOutcome::Invalid, "a nonzero padding byte");
    for header in [0x29u8, 0x3A] {
        let mut h = sig.clone();
        h[0] = header;
        assert_eq!(prop(&k.pk, &h), SigOutcome::Invalid, "header {header:#x}");
    }
    assert_eq!(prop(&not_a_key, &sig), SigOutcome::Invalid, "897 bytes starting 0x0A is no key");
    assert_eq!(verify_validation_blob(&falcon_val(&k, SEQ, HASH)), SigOutcome::Valid);
    assert_eq!(verify_validation_blob(&vblob_comp), SigOutcome::Invalid, "validation, compressed form");
    assert_eq!(verify_validation_blob(&vblob_dirty), SigOutcome::Invalid, "validation, nonzero padding");
    assert_eq!(verify_validation_blob(&vblob_not_a_key), SigOutcome::Invalid, "validation, 0x0A key");
    // Manifests: the compressed form of either signature is refused.
    let good = manifest(1, &k.pk, &e.pk, |m| k.sign(m), |m| e.sign(m));
    assert!(verify_manifest(&good).is_ok());
    assert!(verify_manifest(&manifest(1, &k.pk, &e.pk, |m| compressed(&k.sign(m)), |m| e.sign(m))).is_err());
    assert!(verify_manifest(&manifest(1, &k.pk, &e.pk, |m| k.sign(m), |m| compressed(&e.sign(m)))).is_err());
    // A key that is no key is refused whatever the rules: it never becomes Unsupported.
    rules(Some(false), Some(false));
    assert_eq!(prop(&not_a_key, &sig), SigOutcome::Invalid);
    assert_eq!(verify_validation_blob(&vblob_not_a_key), SigOutcome::Invalid);
    rules(None, None);
    println!("one encoding: the compressed form (which PQClean alone verifies), 665 and 667 bytes, nonzero padding, other headers, and an 897-byte key not starting 0x09 are Invalid at every site");
}

/// The 35-validator UNL of `pq_verify.rs`, with validators switching their signing keys to Falcon-512 instead.
/// Before QuantumFalcon xrpld leaves a manifest with a Falcon key out of a list (ValidatorList.cpp:112-123), so the
/// Ed25519 masters stay trusted and their Falcon validations do not count: the quorum stays 28 of 35.
#[test]
fn switched_validators_count_again() {
    let _g = serial();
    let masters: Vec<Vec<u8>> = (0..35).map(|i| ed25519::derive_keypair(&[i as u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap().1).collect();
    let secp_keys: Vec<(Vec<u8>, Vec<u8>)> = (0..35).map(|i| secp256k1::derive_keypair(&[100 + i as u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap()).collect();
    let fk: Vec<Falcon> = (0..35).map(|i| falcon(150 + i as u8)).collect();
    let secp_vals: Vec<Vec<u8>> =
        secp_keys.iter().map(|(sk, pk)| val_blob(pk, SEQ, HASH, |m| secp256k1::sign(sk, &sha512_half(m)).unwrap())).collect();
    let f_vals: Vec<Vec<u8>> = fk.iter().map(|k| falcon_val(k, SEQ, HASH)).collect();
    let run = |k: usize| -> (usize, usize, bool) {
        let mut t = Tally::default();
        let entries: Vec<(String, Option<String>)> = (0..35)
            .map(|i| (hex::encode(&masters[i]), Some(hex::encode(if i < k { &fk[i].pk } else { &secp_keys[i].1 }))))
            .collect();
        t.set_unl(&entries);
        for i in 0..35 {
            gate(&mut t, if i < k { &f_vals[i] } else { &secp_vals[i] });
        }
        (t.count(SEQ, &HASH), t.quorum(), t.newest_quorum() == Some((SEQ, HASH)))
    };
    println!("switched to Falcon | QuantumFalcon on: counted, validated? | off: counted, validated?");
    for k in [0, 1, 7, 8, 9, 20, 35] {
        rules(Some(true), Some(false));
        let on = run(k);
        rules(Some(false), Some(false));
        let off = run(k);
        println!("{k:>18} | {:>2} {:<3} | {:>2} {}", on.0, if on.2 { "yes" } else { "NO" }, off.0, if off.2 { "yes" } else { "NO" });
        assert_eq!(on, (35, 28, true), "QuantumFalcon on, k={k}");
        assert_eq!(off, (35 - k, 28, k <= 7), "QuantumFalcon off, k={k}");
    }
    rules(None, None);
}

// ---- manifests and validator lists: the raw data is the Falcon message -----------------------------------

/// Every pairing xrpld's `manifestKeysEnabled` allows with a Falcon key on either side (Manifest.cpp:211-232): a
/// Falcon master over a Falcon, secp256k1, Ed25519 or ML-DSA-44 signing key, and a secp256k1, Ed25519 or ML-DSA-44
/// master over a Falcon signing key. A Falcon key needs QuantumFalcon, an ML-DSA-44 key Quantum.
#[test]
fn falcon_manifests_with_every_key_pair() {
    let _g = serial();
    let pairs: Vec<(Key, Key)> = vec![
        (Key::Falcon(falcon(20)), Key::Falcon(falcon(21))),
        (Key::Falcon(falcon(22)), secp(23)),
        (Key::Falcon(falcon(24)), ed(25)),
        (Key::Falcon(falcon(26)), Key::Ml(mldsa(27))),
        (secp(28), Key::Falcon(falcon(29))),
        (ed(30), Key::Falcon(falcon(31))),
        (Key::Ml(mldsa(32)), Key::Falcon(falcon(33))),
        (ed(34), secp(35)), // a control with no post-quantum key
    ];
    let has = |p: &(Key, Key), name: &str| p.0.name() == name || p.1.name() == name;
    let mut n = 0;
    for p in &pairs {
        let m = key_manifest(1, &p.0, &p.1);
        let what = format!("{} master, {} signing key ({} bytes)", p.0.name(), p.1.name(), m.len());
        // The sizes of xrpld's spec (E4): Falcon/Falcon 3,144; Ed25519 + Falcon 1,676; secp256k1 + Falcon 1,682-1,684.
        match (p.0.name(), p.1.name()) {
            ("Falcon-512", "Falcon-512") => assert_eq!(m.len(), 3144),
            ("Ed25519", "Falcon-512") => assert_eq!(m.len(), 1676),
            ("secp256k1", "Falcon-512") => assert!((1682..=1684).contains(&m.len()), "{what}"),
            _ => {}
        }
        for (qf, q) in [(true, true), (true, false), (false, true), (false, false)] {
            rules(Some(qf), Some(q));
            let want = (qf || !has(p, "Falcon-512")) && (q || !has(p, "ML-DSA-44"));
            let got = verify_manifest(&m);
            assert_eq!(got.is_ok(), want, "{what}, QuantumFalcon {qf}, Quantum {q}: {:?}", got.as_ref().err());
            if let Ok(v) = got {
                assert_eq!((v.master_key.as_slice(), v.signing_key.as_deref(), v.sequence), (p.0.pk(), Some(p.1.pk()), 1));
            }
        }
        // One byte of the ephemeral signature, or of the master signature: refused.
        rules(Some(true), Some(true));
        let tail = m.len() - 20; // inside the master signature (the last field)
        assert!(verify_manifest(&flip(&m, tail)).is_err(), "{what}: master signature");
        // Past the signing key, its field header and length: inside the ephemeral signature.
        let eph_at = at(&m, p.1.pk()) + p.1.pk().len() + 3 + 10;
        assert!(verify_manifest(&flip(&m, eph_at)).is_err(), "{what}: ephemeral signature");
        n += 1;
        println!("manifest: {what}: verifies with its amendments, refused without");
    }
    assert_eq!(n, 8);
    rules(None, None);
}

/// A list whose publisher signs with Falcon (a Falcon master and signing key, as AlphaNet's), and the same validators
/// under a classic publisher, before and after QuantumFalcon.
#[test]
fn a_falcon_signed_validator_list() {
    let _g = serial();
    let (publ, pubs) = (Key::Falcon(falcon(60)), Key::Falcon(falcon(61)));
    // Four validators with Falcon masters and Falcon signing keys, two Ed25519 masters with Falcon signing keys, and
    // one with no Falcon key at all.
    let mut validators: Vec<(Key, Key)> = (0..4u8).map(|i| (Key::Falcon(falcon(70 + i)), Key::Falcon(falcon(80 + i)))).collect();
    validators.push((ed(90), Key::Falcon(falcon(91))));
    validators.push((ed(92), Key::Falcon(falcon(93))));
    validators.push((ed(94), secp(95)));
    let listed: Vec<Value> = validators
        .iter()
        .map(|(m, s)| json!({"validation_public_key": hex::encode_upper(m.pk()), "manifest": b64(&key_manifest(1, m, s))}))
        .collect();
    let blob = serde_json::to_vec(&json!({"sequence": 7, "expiration": 900_000_000u64, "validators": listed})).unwrap();
    let body_of = |master: &Key, signing: &Key| {
        json!({
            "public_key": hex::encode_upper(master.pk()),
            "manifest": b64(&key_manifest(1, master, signing)),
            "blob": b64(&blob),
            "signature": hex::encode_upper(signing.sign(&blob)),
        })
    };
    let falcon_body = body_of(&publ, &pubs);
    let pin = hex::encode_upper(publ.pk());

    rules(Some(true), Some(false));
    let ok = verify_vl_at(&falcon_body, Some(&pin), 800_000_000).expect("a Falcon-signed list verifies with QuantumFalcon");
    assert_eq!((ok.entries.len(), ok.manifests_rejected, ok.masters_waiting), (7, 0, 0));
    for (e, (m, s)) in ok.entries.iter().zip(&validators) {
        assert_eq!(e.public_key, hex::encode_upper(m.pk()));
        assert_eq!(e.signing_key.as_deref(), Some(hex::encode_upper(s.pk()).as_str()));
    }
    let mut forged = falcon_body.clone();
    forged["blob"] = json!(b64(&flip(&blob, 40)));
    assert!(verify_vl_at(&forged, Some(&pin), 800_000_000).unwrap_err().contains("blob signature"));
    let mut forged = falcon_body.clone();
    let sig = hex::decode(falcon_body["signature"].as_str().unwrap()).unwrap();
    forged["signature"] = json!(hex::encode_upper(compressed(&sig)));
    assert!(verify_vl_at(&forged, Some(&pin), 800_000_000).unwrap_err().contains("blob signature"), "the compressed form");

    // Before QuantumFalcon xrpld refuses the Falcon publisher's manifest (ValidatorList.cpp:1170-1208): no list.
    rules(Some(false), Some(true));
    let err = verify_vl_at(&falcon_body, Some(&pin), 800_000_000).expect_err("refused before QuantumFalcon");
    assert!(err.contains("vl publisher manifest"), "{err}");

    // A classic publisher: before QuantumFalcon the four Falcon masters are left out ("Invalid node identity",
    // ValidatorList.cpp:82-110) and the two Falcon signing keys withheld (their manifests left out, :112-123).
    let (cm, cs) = (ed(62), secp(63));
    let classic = body_of(&cm, &cs);
    let cpin = hex::encode_upper(cm.pk());
    rules(Some(false), Some(false));
    let before = verify_vl_at(&classic, Some(&cpin), 800_000_000).expect("a classic list verifies");
    assert_eq!((before.entries.len(), before.masters_waiting, before.manifests_rejected), (3, 4, 2));
    assert_eq!(before.entries.iter().filter(|e| e.signing_key.is_some()).count(), 1);
    rules(Some(true), Some(false));
    let after = verify_vl_at(&classic, Some(&cpin), 800_000_000).expect("a classic list verifies");
    assert_eq!((after.entries.len(), after.masters_waiting, after.manifests_rejected), (7, 0, 0));
    rules(None, None);
    println!("validator list: a Falcon publisher (Falcon master and signing key) and 6 validators with Falcon keys verify with QuantumFalcon; a forged blob or a compressed signature is refused; before QuantumFalcon the list is refused, and under a classic publisher the 4 Falcon masters are left out and 2 Falcon signing keys withheld");
}

// ---- real data ------------------------------------------------------------------------------------------

/// AlphaNet's live validator list (fetched 2026-12-08 15:45Z): a Falcon publisher with a 3,144-byte Falcon/Falcon
/// manifest, a 666-byte blob signature, and six validators with 3,168-byte Falcon/Falcon manifests: 15 signatures
/// xrpld made, all checked here.
#[test]
fn alphanet_live_validator_list() {
    let _g = serial();
    let v = vectors();
    let body = v["alphanet"]["vl"].clone();
    let pin = body["public_key"].as_str().unwrap().to_string();
    assert_eq!((pin.len(), &pin[..2]), (1794, "09"));
    rules(Some(true), Some(false));
    let ok = verify_vl_at(&body, Some(&pin), FETCHED).expect("AlphaNet's list verifies with QuantumFalcon");
    assert_eq!((ok.sequence, ok.entries.len(), ok.manifests_rejected, ok.masters_waiting), (1_796_668_356, 6, 0, 0));
    let publisher_manifest = decode_b64(body["manifest"].as_str().unwrap()).unwrap();
    assert_eq!(publisher_manifest.len(), 3144);
    let mut signatures = 3; // the publisher's two manifest signatures and the blob's
    let blob: Value = serde_json::from_slice(&decode_b64(body["blob"].as_str().unwrap()).unwrap()).unwrap();
    for (e, listed) in ok.entries.iter().zip(blob["validators"].as_array().unwrap()) {
        let master = hex::decode(&e.public_key).unwrap();
        let signing = hex::decode(e.signing_key.as_deref().expect("a signing key")).unwrap();
        assert!(pq::is_falcon_key(&master) && pq::is_falcon_key(&signing) && master != signing);
        let m = decode_b64(listed["manifest"].as_str().unwrap()).unwrap();
        assert_eq!(m.len(), 3168);
        assert_eq!(verify_manifest(&m).expect("verifies").signing_key, Some(signing));
        assert!(verify_manifest(&flip(&m, m.len() - 20)).is_err(), "a flipped master-signature byte");
        signatures += 2;
    }
    assert_eq!(signatures, 15);
    // Forgeries: the blob, its signature, the publisher's manifest; and the expiry still holds.
    let mut forged = body.clone();
    let raw = decode_b64(body["blob"].as_str().unwrap()).unwrap();
    forged["blob"] = json!(b64(&flip(&raw, raw.len() / 2)));
    assert!(verify_vl_at(&forged, Some(&pin), FETCHED).is_err());
    let mut forged = body.clone();
    let sig = hex::decode(body["signature"].as_str().unwrap()).unwrap();
    assert_eq!((sig.len(), sig[0]), (666, 0x39));
    forged["signature"] = json!(hex::encode_upper(flip(&sig, 300)));
    assert!(verify_vl_at(&forged, Some(&pin), FETCHED).is_err());
    let mut forged = body.clone();
    forged["manifest"] = json!(b64(&flip(&publisher_manifest, 3000)));
    assert!(verify_vl_at(&forged, Some(&pin), FETCHED).is_err());
    assert!(verify_vl_at(&body, Some(&pin), ok.expiration).unwrap_err().contains("expired"));
    // Before QuantumFalcon, with Quantum or without: refused, as xrpld refuses the publisher's Falcon manifest.
    for q in [false, true] {
        rules(Some(false), Some(q));
        assert!(verify_vl_at(&body, Some(&pin), FETCHED).unwrap_err().contains("vl publisher manifest"));
        assert!(verify_manifest(&decode_b64(blob["validators"][0]["manifest"].as_str().unwrap()).unwrap()).is_err());
    }
    rules(None, None);
    println!("AlphaNet's live list: 15 Falcon signatures from xrpld verify (publisher manifest 3,144 B, blob, 6 validator manifests 3,168 B); forgeries refused; before QuantumFalcon the list is refused");
}

/// Payments a real xrpld of `xrplf/alphanet-uov-falcon` @8b755aec22 signed (`sign`, `key_type: falcon`): single
/// signatures over the raw 'STX\0' ‖ fields.
#[test]
fn xrpld_signed_falcon_payments() {
    let _g = serial();
    let v = vectors();
    let keys = v["xrpld"]["keys"].as_array().unwrap();
    let mut n = 0;
    for k in keys {
        let blob = hex::decode(k["payment"]["tx_blob"].as_str().unwrap()).unwrap();
        assert_eq!(blob.len(), 1644);
        assert_eq!(hex::encode_upper(transaction_hash(&blob).0), k["payment"]["hash"].as_str().unwrap());
        let tx = xrpl_core::codec::decode_transaction_binary(&blob).expect("decodes");
        assert!(tx["SigningPubKey"].as_str().unwrap().eq_ignore_ascii_case(k["public_key_hex"].as_str().unwrap()));
        let sig = hex::decode(tx["TxnSignature"].as_str().unwrap()).unwrap();
        let forged = flip(&blob, at(&blob, &sig) + 333);
        let mut ctx = tx.clone();
        ctx["TxnSignature"] = json!(hex::encode_upper(compressed(&sig)));
        let comp = xrpl_core::codec::encode_transaction_json(&ctx).expect("encodes");
        assert!(comp.len() < blob.len());

        rules(Some(true), Some(false));
        assert_eq!(validate_transaction(&blob).0, ValidationResult::Valid, "{}", k["payment"]["hash"]);
        let bad = ValidationResult::Invalid("signature verification failed".into());
        assert_eq!(validate_transaction(&forged).0, bad);
        assert_eq!(validate_transaction(&comp).0, bad, "the compressed form");
        // Before QuantumFalcon: "Invalid signature." in xrpld, refused without verifying; Quantum changes nothing.
        let gated = ValidationResult::Invalid(pq::BEFORE_QUANTUM_FALCON.into());
        for q in [false, true] {
            rules(Some(false), Some(q));
            assert_eq!(validate_transaction(&blob).0, gated);
            assert_eq!(validate_transaction(&forged).0, gated);
        }
        n += 1;
    }
    rules(None, None);
    assert_eq!(n, 8);
    println!("transactions: 8 Payments xrpld signed with Falcon keys are Valid with QuantumFalcon; a flipped signature byte or the compressed form is Invalid; before QuantumFalcon all refused");
}

/// xrpld's `falconGatesSignature` (apply.cpp:299-334): before QuantumFalcon a Falcon key in any signature object
/// refuses the transaction, unverified. Made here from one of xrpld's Payments: the transaction multi-signed by a
/// Falcon signer, and a Falcon counterparty or batch signer (own key, and as a multi-signer).
#[test]
fn falcon_gates_every_signature_object() {
    let _g = serial();
    let v = vectors();
    let blob = hex::decode(v["xrpld"]["keys"][0]["payment"]["tx_blob"].as_str().unwrap()).unwrap();
    let mut base = xrpl_core::codec::decode_transaction_binary(&blob).expect("decode");
    let account = base["Account"].as_str().unwrap().to_string();
    let fal = hex::encode_upper(&falcon(41).pk);
    let fal_sig = hex::encode_upper(vec![0xA5u8; 666]);
    let secp_key = "02".to_owned() + &"11".repeat(32);
    // The transaction's own key is secp256k1 (its signature is not genuine: nothing here gets that far), so only
    // the object under test can carry a Falcon key.
    base["SigningPubKey"] = json!(secp_key);
    base["TxnSignature"] = json!("00");
    let signer = |key: &str| json!({"Account": account, "SigningPubKey": key, "TxnSignature": fal_sig});
    let gated = ValidationResult::Invalid(pq::BEFORE_QUANTUM_FALCON.into());
    let cases: Vec<(&str, Value)> = vec![
        ("the transaction, multi-signed", json!({"SigningPubKey": "", "TxnSignature": null, "Signers": [{"Signer": signer(&fal)}]})),
        ("CounterpartySignature, own key", json!({"CounterpartySignature": {"SigningPubKey": fal, "TxnSignature": fal_sig}})),
        ("CounterpartySignature, a multi-signer", json!({"CounterpartySignature": {"SigningPubKey": "", "Signers": [{"Signer": signer(&fal)}]}})),
        ("BatchSigner, own key", json!({"BatchSigners": [{"BatchSigner": signer(&fal)}]})),
        ("BatchSigner, a multi-signer", json!({"BatchSigners": [{"BatchSigner": {"Account": account, "SigningPubKey": "", "Signers": [{"Signer": signer(&fal)}]}}]})),
    ];
    let mut n = 0;
    for (label, patch) in cases {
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
            xrpl_core::codec::encode_transaction_json(&tx).unwrap_or_else(|e| panic!("{label}: encode: {e}"))
        };
        let falcon_tx = with(&patch);
        let control = with(&serde_json::from_str(&patch.to_string().replace(&fal, &secp_key)).unwrap());
        rules(Some(false), Some(true));
        assert_eq!(validate_transaction(&falcon_tx).0, gated, "{label}: refused before QuantumFalcon");
        assert_ne!(validate_transaction(&control).0, gated, "{label}: a secp256k1 key is not gated");
        rules(Some(true), Some(false));
        assert_ne!(validate_transaction(&falcon_tx).0, gated, "{label}: not gated once QuantumFalcon is on");
        n += 1;
    }
    // The multi-signed transaction: since 2026-12-09 the mempool verifies every multi-signer (STTx.cpp:689-770). This
    // one is the account itself, which may not multi-sign for itself: refused before its (made-up) signature is read.
    rules(Some(true), Some(false));
    let ms = {
        let mut tx = base.clone();
        tx["SigningPubKey"] = json!("");
        tx.as_object_mut().unwrap().remove("TxnSignature");
        tx["Signers"] = json!([{"Signer": signer(&fal)}]);
        xrpl_core::codec::encode_transaction_json(&tx).unwrap()
    };
    assert_eq!(validate_transaction(&ms).0, ValidationResult::Invalid("Invalid multisigner.".into()));
    rules(None, None);
    println!("falcon gate: {n} signature objects with a Falcon key (the transaction's signers, a counterparty, a batch signer, each own key and multi-signer) refused before QuantumFalcon, their secp256k1 twins not, none after");
}

/// Since 2026-12-09 the mempool refuses what xrpld cannot build (its template): a CounterpartySignature belongs to a
/// LoanSet, BatchSigners to a Batch (with RawTransactions). A made transaction carrying one is retyped so the object
/// under test reaches the gates: a LoanSet, or a Batch of inner Payments from the account and each batch signer.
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

/// Proposals and validations the engine's own peer code received from a private network of three XRPLF xrpld
/// validators (`xrplf/alphanet-uov-falcon` @8b755aec22) signing with Falcon-512 keys (`privnet` in the vectors).
#[test]
fn real_xrpld_falcon_proposals_and_validations() {
    let _g = serial();
    let v = vectors();
    let net = v.get("privnet").expect("the live run's messages");
    let vals = net["validations"].as_array().unwrap();
    let props = net["proposals"].as_array().unwrap();
    assert_eq!((vals.len(), props.len()), (30, 30));
    let h = |x: &Value, k: &str| hex::decode(x[k].as_str().unwrap()).unwrap();
    // Every message is signed by one of the three validators' keys (their hf... tokens, decoded when recorded).
    let validator_keys: Vec<Vec<u8>> = net["validators"].as_array().unwrap().iter().map(|k| h(k, "public_key")).collect();
    assert_eq!(validator_keys.len(), 3);
    assert!(props.iter().all(|p| validator_keys.contains(&h(p, "node_pub_key"))));
    assert!(vals.iter().all(|x| validator_keys.contains(&split_validation_blob(&h(x, "data")).unwrap().signing_pub_key)));
    for q in [true, false] {
        rules(Some(true), Some(q));
        for x in vals {
            let blob = h(x, "data");
            assert_eq!(verify_validation_blob(&blob), SigOutcome::Valid);
            let s = split_validation_blob(&blob).unwrap();
            assert!(pq::is_falcon_key(&s.signing_pub_key) && s.signature.len() == 666);
            let sig_at = at(&blob, &s.signature);
            for a in [sig_at + 333, at(&blob, &s.signing_pub_key) + 400] {
                assert_eq!(verify_validation_blob(&flip(&blob, a)), SigOutcome::Invalid);
            }
        }
        for p in props {
            let (key, sig) = (h(p, "node_pub_key"), h(p, "signature"));
            let (seq, ct) = (p["propose_seq"].as_u64().unwrap() as u32, p["close_time"].as_u64().unwrap() as u32);
            let (prev, set) = (h(p, "previous_ledger"), h(p, "tx_set_hash"));
            assert!(pq::is_falcon_key(&key) && sig.len() == 666);
            assert_eq!(verify_proposal(&key, &sig, seq, ct, &prev, &set), SigOutcome::Valid);
            assert_eq!(verify_proposal(&key, &flip(&sig, 333), seq, ct, &prev, &set), SigOutcome::Invalid);
            assert_eq!(verify_proposal(&key, &compressed(&sig), seq, ct, &prev, &set), SigOutcome::Invalid);
            assert_eq!(verify_proposal(&key, &sig, seq + 1, ct, &prev, &set), SigOutcome::Invalid);
        }
    }
    rules(Some(false), Some(true));
    for x in vals {
        assert_eq!(verify_validation_blob(&h(x, "data")), SigOutcome::Unsupported);
    }
    for p in props {
        let (seq, ct) = (p["propose_seq"].as_u64().unwrap() as u32, p["close_time"].as_u64().unwrap() as u32);
        assert_eq!(
            verify_proposal(&h(p, "node_pub_key"), &h(p, "signature"), seq, ct, &h(p, "previous_ledger"), &h(p, "tx_set_hash")),
            SigOutcome::Unsupported
        );
    }
    // The quorum: the three validators sign with their master keys (validation_seed, no manifest).
    rules(Some(true), Some(false));
    let keys: Vec<(String, Option<String>)> =
        net["validators"].as_array().unwrap().iter().map(|k| (k["public_key"].as_str().unwrap().to_string(), None)).collect();
    let mut t = Tally::default();
    t.set_unl(&keys);
    for x in vals {
        assert_eq!(gate(&mut t, &h(x, "data")), SigOutcome::Valid);
    }
    let mut reached = 0;
    for l in net["validated_ledgers"].as_array().unwrap() {
        let hash: [u8; 32] = h(l, "ledger_hash").try_into().unwrap();
        if t.count(l["ledger_index"].as_u64().unwrap() as u32, &hash) as usize == keys.len() {
            reached += 1;
        }
    }
    let want = net["expect"]["ledgers_with_every_validator"].as_u64().unwrap() as usize;
    assert_eq!(reached, want);
    rules(None, None);
    println!(
        "{} real Falcon validations and {} proposals from XRPLF's xrpld: all Valid with QuantumFalcon (Quantum on or off); flipped bytes, the compressed form and another sequence Invalid; before QuantumFalcon all Unsupported; {reached} ledgers with every validator in our tally",
        vals.len(),
        props.len()
    );
}
