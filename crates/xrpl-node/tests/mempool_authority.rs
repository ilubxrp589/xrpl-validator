//! Feature `pq`, AlphaNet's profile, the signing-authority check switched on (L8): who may sign, as xrpld 5f17c29's
//! `Transactor::checkSign` judges it once the signatures verified: the RegularKey (a secp256k1 key and an SLH-DSA
//! key), the master key enabled or disabled, any other key, a PasskeyList key, a pseudo-account, the multi-signers
//! against the SignerList and its quorum, and a Batch's BatchSigners. The specification and the expected verdicts:
//! `docs/post-quantum/signing-authority-2026-12-15.md`.
//!
//! Every row is judged with the check on and off; off, every row is the verdict it was before L8 (the signatures all
//! verify). The table of disagreements is the failure message.
//!   cargo test -p xrpl-node --features pq --test mempool_authority -- --nocapture
#![cfg(feature = "pq")]

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard};

use serde_json::{json, Value};
use slh_dsa::{Sha2_128s, SigningKey};
use xrpl_core::codec::definitions::Definitions;
use xrpl_core::crypto::secp256k1;
use xrpl_core::crypto::signing::{public_key_to_account_id, sha512_half};
use xrpl_ledger::ledger::keylet;
use xrpl_node::mempool::{authority_note, context, set_signing_authority, validate_transaction_predicted, ValidationResult};
use xrpl_node::pq::{self, Profile};

static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    pq::force_profile(Some(Profile::AlphaNet));
    for f in [pq::force_quantum, pq::force_quantum_sphincs, pq::force_on_chain_manifests] {
        f(Some(true));
    }
    context::force_amendments(None);
    context::set_network_id(0);
    context::set_max_fee_drops(None);
    g
}

fn done() {
    set_signing_authority(false);
    pq::force_profile(None);
    for f in [pq::force_quantum, pq::force_quantum_sphincs, pq::force_on_chain_manifests] {
        f(None);
    }
    context::force_amendments(None);
}

static DEFS: LazyLock<Definitions> = LazyLock::new(|| {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/server_definitions_alphanet_5f17c29_2026-12-14.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let d = Definitions::from_server_definitions(&v).unwrap();
    assert_eq!(d.hash(), Some("42FEACC3E793389C5C866D7F34DB4B4BF6486468591DFA4AC634C9F43E64AEA7"));
    d
});

fn h(b: &[u8]) -> String {
    hex::encode_upper(b)
}

fn addr(id: &[u8; 20]) -> String {
    xrpl_core::address::encode_account_id(id)
}

// ---- keys -----------------------------------------------------------------------------------------------------------

/// A signing key: secp256k1, or SLH-DSA-SHA2-128s (`F5` ‖ its 32 bytes), which signs the raw data.
enum Key {
    Secp { sk: Vec<u8>, pk: Vec<u8> },
    Slh { sk: Box<SigningKey<Sha2_128s>>, pk: Vec<u8> },
}

