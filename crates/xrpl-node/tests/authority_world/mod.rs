//! What the tests of who may sign share (`mempool_authority.rs`, `mempool_firewall.rs`): keys, transactions signed by one key,
//! by a list and by a second party, ledger entries, and the table of rows judged with the check on and off.
#![allow(dead_code)]

pub mod own;

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard};

use serde_json::{json, Value};
use slh_dsa::{Sha2_128s, SigningKey};
use xrpl_core::codec::definitions::Definitions;
use xrpl_core::crypto::secp256k1;
use xrpl_core::crypto::signing::{public_key_to_account_id, sha512_half};
use xrpl_ledger::ledger::keylet;
use xrpl_node::mempool::{authority_note, context, set_firewall_next, set_signing_authority, validate_transaction_predicted, ValidationResult};
use xrpl_node::pq::{self, Profile};

static SERIAL: Mutex<()> = Mutex::new(());
pub fn serial() -> MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    rules();
    g
}

/// AlphaNet's rules, every amendment unknown: how a test starts (its lock held), and starts again after [`done`].
pub fn rules() {
    pq::force_profile(Some(Profile::AlphaNet));
    for f in [pq::force_quantum, pq::force_quantum_sphincs, pq::force_on_chain_manifests] {
        f(Some(true));
    }
    context::force_amendments(None);
    context::set_network_id(0);
    context::set_max_fee_drops(None);
}

pub fn done() {
    set_signing_authority(false);
    set_firewall_next(false);
    pq::force_profile(None);
    for f in [pq::force_quantum, pq::force_quantum_sphincs, pq::force_on_chain_manifests] {
        f(None);
    }
    context::force_amendments(None);
}

pub static DEFS: LazyLock<Definitions> = LazyLock::new(|| {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/server_definitions_alphanet_5f17c29_2026-12-14.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let d = Definitions::from_server_definitions(&v).unwrap();
    assert_eq!(d.hash(), Some("42FEACC3E793389C5C866D7F34DB4B4BF6486468591DFA4AC634C9F43E64AEA7"));
    d
});

pub fn h(b: &[u8]) -> String {
    hex::encode_upper(b)
}

pub fn addr(id: &[u8; 20]) -> String {
    xrpl_core::address::encode_account_id(id)
}

// ---- keys -----------------------------------------------------------------------------------------------------------

/// A signing key: secp256k1, or SLH-DSA-SHA2-128s (`F5` ‖ its 32 bytes), which signs the raw data.
pub enum Key {
    Secp { sk: Vec<u8>, pk: Vec<u8> },
    Slh { sk: Box<SigningKey<Sha2_128s>>, pk: Vec<u8> },
}

