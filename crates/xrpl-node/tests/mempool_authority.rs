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

/// `tx` from `sender` with its second signature object in `field`, by one key or by `signers`: `prefix` is the
/// single form's, `multi_prefix` a signer list's (with fixCleanup3_4_0). The sender signs last.
fn cosigned(mut tx: Value, sender: &Key, field: &str, prefixes: (&[u8; 4], &[u8; 4]), signers: &[([u8; 20], &Key)], list: bool) -> Vec<u8> {
    tx["SigningPubKey"] = json!(h(sender.pk()));
    let data = DEFS.encode_for_signing(&tx).expect("encodes for signing");
    if list {
        let start = [&prefixes.1[..], &data[4..]].concat();
        let mut e: Vec<([u8; 20], Value)> = signers
            .iter()
            .map(|(a, k)| {
                let sig = k.sign(&[&start[..], &a[..]].concat());
                (*a, json!({"Signer": {"Account": addr(a), "SigningPubKey": h(k.pk()), "TxnSignature": h(&sig)}}))
            })
            .collect();
        e.sort_by(|x, y| x.0.cmp(&y.0));
        tx[field] = json!({"Signers": e.into_iter().map(|(_, v)| v).collect::<Vec<_>>()});
    } else {
        let k = signers[0].1;
        let sig = k.sign(&[&prefixes.0[..], &data[4..]].concat());
        tx[field] = json!({"SigningPubKey": h(k.pk()), "TxnSignature": h(&sig)});
    }
    single(tx, sender)
}

fn amendments(names: &[&str]) {
    context::force_amendments(Some(names.iter().map(|n| context::amendment_id(n)).collect()));
}

/// A sponsor (`checkSponsor`, `T:529-564`, then its signature by the same rules as the sender's, `T:1254-1270`). The
/// drill of 2026-12-23 (`places_drill.py`, rows SX): xrpld refuses another account's key, `tefBAD_AUTH`.
#[test]
fn sponsor_signing_authority() {
    let _g = serial();
    amendments(&["Sponsor", "fixCleanup3_4_0", "Beneficiary"]);
    let (a, s, x, rk, m1, m2) = (secp(41), slh(42), secp(43), secp(44), secp(45), slh(46));
    let tx = |flags: u32| {
        let mut t = payment(&a.addr(), 100);
        t["Sponsor"] = json!(s.addr());
        t["SponsorFlags"] = json!(flags);
        t
    };
    let by = |k: &Key| cosigned(tx(1), &a, "SponsorSignature", (b"SPN\0", b"SPM\0"), &[(s.id(), k)], false);
    let list = |l: &[([u8; 20], &Key)]| cosigned(tx(1), &a, "SponsorSignature", (b"SPN\0", b"SPM\0"), l, true);
    let base = World::new().root(&a.id(), 0, json!({}));
    let w = base.clone().root(&s.id(), 0, json!({}));
    let mut t = Table::default();
    t.row("P1 the sponsor's own key", &by(&s), &w, "Valid", false);
    t.row("P2 another account's key", &by(&x), &w, "Invalid tefBAD_AUTH", false);
    let wr = base.clone().root(&s.id(), 0, json!({"RegularKey": rk.addr()}));
    t.row("P3 the sponsor's regular key", &by(&rk), &wr, "Valid", false);
    let wd = base.clone().root(&s.id(), DISABLE_MASTER, json!({}));
    t.row("P4 the sponsor's disabled master key", &by(&s), &wd, "Invalid tefMASTER_DISABLED", false);
    let wl = w.clone().signer_list(&s.id(), 2, &[(m1.id(), 1), (m2.id(), 1)]);
    t.row("P5 the sponsor's signer list", &list(&[(m1.id(), &m1), (m2.id(), &m2)]), &wl, "Valid", false);
    t.row("P6 the same below its quorum", &list(&[(m1.id(), &m1)]), &wl, "Invalid tefBAD_QUORUM", false);
    t.row("P7 signers, and the sponsor has no list", &list(&[(m1.id(), &m1)]), &w, "Invalid tefNOT_MULTI_SIGNING", false);
    // P8, a sponsor with no account, is F19 below: the fee check says so too.
    let stranger = cosigned(tx(1), &x, "SponsorSignature", (b"SPN\0", b"SPM\0"), &[(s.id(), &s)], false);
    t.row("P9 a good sponsor, the sender's key is another's", &stranger, &w, "Invalid tefBAD_AUTH", false);

    // Without the sponsor's signature, a Sponsorship between the two must allow it.
    let sponsorship = |flags: u32| {
        let mut w = w.clone();
        let e = json!({"LedgerEntryType": "Sponsorship", "Owner": s.addr(), "Sponsee": a.addr(), "Flags": flags,
                       "OwnerNode": "0", "FeeAmount": "1000"});
        let key = sha512_half(&[&[0x00, 0x3E][..], &s.id()[..], &a.id()[..]].concat());
        w.entries.insert(key, DEFS.encode(&e).unwrap());
        w
    };
    let plain = |flags: u32| single(tx(flags), &a);
    t.row("P10 no signature, no Sponsorship", &plain(1), &w, "Held terNO_PERMISSION", false);
    t.row("P11 a Sponsorship", &plain(1), &sponsorship(0), "Valid", false);
    t.row("P12 one that wants a signature for the fee", &plain(1), &sponsorship(0x0001_0000), "Held terNO_PERMISSION", false);
    t.row("P13 the same, only the reserve is sponsored", &plain(2), &sponsorship(0x0001_0000), "Valid", false);
    t.row("P14 one that wants a signature for the reserve", &plain(3), &sponsorship(0x0002_0000), "Held terNO_PERMISSION", false);
    t.finish();
}