fn secp(seed: u8) -> Key {
    let (sk, pk) = secp256k1::derive_keypair(&[seed; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    Key::Secp { sk, pk }
}

fn slh(seed: u8) -> Key {
    let sk = SigningKey::<Sha2_128s>::slh_keygen_internal(&[seed; 16], &[seed ^ 0x5A; 16], &[seed ^ 0xA5; 16]);
    let vk: &slh_dsa::VerifyingKey<Sha2_128s> = sk.as_ref();
    let mut pk = vec![0xF5];
    pk.extend_from_slice(&vk.to_bytes());
    Key::Slh { sk: Box::new(sk), pk }
}

impl Key {
    fn pk(&self) -> &[u8] {
        match self {
            Key::Secp { pk, .. } | Key::Slh { pk, .. } => pk,
        }
    }
    /// The account the key signs for (`calcAccountID`).
    fn id(&self) -> [u8; 20] {
        public_key_to_account_id(self.pk())
    }
    fn addr(&self) -> String {
        addr(&self.id())
    }
    /// Over `data` (prefix included): secp256k1 over its SHA-512Half, SLH-DSA over the bytes.
    fn sign(&self, data: &[u8]) -> Vec<u8> {
        match self {
            Key::Secp { sk, .. } => secp256k1::sign(sk, &sha512_half(data)).unwrap(),
            Key::Slh { sk, .. } => sk.try_sign_with_context(data, &[], None).expect("sign").to_bytes().to_vec(),
        }
    }
}

// ---- transactions ---------------------------------------------------------------------------------------------------

fn payment(from: &str, fee: u64) -> Value {
    json!({"TransactionType": "Payment", "Account": from, "Destination": addr(&[0x99; 20]), "Amount": "1000000",
           "Fee": fee.to_string(), "Sequence": 5, "Flags": 0})
}

/// `tx` signed by `k` alone.
fn single(mut tx: Value, k: &Key) -> Vec<u8> {
    tx["SigningPubKey"] = json!(h(k.pk()));
    let data = DEFS.encode_for_signing(&tx).expect("encodes for signing");
    tx["TxnSignature"] = json!(h(&k.sign(&data)));
    DEFS.encode(&tx).expect("encodes")
}

/// `tx` multi-signed: each `(account, key)` signs `SMT\0` ‖ fields ‖ account.
fn multi(mut tx: Value, signers: &[([u8; 20], &Key)]) -> Vec<u8> {
    tx["SigningPubKey"] = json!("");
    let data = DEFS.encode_for_signing(&tx).expect("encodes for signing");
    let start = [&b"SMT\0"[..], &data[4..]].concat();
    let mut e: Vec<([u8; 20], Value)> = signers
        .iter()
        .map(|(a, k)| {
            let sig = k.sign(&[&start[..], &a[..]].concat());
            (*a, json!({"Signer": {"Account": addr(a), "SigningPubKey": h(k.pk()), "TxnSignature": h(&sig)}}))
        })
        .collect();
    e.sort_by(|x, y| x.0.cmp(&y.0));
    tx["Signers"] = json!(e.into_iter().map(|(_, v)| v).collect::<Vec<_>>());
    DEFS.encode(&tx).expect("encodes")
}

/// A Batch from `outer` (sequence 5, all-or-nothing) of a payment from `outer` and one from `other`, with `other`'s
/// BatchSigner signed by `key`.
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
    let tx = json!({"TransactionType": "Batch", "Account": outer.addr(), "Sequence": 5, "Flags": 0x0001_0000u32,
                    "Fee": "100", "RawTransactions": inners, "BatchSigners": [signer]});
    single(tx, outer)
}

// ---- ledger state ---------------------------------------------------------------------------------------------------

const DISABLE_MASTER: u32 = 0x0010_0000;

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
    /// An account root: `flags`, and a RegularKey and other fields when given.
    fn root(mut self, id: &[u8; 20], flags: u32, extra: Value) -> Self {
        let mut r = json!({"LedgerEntryType": "AccountRoot", "Account": addr(id), "Balance": "1000000000",
                           "Flags": flags, "OwnerCount": 0, "Sequence": 5});
        for (k, v) in extra.as_object().unwrap() {
            r[k] = v.clone();
        }
        self.entries.insert(keylet::account_root_key(id).0, DEFS.encode(&r).unwrap());
        self
    }
    fn signer_list(mut self, id: &[u8; 20], quorum: u32, list: &[([u8; 20], u16)]) -> Self {
        let entries: Vec<Value> =
            list.iter().map(|(a, w)| json!({"SignerEntry": {"Account": addr(a), "SignerWeight": w}})).collect();
        let l = json!({"LedgerEntryType": "SignerList", "Flags": 0, "OwnerNode": "0", "SignerQuorum": quorum,
                       "SignerEntries": entries, "SignerListID": 0});
        self.entries.insert(keylet::signers_key(id).0, DEFS.encode(&l).unwrap());
        self
    }
    fn passkeys(mut self, id: &[u8; 20], keys: &[&[u8]]) -> Self {
        let list: Vec<Value> = keys.iter().map(|k| json!({"Passkey": {"PublicKey": h(k)}})).collect();
        let l = json!({"LedgerEntryType": "PasskeyList", "Owner": addr(id), "OwnerNode": "0", "Passkeys": list});
        let key = sha512_half(&[&[0x00, 0x47][..], &id[..], &0u32.to_be_bytes()].concat());
        self.entries.insert(key, DEFS.encode(&l).unwrap());
        self
    }
}

// ---- the table ------------------------------------------------------------------------------------------------------

/// The verdict as a short string: `Valid`, or the class and the code its reason starts with.
fn verdict(r: &ValidationResult) -> String {
    let code = |s: &str| s.split(':').next().unwrap_or_default().to_string();
    match r {
        ValidationResult::Valid => "Valid".into(),
        ValidationResult::Invalid(s) => format!("Invalid {}", code(s)),
        ValidationResult::Held(s) => format!("Held {}", code(s)),
    }
}