pub fn secp(seed: u8) -> Key {
    let (sk, pk) = secp256k1::derive_keypair(&[seed; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    Key::Secp { sk, pk }
}

pub fn slh(seed: u8) -> Key {
    let sk = SigningKey::<Sha2_128s>::slh_keygen_internal(&[seed; 16], &[seed ^ 0x5A; 16], &[seed ^ 0xA5; 16]);
    let vk: &slh_dsa::VerifyingKey<Sha2_128s> = sk.as_ref();
    let mut pk = vec![0xF5];
    pk.extend_from_slice(&vk.to_bytes());
    Key::Slh { sk: Box::new(sk), pk }
}

impl Key {
    pub fn pk(&self) -> &[u8] {
        match self {
            Key::Secp { pk, .. } | Key::Slh { pk, .. } => pk,
        }
    }
    /// The account the key signs for (`calcAccountID`).
    pub fn id(&self) -> [u8; 20] {
        public_key_to_account_id(self.pk())
    }
    pub fn addr(&self) -> String {
        addr(&self.id())
    }
    /// Over `data` (prefix included): secp256k1 over its SHA-512Half, SLH-DSA over the bytes.
    pub fn sign(&self, data: &[u8]) -> Vec<u8> {
        match self {
            Key::Secp { sk, .. } => secp256k1::sign(sk, &sha512_half(data)).unwrap(),
            Key::Slh { sk, .. } => sk.try_sign_with_context(data, &[], None).expect("sign").to_bytes().to_vec(),
        }
    }
}

// ---- transactions ---------------------------------------------------------------------------------------------------

pub fn payment(from: &str, fee: u64) -> Value {
    json!({"TransactionType": "Payment", "Account": from, "Destination": addr(&[0x99; 20]), "Amount": "1000000",
           "Fee": fee.to_string(), "Sequence": 5, "Flags": 0})
}

/// `tx` signed by `k` alone.
pub fn single(mut tx: Value, k: &Key) -> Vec<u8> {
    tx["SigningPubKey"] = json!(h(k.pk()));
    let data = DEFS.encode_for_signing(&tx).expect("encodes for signing");
    tx["TxnSignature"] = json!(h(&k.sign(&data)));
    DEFS.encode(&tx).expect("encodes")
}

/// `tx` multi-signed: each `(account, key)` signs `SMT\0` ‖ fields ‖ account.
pub fn multi(mut tx: Value, signers: &[([u8; 20], &Key)]) -> Vec<u8> {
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
pub fn batch(outer: &Key, other: &[u8; 20], key: &Key) -> Vec<u8> {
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

pub const DISABLE_MASTER: u32 = 0x0010_0000;

#[derive(Clone, Default)]
pub struct World {
    pub entries: HashMap<[u8; 32], Vec<u8>>,
}

impl World {
    pub fn new() -> Self {
        let mut w = World::default();
        let fees = json!({"LedgerEntryType": "FeeSettings", "BaseFeeDrops": "10", "ReserveBaseDrops": "1000000",
                          "ReserveIncrementDrops": "200000", "Flags": 0});
        w.entries.insert(keylet::fee_settings_key().0, DEFS.encode(&fees).unwrap());
        w
    }
    /// An account root: `flags`, and a RegularKey and other fields when given.
    pub fn root(mut self, id: &[u8; 20], flags: u32, extra: Value) -> Self {
        let mut r = json!({"LedgerEntryType": "AccountRoot", "Account": addr(id), "Balance": "1000000000",
                           "Flags": flags, "OwnerCount": 0, "Sequence": 5});
        for (k, v) in extra.as_object().unwrap() {
            r[k] = v.clone();
        }
        self.entries.insert(keylet::account_root_key(id).0, DEFS.encode(&r).unwrap());
        self
    }
    pub fn signer_list(mut self, id: &[u8; 20], quorum: u32, list: &[([u8; 20], u16)]) -> Self {
        let entries: Vec<Value> =
            list.iter().map(|(a, w)| json!({"SignerEntry": {"Account": addr(a), "SignerWeight": w}})).collect();
        let l = json!({"LedgerEntryType": "SignerList", "Flags": 0, "OwnerNode": "0", "SignerQuorum": quorum,
                       "SignerEntries": entries, "SignerListID": 0});
        self.entries.insert(keylet::signers_key(id).0, DEFS.encode(&l).unwrap());
        self
    }
    pub fn passkeys(mut self, id: &[u8; 20], keys: &[&[u8]]) -> Self {
        let list: Vec<Value> = keys.iter().map(|k| json!({"Passkey": {"PublicKey": h(k)}})).collect();
        let l = json!({"LedgerEntryType": "PasskeyList", "Owner": addr(id), "OwnerNode": "0", "Passkeys": list});
        let key = sha512_half(&[&[0x00, 0x47][..], &id[..], &0u32.to_be_bytes()].concat());
        self.entries.insert(key, DEFS.encode(&l).unwrap());
        self
    }
}

// ---- the table ------------------------------------------------------------------------------------------------------

/// The verdict as a short string: `Valid`, or the class and the code its reason starts with.
pub fn verdict(r: &ValidationResult) -> String {
    let code = |s: &str| s.split(':').next().unwrap_or_default().to_string();
    match r {
        ValidationResult::Valid => "Valid".into(),
        ValidationResult::Invalid(s) => format!("Invalid {}", code(s)),
        ValidationResult::Held(s) => format!("Held {}", code(s)),
    }
}

pub fn judge(blob: &[u8], w: &World, on: bool) -> (String, Option<String>) {
    set_signing_authority(on);
    let state = |k: &[u8; 32]| w.entries.get(k).cloned();
    let (r, _, _, _) = validate_transaction_predicted(blob, &state);
    (verdict(&r), authority_note())
}

#[derive(Default)]
pub struct Table {
    pub rows: usize,
    pub bad: Vec<String>,
}

impl Table {
    /// With the check on: `want`, and a note iff `note`; off: Valid.
    pub fn row(&mut self, name: &str, blob: &[u8], w: &World, want: &str, note: bool) {
        self.rows += 1;
        let (on, n) = judge(blob, w, true);
        let (off, _) = judge(blob, w, false);
        if on != want || n.is_some() != note || off != "Valid" {
            self.bad.push(format!("{name}: on {on} (note {n:?}), off {off}; want on {want} (note {note}), off Valid"));
        }
    }
    pub fn finish(self) {
        let n = self.rows;
        done();
        assert!(self.bad.is_empty(), "{} of {n} rows differ:\n{}", self.bad.len(), self.bad.join("\n"));
        println!("{n} rows as expected");
    }
}

/// `tx` from `sender` with its second signature object in `field`, by one key or by `signers`: `prefix` is the
/// single form's, `multi_prefix` a signer list's (with fixCleanup3_4_0). The sender signs last.
pub fn cosigned(mut tx: Value, sender: &Key, field: &str, prefixes: (&[u8; 4], &[u8; 4]), signers: &[([u8; 20], &Key)], list: bool) -> Vec<u8> {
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

/// `tx` from `sender` with one key's signature in `field`, not yet signed by the sender.
pub fn cosigned_only(mut tx: Value, sender: &Key, field: &str, prefix: &[u8; 4], k: &Key) -> Value {
    tx["SigningPubKey"] = json!(h(sender.pk()));
    let data = DEFS.encode_for_signing(&tx).expect("encodes for signing");
    let sig = k.sign(&[&prefix[..], &data[4..]].concat());
    tx[field] = json!({"SigningPubKey": h(k.pk()), "TxnSignature": h(&sig)});
    tx
}

pub fn amendments(names: &[&str]) {
    context::force_amendments(Some(names.iter().map(|n| context::amendment_id(n)).collect()));
}

pub const CPT: (&[u8; 4], &[u8; 4]) = (b"CPT\0", b"CPM\0");

/// A transaction of type `kind` from `k`, sequence 5, with `extra` fields.
pub fn typed(kind: &str, k: &Key, fee: u64, extra: Value) -> Value {
    let mut t = json!({"TransactionType": kind, "Account": k.addr(), "Fee": fee.to_string(), "Sequence": 5, "Flags": 0});
    for (n, v) in extra.as_object().unwrap() {
        t[n] = v.clone();
    }
    t
}

/// The whole reason of a refusal, not its code alone.
pub fn reason(blob: &[u8], w: &World) -> String {
    set_signing_authority(true);
    let (r, _, _, _) = validate_transaction_predicted(blob, &|k: &[u8; 32]| w.entries.get(k).cloned());
    match r {
        ValidationResult::Valid => "Valid".into(),
        ValidationResult::Invalid(s) | ValidationResult::Held(s) => s,
    }
}

/// An account's firewall: its counterparty, its backup, and `extra` fields.
pub fn firewall(mut w: World, owner: &Key, counterparty: &Key, extra: Value) -> World {
    let mut e = json!({"LedgerEntryType": "Firewall", "Owner": owner.addr(), "Counterparty": counterparty.addr(),
                       "Backup": addr(&[0x66; 20]), "Flags": 0, "OwnerNode": "0"});
    for (k, v) in extra.as_object().unwrap() {
        e[k] = v.clone();
    }
    w.entries.insert(firewall_key(owner), DEFS.encode(&e).unwrap());
    w
}

pub fn firewall_key(owner: &Key) -> [u8; 32] {
    sha512_half(&[&[0x00, 0x55][..], &owner.id()[..]].concat())
}