/// A loan's second party (`LoanSet::checkSign`, `LoanSet.cpp:227-253`): the Counterparty, or the broker's owner when none
/// is named. (The same drill, rows CX.)
#[test]
fn loan_counterparty_signing_authority() {
    let _g = serial();
    amendments(&["LendingProtocol", "SingleAssetVault", "MPTokensV1", "fixCleanup3_4_0", "Beneficiary"]);
    let (a, c, x, m) = (secp(51), slh(52), secp(53), secp(54));
    let broker = [0xAB; 32];
    let tx = |named: bool| {
        let mut t = json!({"TransactionType": "LoanSet", "Account": a.addr(), "LoanBrokerID": h(&broker),
                           "PrincipalRequested": "1000", "Fee": "100", "Sequence": 5, "Flags": 0});
        if named {
            t["Counterparty"] = json!(c.addr());
        }
        t
    };
    let p = (b"CPT\0", b"CPM\0");
    let by = |named: bool, k: &Key| cosigned(tx(named), &a, "CounterpartySignature", p, &[(c.id(), k)], false);
    let base = World::new().root(&a.id(), 0, json!({}));
    let w = base.clone().root(&c.id(), 0, json!({}));
    let mut wb = w.clone();
    let entry = json!({"LedgerEntryType": "LoanBroker", "Owner": c.addr(), "Account": addr(&[0x77; 20]), "Flags": 0,
                       "Sequence": 3, "LoanSequence": 1, "OwnerNode": "0", "VaultNode": "0", "VaultID": h(&[0xCD; 32])});
    wb.entries.insert(broker, DEFS.encode(&entry).unwrap());
    let mut t = Table::default();
    t.row("L1 the counterparty's own key", &by(true, &c), &w, "Valid", false);
    t.row("L2 another account's key", &by(true, &x), &w, "Invalid tefBAD_AUTH", false);
    t.row("L3 none named: the broker's owner", &by(false, &c), &wb, "Valid", false);
    t.row("L4 none named, another account's key", &by(false, &x), &wb, "Invalid tefBAD_AUTH", false);
    // The open ledger may hold the broker already.
    t.row("L5 none named, no such broker", &by(false, &c), &w, "Held temBAD_SIGNER", false);
    t.row("L6 the counterparty has no account", &by(true, &c), &base, "Held terNO_ACCOUNT", false);
    let list = cosigned(tx(true), &a, "CounterpartySignature", p, &[(m.id(), &m)], true);
    let wl = w.clone().signer_list(&c.id(), 1, &[(m.id(), 1)]);
    t.row("L7 the counterparty's signer list", &list, &wl, "Valid", false);
    t.row("L8 signers, and it has no list", &list, &w, "Invalid tefNOT_MULTI_SIGNING", false);
    t.finish();
}

/// Beneficiary on (AlphaNet `c755b98`: `Supported::Yes`; `checkSingleSign`'s fourth rule): the account's beneficiary signs
/// for it once the account has been silent for the TimeLock. Any other key stays refused: until 2026-12-23 the check
/// decided nothing here while the amendment was on, for the sender's own key too (`places_drill.py`, net PF's first run).
#[test]
fn beneficiary_signing_authority() {
    let _g = serial();
    let (a, b, x, p) = (secp(61), secp(62), secp(63), secp(64));
    let entry = |mut w: World| {
        let e = json!({"LedgerEntryType": "Beneficiary", "Account": a.addr(), "Beneficiary": b.addr(), "TimeLock": 600,
                       "Flags": 0, "OwnerNode": "0"});
        w.entries.insert(sha512_half(&[&[0x00, 0x46][..], &a.id()[..]].concat()), DEFS.encode(&e).unwrap());
        w
    };
    let last = |t: u32| entry(World::new().root(&a.id(), 0, json!({"LastInteraction": t})));
    let by = |k: &Key| single(payment(&a.addr(), 100), k);
    let mut t = Table::default();
    amendments(&["Beneficiary"]);
    xrpl_node::mempool::set_parent_close_time(Some(10_000));
    t.row("H1 another key, no beneficiary", &by(&x), &World::new().root(&a.id(), 0, json!({})), "Invalid tefBAD_AUTH", false);
    t.row("H2 another key, a beneficiary set", &by(&x), &last(1_000), "Invalid tefBAD_AUTH", false);
    t.row("H3 the beneficiary, the account silent", &by(&b), &last(1_000), "Valid", false);
    t.row("H4 the same, at the very second", &by(&b), &last(9_400), "Valid", false);
    t.row("H5 the same, a second early", &by(&b), &last(9_401), "Invalid tefBAD_AUTH", false);
    t.row("H6 no LastInteraction", &by(&b), &entry(World::new().root(&a.id(), 0, json!({}))), "Invalid tefBAD_AUTH", false);
    t.row("H7 the account's own key", &by(&a), &last(9_999), "Valid", false);
    t.row("H8 a passkey of the account", &by(&p), &last(9_999).passkeys(&a.id(), &[p.pk()]), "Valid", false);
    xrpl_node::mempool::set_parent_close_time(None);
    t.row("H9 the beneficiary, the time not known", &by(&b), &last(1_000), "Valid", true);
    t.row("H10 another key, the time not known", &by(&x), &last(1_000), "Invalid tefBAD_AUTH", false);
    context::force_amendments(None);
    t.row("H11 the beneficiary, the amendments not known", &by(&b), &last(1_000), "Valid", true);
    amendments(&["Quantum"]);
    t.row("H12 the beneficiary, the amendment off", &by(&b), &last(1_000), "Invalid tefBAD_AUTH", false);
    t.finish();
}