fn judge(blob: &[u8], w: &World, on: bool) -> (String, Option<String>) {
    set_signing_authority(on);
    let state = |k: &[u8; 32]| w.entries.get(k).cloned();
    let (r, _, _, _) = validate_transaction_predicted(blob, &state);
    (verdict(&r), authority_note())
}

#[derive(Default)]
struct Table {
    rows: usize,
    bad: Vec<String>,
}

impl Table {
    /// With the check on: `want`, and a note iff `note`; off: Valid.
    fn row(&mut self, name: &str, blob: &[u8], w: &World, want: &str, note: bool) {
        self.rows += 1;
        let (on, n) = judge(blob, w, true);
        let (off, _) = judge(blob, w, false);
        if on != want || n.is_some() != note || off != "Valid" {
            self.bad.push(format!("{name}: on {on} (note {n:?}), off {off}; want on {want} (note {note}), off Valid"));
        }
    }
    fn finish(self) {
        let n = self.rows;
        done();
        assert!(self.bad.is_empty(), "{} of {n} rows differ:\n{}", self.bad.len(), self.bad.join("\n"));
        println!("{n} rows as expected");
    }
}

#[test]
fn single_signing_authority() {
    let _g = serial();
    let (a, r, x, p) = (secp(11), secp(12), secp(13), secp(14));
    let q = slh(15);
    let mut t = Table::default();
    let base = World::new();
    let tx = || payment(&a.addr(), 100);

    let w = base.clone().root(&a.id(), 0, json!({}));
    t.row("S1 the master key, enabled", &single(tx(), &a), &w, "Valid", false);
    let w = base.clone().root(&a.id(), 0, json!({"RegularKey": r.addr()}));
    t.row("S2 the regular key (secp256k1)", &single(tx(), &r), &w, "Valid", false);
    t.row("S2b the master key, a regular key set", &single(tx(), &a), &w, "Valid", false);
    let w = base.clone().root(&a.id(), DISABLE_MASTER, json!({"RegularKey": r.addr()}));
    t.row("S3 the regular key, master disabled", &single(tx(), &r), &w, "Valid", false);
    t.row("S4 the master key, disabled", &single(tx(), &a), &w, "Invalid tefMASTER_DISABLED", false);
    t.row("S5 a random key, master disabled", &single(tx(), &x), &w, "Invalid tefBAD_AUTH", false);
    let w0 = base.clone().root(&a.id(), 0, json!({}));
    t.row("S6 a random key, no regular key", &single(tx(), &x), &w0, "Invalid tefBAD_AUTH", false);
    let wq = base.clone().root(&a.id(), DISABLE_MASTER, json!({"RegularKey": q.addr()}));
    let by_q = single(tx(), &q);
    t.row("S7 an SLH-DSA regular key, master disabled", &by_q, &wq, "Valid", false);
    t.row("S8 an SLH-DSA key, not the regular key", &by_q, &w, "Invalid tefBAD_AUTH", false);
    // checkSingleSign's PasskeyList branch: a key whose account ID is a listed passkey's (T:1704-1718).
    let wp = base.clone().root(&a.id(), DISABLE_MASTER, json!({})).passkeys(&a.id(), &[p.pk()]);
    t.row("S9 a PasskeyList key", &single(tx(), &p), &wp, "Valid", false);
    let wp2 = base.clone().root(&a.id(), DISABLE_MASTER, json!({})).passkeys(&a.id(), &[r.pk()]);
    t.row("S10 a key not in the PasskeyList", &single(tx(), &p), &wp2, "Invalid tefBAD_AUTH", false);

    // A pseudo-account (AMMID) signing with its own key: refused once BatchV1_1 is on (T:1206-1222); with every gate
    // off it is judged as any account; with the gates unknown, not decided.
    let amm = json!({"AMMID": h(&[0x33; 32])});
    let wa = base.clone().root(&a.id(), 0, amm);
    context::force_amendments(Some(vec![context::amendment_id("BatchV1_1")]));
    t.row("S11 a pseudo-account, BatchV1_1 on", &single(tx(), &a), &wa, "Invalid tefBAD_AUTH", false);
    context::force_amendments(Some(vec![]));
    t.row("S12 a pseudo-account, the gates off", &single(tx(), &a), &wa, "Valid", false);
    context::force_amendments(None);
    t.row("S13 a pseudo-account, the gates unknown", &single(tx(), &a), &wa, "Valid", true);
    t.finish();
}

