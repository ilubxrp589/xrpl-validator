//! Feature `pq`, AlphaNet's profile: what AlphaNet's build `c755b98` adds (`docs/post-quantum/key-moves-2026-12-21.md`),
//! from XRPLF's public branches `xrplf/paychan-key-move` @502f5027a2, `xrplf/quantum-sunset` @49dc7caf65 and
//! `xrplf/confidential-balance-move` @fb83da2288: its numbering (`2E6A6538…`); QuantumSunset's gate at ingress over
//! every signature object (a P-256 key still signs); PaymentChannelRotate's preflight and result, and a claim by the
//! previous key on both sides of `PreviousKeyExpiration` with and without fixCleanup3_2_0; QuantumRecover's preflight,
//! fee and preclaim in order, on XRPLF's own seed proofs; ConfidentialMPTMigrate's preflight, fee and preclaim up to
//! its receipt (the register proof first), and the issuer's key move.
//!
//! Each row is xrpld's verdict and, for a transaction it applies, the result the engine predicts. Every row is judged,
//! then compared; the table of disagreements is the failure message.
//!   cargo test -p xrpl-node --features pq --test mempool_key_moves -- --nocapture
//!
//! XRPLF's proof files (`seed-proof-*.bin`, 1.4 MB) are not in this repository: `scripts/fetch-zk-vectors.sh` fetches
//! them to `tests/vectors/zk/` and checks each SHA-256; without them the rows that need them say "skipped", unless
//! `XRPL_ZK_VECTORS=required`.
#![cfg(feature = "pq")]

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use slh_dsa::{Sha2_128s, SigningKey};
use xrpl_core::codec::definitions::Definitions;
use xrpl_core::crypto::secp256k1;
use xrpl_core::crypto::signing::{public_key_to_account_id, sha512_half};
use xrpl_ledger::ledger::keylet;
use xrpl_node::mempool::{context, predict_unchecked, validate_transaction_predicted, Prediction, ValidationResult};
use xrpl_node::pq::{self, Profile};

static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    pq::force_profile(Some(Profile::AlphaNet));
    for f in [pq::force_quantum, pq::force_quantum_uov, pq::force_quantum_falcon, pq::force_quantum_sphincs, pq::force_quantum_mldsa65, pq::force_on_chain_manifests] {
        f(Some(true));
    }
    context::force_amendments(None);
    xrpl_node::mempool::set_parent_close_time(None);
    xrpl_node::mempool::set_in_flight(false);
    context::set_network_id(0);
    context::set_max_fee_drops(None);
    g
}

fn done() {
    pq::force_profile(None);
    for f in [pq::force_quantum, pq::force_quantum_uov, pq::force_quantum_falcon, pq::force_quantum_sphincs, pq::force_quantum_mldsa65, pq::force_on_chain_manifests] {
        f(None);
    }
    context::force_amendments(None);
    context::set_network_id(0);
    xrpl_node::mempool::set_parent_close_time(None);
}

/// The rules: these amendments enabled, every other off.
fn rules(names: &[&str]) {
    context::force_amendments(Some(names.iter().map(|n| context::amendment_id(n)).collect()));
}

/// AlphaNet c755b98's numbering (the vendored answer, hash 2E6A6538…).
static DEFS: LazyLock<Definitions> = LazyLock::new(|| {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/server_definitions_alphanet_c755b98_2026-12-21.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let d = Definitions::from_server_definitions(&v).unwrap();
    assert_eq!(d.hash(), Some("2E6A6538037E37F408722A0553C1A120C6E38DFBB927886E1B99A0D1C1824065"));
    d
});

fn h(b: &[u8]) -> String {
    hex::encode_upper(b)
}

fn addr(id: &[u8; 20]) -> String {
    xrpl_core::address::encode_account_id(id)
}

fn id_of(a: &str) -> [u8; 20] {
    xrpl_core::address::decode_account_id(a).unwrap()
}

// ---- keys -----------------------------------------------------------------------------------------------------------

/// secp256k1, Ed25519 (`ED` ‖ 32), SLH-DSA-SHA2-128s (`F5` ‖ 32), or a P-256 key (`F6` ‖ x ‖ y).
enum Key {
    Secp { sk: Vec<u8>, pk: Vec<u8> },
    Ed { sk: Vec<u8>, pk: Vec<u8> },
    Slh { sk: Box<SigningKey<Sha2_128s>>, pk: Vec<u8> },
    P256 { key: openssl::ec::EcKey<openssl::pkey::Private>, pk: Vec<u8> },
}