/// Who pays a sponsored transaction's fee (`getFeePayer`, `checkFee`, `accountReserve`): a Sponsorship's FeeAmount, at most
/// its MaxFee, even when the sponsor signed; without one the sponsor's XRP above its reserve; the sender when only the
/// reserve is sponsored. The same with the signing-authority check on or off. The fee is 100 drops, the reserve 1,000,000
/// and 200,000 for each object.
#[test]
fn who_pays_a_sponsored_fee() {
    let _g = serial();
    amendments(&["Sponsor", "fixCleanup3_4_0"]);
    let (a, s) = (secp(71), secp(72));
    let tx = |flags: u32| {
        let mut t = payment(&a.addr(), 100);
        t["Sponsor"] = json!(s.addr());
        t["SponsorFlags"] = json!(flags);
        t
    };
    let signed = |flags: u32| cosigned(tx(flags), &a, "SponsorSignature", (b"SPN\0", b"SPM\0"), &[(s.id(), &s)], false);
    let world = |sender: u64, sponsor: Value| {
        World::new().root(&a.id(), 0, json!({"Balance": sender.to_string()})).root(&s.id(), 0, sponsor)
    };
    let prepaid = |mut w: World, extra: Value| {
        let mut e = json!({"LedgerEntryType": "Sponsorship", "Owner": s.addr(), "Sponsee": a.addr(), "Flags": 0, "OwnerNode": "0"});
        for (k, v) in extra.as_object().unwrap() {
            e[k] = v.clone();
        }
        let key = sha512_half(&[&[0x00, 0x3E][..], &s.id()[..], &a.id()[..]].concat());
        w.entries.insert(key, DEFS.encode(&e).unwrap());
        w
    };
    let rich = || world(0, json!({}));
    let (ok, poor) = ("Valid", "Held terINSUF_FEE_B");
    let owns = |n: u64, xrp: u64| json!({"OwnerCount": n, "Balance": xrp.to_string()});
    let counts = |xrp: u64| json!({"OwnerCount": 2, "SponsoredOwnerCount": 1, "SponsoringOwnerCount": 3, "Balance": xrp.to_string()});
    let accounts = |xrp: u64| json!({"Sponsor": addr(&[0x55; 20]), "SponsoringAccountCount": 2, "Balance": xrp.to_string()});
    let rows: Vec<(&str, Vec<u8>, World, &str)> = vec![
        ("F1 the sponsor's reserve and the fee", signed(1), world(0, owns(0, 1_000_100)), ok),
        ("F2 a drop less", signed(1), world(0, owns(0, 1_000_099)), poor),
        ("F3 with two objects", signed(1), world(0, owns(2, 1_400_100)), ok),
        ("F4 a drop less", signed(1), world(0, owns(2, 1_400_099)), poor),
        ("F5 two objects, one sponsored, and it sponsors three", signed(1), world(0, counts(1_800_100)), ok),
        ("F6 a drop less", signed(1), world(0, counts(1_800_099)), poor),
        ("F7 a sponsored account that sponsors two", signed(1), world(0, accounts(2_000_100)), ok),
        ("F8 a drop less", signed(1), world(0, accounts(2_000_099)), poor),
        ("F9 less than its reserve", signed(1), world(1_000_000_000, owns(0, 500)), poor),
        ("F10 prepaid, the fee exactly", single(tx(1), &a), prepaid(rich(), json!({"FeeAmount": "100"})), ok),
        ("F11 prepaid, a drop less", single(tx(1), &a), prepaid(rich(), json!({"FeeAmount": "99"})), poor),
        ("F12 prepaid, MaxFee the fee", single(tx(1), &a), prepaid(rich(), json!({"FeeAmount": "5000", "MaxFee": "100"})), ok),
        ("F13 prepaid, MaxFee a drop less", single(tx(1), &a), prepaid(rich(), json!({"FeeAmount": "5000", "MaxFee": "99"})), poor),
        ("F14 a Sponsorship without FeeAmount", single(tx(1), &a), prepaid(rich(), json!({})), poor),
        ("F15 signed, but the Sponsorship pays", signed(1), prepaid(rich(), json!({"FeeAmount": "99"})), poor),
        ("F16 only the reserve is sponsored: the sender pays", signed(2), world(100, json!({})), ok),
        ("F17 the sender a drop short", signed(2), world(99, json!({})), poor),
        ("F18 the same, whatever the Sponsorship holds", signed(2), prepaid(world(100, json!({})), json!({"FeeAmount": "1"})), ok),
        ("F19 the sponsor has no account", signed(1), World::new().root(&a.id(), 0, json!({})), "Held terNO_ACCOUNT"),
    ];
    let mut bad = Vec::new();
    for (name, blob, w, want) in &rows {
        for on in [true, false] {
            let (got, _) = judge(blob, w, on);
            if got != *want {
                bad.push(format!("{name} (authority {on}): {got}, want {want}"));
            }
        }
    }
    done();
    assert!(bad.is_empty(), "{} of {} rows differ:\n{}", bad.len(), 2 * rows.len(), bad.join("\n"));
}

// ---- AlphaNet's own types, and the second party's signature on them -------------------------------------------------

/// AlphaNet `c755b98`'s types that the engine has no rules of its own for, by the amendment that gates them (read from
/// its `transactions.macro`). Until 2026-12-23 the engine answered "Invalid transaction type" to each.
const ALPHANET_TYPES: &[(&str, &[&str])] = &[
    ("SmartContract", &["ContractCreate", "ContractModify", "ContractDelete", "ContractClawback", "ContractUserDelete", "ContractCall"]),
    ("Beneficiary", &["BeneficiarySet"]),
    ("TokenIssuance", &["TokenIssuanceCreate", "TokenIssuanceSet", "TokenIssuanceDestroy", "TokenConvert"]),
    ("Repo", &["RepoCreate", "RepoAccept", "RepoCancel", "RepoClose", "RepoDefault"]),
    ("Firewall", &["FirewallSet", "FirewallDelete", "WithdrawPreauth"]),
    ("CouponPayments", &["CouponScheduleCreate", "CouponScheduleSet", "CouponScheduleDelete", "CouponClaim", "CouponPay"]),
    ("TokenPaychan", &["PaymentChannelClawback"]),
    ("Subscription", &["SubscriptionSet", "SubscriptionCancel", "SubscriptionClaim"]),
    ("AMMCurves", &["AMMCollectFees", "AMMPositionTransfer", "AMMBinCreate", "AMMBinDestroy"]),
    ("PerpetualFutures", &["PerpExchangeSet", "PerpExchangeDelete", "PerpMarketSet", "PerpMarketDelete", "MarginDeposit",
                           "MarginWithdraw", "PerpOrderCreate", "PerpOrderCancel", "PerpLiquidate", "PerpRefresh"]),
    ("FirewallLimits", &["FirewallLimitSet"]),
    ("StructuredCredit", &["LoanTransfer"]),
    ("ManagedVault", &["VaultManagerSet", "VaultTrade", "VaultMark", "VaultManagerCover", "VaultManagerClaim", "VaultManagerDelete"]),
    ("Options", &["OptionPairCreate", "OptionCreate", "OptionSettle"]),
];