#[test]
fn multi_signing_authority() {
    let _g = serial();
    let a = secp(21);
    let (s1, s2, s3, s4) = (secp(22), secp(23), secp(24), secp(25));
    let rk = secp(26);
    let mut t = Table::default();
    let tx = || payment(&a.addr(), 100);
    let base = World::new()
        .root(&a.id(), 0, json!({}))
        .root(&s1.id(), 0, json!({}))
        .root(&s2.id(), 0, json!({"RegularKey": rk.addr()}))
        .root(&s3.id(), DISABLE_MASTER, json!({}));
    let w = base.clone().signer_list(&a.id(), 2, &[(s1.id(), 1), (s2.id(), 1), (s3.id(), 1), (s4.id(), 1)]);

    t.row("M1 at the quorum", &multi(tx(), &[(s1.id(), &s1), (s2.id(), &s2)]), &w, "Valid", false);
    t.row("M2 below the quorum", &multi(tx(), &[(s1.id(), &s1)]), &w, "Invalid tefBAD_QUORUM", false);
    let stranger = secp(27);
    t.row(
        "M3 an unlisted signer",
        &multi(tx(), &[(s1.id(), &s1), (stranger.id(), &stranger)]),
        &w,
        "Invalid tefBAD_SIGNATURE",
        false,
    );
    t.row(
        "M4 no SignerList",
        &multi(tx(), &[(s1.id(), &s1), (s2.id(), &s2)]),
        &base,
        "Invalid tefNOT_MULTI_SIGNING",
        false,
    );
    t.row("M5 a signer's regular key", &multi(tx(), &[(s1.id(), &s1), (s2.id(), &rk)]), &w, "Valid", false);
    t.row(
        "M6 a key that is not the signer's",
        &multi(tx(), &[(s1.id(), &s1), (s2.id(), &stranger)]),
        &w,
        "Invalid tefBAD_SIGNATURE",
        false,
    );
    t.row(
        "M7 a signer's disabled master key",
        &multi(tx(), &[(s1.id(), &s1), (s3.id(), &s3)]),
        &w,
        "Invalid tefMASTER_DISABLED",
        false,
    );
    t.row("M8 a phantom signer's own key", &multi(tx(), &[(s1.id(), &s1), (s4.id(), &s4)]), &w, "Valid", false);
    let w3 = base.clone().signer_list(&a.id(), 3, &[(s1.id(), 2), (s2.id(), 1)]);
    t.row("M9 weights 2 + 1 at a quorum of 3", &multi(tx(), &[(s1.id(), &s1), (s2.id(), &s2)]), &w3, "Valid", false);
    t.row("M10 weight 2 below a quorum of 3", &multi(tx(), &[(s1.id(), &s1)]), &w3, "Invalid tefBAD_QUORUM", false);
    t.finish();
}

#[test]
fn batch_signers_and_what_is_not_decided() {
    let _g = serial();
    let (a, b, x) = (secp(31), secp(32), secp(33));
    let mut t = Table::default();
    let w = World::new().root(&a.id(), 0, json!({})).root(&b.id(), 0, json!({}));
    t.row("B1 a BatchSigner's own key", &batch(&a, &b.id(), &b), &w, "Valid", false);
    t.row("B2 a BatchSigner signed by another key", &batch(&a, &b.id(), &x), &w, "Invalid tefBAD_AUTH", false);
    let wa = World::new().root(&a.id(), 0, json!({}));
    t.row("B3 an uncreated BatchSigner's own key", &batch(&a, &b.id(), &b), &wa, "Valid", false);
    t.row("B4 an uncreated BatchSigner, another key", &batch(&a, &b.id(), &x), &wa, "Invalid tefBAD_AUTH", false);

    // A Delegate: checkPermission runs first and is not ported, so who may sign is not decided (a note, no refusal).
    let d = secp(34);
    let wd = World::new().root(&a.id(), 0, json!({})).root(&d.id(), 0, json!({}));
    let mut tx = payment(&a.addr(), 100);
    tx["Delegate"] = json!(d.addr());
    let blob = single(tx, &x);
    let (on, n) = judge(&blob, &wd, true);
    let (off, _) = judge(&blob, &wd, false);
    assert_eq!(on, off, "a Delegate: the check refuses nothing");
    if on == "Valid" {
        assert!(n.is_some_and(|n| n.contains("Delegate")), "a Delegate: the note says why");
    }
    t.finish();
}