fn secp(seed: u8) -> Key {
    let (sk, pk) = secp256k1::derive_keypair(&[seed; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    Key::Secp { sk, pk }
}

fn ed(seed: u8) -> Key {
    let sk = sha512_half(&[seed; 16]).to_vec();
    let pk = xrpl_core::crypto::ed25519::public_key(&sk).unwrap();
    Key::Ed { sk, pk }
}

fn slh(seed: u8) -> Key {
    let sk = SigningKey::<Sha2_128s>::slh_keygen_internal(&[seed; 16], &[seed ^ 0x5A; 16], &[seed ^ 0xA5; 16]);
    let vk: &slh_dsa::VerifyingKey<Sha2_128s> = sk.as_ref();
    let mut pk = vec![0xF5];
    pk.extend_from_slice(&vk.to_bytes());
    Key::Slh { sk: Box::new(sk), pk }
}

fn p256(seed: u8) -> Key {
    use openssl::bn::{BigNum, BigNumContext};
    use openssl::ec::{EcGroup, EcKey, EcPoint, PointConversionForm};
    use openssl::nid::Nid;
    let g = EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap();
    let mut ctx = BigNumContext::new().unwrap();
    let mut n = BigNum::new().unwrap();
    g.order(&mut n, &mut ctx).unwrap();
    let d0 = BigNum::from_slice(&Sha256::digest([&b"key moves test key "[..], &[seed]].concat())).unwrap();
    let mut d = BigNum::new().unwrap();
    d.nnmod(&d0, &n, &mut ctx).unwrap();
    let mut q = EcPoint::new(&g).unwrap();
    q.mul_generator(&g, &d, &ctx).unwrap();
    let key = EcKey::from_private_components(&g, &d, &q).unwrap();
    let mut pk = q.to_bytes(&g, PointConversionForm::UNCOMPRESSED, &mut ctx).unwrap();
    pk[0] = 0xF6;
    Key::P256 { key, pk }
}

impl Key {
    fn pk(&self) -> &[u8] {
        match self {
            Key::Secp { pk, .. } | Key::Ed { pk, .. } | Key::Slh { pk, .. } | Key::P256 { pk, .. } => pk,
        }
    }
    fn id(&self) -> [u8; 20] {
        public_key_to_account_id(self.pk())
    }
    fn addr(&self) -> String {
        addr(&self.id())
    }
    /// Over `data`: secp256k1 over its SHA-512Half, Ed25519 and SLH-DSA over the bytes, P-256 over its SHA-256 (DER,
    /// low S).
    fn sign(&self, data: &[u8]) -> Vec<u8> {
        match self {
            Key::Secp { sk, .. } => secp256k1::sign(sk, &sha512_half(data)).unwrap(),
            Key::Ed { sk, .. } => xrpl_core::crypto::ed25519::sign(sk, data).unwrap(),
            Key::Slh { sk, .. } => sk.try_sign_with_context(data, &[], None).expect("sign").to_bytes().to_vec(),
            Key::P256 { key, .. } => {
                use openssl::bn::{BigNum, BigNumContext};
                use openssl::ecdsa::EcdsaSig;
                let sig = EcdsaSig::sign(&Sha256::digest(data), key).unwrap();
                let mut n = BigNum::new().unwrap();
                key.group().order(&mut n, &mut BigNumContext::new().unwrap()).unwrap();
                let mut half = BigNum::new().unwrap();
                half.rshift1(&n).unwrap();
                let s = sig.s().to_owned().unwrap();
                let s = if s.ucmp(&half) == std::cmp::Ordering::Greater {
                    let mut t = BigNum::new().unwrap();
                    t.checked_sub(&n, &s).unwrap();
                    t
                } else {
                    s
                };
                EcdsaSig::from_private_components(sig.r().to_owned().unwrap(), s).unwrap().to_der().unwrap()
            }
        }
    }
}

// ---- transactions ---------------------------------------------------------------------------------------------------

fn tx(kind: &str, from: &str, fee: u64, extra: Value) -> Value {
    let mut t = json!({"TransactionType": kind, "Account": from, "Fee": fee.to_string(), "Sequence": 5, "Flags": 0});
    for (k, v) in extra.as_object().unwrap() {
        t[k] = v.clone();
    }
    t
}

fn single(mut t: Value, k: &Key) -> Vec<u8> {
    t["SigningPubKey"] = json!(h(k.pk()));
    let data = DEFS.encode_for_signing(&t).expect("encodes for signing");
    t["TxnSignature"] = json!(h(&k.sign(&data)));
    DEFS.encode(&t).expect("encodes")
}

fn multi(mut t: Value, signers: &[(&str, &Key)]) -> Vec<u8> {
    t["SigningPubKey"] = json!("");
    let data = DEFS.encode_for_signing(&t).expect("encodes for signing");
    let start = [&b"SMT\0"[..], &data[4..]].concat();
    let mut e: Vec<([u8; 20], Value)> = signers
        .iter()
        .map(|(a, k)| {
            let sig = k.sign(&[&start[..], &id_of(a)[..]].concat());
            (id_of(a), json!({"Signer": {"Account": a, "SigningPubKey": h(k.pk()), "TxnSignature": h(&sig)}}))
        })
        .collect();
    e.sort_by_key(|x| x.0);
    t["Signers"] = json!(e.into_iter().map(|(_, v)| v).collect::<Vec<_>>());
    DEFS.encode(&t).expect("encodes")
}

/// A Batch from `outer` of a payment from `outer` and one from `other`, `other`'s BatchSigner signed by `key`.
fn batch(outer: &Key, other: &[u8; 20], key: &Key) -> Vec<u8> {
    let inner = |acct: &str, seq: u32| {
        json!({"RawTransaction": {"TransactionType": "Payment", "Account": acct, "Destination": addr(&[0x99; 20]),
               "Amount": "1000000", "Fee": "0", "Sequence": seq, "Flags": 0x4000_0000u32, "SigningPubKey": ""}})
    };
    let inners = vec![inner(&outer.addr(), 6), inner(&addr(other), 5)];
    let mut data = b"BCH\0".to_vec();
    data.extend_from_slice(&outer.id());
    data.extend_from_slice(&5u32.to_be_bytes());
    data.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    data.extend_from_slice(&(inners.len() as u32).to_be_bytes());
    for i in &inners {
        let blob = DEFS.encode(&i["RawTransaction"]).unwrap();
        data.extend_from_slice(&sha512_half(&[&b"TXN\0"[..], &blob].concat()));
    }
    let sig = key.sign(&[&data[..], &other[..]].concat());
    let signer = json!({"BatchSigner": {"Account": addr(other), "SigningPubKey": h(key.pk()), "TxnSignature": h(&sig)}});
    let t = json!({"TransactionType": "Batch", "Account": outer.addr(), "Sequence": 5, "Flags": 0x0001_0000u32,
                   "Fee": "100", "RawTransactions": inners, "BatchSigners": [signer]});
    single(t, outer)
}

fn payment(from: &str) -> Value {
    tx("Payment", from, 100, json!({"Destination": addr(&[0x99; 20]), "Amount": "1000000"}))
}

// ---- ledger state ---------------------------------------------------------------------------------------------------

#[derive(Clone, Default)]
struct World {
    entries: HashMap<[u8; 32], Vec<u8>>,
}

impl World {
    fn new() -> Self {
        let mut w = World::default();
        let fees = json!({"LedgerEntryType": "FeeSettings", "BaseFeeDrops": "10", "ReserveBaseDrops": "1000000",
                          "ReserveIncrementDrops": "200000", "Flags": 0});
        w.entries.insert(keylet::fee_settings_key().0, DEFS.encode(&fees).unwrap());
        w
    }
    fn root(mut self, id: &[u8; 20], flags: u32, extra: Value) -> Self {
        let mut r = json!({"LedgerEntryType": "AccountRoot", "Account": addr(id), "Balance": "100000000000",
                           "Flags": flags, "OwnerCount": 0, "Sequence": 5});
        for (k, v) in extra.as_object().unwrap() {
            r[k] = v.clone();
        }
        self.entries.insert(keylet::account_root_key(id).0, DEFS.encode(&r).unwrap());
        self
    }
    fn entry(mut self, key: [u8; 32], v: Value) -> Self {
        self.entries.insert(key, DEFS.encode(&v).unwrap());
        self
    }
    fn state(&self) -> impl Fn(&[u8; 32]) -> Option<Vec<u8>> + '_ {
        move |k: &[u8; 32]| self.entries.get(k).cloned()
    }
}

// ---- the table ------------------------------------------------------------------------------------------------------

fn verdict(r: &ValidationResult) -> String {
    match r {
        ValidationResult::Valid => "Valid".into(),
        ValidationResult::Invalid(s) => format!("Invalid {s}"),
        ValidationResult::Held(s) => format!("Held {s}"),
    }
}

fn prediction(p: &Prediction) -> String {
    match p {
        Prediction::None => "None".into(),
        Prediction::Code(c) => c.clone(),
        Prediction::Unknown(u) => format!("Unknown {u}"),
    }
}

#[derive(Default)]
struct Table {
    rows: usize,
    bad: Vec<String>,
}

impl Table {
    /// `want_verdict` and `want_prediction` are prefixes of what the engine says.
    fn row(&mut self, name: &str, blob: &[u8], w: &World, want_verdict: &str, want_prediction: &str) {
        self.rows += 1;
        let state = w.state();
        let (r, _, _, p) = validate_transaction_predicted(blob, &state);
        let (v, p) = (verdict(&r), prediction(&p));
        if !v.starts_with(want_verdict) || !p.starts_with(want_prediction) {
            self.bad.push(format!("{name}: want [{want_verdict}] [{want_prediction}], got [{v}] [{p}]"));
        }
    }
    /// The prediction alone ([`predict_unchecked`]): for a transaction signed by a key this test does not hold.
    fn predicted(&mut self, name: &str, blob: &[u8], w: &World, want: &str) {
        self.rows += 1;
        let state = w.state();
        let p = prediction(&predict_unchecked(blob, &state));
        if !p.starts_with(want) {
            self.bad.push(format!("{name}: want [{want}], got [{p}]"));
        }
    }
    fn finish(self, what: &str) {
        done();
        assert!(self.bad.is_empty(), "{what}: {} of {} rows disagree:\n{}", self.bad.len(), self.rows, self.bad.join("\n"));
        eprintln!("{what}: {} rows agree", self.rows);
    }
}

const SUNSET: &str = "Key type retired by QuantumSunset.";

// ---- 1. the numbering -----------------------------------------------------------------------------------------------

#[test]
fn the_numbering_is_c755b98s() {
    let _g = serial();
    let defs = xrpl_node::numbering::active();
    assert_eq!(defs.hash(), Some("2E6A6538037E37F408722A0553C1A120C6E38DFBB927886E1B99A0D1C1824065"));
    for (name, code) in [("QuantumRecover", 198), ("PaymentChannelRotate", 199), ("ConfidentialMPTMigrate", 254)] {
        assert_eq!(defs.transaction_type_code(name).unwrap(), code, "{name}");
    }
    assert!(xrpl_node::numbering::knows_field(&defs, 2, 186), "PreviousKeyExpiration");
    assert!(xrpl_node::numbering::knows_field(&defs, 7, 244), "PreviousPublicKey");
    done();
}

// ---- 2. QuantumSunset -----------------------------------------------------------------------------------------------

#[test]
fn quantum_sunset_retires_secp256k1_and_ed25519_in_every_signature_object() {
    let _g = serial();
    let (s, e, q, p) = (secp(1), ed(2), slh(3), p256(4));
    let w = World::new()
        .root(&s.id(), 0, json!({}))
        .root(&e.id(), 0, json!({}))
        .root(&q.id(), 0, json!({}))
        .root(&p.id(), 0, json!({}));
    let mut t = Table::default();
    let on = ["QuantumSunset", "Passkey", "BatchV1_1"];
    let off = ["Passkey", "BatchV1_1"];
    for (name, k) in [("secp256k1", &s), ("Ed25519", &e)] {
        rules(&off);
        t.row(&format!("{name} before the sunset"), &single(payment(&k.addr()), k), &w, "Valid", "None");
        rules(&on);
        t.row(&format!("{name} after the sunset"), &single(payment(&k.addr()), k), &w, &format!("Invalid {SUNSET}"), "None");
    }
    rules(&on);
    t.row("SLH-DSA after the sunset", &single(payment(&q.addr()), &q), &w, "Valid", "None");
    t.row("P-256 after the sunset: not retired", &single(payment(&p.addr()), &p), &w, "Valid", "None");
    // A multi-signer, and a batch signer, with a secp256k1 key: the whole transaction.
    let w2 = w.clone().entry(
        keylet::signers_key(&q.id()).0,
        json!({"LedgerEntryType": "SignerList", "Flags": 0, "OwnerNode": "0", "SignerQuorum": 1, "SignerListID": 0,
               "SignerEntries": [{"SignerEntry": {"Account": s.addr(), "SignerWeight": 1}}]}),
    );
    let m = multi(payment(&q.addr()), &[(&s.addr(), &s)]);
    t.row("a secp256k1 multi-signer after the sunset", &m, &w2, &format!("Invalid {SUNSET}"), "None");
    rules(&off);
    t.row("the same before the sunset", &m, &w2, "Valid", "None");
    rules(&on);
    t.row("a secp256k1 batch signer after the sunset", &batch(&q, &s.id(), &s), &w, &format!("Invalid {SUNSET}"), "None");
    t.row("a P-256 batch signer after the sunset", &batch(&q, &p.id(), &p), &w, "Valid", "None");
    // The rules unknown: nothing refused for them.
    context::force_amendments(None);
    t.row("rules unknown", &single(payment(&s.addr()), &s), &w, "Valid", "None");
    t.finish("QuantumSunset");
}

// ---- 3. PaymentChannelRotate and the claim by the previous key ------------------------------------------------------

const CHANNEL: [u8; 32] = [0xC4; 32];

fn channel(src: &Key, dst: &[u8; 20], key: &Key, extra: Value) -> Value {
    let mut c = json!({"LedgerEntryType": "PayChannel", "Account": src.addr(), "Destination": addr(dst),
                       "Amount": "10000000", "Balance": "0", "PublicKey": h(key.pk()), "SettleDelay": 3600,
                       "OwnerNode": "0", "Flags": 0, "PreviousTxnID": h(&[0; 32]), "PreviousTxnLgrSeq": 1});
    for (k, v) in extra.as_object().unwrap() {
        c[k] = v.clone();
    }
    c
}

fn rotate(from: &Key, ch: &[u8; 32], key: &[u8]) -> Vec<u8> {
    single(tx("PaymentChannelRotate", &from.addr(), 10, json!({"Channel": h(ch), "PublicKey": h(key)})), from)
}

#[test]
fn payment_channel_rotate_is_judged_as_xrpld_judges_it() {
    let _g = serial();
    let (src, dst, old, new) = (secp(1), secp(2), secp(3), ed(4));
    let w0 = World::new().root(&src.id(), 0, json!({})).root(&dst.id(), 0, json!({}));
    let with = |extra: Value| w0.clone().entry(CHANNEL, channel(&src, &dst.id(), &old, extra));
    let mut t = Table::default();
    let on = ["PaymentChannelRotate", "fixCleanup3_2_0", "Passkey"];
    rules(&["fixCleanup3_2_0"]);
    t.row("amendment off", &rotate(&src, &CHANNEL, new.pk()), &with(json!({})), "Invalid temDISABLED", "None");
    rules(&on);
    xrpl_node::mempool::set_parent_close_time(Some(1000));
    t.row("zero channel", &rotate(&src, &[0; 32], new.pk()), &with(json!({})), "Invalid temMALFORMED", "None");
    t.row("a UOV reference as the key", &rotate(&src, &CHANNEL, &[0xF1; 21]), &with(json!({})), "Invalid temMALFORMED", "None");
    t.row("a P-256 key, Passkey on", &rotate(&src, &CHANNEL, p256(5).pk()), &with(json!({})), "Valid", "tesSUCCESS");
    rules(&["PaymentChannelRotate", "fixCleanup3_2_0"]);
    t.row("a P-256 key, Passkey off", &rotate(&src, &CHANNEL, p256(5).pk()), &with(json!({})), "Invalid temMALFORMED", "None");
    rules(&on);
    t.row("no such channel", &rotate(&src, &CHANNEL, new.pk()), &w0, "Valid", "tecNO_ENTRY");
    t.row("not the source", &rotate(&dst, &CHANNEL, new.pk()), &with(json!({})), "Valid", "tecNO_PERMISSION");
    t.row("the channel's own key", &rotate(&src, &CHANNEL, old.pk()), &with(json!({})), "Valid", "tecDUPLICATE");
    t.row("a new key", &rotate(&src, &CHANNEL, new.pk()), &with(json!({})), "Valid", "tesSUCCESS");
    let pending = json!({"PreviousPublicKey": h(secp(6).pk()), "PreviousKeyExpiration": 1000});
    t.row("a previous key until 1000, at 1000 (fix on)", &rotate(&src, &CHANNEL, new.pk()), &with(pending.clone()), "Valid", "tecTOO_SOON");
    rules(&["PaymentChannelRotate", "Passkey"]);
    t.row("a previous key until 1000, at 1000 (fix off)", &rotate(&src, &CHANNEL, new.pk()), &with(pending.clone()), "Valid", "tesSUCCESS");
    rules(&on);
    xrpl_node::mempool::set_parent_close_time(Some(1001));
    t.row("a previous key until 1000, at 1001", &rotate(&src, &CHANNEL, new.pk()), &with(pending.clone()), "Valid", "tesSUCCESS");
    t.row("an expired channel: closed", &rotate(&src, &CHANNEL, new.pk()), &with(json!({"Expiration": 900})), "Valid", "tesSUCCESS");
    t.row("an expired channel before the owner check", &rotate(&dst, &CHANNEL, new.pk()), &with(json!({"Expiration": 900})), "Valid", "tesSUCCESS");
    xrpl_node::mempool::set_parent_close_time(None);
    t.row("a previous key, the close time unknown", &rotate(&src, &CHANNEL, new.pk()), &with(pending), "Valid", "Unknown");
    t.finish("PaymentChannelRotate");
}

/// A claim of `drops` by the destination, signed by `signer`'s key over `CLM\0` ‖ channel ‖ drops.
fn claim(dst: &Key, signer: &Key, drops: u64) -> Vec<u8> {
    let mut msg = b"CLM\0".to_vec();
    msg.extend_from_slice(&CHANNEL);
    msg.extend_from_slice(&drops.to_be_bytes());
    let sig = signer.sign(&msg);
    single(
        tx("PaymentChannelClaim", &dst.addr(), 10, json!({"Channel": h(&CHANNEL), "Balance": drops.to_string(),
            "Amount": drops.to_string(), "PublicKey": h(signer.pk()), "Signature": h(&sig)})),
        dst,
    )
}

#[test]
fn a_claim_by_the_previous_key_is_paid_until_its_expiration() {
    let _g = serial();
    let (src, dst, old, new) = (secp(1), secp(2), secp(3), ed(4));
    let rotated = json!({"PublicKey": h(new.pk()), "PreviousPublicKey": h(old.pk()), "PreviousKeyExpiration": 1000});
    let w = World::new()
        .root(&src.id(), 0, json!({}))
        .root(&dst.id(), 0, json!({}))
        .entry(CHANNEL, channel(&src, &dst.id(), &new, rotated));
    let mut t = Table::default();
    let pass = "Unknown the claim's key is";
    for (fix, name) in [(true, "fix on"), (false, "fix off")] {
        rules(if fix { &["PaymentChannelRotate", "fixCleanup3_2_0"][..] } else { &["PaymentChannelRotate"][..] });
        xrpl_node::mempool::set_parent_close_time(Some(999));
        t.row(&format!("previous key before its end ({name})"), &claim(&dst, &old, 1_000), &w, "Valid", pass);
        t.row(&format!("the new key ({name})"), &claim(&dst, &new, 1_000), &w, "Valid", pass);
        xrpl_node::mempool::set_parent_close_time(Some(1000));
        let at = if fix { pass } else { "temBAD_SIGNER" };
        t.row(&format!("previous key at its end ({name})"), &claim(&dst, &old, 1_000), &w, "Valid", at);
        xrpl_node::mempool::set_parent_close_time(Some(1001));
        let after = if fix { "tecNO_PERMISSION" } else { "temBAD_SIGNER" };
        t.row(&format!("previous key after its end ({name})"), &claim(&dst, &old, 1_000), &w, "Valid", after);
        t.row(&format!("another key ({name})"), &claim(&dst, &secp(7), 1_000), &w, "Valid", after);
    }
    t.finish("PaymentChannelClaim");
}

// ---- 4. QuantumRecover on XRPLF's own proofs ------------------------------------------------------------------------

/// XRPLF's seed-proof files, each checked by its SHA-256 (`scripts/fetch-zk-vectors.sh`).
fn vector(name: &str) -> Option<Vec<u8>> {
    let sha = match name {
        "seed-proof-secp256k1.bin" => "f44f7fc9801cd6613c77674887fd1e2e9cb102cd76fb34bb2da6f76239beceb2",
        "seed-proof-ed25519.bin" => "6204688f73a833614acab7d35d8eb679b92e9259df7052eb4d3b107237d305cd",
        "seed-proof-ed25519-secret.bin" => "44ab826ee0901301d21be0b6e57d9aee6a08d9c7b552088dc9d5a227ee63881a",
        other => panic!("{other}"),
    };
    let dir = std::env::var("XRPL_ZK_VECTORS_DIR")
        .unwrap_or_else(|_| concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/zk").to_string());
    match std::fs::read(format!("{dir}/{name}")) {
        Ok(b) => {
            assert_eq!(hex::encode(Sha256::digest(&b)), sha, "{name} is XRPLF's");
            Some(b)
        }
        Err(_) if std::env::var("XRPL_ZK_VECTORS").as_deref() == Ok("required") => panic!("{name}: fetch it"),
        Err(_) => {
            eprintln!("skipped: {name} not fetched (scripts/fetch-zk-vectors.sh)");
            None
        }
    }
}

/// XRPLF's test accounts (`QuantumRecover_test.cpp`): their public keys, derived by the SDK from the jtx passphrases.
fn xrplf_key(name: &str) -> Vec<u8> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/quantum_recover_accounts.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let a = &v["accounts"][name];
    let pk = hex::decode(a["public_key"].as_str().unwrap()).unwrap();
    assert_eq!(addr(&public_key_to_account_id(&pk)), a["address"].as_str().unwrap(), "{name}'s key");
    pk
}

const MASTER: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
const ED_MASTER: &str = "rGWrZyQqhTp9Xu7G5Pkayo7bXjH4k4QYpf";
const BOB: &str = "rPMh7Pi9ct699iZUTWaytJUoHcJ7cgyziK";
const NOVA: &str = "rhyKhUprSx9a4hNyaEkqnH6Si6Bz8rBt67";
const NOVA65: &str = "rshhxAoaNhfqzBupwXQZZ4AQ5FCcp9W1hx";
const DISABLE_MASTER: u32 = 0x0010_0000;

/// A QuantumRecover as XRPLF's test builds it (sequence 10, network 0), unsigned: `SigningPubKey` the key given.
fn recover_unsigned(account: &str, owner: &str, key: &[u8], proof: &[u8], extra: Value) -> Vec<u8> {
    let mut t = tx("QuantumRecover", account, 200_000, json!({"Owner": owner, "ZKProof": h(proof), "Sequence": 10,
                                                              "SigningPubKey": h(key), "TxnSignature": "00"}));
    for (k, v) in extra.as_object().unwrap() {
        t[k] = v.clone();
    }
    DEFS.encode(&t).unwrap()
}

#[test]
fn quantum_recover_is_judged_as_xrpld_judges_it() {
    let _g = serial();
    let q = slh(3);
    let w = World::new().root(&q.id(), 0, json!({})).root(&id_of(MASTER), 0, json!({}));
    let mut t = Table::default();
    let signed = |owner: &str, proof: &[u8], fee: u64| {
        single(tx("QuantumRecover", &q.addr(), fee, json!({"Owner": owner, "ZKProof": h(proof)})), &q)
    };
    rules(&[]);
    t.row("QuantumSunset off", &signed(MASTER, &[7; 100], 200_000), &w, "Invalid temDISABLED", "None");
    rules(&["QuantumSunset"]);
    let s = secp(1);
    let by_secp = single(tx("QuantumRecover", &s.addr(), 200_000, json!({"Owner": MASTER, "ZKProof": h(&[7; 100])})), &s);
    t.row("a secp256k1 signer", &by_secp, &w.clone().root(&s.id(), 0, json!({})), &format!("Invalid {SUNSET}"), "None");
    t.row("Owner is Account", &signed(&q.addr(), &[7; 100], 200_000), &w, "Invalid temMALFORMED", "None");
    t.row("ZKProof of 245,664 bytes", &signed(MASTER, &vec![7; 245_664], 200_000), &w, "Invalid temMALFORMED", "None");
    t.row("one base fee: below one owner reserve", &signed(MASTER, &[7; 100], 10), &w, "Held telINSUF_FEE_P", "None");
    t.row("Owner does not exist", &signed(BOB, &[7; 100], 200_000), &w, "Valid", "tecNO_TARGET");
    t.row("not a seed proof", &signed(MASTER, &[7; 100], 200_000), &w, "Valid", "tecBAD_PROOF");
    // XRPLF's proofs: the accounts and the sequence they were made for, network 0 (`predict_unchecked`: the signer's
    // key is XRPLF's test key, which signs nothing here).
    let (Some(secp_proof), Some(ed_proof), Some(secret_proof)) =
        (vector("seed-proof-secp256k1.bin"), vector("seed-proof-ed25519.bin"), vector("seed-proof-ed25519-secret.bin"))
    else {
        t.finish("QuantumRecover (without XRPLF's proofs)");
        return;
    };
    let (nova, nova65) = (xrplf_key("nova"), xrplf_key("nova65"));
    let world = World::new()
        .root(&id_of(MASTER), 0, json!({}))
        .root(&id_of(BOB), 0, json!({"RegularKey": ED_MASTER}))
        .root(&id_of(ED_MASTER), 0, json!({}))
        .root(&id_of(NOVA), 0, json!({}))
        .root(&id_of(NOVA65), 0, json!({}));
    t.predicted("master's seed, Owner master", &recover_unsigned(NOVA, MASTER, &nova, &secp_proof, json!({})), &world, "tesSUCCESS");
    t.predicted("Ed25519 seed, Owner bob by its RegularKey", &recover_unsigned(NOVA, BOB, &nova, &ed_proof, json!({})), &world, "tesSUCCESS");
    t.predicted("Ed25519 secret, Owner edMaster", &recover_unsigned(NOVA65, ED_MASTER, &nova65, &secret_proof, json!({})), &world, "tesSUCCESS");
    t.predicted(
        "a ticket stands for the sequence",
        &recover_unsigned(NOVA, MASTER, &nova, &secp_proof, json!({"Sequence": 0, "TicketSequence": 10})),
        &world,
        "tesSUCCESS",
    );
    t.predicted("another sequence", &recover_unsigned(NOVA, MASTER, &nova, &secp_proof, json!({"Sequence": 11})), &world, "tecBAD_PROOF");
    t.predicted("another signer than Account's master", &recover_unsigned(NOVA, MASTER, &nova65, &secp_proof, json!({})), &world, "tefBAD_AUTH");
    let disabled = world.clone().root(&id_of(MASTER), DISABLE_MASTER, json!({}));
    t.predicted("Owner's master disabled", &recover_unsigned(NOVA, MASTER, &nova, &secp_proof, json!({})), &disabled, "tefMASTER_DISABLED");
    let no_key = world.clone().root(&id_of(BOB), 0, json!({}));
    t.predicted("bob without that RegularKey", &recover_unsigned(NOVA, BOB, &nova, &ed_proof, json!({})), &no_key, "tefBAD_AUTH");
    let mut flipped = secp_proof.clone();
    flipped[100] ^= 1;
    t.predicted("a flipped seal byte", &recover_unsigned(NOVA, MASTER, &nova, &flipped, json!({})), &world, "tecBAD_PROOF");
    context::set_network_id(24199);
    t.predicted(
        "another network's binding",
        &recover_unsigned(NOVA, MASTER, &nova, &secp_proof, json!({"NetworkID": 24199})),
        &world,
        "tecBAD_PROOF",
    );
    t.finish("QuantumRecover");
}

// ---- 5. ConfidentialMPTMigrate and the issuer's key move ------------------------------------------------------------

/// The SDK-made case (`tests/vectors/migrate_case_c755b98.json`): an EC balance, the new key and encryption, the
/// register proof; no receipt (223,290 zero bytes stand for one).
struct Case {
    tx: Value,
    mptoken: Value,
    issuance: Value,
    register: Vec<u8>,
}

fn case() -> Case {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/migrate_case_c755b98.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    Case {
        tx: v["tx"].clone(),
        mptoken: v["mptoken"].clone(),
        issuance: v["issuance"].clone(),
        register: hex::decode(v["register_proof"].as_str().unwrap()).unwrap(),
    }
}

const LSF_CAN_HOLD_CONFIDENTIAL: u32 = 0x80;

fn migrate_world(c: &Case, issuance_extra: Value, mptoken: Option<Value>) -> World {
    let holder = id_of(c.tx["Account"].as_str().unwrap());
    let issuer = id_of(c.issuance["Issuer"].as_str().unwrap());
    let id: [u8; 24] = hex::decode(c.tx["MPTokenIssuanceID"].as_str().unwrap()).unwrap().try_into().unwrap();
    let ik = keylet::mpt_issuance_key(&id);
    let mut iss = json!({"LedgerEntryType": "MPTokenIssuance", "Issuer": addr(&issuer), "Sequence": 1,
                         "Flags": LSF_CAN_HOLD_CONFIDENTIAL, "OutstandingAmount": "1000", "OwnerNode": "0",
                         "PreviousTxnID": h(&[0; 32]), "PreviousTxnLgrSeq": 1,
                         "IssuerEncryptionKey": c.issuance["IssuerEncryptionKey"].clone()});
    for (k, v) in issuance_extra.as_object().unwrap() {
        iss[k] = v.clone();
    }
    let mut w = World::new().root(&holder, 0, json!({})).root(&issuer, 0, json!({})).entry(ik.0, iss);
    if let Some(mut m) = mptoken {
        for (k, v) in [("MPTAmount", json!("500")), ("OwnerNode", json!("0")), ("PreviousTxnID", json!(h(&[0; 32]))), ("PreviousTxnLgrSeq", json!(1))] {
            m[k] = v;
        }
        w = w.entry(keylet::mptoken_key(&ik, &holder).0, m);
    }
    w
}

fn migrate_blob(c: &Case, receipt: &[u8], register: &[u8], change: Value) -> Vec<u8> {
    let mut t = c.tx.clone();
    t["ZKProof"] = json!(h(&[receipt, register].concat()));
    t["SigningPubKey"] = json!(h(secp(2).pk()));
    t["TxnSignature"] = json!("00");
    for (k, v) in change.as_object().unwrap() {
        t[k] = v.clone();
    }
    DEFS.encode(&t).unwrap()
}

#[test]
fn confidential_mpt_migrate_is_judged_as_xrpld_judges_it() {
    let _g = serial();
    let c = case();
    let holder = secp(2);
    assert_eq!(holder.addr(), c.tx["Account"].as_str().unwrap(), "the case's holder is this test's key 2");
    let lattice = ["ConfidentialTransfer", "ConfidentialTransferLattice", "ConfidentialMPTMigration", "MPTokensV1"];
    let w = migrate_world(&c, json!({}), Some(c.mptoken.clone()));
    let receipt = vec![0u8; 223_290];
    let signed = |change: Value| -> Vec<u8> {
        let mut t = c.tx.clone();
        t["ZKProof"] = json!(h(&[&receipt[..], &c.register[..]].concat()));
        for (k, v) in change.as_object().unwrap() {
            t[k] = v.clone();
        }
        single(t, &holder)
    };
    let mut t = Table::default();
    rules(&["ConfidentialTransfer", "ConfidentialTransferLattice", "MPTokensV1"]);
    t.row("ConfidentialMPTMigration off", &signed(json!({})), &w, "Invalid temDISABLED", "None");
    rules(&["ConfidentialTransfer", "ConfidentialMPTMigration", "MPTokensV1"]);
    t.row("the lattice rules off", &signed(json!({})), &w, "Invalid temDISABLED", "None");
    rules(&lattice);
    t.row("one base fee: below 35", &signed(json!({"Fee": "340"})), &w, "Held telINSUF_FEE_P", "None");
    t.row("a whole move, 268 KB: the receipt is junk", &signed(json!({})), &w, "Valid", "tecBAD_PROOF: the receipt");
    t.row("the receipt alone", &single(set(&c.tx, "ZKProof", json!(h(&receipt))), &holder), &w, "Invalid temMALFORMED", "None");
    t.row("an issuer part of 351 bytes", &signed(json!({"IssuerEncryptedAmount": h(&[0x11; 351])})), &w, "Invalid temBAD_CIPHERTEXT", "None");
    t.row("a key that is not a lattice key", &signed(json!({"HolderEncryptionKey": h(&[0xFF; 8_800])})), &w, "Invalid temMALFORMED", "None");
    // The preclaim, in order (predict_unchecked: these change what the signature covers).
    let mut bad = c.register.clone();
    bad[40] ^= 1;
    t.predicted("the register proof first", &migrate_blob(&c, &receipt, &bad, json!({})), &w, "tecBAD_PROOF: the register proof");
    t.predicted("no MPToken", &migrate_blob(&c, &receipt, &c.register, json!({})), &migrate_world(&c, json!({}), None), "tecOBJECT_NOT_FOUND");
    let moved = set(&set(&c.mptoken, "HolderEncryptionKey", json!(h(&[0x11; 8_800]))), "ConfidentialBalanceSpending", json!(h(&[0x11; 10_208])));
    t.predicted("the balance moved already", &migrate_blob(&c, &receipt, &c.register, json!({})), &migrate_world(&c, json!({}), Some(moved)), "tecNO_PERMISSION");
    let ec_issuer = json!({"IssuerEncryptionKey": h(holder.pk())});
    t.predicted("the issuer key is not a lattice key yet", &migrate_blob(&c, &receipt, &c.register, json!({})), &migrate_world(&c, ec_issuer, Some(c.mptoken.clone())), "tecNO_PERMISSION");
    let locked = json!({"Flags": LSF_CAN_HOLD_CONFIDENTIAL | 0x01});
    t.predicted("the issuance is locked", &migrate_blob(&c, &receipt, &c.register, json!({})), &migrate_world(&c, locked, Some(c.mptoken.clone())), "tecLOCKED");
    t.predicted("another sequence: the register context", &migrate_blob(&c, &receipt, &c.register, json!({"Sequence": 22})), &w, "tecBAD_PROOF: the register proof");
    t.finish("ConfidentialMPTMigrate");
}

fn set(v: &Value, k: &str, x: Value) -> Value {
    let mut v = v.clone();
    v[k] = x;
    v
}

/// An issuer with an EC key moves to a lattice key under ConfidentialMPTMigration, also with a confidential amount
/// outstanding, unless it is above 2^32 - 1; without the amendment a stored key is never replaced. (Its register proof
/// is junk here: a move that passes the rules is refused by the proof, the last step.)
#[test]
fn the_issuer_key_move() {
    let _g = serial();
    let c = case();
    let issuer = secp(1);
    assert_eq!(issuer.addr(), c.issuance["Issuer"].as_str().unwrap(), "the case's issuer is this test's key 1");
    let set_key = single(
        tx("MPTokenIssuanceSet", &issuer.addr(), 100, json!({"MPTokenIssuanceID": c.tx["MPTokenIssuanceID"].clone(),
            "IssuerEncryptionKey": c.issuance["IssuerEncryptionKey"].clone(), "ZKProof": h(&[0xAB; 3_000])})),
        &issuer,
    );
    let ec = |coa: &str| json!({"IssuerEncryptionKey": h(secp(9).pk()), "ConfidentialOutstandingAmount": coa, "Flags": LSF_CAN_HOLD_CONFIDENTIAL | 0x02});
    let mut t = Table::default();
    rules(&["ConfidentialTransfer", "ConfidentialTransferLattice", "ConfidentialMPTMigration", "MPTokensV1", "ConfidentialMPTKeyRotation"]);
    t.row("an EC key, nothing outstanding", &set_key, &migrate_world(&c, ec("0"), None), "Valid", "tecBAD_PROOF");
    t.row("an EC key, 500 outstanding", &set_key, &migrate_world(&c, ec("500"), None), "Valid", "tecBAD_PROOF");
    t.row("an EC key, 2^32 outstanding", &set_key, &migrate_world(&c, ec("4294967296"), None), "Valid", "tecLIMIT_EXCEEDED");
    let lattice_key = json!({"Flags": LSF_CAN_HOLD_CONFIDENTIAL | 0x02});
    t.row("a lattice key is never replaced", &set_key, &migrate_world(&c, lattice_key, None), "Valid", "tecNO_PERMISSION");
    rules(&["ConfidentialTransfer", "ConfidentialTransferLattice", "MPTokensV1", "ConfidentialMPTKeyRotation"]);
    t.row("without ConfidentialMPTMigration", &set_key, &migrate_world(&c, ec("0"), None), "Valid", "tecNO_PERMISSION");
    t.finish("MPTokenIssuanceSet key move");
}

// ---- 6. a QuantumRecover in flight -----------------------------------------------------------------------------------

/// With the in-flight overlay (L10b), a QuantumRecover not yet in a validated ledger changes who may sign for Owner:
/// Owner's RegularKey becomes the sender, and the master key, the proof's, is disabled. (The recover's own checks are
/// not this test's: it is noted as judged.)
#[test]
fn a_quantum_recover_in_flight_changes_who_may_sign_for_owner() {
    let _g = serial();
    let Some(proof) = vector("seed-proof-secp256k1.bin") else {
        done();
        return;
    };
    let master_seed = xrpl_core::crypto::Seed::from_base58("snoPBrXtMeMyMHUVTgbuqAfg1SUTb").unwrap();
    let (sk, pk) = secp256k1::derive_keypair(master_seed.as_bytes()).map(|(s, p)| (s.to_vec(), p)).unwrap();
    let master = Key::Secp { sk, pk };
    assert_eq!(master.addr(), MASTER);
    let q = slh(3);
    let w = World::new().root(&id_of(MASTER), 0, json!({})).root(&q.id(), 0, json!({}));
    rules(&["BatchV1_1"]);
    xrpl_node::mempool::set_signing_authority(true);
    xrpl_node::mempool::set_in_flight(true);
    xrpl_node::mempool::set_in_flight_overlay(true);
    let mut t = Table::default();
    let by_q = single(payment(MASTER), &q);
    let by_master = single(payment(MASTER), &master);
    t.row("before: Owner's payment signed by the sender", &by_q, &w, "Invalid tefBAD_AUTH", "None");
    t.row("before: Owner's payment signed by its master", &by_master, &w, "Valid", "None");
    let recover = single(tx("QuantumRecover", &q.addr(), 200_000, json!({"Owner": MASTER, "ZKProof": h(&proof)})), &q);
    assert!(xrpl_node::mempool::note_in_flight(&recover));
    t.row("in flight: signed by the sender, now its RegularKey", &by_q, &w, "Valid", "None");
    t.row("in flight: signed by its master, now disabled", &by_master, &w, "Held tefMASTER_DISABLED", "None");
    // The same inside a Batch: it may not apply, so Owner's payment signed by the sender is held, and one signed by the
    // master key still passes. With the overlay and with the record alone.
    let inner = |kind: &str, seq: u32, extra: Value| {
        let mut i = tx(kind, &q.addr(), 0, extra);
        for (k, v) in [("Fee", json!("0")), ("Sequence", json!(seq)), ("Flags", json!(0x4000_0000u32)), ("SigningPubKey", json!(""))] {
            i[k] = v;
        }
        json!({"RawTransaction": i})
    };
    let raw = json!([inner("QuantumRecover", 6, json!({"Owner": MASTER, "ZKProof": h(&proof)})),
                     inner("Payment", 7, json!({"Destination": addr(&[0x99; 20]), "Amount": "1000000"}))]);
    let in_batch = single(tx("Batch", &q.addr(), 400_000, json!({"Flags": 0x0001_0000u32, "RawTransactions": raw})), &q);
    for overlay in [true, false] {
        xrpl_node::mempool::set_in_flight(true);
        xrpl_node::mempool::set_in_flight_overlay(overlay);
        assert!(xrpl_node::mempool::note_in_flight(&in_batch));
        t.row(&format!("in a Batch: signed by the sender (overlay {overlay})"), &by_q, &w, "Held tefBAD_AUTH", "None");
        t.row(&format!("in a Batch: signed by its master (overlay {overlay})"), &by_master, &w, "Valid", "None");
    }
    xrpl_node::mempool::set_signing_authority(false);
    xrpl_node::mempool::set_in_flight_overlay(false);
    xrpl_node::mempool::set_in_flight(false);
    t.finish("QuantumRecover in flight");
}