const CPT: (&[u8; 4], &[u8; 4]) = (b"CPT\0", b"CPM\0");

/// A transaction of type `kind` from `k`, sequence 5, with `extra` fields.
fn typed(kind: &str, k: &Key, fee: u64, extra: Value) -> Value {
    let mut t = json!({"TransactionType": kind, "Account": k.addr(), "Fee": fee.to_string(), "Sequence": 5, "Flags": 0});
    for (n, v) in extra.as_object().unwrap() {
        t[n] = v.clone();
    }
    t
}

/// The whole reason of a refusal, not its code alone.
fn reason(blob: &[u8], w: &World) -> String {
    set_signing_authority(true);
    let (r, _, _, _) = validate_transaction_predicted(blob, &|k: &[u8; 32]| w.entries.get(k).cloned());
    match r {
        ValidationResult::Valid => "Valid".into(),
        ValidationResult::Invalid(s) | ValidationResult::Held(s) => s,
    }
}

/// Every type AlphaNet has is judged by its rules: `temDISABLED` while its amendment is off, and never refused for its
/// number. On `xrplf/quantum`'s rules, which have none of them, the number is the refusal.
#[test]
fn alphanets_own_types_are_not_refused_for_their_number() {
    let _g = serial();
    let a = secp(81);
    let w = World::new().root(&a.id(), 0, json!({}));
    let all: Vec<&str> = ALPHANET_TYPES.iter().map(|(n, _)| *n).chain(["fixCleanup3_4_0"]).collect();
    let mut bad = Vec::new();
    let mut n = 0;
    for (amendment, kinds) in ALPHANET_TYPES {
        for kind in *kinds {
            n += 1;
            let t = typed(kind, &a, 1_000_000, json!({}));
            // Two of them must carry the second signature.
            let blob = if matches!(*kind, "FirewallDelete" | "WithdrawPreauth") {
                cosigned(t, &a, "CounterpartySignature", CPT, &[(a.id(), &a)], false)
            } else {
                single(t, &a)
            };
            amendments(&all);
            let on = reason(&blob, &w);
            if on.contains("invalidTransaction") || on.starts_with("temDISABLED") {
                bad.push(format!("{kind}, all on: {on}"));
            }
            let without: Vec<&str> = all.iter().filter(|x| *x != amendment).copied().collect();
            amendments(&without);
            let off = reason(&blob, &w);
            if !off.starts_with("temDISABLED") {
                bad.push(format!("{kind}, {amendment} off: {off}"));
            }
            pq::force_profile(Some(Profile::Quantum));
            let elsewhere = reason(&blob, &w);
            pq::force_profile(Some(Profile::AlphaNet));
            if !elsewhere.starts_with("invalidTransaction") {
                bad.push(format!("{kind}, xrplf/quantum's rules: {elsewhere}"));
            }
        }
    }
    done();
    assert_eq!(n, 53);
    assert!(bad.is_empty(), "{} differ:\n{}", bad.len(), bad.join("\n"));
}

/// Where a CounterpartySignature may stand (`transactions.macro`): nine types take one, two of them must have it; every
/// other type refuses it as it is built. The three classic types take one only with the Firewall's amendments.
#[test]
fn where_a_counterparty_signature_may_stand() {
    let _g = serial();
    let (a, c) = (secp(82), secp(83));
    let w = World::new().root(&a.id(), 0, json!({})).root(&c.id(), 0, json!({}));
    let co = |t: Value| cosigned(t, &a, "CounterpartySignature", CPT, &[(c.id(), &c)], false);
    let regkey = || typed("SetRegularKey", &a, 100, json!({"RegularKey": c.addr()}));
    let delegate = || typed("DelegateSet", &a, 100, json!({"Authorize": c.addr(), "Permissions": []}));
    let mut bad = Vec::new();
    let mut row = |name: &str, blob: &[u8], want: &str| {
        let got = reason(blob, &w);
        if !got.starts_with(want) {
            bad.push(format!("{name}: {got}, want {want}"));
        }
    };
    let misplaced = "invalidTransaction: CounterpartySignature is not a field";
    let on = ["Firewall", "FirewallLimits", "PermissionDelegationV1_1", "fixCleanup3_4_0"];
    amendments(&on);
    row("a Payment", &co(payment(&a.addr(), 100)), misplaced);
    row("an AccountSet", &co(typed("AccountSet", &a, 100, json!({}))), misplaced);
    row("a SetRegularKey", &co(regkey()), "Valid");
    row("a DelegateSet", &co(delegate()), "Valid");
    for kind in ["FirewallDelete", "WithdrawPreauth"] {
        let t = typed(kind, &a, 100, json!({"FirewallID": h(&[7; 32])}));
        row(kind, &single(t, &a), "invalidTransaction: Field 'CounterpartySignature' is required but missing.");
    }
    let create = typed("FirewallSet", &a, 100, json!({"Counterparty": c.addr(), "Backup": addr(&[0x66; 20])}));
    row("a new firewall", &single(create.clone(), &a), "Valid");
    row("a new firewall, with a second signature", &co(create), "temMALFORMED");
    amendments(&["PermissionDelegationV1_1", "fixCleanup3_4_0"]);
    row("a SetRegularKey, Firewall off", &co(regkey()), "temDISABLED");
    amendments(&["Firewall", "PermissionDelegationV1_1", "fixCleanup3_4_0"]);
    row("a DelegateSet, FirewallLimits off", &co(delegate()), "temDISABLED");
    amendments(&["FirewallLimits", "fixCleanup3_4_0"]);
    let limit = typed("FirewallLimitSet", &a, 100, json!({"Asset": {"currency": "XRP"}, "LimitAmount": "5", "Period": 3600}));
    row("a FirewallLimitSet, Firewall off", &co(limit), "temDISABLED");
    amendments(&on);
    pq::force_profile(Some(Profile::Quantum));
    row("a SetRegularKey, xrplf/quantum's rules", &co(regkey()), misplaced);
    done();
    assert!(bad.is_empty(), "{} differ:\n{}", bad.len(), bad.join("\n"));
}

/// `LoanTransfer::checkSign`: the second signature is the other broker owner's (the seller's when the buyer sends), or the
/// Counterparty's when one is named; whether one is needed is a later rule, which takes the fee.
#[test]
fn loan_transfer_signing_authority() {
    let _g = serial();
    amendments(&["StructuredCredit", "LendingProtocol", "SingleAssetVault", "fixCleanup3_4_0"]);
    let (s, b, x, m) = (secp(91), secp(92), secp(93), secp(94));
    let (loan, selling, buying) = ([0xA1; 32], [0xA2; 32], [0xA3; 32]);
    let tx = |from: &Key, named: Option<&Key>| {
        let mut t = typed("LoanTransfer", from, 100, json!({"LoanID": h(&loan), "LoanBrokerID": h(&buying)}));
        if let Some(c) = named {
            t["Counterparty"] = json!(c.addr());
        }
        t
    };
    let by = |from: &Key, named: Option<&Key>, k: &Key| cosigned(tx(from, named), from, "CounterpartySignature", CPT, &[(k.id(), k)], false);
    let mut none = World::new();
    for k in [&s, &b, &x] {
        none = none.root(&k.id(), 0, json!({}));
    }
    let mut w = none.clone();
    for (id, owner) in [(selling, &s), (buying, &b)] {
        let e = json!({"LedgerEntryType": "LoanBroker", "Owner": owner.addr(), "Account": addr(&[0x77; 20]), "Flags": 0,
                       "Sequence": 3, "LoanSequence": 1, "OwnerNode": "0", "VaultNode": "0", "VaultID": h(&[0xCD; 32])});
        w.entries.insert(id, DEFS.encode(&e).unwrap());
    }
    let e = json!({"LedgerEntryType": "Loan", "Borrower": x.addr(), "LoanBrokerID": h(&selling), "Flags": 0, "LoanSequence": 1});
    w.entries.insert(loan, DEFS.encode(&e).unwrap());
    let mut t = Table::default();
    t.row("T1 the seller sends, the buyer signs", &by(&s, None, &b), &w, "Valid", false);
    t.row("T2 the buyer sends, the seller signs", &by(&b, None, &s), &w, "Valid", false);
    t.row("T3 the seller sends, another account signs", &by(&s, None, &x), &w, "Invalid tefBAD_AUTH", false);
    t.row("T4 the buyer sends and signs twice", &by(&b, None, &b), &w, "Invalid tefBAD_AUTH", false);
    t.row("T5 a named third account signs (tecNO_PERMISSION later)", &by(&s, Some(&x), &x), &w, "Valid", false);
    t.row("T6 the buyer named, another account signs", &by(&s, Some(&b), &x), &w, "Invalid tefBAD_AUTH", false);
    t.row("T7 no second signature (tecNO_PERMISSION later)", &single(tx(&s, None), &s), &w, "Valid", false);
    t.row("T8 neither owner sends: the seller is the other", &by(&x, None, &s), &w, "Valid", false);
    let list = cosigned(tx(&s, None), &s, "CounterpartySignature", CPT, &[(m.id(), &m)], true);
    t.row("T9 the buyer's signer list", &list, &w.clone().signer_list(&b.id(), 1, &[(m.id(), 1)]), "Valid", false);
    t.row("T10 signers, and the buyer has no list", &list, &w, "Invalid tefNOT_MULTI_SIGNING", false);
    // A loan or broker this ledger does not hold may be in the open ledger already.
    t.row("T11 no such loan", &by(&s, None, &b), &none, "Held temBAD_SIGNER", false);
    t.finish();
}

/// An account's firewall: its counterparty, its backup, and `extra` fields.
fn firewall(mut w: World, owner: &Key, counterparty: &Key, extra: Value) -> World {
    let mut e = json!({"LedgerEntryType": "Firewall", "Owner": owner.addr(), "Counterparty": counterparty.addr(),
                       "Backup": addr(&[0x66; 20]), "Flags": 0, "OwnerNode": "0"});
    for (k, v) in extra.as_object().unwrap() {
        e[k] = v.clone();
    }
    w.entries.insert(firewall_key(owner), DEFS.encode(&e).unwrap());
    w
}

fn firewall_key(owner: &Key) -> [u8; 32] {
    sha512_half(&[&[0x00, 0x55][..], &owner.id()[..]].concat())
}

/// The Firewall's own types (`FirewallSet`, `FirewallDelete`, `WithdrawPreauth`, `FirewallLimitSet`, each in its preclaim):
/// the second signature is the counterparty's the ledger's firewall names, not one the transaction names; a check that
/// takes the fee (a `tec`) comes before it.
#[test]
fn firewall_counterparty_signing_authority() {
    let _g = serial();
    amendments(&["Firewall", "FirewallLimits", "fixCleanup3_4_0"]);
    let (a, c, x, n, m) = (secp(101), secp(102), secp(103), secp(104), secp(105));
    let id = h(&firewall_key(&a));
    let mut plain = World::new();
    for k in [&a, &c, &x, &n] {
        plain = plain.root(&k.id(), 0, json!({}));
    }
    let w = firewall(plain.clone(), &a, &c, json!({}));
    let co = |t: Value, k: &Key| cosigned(t, &a, "CounterpartySignature", CPT, &[(k.id(), k)], false);
    let set = |extra: Value| {
        let mut t = typed("FirewallSet", &a, 100, extra);
        t["FirewallID"] = json!(id);
        t
    };
    let bad = "Invalid tefBAD_AUTH";
    let mut t = Table::default();
    let create = typed("FirewallSet", &a, 100, json!({"Counterparty": c.addr(), "Backup": x.addr()}));
    t.row("U1 a new firewall needs no second signature", &single(create, &a), &plain, "Valid", false);
    let max = || set(json!({"MaxFee": "5000"}));
    t.row("U2 a change, the counterparty signs", &co(max(), &c), &w, "Valid", false);
    t.row("U3 a change, another account signs", &co(max(), &x), &w, bad, false);
    let hand = || set(json!({"Counterparty": n.addr()}));
    t.row("U4 a new counterparty, the old one signs", &co(hand(), &c), &w, "Valid", false);
    t.row("U5 a new counterparty signs for itself", &co(hand(), &n), &w, bad, false);
    t.row("U6 a change nobody else signed", &single(max(), &a), &w, "Invalid temBAD_SIGNER", false);
    t.row("U7 the owner alone may refuse unlisted assets", &single(set(json!({"UnlistedAssets": 1})), &a), &w, "Valid", false);
    t.row("U8 the same with another change", &single(set(json!({"UnlistedAssets": 1, "MaxFee": "5000"})), &a), &w,
          "Invalid temBAD_SIGNER", false);
    t.row("U9 no such firewall (tecNO_TARGET first)", &co(max(), &x), &plain, "Valid", false);
    let mut theirs = plain.clone();
    let e = firewall(plain.clone(), &x, &c, json!({})).entries[&firewall_key(&x)].clone();
    theirs.entries.insert(firewall_key(&a), e);
    t.row("U10 another account's (tecNO_PERMISSION first)", &co(max(), &x), &theirs, "Valid", false);
    t.row("U11 the counterparty it has (tecDUPLICATE first)", &co(set(json!({"Counterparty": c.addr()})), &x), &w, "Valid", false);
    t.row("U12 one with no account (tecNO_DST first)", &co(set(json!({"Counterparty": m.addr()})), &x), &w, "Valid", false);
    let list = cosigned(max(), &a, "CounterpartySignature", CPT, &[(m.id(), &m)], true);
    t.row("U13 the counterparty's signer list", &list, &w.clone().signer_list(&c.id(), 1, &[(m.id(), 1)]), "Valid", false);
    t.row("U14 signers, and it has no list", &list, &w, "Invalid tefNOT_MULTI_SIGNING", false);

    let pq = slh(106);
    let guarded = firewall(plain.clone().root(&pq.id(), 0, json!({})), &a, &pq, json!({}));
    t.row("U15 a counterparty with an SLH-DSA key", &co(max(), &pq), &guarded, "Valid", false);

    let del = || typed("FirewallDelete", &a, 100, json!({"FirewallID": id}));
    t.row("D1 the counterparty signs", &co(del(), &c), &w, "Valid", false);
    t.row("D2 another account signs", &co(del(), &x), &w, bad, false);
    t.row("D3 no such firewall", &co(del(), &x), &plain, "Valid", false);

    let pre = |f: &str, who: &Key| typed("WithdrawPreauth", &a, 100, json!({"FirewallID": id, f: who.addr()}));
    let preauth = |mut w: World, who: &Key, tag: u32| {
        let e = json!({"LedgerEntryType": "WithdrawPreauth", "Account": a.addr(), "Authorize": who.addr(), "Flags": 0, "OwnerNode": "0"});
        w.entries.insert(sha512_half(&[&[0x00, 0x57][..], &a.id()[..], &who.id()[..], &tag.to_be_bytes()].concat()), DEFS.encode(&e).unwrap());
        w
    };
    t.row("W1 the counterparty signs", &co(pre("Authorize", &n), &c), &w, "Valid", false);
    t.row("W2 another account signs", &co(pre("Authorize", &n), &x), &w, bad, false);
    t.row("W3 no such account (tecNO_TARGET first)", &co(pre("Authorize", &m), &x), &w, "Valid", false);
    t.row("W4 allowed already (tecDUPLICATE first)", &co(pre("Authorize", &n), &x), &preauth(w.clone(), &n, 0), "Valid", false);
    t.row("W5 allowed with another tag", &co(pre("Authorize", &n), &x), &preauth(w.clone(), &n, 9), bad, false);
    t.row("W6 not allowed yet (tecNO_ENTRY first)", &co(pre("Unauthorize", &n), &x), &w, "Valid", false);
    t.row("W7 taken back, another account signs", &co(pre("Unauthorize", &n), &x), &preauth(w.clone(), &n, 0), bad, false);
    t.row("W8 no firewall (tecNO_TARGET first)", &co(pre("Authorize", &n), &x), &plain, "Valid", false);
    let mut other = pre("Authorize", &n);
    other["FirewallID"] = json!(h(&[9; 32]));
    t.row("W9 another firewall's ID (tecNO_PERMISSION first)", &co(other, &x), &w, "Valid", false);

    let limit = |extra: Value| typed("FirewallLimitSet", &a, 100, extra);
    let xrp = || limit(json!({"Asset": {"currency": "XRP"}, "LimitAmount": "5000000", "Period": 3600}));
    t.row("M1 the counterparty signs", &co(xrp(), &c), &w, "Valid", false);
    t.row("M2 another account signs", &co(xrp(), &x), &w, bad, false);
    t.row("M3 no firewall (tecNO_TARGET first)", &co(xrp(), &x), &plain, "Valid", false);
    t.row("M4 nobody else signed: loosening or not is not decided", &single(xrp(), &a), &w, "Valid", true);
    let mut gone = limit(json!({"Asset": {"currency": "XRP"}}));
    gone["Flags"] = json!(1);
    t.row("M5 no limit to delete (tecNO_ENTRY first)", &co(gone.clone(), &x), &w, "Valid", false);
    let held = json!({"FirewallLimit": {"LimitAmount": "9", "Period": 3600, "Spent": "0", "StartDate": 0}});
    t.row("M6 one to delete", &co(gone, &x), &firewall(plain.clone().root(&a.id(), 0, held), &a, &c, json!({})), bad, false);
    let usd = json!({"currency": "USD", "issuer": n.addr()});
    let iou = || limit(json!({"Asset": usd, "LimitAmount": {"currency": "USD", "issuer": n.addr(), "value": "5"}, "Period": 3600}));
    t.row("M7 no line of the asset (tecNO_LINE first)", &co(iou(), &x), &w, "Valid", false);
    let line = |flags: u32| {
        let (lo, hi) = if a.id() < n.id() { (&a, &n) } else { (&n, &a) };
        let mut usd20 = [0u8; 20];
        usd20[12..15].copy_from_slice(b"USD");
        let e = json!({"LedgerEntryType": "RippleState", "Flags": flags,
                       "Balance": {"currency": "USD", "issuer": "rrrrrrrrrrrrrrrrrrrrBZbvji", "value": "0"},
                       "LowLimit": {"currency": "USD", "issuer": lo.addr(), "value": "0"},
                       "HighLimit": {"currency": "USD", "issuer": hi.addr(), "value": "0"}});
        let mut w = w.clone();
        w.entries.insert(keylet::ripple_state_key(&a.id(), &n.id(), &usd20).0, DEFS.encode(&e).unwrap());
        w
    };
    let (mine, peers) = if a.id() < n.id() { (0x0001_0000, 0x0002_0000) } else { (0x0002_0000, 0x0001_0000) };
    t.row("M8 a line that is the peer's alone (tecNO_LINE first)", &co(iou(), &x), &line(peers), "Valid", false);
    t.row("M9 the account's line, another account signs", &co(iou(), &x), &line(mine), bad, false);
    t.row("M10 the account's line, the counterparty signs", &co(iou(), &c), &line(mine), "Valid", false);
    let mut token = [0u8; 24];
    token[..4].copy_from_slice(&7u32.to_be_bytes());
    token[4..].copy_from_slice(&n.id());
    let mpt = || {
        let asset = json!({"mpt_issuance_id": h(&token)});
        limit(json!({"Asset": asset, "LimitAmount": {"mpt_issuance_id": h(&token), "value": "5"}, "Period": 3600}))
    };
    t.row("M11 none of the token (tecOBJECT_NOT_FOUND first)", &co(mpt(), &x), &w, "Valid", false);
    let mut holds = w.clone();
    let e = json!({"LedgerEntryType": "MPToken", "Account": a.addr(), "MPTokenIssuanceID": h(&token), "Flags": 0, "OwnerNode": "0"});
    holds.entries.insert(keylet::mptoken_key(&keylet::mpt_issuance_key(&token), &a.id()).0, DEFS.encode(&e).unwrap());
    t.row("M12 it holds the token, another account signs", &co(mpt(), &x), &holds, bad, false);
    t.finish();
}

/// `Transactor::checkFirewall`, for the three classic types that change who may sign: behind a firewall a new RegularKey, a
/// SignerList and a permission the delegate does not have need the counterparty's signature.
#[test]
fn key_changes_behind_a_firewall() {
    let _g = serial();
    let on = ["Firewall", "FirewallLimits", "PermissionDelegationV1_1", "fixCleanup3_4_0"];
    amendments(&on);
    let (a, c, x, d) = (secp(111), secp(112), secp(113), secp(114));
    let mut plain = World::new();
    for k in [&a, &c, &x, &d] {
        plain = plain.root(&k.id(), 0, json!({}));
    }
    let w = firewall(plain.clone(), &a, &c, json!({}));
    let co = |t: Value, k: &Key| cosigned(t, &a, "CounterpartySignature", CPT, &[(k.id(), k)], false);
    let regkey = || typed("SetRegularKey", &a, 100, json!({"RegularKey": d.addr()}));
    let list = || {
        typed("SignerListSet", &a, 100,
              json!({"SignerQuorum": 1, "SignerEntries": [{"SignerEntry": {"Account": d.addr(), "SignerWeight": 1}}]}))
    };
    let grants = |p: &[u32]| -> Value { p.iter().map(|v| json!({"Permission": {"PermissionValue": v}})).collect() };
    let delegate = |p: &[u32]| typed("DelegateSet", &a, 100, json!({"Authorize": d.addr(), "Permissions": grants(p)}));
    let holds = |p: &[u32]| {
        let mut w = w.clone();
        let e = json!({"LedgerEntryType": "Delegate", "Account": a.addr(), "Authorize": d.addr(), "Permissions": grants(p),
                       "Flags": 0, "OwnerNode": "0"});
        w.entries.insert(sha512_half(&[&[0x00, 0x45][..], &a.id()[..], &d.id()[..]].concat()), DEFS.encode(&e).unwrap());
        w
    };
    let (bad, blocked) = ("Invalid tefBAD_AUTH", "Invalid tefFIREWALL_BLOCK");
    let mut t = Table::default();
    for (kind, tx) in [("a SetRegularKey", &regkey as &dyn Fn() -> Value), ("a SignerListSet", &list)] {
        t.row(&format!("K1 {kind}, no firewall"), &single(tx(), &a), &plain, "Valid", false);
        t.row(&format!("K2 {kind}, no firewall: whoever signed second"), &co(tx(), &x), &plain, "Valid", false);
        t.row(&format!("K3 {kind}, nobody else signed"), &single(tx(), &a), &w, blocked, false);
        t.row(&format!("K4 {kind}, the counterparty signs"), &co(tx(), &c), &w, "Valid", false);
        t.row(&format!("K5 {kind}, another account signs"), &co(tx(), &x), &w, bad, false);
    }
    t.row("G1 a new permission, nobody else signed", &single(delegate(&[1]), &a), &w, blocked, false);
    t.row("G2 a new permission, the counterparty signs", &co(delegate(&[1]), &c), &w, "Valid", false);
    t.row("G3 a new permission, another account signs", &co(delegate(&[1]), &x), &w, bad, false);
    t.row("G4 one of the two it has", &single(delegate(&[1]), &a), &holds(&[1, 2]), "Valid", false);
    t.row("G5 one it has and a new one", &single(delegate(&[1, 3]), &a), &holds(&[1, 2]), blocked, false);
    t.row("G6 all taken back", &single(delegate(&[]), &a), &holds(&[1, 2]), "Valid", false);
    t.row("G7 all taken back, another account signs too", &co(delegate(&[]), &x), &holds(&[1, 2]), bad, false);
    amendments(&["Firewall", "PermissionDelegationV1_1", "fixCleanup3_4_0"]);
    t.row("G8 a new permission, FirewallLimits off", &single(delegate(&[1]), &a), &w, "Valid", false);
    t.finish();
}

/// Each signer of the second signature adds a base fee (`calculateCounterpartyFee`, `LoanTransfer::calculateBaseFee`), for
/// SetRegularKey's free key too; AMMBinCreate and OptionPairCreate cost an owner reserve, a contract at least that more.
#[test]
fn what_a_second_signature_costs() {
    let _g = serial();
    amendments(&["Firewall", "FirewallLimits", "StructuredCredit", "AMMCurves", "Options", "SmartContract", "Beneficiary",
                 "PermissionDelegationV1_1", "fixCleanup3_4_0"]);
    let (a, c, m1, m2) = (secp(121), secp(122), secp(123), secp(124));
    let w = World::new().root(&a.id(), 0, json!({})).root(&c.id(), 0, json!({}));
    let spent = World::new().root(&a.id(), 0x0001_0000, json!({})).root(&c.id(), 0, json!({}));
    let signed = |kind: &str, seconds: usize, extra: &Value, fee: u64| {
        let t = typed(kind, &a, fee, extra.clone());
        match seconds {
            0 => single(t, &a),
            1 => cosigned(t, &a, "CounterpartySignature", CPT, &[(c.id(), &c)], false),
            _ => cosigned(t, &a, "CounterpartySignature", CPT, &[(m1.id(), &m1), (m2.id(), &m2)], true),
        }
    };
    let id = json!({"FirewallID": h(&[7; 32])});
    // (the type, its second signers, its fields, the ledger, the fee due)
    let rows: Vec<(&str, usize, Value, &World, u64)> = vec![
        ("FirewallSet", 1, id.clone(), &w, 20),
        ("FirewallDelete", 1, id.clone(), &w, 20),
        ("FirewallDelete", 2, id, &w, 30),
        ("WithdrawPreauth", 1, json!({"FirewallID": h(&[7; 32]), "Authorize": c.addr()}), &w, 20),
        ("FirewallLimitSet", 1, json!({"Asset": {"currency": "XRP"}}), &w, 20),
        ("LoanTransfer", 2, json!({"LoanID": h(&[1; 32]), "LoanBrokerID": h(&[2; 32])}), &w, 30),
        ("SignerListSet", 1, json!({"SignerQuorum": 0}), &w, 20),
        ("DelegateSet", 1, json!({"Authorize": c.addr(), "Permissions": []}), &w, 20),
        // Its free key, then the free key spent.
        ("SetRegularKey", 1, json!({}), &w, 10),
        ("SetRegularKey", 1, json!({}), &spent, 20),
        ("AMMBinCreate", 0, json!({}), &w, 200_000),
        ("OptionPairCreate", 0, json!({}), &w, 200_000),
        ("ContractCreate", 0, json!({}), &w, 200_010),
        ("BeneficiarySet", 0, json!({}), &w, 10),
    ];
    let mut bad = Vec::new();
    for (kind, seconds, extra, w, due) in &rows {
        for (fee, want) in [(*due - 1, "Held telINSUF_FEE_P"), (*due, "Valid")] {
            let (got, _) = judge(&signed(kind, *seconds, extra, fee), w, false);
            if got != want {
                bad.push(format!("{kind}, {seconds} second signers, {fee} drops: {got}, want {want}"));
            }
        }
    }
    done();
    assert!(bad.is_empty(), "{} differ:\n{}", bad.len(), bad.join("\n"));
}

/// The Firewall's own types are never inside a Batch (each `preflight`: the second signature cannot be carried there); others
/// of AlphaNet's types may be.
#[test]
fn the_firewalls_types_inside_a_batch() {
    let _g = serial();
    amendments(&["BatchV1_1", "LendingProtocolV1_2", "Firewall", "FirewallLimits", "Beneficiary", "fixCleanup3_4_0"]);
    let a = secp(131);
    let w = World::new().root(&a.id(), 0, json!({}));
    let inside = |kind: &str, extra: Value| {
        let one = |kind: &str, seq: u32, extra: Value| {
            let mut t = typed(kind, &a, 0, extra);
            (t["Sequence"], t["Flags"], t["SigningPubKey"]) = (json!(seq), json!(0x4000_0000u32), json!(""));
            json!({"RawTransaction": t})
        };
        let pay = json!({"Destination": addr(&[0x99; 20]), "Amount": "1000000"});
        let raw = [one("Payment", 6, pay), one(kind, 7, extra)];
        let mut t = typed("Batch", &a, 1_000, json!({"RawTransactions": raw}));
        t["Flags"] = json!(0x0001_0000u32);
        single(t, &a)
    };
    let id = h(&firewall_key(&a));
    let got: Vec<String> = [
        inside("BeneficiarySet", json!({"Beneficiary": addr(&[0x66; 20]), "TimeLock": 5})),
        inside("FirewallSet", json!({"FirewallID": id, "MaxFee": "5000"})),
        inside("FirewallLimitSet", json!({"Asset": {"currency": "XRP"}, "LimitAmount": "5", "Period": 3600})),
    ]
    .iter()
    .map(|b| judge(b, &w, false).0)
    .collect();
    done();
    assert_eq!(got, ["Valid", "Invalid temINVALID_INNER_BATCH", "Invalid temINVALID_INNER_BATCH"]);
}
