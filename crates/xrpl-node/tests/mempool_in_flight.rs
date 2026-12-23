//! Feature `pq`, AlphaNet's profile, the signing-authority check on (L8), the in-flight record on and off (L9's option
//! A, `docs/post-quantum/open-ledger-2026-12-15.md`): the engine judges against the validated ledger and keeps what it
//! judged that no validated ledger holds yet. Each row notes some transactions as in flight, then judges one more:
//! - a refusal of who may sign is held, not final, while an in-flight SetRegularKey, SignerListSet, AccountSet (the
//!   master flag) or PasskeyListSet changes it; every other refusal stays what it was;
//! - a predicted result that reads an entry an in-flight transaction writes (the confidential MPToken, a credential, a
//!   DepositPreauth, an account root) is `Unknown`, naming the in-flight transaction;
//! - with the record off, every row is what it was before L9;
//! - L10b, the overlay on (option B for who may sign): a pass on the validated state plus the in-flight changes to who
//!   may sign is `Valid`; a refusal those changes decide is `Held`, naming them; a refusal both views make is final.
//!
//! The lattice proofs are junk (as in `mempool_lattice.rs`), so a Send that passes everything else predicts
//! `tecBAD_PROOF`. The table of disagreements is the failure message.
//!   cargo test -p xrpl-node --features pq --test mempool_in_flight -- --nocapture
#![cfg(feature = "pq")]

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard};

use serde_json::{json, Value};
use xrpl_core::codec::definitions::Definitions;
use xrpl_core::crypto::secp256k1;
use xrpl_core::crypto::signing::{public_key_to_account_id, sha512_half};
use xrpl_ledger::ledger::keylet;
use xrpl_node::mempool::{
    context, in_flight_count, in_flight_note, note_in_flight, prune_in_flight, set_in_flight, set_in_flight_considered,
    set_in_flight_overlay, set_parent_close_time, set_signing_authority, validate_transaction_predicted, Prediction, ValidationResult,
};
use xrpl_node::pq::{self, Profile};

static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    pq::force_profile(Some(Profile::AlphaNet));
    for f in [pq::force_quantum, pq::force_quantum_sphincs, pq::force_on_chain_manifests] {
        f(Some(true));
    }
    let on = ["MPTokensV1", "fixCleanup3_4_0", "ConfidentialTransfer", "ConfidentialMPTKeyRotation",
              "ConfidentialTransferLattice", "Credentials"];
    context::force_amendments(Some(on.iter().map(|n| context::amendment_id(n)).collect()));
    context::set_network_id(0);
    context::set_max_fee_drops(None);
    set_signing_authority(true);
    g
}

fn done() {
    set_in_flight(false);
    set_in_flight_overlay(false);
    set_in_flight_considered(true);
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

// ---- keys and transactions ------------------------------------------------------------------------------------------

struct Key {
    sk: Vec<u8>,
    pk: Vec<u8>,
}

fn key(seed: u8) -> Key {
    let (sk, pk) = secp256k1::derive_keypair(&[seed; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    Key { sk, pk }
}

impl Key {
    fn id(&self) -> [u8; 20] {
        public_key_to_account_id(&self.pk)
    }
    fn addr(&self) -> String {
        addr(&self.id())
    }
    fn sign(&self, data: &[u8]) -> Vec<u8> {
        secp256k1::sign(&self.sk, &sha512_half(data)).unwrap()
    }
}

/// A transaction of `kind` from `from` at `seq`, with `extra` fields.
fn tx(kind: &str, from: &Key, seq: u32, fee: u64, extra: Value) -> Value {
    let mut t = json!({"TransactionType": kind, "Account": from.addr(), "Fee": fee.to_string(), "Sequence": seq,
                       "Flags": 0});
    for (k, v) in extra.as_object().unwrap() {
        t[k] = v.clone();
    }
    t
}

fn payment(from: &Key, seq: u32) -> Value {
    tx("Payment", from, seq, 100, json!({"Destination": addr(&[0x99; 20]), "Amount": "1000000"}))
}

/// `t` signed by `k` alone.
fn single(mut t: Value, k: &Key) -> Vec<u8> {
    t["SigningPubKey"] = json!(h(&k.pk));
    let data = DEFS.encode_for_signing(&t).expect("encodes for signing");
    t["TxnSignature"] = json!(h(&k.sign(&data)));
    DEFS.encode(&t).expect("encodes")
}

/// `t` multi-signed, each signer with its own key.
fn multi(mut t: Value, signers: &[&Key]) -> Vec<u8> {
    t["SigningPubKey"] = json!("");
    let data = DEFS.encode_for_signing(&t).expect("encodes for signing");
    let start = [&b"SMT\0"[..], &data[4..]].concat();
    let mut e: Vec<([u8; 20], Value)> = signers
        .iter()
        .map(|k| {
            let sig = k.sign(&[&start[..], &k.id()[..]].concat());
            (k.id(), json!({"Signer": {"Account": k.addr(), "SigningPubKey": h(&k.pk), "TxnSignature": h(&sig)}}))
        })
        .collect();
    e.sort_by_key(|x| x.0);
    t["Signers"] = json!(e.into_iter().map(|(_, v)| v).collect::<Vec<_>>());
    DEFS.encode(&t).expect("encodes")
}

/// A Batch from `outer` (sequence 5) in `mode`: each inner transaction of its account, with the signature of every
/// account but `outer`'s.
fn batch(outer: &Key, mode: u32, inners: Vec<(&Key, Value)>) -> Vec<u8> {
    let mut raw = Vec::new();
    let mut data = [&b"BCH\0"[..], &outer.id(), &5u32.to_be_bytes(), &mode.to_be_bytes(), &(inners.len() as u32).to_be_bytes()].concat();
    for (_, t) in &inners {
        let mut t = t.clone();
        t["Fee"] = json!("0");
        t["Flags"] = json!(t["Flags"].as_u64().unwrap() | 0x4000_0000);
        t["SigningPubKey"] = json!("");
        data.extend_from_slice(&sha512_half(&[&b"TXN\0"[..], &DEFS.encode(&t).unwrap()].concat()));
        raw.push(json!({"RawTransaction": t}));
    }
    let mut others: Vec<&Key> = inners.iter().map(|(k, _)| *k).filter(|k| k.id() != outer.id()).collect();
    others.sort_by_key(|k| k.id());
    others.dedup_by_key(|k| k.id());
    let signers: Vec<Value> = others
        .iter()
        .map(|k| {
            let sig = k.sign(&[&data[..], &k.id()[..]].concat());
            json!({"BatchSigner": {"Account": k.addr(), "SigningPubKey": h(&k.pk), "TxnSignature": h(&sig)}})
        })
        .collect();
    let mut t = tx("Batch", outer, 5, 1_000, json!({"Flags": mode, "RawTransactions": raw}));
    if !signers.is_empty() {
        t["BatchSigners"] = json!(signers);
    }
    single(t, outer)
}

fn signer_entries(list: &[(&Key, u16)]) -> Value {
    json!(list.iter().map(|(k, w)| json!({"SignerEntry": {"Account": k.addr(), "SignerWeight": w}})).collect::<Vec<_>>())
}

// ---- ledger state ---------------------------------------------------------------------------------------------------

const DISABLE_MASTER: u32 = 0x0010_0000;
const DEPOSIT_AUTH: u32 = 0x0100_0000;
const KEY: usize = 8_800;
const CT: usize = 10_208;
const PART: usize = 352;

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
    fn put(mut self, k: [u8; 32], v: Value) -> Self {
        self.entries.insert(k, DEFS.encode(&v).expect("entry encodes"));
        self
    }
    /// An account root at sequence 5 (or `extra`'s), with `flags` and `extra` fields.
    fn root(self, k: &Key, flags: u32, extra: Value) -> Self {
        let mut r = json!({"LedgerEntryType": "AccountRoot", "Account": k.addr(), "Balance": "1000000000",
                           "Flags": flags, "OwnerCount": 0, "Sequence": 5});
        for (n, v) in extra.as_object().unwrap() {
            r[n] = v.clone();
        }
        self.put(keylet::account_root_key(&k.id()).0, r)
    }
    fn signer_list(self, k: &Key, quorum: u32, list: &[(&Key, u16)]) -> Self {
        let l = json!({"LedgerEntryType": "SignerList", "Flags": 0, "OwnerNode": "0", "SignerQuorum": quorum,
                       "SignerEntries": signer_entries(list), "SignerListID": 0});
        self.put(keylet::signers_key(&k.id()).0, l)
    }
    fn state(&self) -> impl Fn(&[u8; 32]) -> Option<Vec<u8>> + '_ {
        |k: &[u8; 32]| self.entries.get(k).cloned()
    }
}

/// The issuance of `i`'s sequence 1.
fn mptid(i: &Key) -> [u8; 24] {
    let mut id = [0u8; 24];
    id[..4].copy_from_slice(&1u32.to_be_bytes());
    id[4..].copy_from_slice(&i.id());
    id
}

struct Lattice {
    i: Key,
    a: Key,
    b: Key,
    c: Key,
}

/// The lattice world (as `mempool_lattice.rs`'s): issuer I with a registered key; A and B registered, B with
/// DepositAuth and A preauthorized; C a plain account.
fn lattice() -> (Lattice, World) {
    let p = Lattice { i: key(51), a: key(52), b: key(53), c: key(54) };
    let id = mptid(&p.i);
    let ik = keylet::mpt_issuance_key(&id);
    let issuance = json!({"LedgerEntryType": "MPTokenIssuance", "Issuer": p.i.addr(), "Sequence": 1, "Flags": 0xE2,
        "OutstandingAmount": "250", "ConfidentialOutstandingAmount": "100", "OwnerNode": "0",
        "IssuerEncryptionKey": h(&vec![0x11; KEY])});
    let registered = |k: &Key| {
        json!({"LedgerEntryType": "MPToken", "Account": k.addr(), "MPTokenIssuanceID": h(&id), "Flags": 0,
               "OwnerNode": "0", "MPTAmount": "50", "HolderEncryptionKey": h(&vec![0x11; KEY]),
               "ConfidentialBalanceSpending": h(&vec![0x11; CT]), "ConfidentialBalanceInbox": h(&vec![0x11; CT]),
               "IssuerEncryptedBalance": h(&vec![0x11; CT]), "ConfidentialAdds": 1, "ConfidentialBalanceVersion": 1})
    };
    let w = World::new()
        .root(&p.i, 0, json!({}))
        .root(&p.a, 0, json!({}))
        .root(&p.b, DEPOSIT_AUTH, json!({}))
        .root(&p.c, 0, json!({}))
        .put(ik.0, issuance)
        .put(keylet::mptoken_key(&ik, &p.a.id()).0, registered(&p.a))
        .put(keylet::mptoken_key(&ik, &p.b.id()).0, registered(&p.b));
    let w = w.put(
        keylet::deposit_preauth_key(&p.b.id(), &p.a.id()).0,
        json!({"LedgerEntryType": "DepositPreauth", "Account": p.b.addr(), "Authorize": p.a.addr(), "OwnerNode": "0"}),
    );
    (p, w)
}

fn send(p: &Lattice, seq: u32, extra: Value) -> Vec<u8> {
    let mut t = tx("ConfidentialMPTSend", &p.a, seq, 350, json!({"MPTokenIssuanceID": h(&mptid(&p.i)),
        "Destination": p.b.addr(), "SenderEncryptedAmount": h(&vec![0x11; CT]),
        "DestinationEncryptedAmount": h(&vec![0x11; PART]), "IssuerEncryptedAmount": h(&vec![0x11; PART]),
        "ZKProof": h(&vec![0xAB; 2000])}));
    for (k, v) in extra.as_object().unwrap() {
        t[k] = v.clone();
    }
    single(t, &p.a)
}

// ---- the table ------------------------------------------------------------------------------------------------------

/// The verdict and the prediction as short strings, and the in-flight note.
fn judge(blob: &[u8], w: &World) -> (String, String, Option<String>) {
    let state = w.state();
    let (r, _, _, p) = validate_transaction_predicted(blob, &state);
    let code = |s: &str| s.split(':').next().unwrap_or_default().to_string();
    let v = match &r {
        ValidationResult::Valid => "Valid".to_string(),
        ValidationResult::Invalid(s) => format!("Invalid {}", code(s)),
        ValidationResult::Held(s) => format!("Held {}", code(s)),
    };
    let p = match p {
        Prediction::None => "None".to_string(),
        Prediction::Code(c) => format!("Code {}", code(&c)),
        Prediction::Unknown(w) => format!("Unknown {w}"),
    };
    (v, p, in_flight_note())
}

/// What a row expects: the verdict, the start of the prediction, and a word the note holds (None: no note).
type Want<'a> = (&'a str, &'a str, Option<&'a str>);

#[derive(Default)]
struct Table {
    rows: usize,
    bad: Vec<String>,
    /// L10b: the signing-authority check on the in-flight overlay too.
    overlay: bool,
}

impl Table {
    /// `blob` judged against `w` with `flight` noted in flight (`on`), and with the record off (`off`, never a note).
    fn row(&mut self, name: &str, flight: &[&[u8]], blob: &[u8], w: &World, on: Want<'_>, off: (&str, &str)) {
        self.rows += 1;
        set_in_flight(true);
        set_in_flight_overlay(self.overlay);
        for f in flight {
            assert!(note_in_flight(f), "{name}: an in-flight transaction is noted");
        }
        let got_on = judge(blob, w);
        set_in_flight(false);
        assert!(flight.iter().all(|f| !note_in_flight(f)), "{name}: nothing is noted with the record off");
        let got_off = judge(blob, w);
        let note_ok = match (on.2, &got_on.2) {
            (None, None) => true,
            (Some(word), Some(n)) => n.contains(word),
            _ => false,
        };
        if got_on.0 != on.0 || !got_on.1.starts_with(on.1) || !note_ok {
            self.bad.push(format!("{name}: on {got_on:?}; want {on:?}"));
        }
        if got_off.0 != off.0 || !got_off.1.starts_with(off.1) || got_off.2.is_some() {
            self.bad.push(format!("{name}: off {got_off:?}; want {off:?}, no note"));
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
fn who_may_sign_in_flight() {
    let _g = serial();
    let (a, r, x, s1, s2, s3, pk) = (key(41), key(42), key(43), key(44), key(45), key(46), key(47));
    let mut t = Table::default();
    let base = World::new()
        .root(&s1, 0, json!({}))
        .root(&s2, 0, json!({}))
        .root(&s3, 0, json!({}));
    let w = base.clone().root(&a, 0, json!({}));

    // SetRegularKey then a transaction signed by the new key (checkSingleSign, T:1656-1722).
    let set_rk = single(tx("SetRegularKey", &a, 5, 100, json!({"RegularKey": r.addr()})), &a);
    let by_r = single(payment(&a, 6), &r);
    t.row("F1 SetRegularKey, then signed by the new key", &[&set_rk], &by_r, &w,
          ("Held tefBAD_AUTH", "None", Some("SetRegularKey")), ("Invalid tefBAD_AUTH", "None"));
    // Master disabled in flight: the master-signed transaction stays Valid (no refusal is added), with the note.
    let wr = base.clone().root(&a, 0, json!({"RegularKey": r.addr()}));
    let disable = single(tx("AccountSet", &a, 5, 100, json!({"SetFlag": 4})), &a);
    let by_a = single(payment(&a, 6), &a);
    t.row("F2 master disabled, then master-signed", &[&disable], &by_a, &wr,
          ("Valid", "None", Some("AccountSet")), ("Valid", "None"));
    // Master enabled again in flight: the refusal of the disabled master key is not final.
    let wd = base.clone().root(&a, DISABLE_MASTER, json!({"RegularKey": r.addr()}));
    let enable = single(tx("AccountSet", &a, 5, 100, json!({"ClearFlag": 4})), &r);
    t.row("F3 master enabled, then master-signed", &[&enable], &by_a, &wd,
          ("Held tefMASTER_DISABLED", "None", Some("AccountSet")), ("Invalid tefMASTER_DISABLED", "None"));
    // SignerListSet then a multi-signed transaction (checkMultiSign, T:1725-1884).
    let list = |q: u32, l: &[(&Key, u16)]| {
        single(tx("SignerListSet", &a, 5, 100, json!({"SignerQuorum": q, "SignerEntries": signer_entries(l)})), &a)
    };
    let set_list = list(2, &[(&s1, 1), (&s2, 1)]);
    let m12 = multi(payment(&a, 6), &[&s1, &s2]);
    t.row("F4 SignerListSet, then multi-signed (no list yet)", &[&set_list], &m12, &w,
          ("Held tefNOT_MULTI_SIGNING", "None", Some("SignerListSet")), ("Invalid tefNOT_MULTI_SIGNING", "None"));
    let wl = base.clone().root(&a, 0, json!({})).signer_list(&a, 2, &[(&s1, 1), (&s2, 1)]);
    let m1 = multi(payment(&a, 6), &[&s1]);
    t.row("F5 SignerListSet (quorum 1), then one signer", &[&list(1, &[(&s1, 1), (&s2, 1)])], &m1, &wl,
          ("Held tefBAD_QUORUM", "None", Some("SignerListSet")), ("Invalid tefBAD_QUORUM", "None"));
    let m3 = multi(payment(&a, 6), &[&s1, &s3]);
    t.row("F6 SignerListSet (adds a signer), then signed by it", &[&list(2, &[(&s1, 1), (&s3, 1)])], &m3, &wl,
          ("Held tefBAD_SIGNATURE", "None", Some("SignerListSet")), ("Invalid tefBAD_SIGNATURE", "None"));
    // PasskeyListSet then a transaction signed by a listed key (checkSingleSign's PasskeyList branch).
    let passkeys = json!({"Passkeys": [{"Passkey": {"PublicKey": h(&pk.pk)}}]});
    let set_pk = single(tx("PasskeyListSet", &a, 5, 100, passkeys), &a);
    let by_pk = single(payment(&a, 6), &pk);
    t.row("F7 PasskeyListSet, then signed by the passkey", &[&set_pk], &by_pk, &w,
          ("Held tefBAD_AUTH", "None", Some("PasskeyListSet")), ("Invalid tefBAD_AUTH", "None"));
    // What stays final: a refusal no in-flight transaction can change.
    let by_x = single(payment(&a, 6), &x);
    t.row("F8 a Payment in flight, then signed by a random key", &[&single(payment(&a, 5), &a)], &by_x, &w,
          ("Invalid tefBAD_AUTH", "None", Some("Payment")), ("Invalid tefBAD_AUTH", "None"));
    let other_rk = single(tx("SetRegularKey", &s1, 5, 100, json!({"RegularKey": x.addr()})), &s1);
    t.row("F9 another account's SetRegularKey in flight", &[&other_rk], &by_x, &w,
          ("Invalid tefBAD_AUTH", "None", None), ("Invalid tefBAD_AUTH", "None"));
    let past = single(payment(&a, 4), &a);
    t.row("F10 a used sequence, SetRegularKey in flight", &[&set_rk], &past, &w,
          ("Invalid tefPAST_SEQ", "None", Some("SetRegularKey")), ("Invalid tefPAST_SEQ", "None"));
    t.row("F11 the in-flight transaction judged again", &[&set_rk], &set_rk, &w, ("Valid", "None", None), ("Valid", "None"));
    t.finish();
}

#[test]
fn who_may_sign_through_the_overlay() {
    let _g = serial();
    let (a, r, x, s1, s2, s3, pk) = (key(41), key(42), key(43), key(44), key(45), key(46), key(47));
    let mut t = Table { overlay: true, ..Table::default() };
    let base = World::new()
        .root(&s1, 0, json!({}))
        .root(&s2, 0, json!({}))
        .root(&s3, 0, json!({}));
    let w = base.clone().root(&a, 0, json!({}));
    let set_rk = single(tx("SetRegularKey", &a, 5, 100, json!({"RegularKey": r.addr()})), &a);
    let by_r = single(payment(&a, 6), &r);
    let by_a = single(payment(&a, 6), &a);
    let by_x = single(payment(&a, 6), &x);

    // What the open ledger would accept passes.
    t.row("O1 SetRegularKey, then signed by the new key", &[&set_rk], &by_r, &w,
          ("Valid", "None", Some("SetRegularKey")), ("Invalid tefBAD_AUTH", "None"));
    let wd = base.clone().root(&a, DISABLE_MASTER, json!({"RegularKey": r.addr()}));
    let enable = single(tx("AccountSet", &a, 5, 100, json!({"ClearFlag": 4})), &r);
    t.row("O2 master enabled, then master-signed", &[&enable], &by_a, &wd,
          ("Valid", "None", Some("AccountSet")), ("Invalid tefMASTER_DISABLED", "None"));
    let list = |q: u32, l: &[(&Key, u16)]| {
        single(tx("SignerListSet", &a, 5, 100, json!({"SignerQuorum": q, "SignerEntries": signer_entries(l)})), &a)
    };
    t.row("O3 SignerListSet, then multi-signed (no list yet)", &[&list(2, &[(&s1, 1), (&s2, 1)])],
          &multi(payment(&a, 6), &[&s1, &s2]), &w, ("Valid", "None", Some("SignerListSet")),
          ("Invalid tefNOT_MULTI_SIGNING", "None"));
    let wl = base.clone().root(&a, 0, json!({})).signer_list(&a, 2, &[(&s1, 1), (&s2, 1)]);
    t.row("O4 SignerListSet (quorum 1), then one signer", &[&list(1, &[(&s1, 1), (&s2, 1)])],
          &multi(payment(&a, 6), &[&s1]), &wl, ("Valid", "None", Some("SignerListSet")), ("Invalid tefBAD_QUORUM", "None"));
    let passkeys = json!({"Passkeys": [{"Passkey": {"PublicKey": h(&pk.pk)}}]});
    t.row("O5 PasskeyListSet, then signed by the passkey", &[&single(tx("PasskeyListSet", &a, 5, 100, passkeys), &a)],
          &single(payment(&a, 6), &pk), &w, ("Valid", "None", Some("PasskeyListSet")), ("Invalid tefBAD_AUTH", "None"));
    // What the in-flight change decides is held: the open ledger refuses, the validated state does not.
    let wr = base.clone().root(&a, 0, json!({"RegularKey": r.addr()}));
    let disable = single(tx("AccountSet", &a, 5, 100, json!({"SetFlag": 4})), &a);
    t.row("O6 master disabled, then master-signed", &[&disable], &by_a, &wr,
          ("Held tefMASTER_DISABLED", "None", Some("AccountSet")), ("Valid", "None"));
    let remove_rk = single(tx("SetRegularKey", &a, 5, 100, json!({})), &a);
    t.row("O7 the RegularKey removed, then signed by it", &[&remove_rk], &by_r, &wr,
          ("Held tefBAD_AUTH", "None", Some("SetRegularKey")), ("Valid", "None"));
    t.row("O8 SignerListSet drops a signer, then signed by it", &[&list(2, &[(&s1, 1), (&s3, 1)])],
          &multi(payment(&a, 6), &[&s1, &s2]), &wl, ("Held tefBAD_SIGNATURE", "None", Some("SignerListSet")),
          ("Valid", "None"));
    // What both views refuse stays final.
    t.row("O9 SetRegularKey, then signed by a random key", &[&set_rk], &by_x, &w,
          ("Invalid tefBAD_AUTH", "None", Some("SetRegularKey")), ("Invalid tefBAD_AUTH", "None"));
    t.row("O10 a Payment in flight, then a random key", &[&single(payment(&a, 5), &a)], &by_x, &w,
          ("Invalid tefBAD_AUTH", "None", Some("Payment")), ("Invalid tefBAD_AUTH", "None"));
    let other_rk = single(tx("SetRegularKey", &s1, 5, 100, json!({"RegularKey": x.addr()})), &s1);
    t.row("O11 another account's SetRegularKey in flight", &[&other_rk], &by_x, &w,
          ("Invalid tefBAD_AUTH", "None", None), ("Invalid tefBAD_AUTH", "None"));
    t.row("O12 a used sequence, SetRegularKey in flight", &[&set_rk], &single(payment(&a, 4), &r), &w,
          ("Invalid tefPAST_SEQ", "None", Some("SetRegularKey")), ("Invalid tefPAST_SEQ", "None"));
    t.row("O13 the in-flight transaction judged again", &[&set_rk], &set_rk, &w, ("Valid", "None", None), ("Valid", "None"));
    t.finish();
}

const ALL_OR_NOTHING: u32 = 0x0001_0000;
const MODES: [(&str, u32); 4] = [("AllOrNothing", ALL_OR_NOTHING), ("OnlyOne", 0x0002_0000), ("UntilFailure", 0x0004_0000),
                                 ("Independent", 0x0008_0000)];

/// Who may sign, changed inside a pending Batch. xrpld applies the inner transactions only when it builds a closed
/// ledger (`apply.cpp:536-542`, called from `BuildLedger.cpp`; `OpenLedger::applyOne` applies the outer one alone), and
/// one may not apply at all (its own failure, a sibling's, the mode). So a refusal that reads what one may change is
/// held, with the record and with the overlay; nothing passes on its strength, and nothing new is refused.
#[test]
fn who_may_sign_inside_a_batch() {
    let _g = serial();
    let on = ["MPTokensV1", "fixCleanup3_4_0", "Credentials", "BatchV1_1", "Passkey"];
    context::force_amendments(Some(on.iter().map(|n| context::amendment_id(n)).collect()));
    let (a, r, x, s1, s2, pk) = (key(41), key(42), key(43), key(44), key(45), key(47));
    let base = World::new().root(&s1, 0, json!({})).root(&s2, 0, json!({}));
    let w = base.clone().root(&a, 0, json!({}));
    let wr = base.clone().root(&a, 0, json!({"RegularKey": r.addr()}));
    let wd = base.clone().root(&a, DISABLE_MASTER, json!({"RegularKey": r.addr()}));
    let of_a = |kind: &str, extra: Value| vec![(&a, tx(kind, &a, 6, 0, extra)), (&a, payment(&a, 7))];
    let set_rk = json!({"RegularKey": r.addr()});
    let (by_r, by_a, by_x) = (single(payment(&a, 8), &r), single(payment(&a, 8), &a), single(payment(&a, 8), &x));
    for overlay in [false, true] {
        let mut t = Table { overlay, ..Table::default() };
        for (name, mode) in MODES {
            let b = batch(&a, mode, of_a("SetRegularKey", set_rk.clone()));
            assert_eq!(judge(&b, &w).0, "Valid", "{name}: the Batch itself");
            t.row(&format!("B1 SetRegularKey in a Batch ({name}), then the new key"), &[&b], &by_r, &w,
                  ("Held tefBAD_AUTH", "None", Some("Batch")), ("Invalid tefBAD_AUTH", "None"));
        }
        let one = |kind: &str, extra: Value| batch(&a, ALL_OR_NOTHING, of_a(kind, extra));
        let list = one("SignerListSet", json!({"SignerQuorum": 2, "SignerEntries": signer_entries(&[(&s1, 1), (&s2, 1)])}));
        t.row("B2 SignerListSet in a Batch, then multi-signed", &[&list], &multi(payment(&a, 8), &[&s1, &s2]), &w,
              ("Held tefNOT_MULTI_SIGNING", "None", Some("Batch")), ("Invalid tefNOT_MULTI_SIGNING", "None"));
        let keys = one("PasskeyListSet", json!({"Passkeys": [{"Passkey": {"PublicKey": h(&pk.pk)}}]}));
        t.row("B3 PasskeyListSet in a Batch, then the passkey", &[&keys], &single(payment(&a, 8), &pk), &w,
              ("Held tefBAD_AUTH", "None", Some("Batch")), ("Invalid tefBAD_AUTH", "None"));
        let enable = batch(&a, ALL_OR_NOTHING, of_a("AccountSet", json!({"ClearFlag": 4})));
        t.row("B4 the master key enabled in a Batch, then master-signed", &[&enable], &by_a, &wd,
              ("Held tefMASTER_DISABLED", "None", Some("Batch")), ("Invalid tefMASTER_DISABLED", "None"));
        // The inner transaction's own account, not the Batch's.
        let other = batch(&a, ALL_OR_NOTHING, vec![(&a, payment(&a, 6)), (&s1, tx("SetRegularKey", &s1, 5, 0, set_rk.clone()))]);
        assert_eq!(judge(&other, &w).0, "Valid", "B5: the Batch itself");
        t.row("B5 another account's SetRegularKey in the Batch, then its new key", &[&other], &single(payment(&s1, 6), &r), &w,
              ("Held tefBAD_AUTH", "None", Some("Batch")), ("Invalid tefBAD_AUTH", "None"));
        t.row("B6 the same Batch, the outer account signed by a random key: final", &[&other], &by_x, &w,
              ("Invalid tefBAD_AUTH", "None", Some("Batch")), ("Invalid tefBAD_AUTH", "None"));
        t.row("B7 the same Batch, a third account: final", &[&other], &single(payment(&s2, 5), &r), &w,
              ("Invalid tefBAD_AUTH", "None", None), ("Invalid tefBAD_AUTH", "None"));
        // No new refusal: what an inner transaction may take away still passes.
        t.row("B8 the master key disabled in a Batch, then master-signed", &[&one("AccountSet", json!({"SetFlag": 4}))], &by_a, &wr,
              ("Valid", "None", Some("Batch")), ("Valid", "None"));
        t.row("B9 the RegularKey removed in a Batch, then signed by it", &[&one("SetRegularKey", json!({}))], &by_r, &wr,
              ("Valid", "None", Some("Batch")), ("Valid", "None"));
        // Payments alone change nothing about who may sign; a used sequence stays final.
        let pays = batch(&a, ALL_OR_NOTHING, vec![(&a, payment(&a, 6)), (&a, payment(&a, 7))]);
        t.row("B10 a Batch of payments, then a random key: final", &[&pays], &by_x, &w,
              ("Invalid tefBAD_AUTH", "None", Some("Batch")), ("Invalid tefBAD_AUTH", "None"));
        let b = one("SetRegularKey", set_rk.clone());
        t.row("B11 a used sequence stays final", &[&b], &single(payment(&a, 4), &r), &w,
              ("Invalid tefPAST_SEQ", "None", Some("Batch")), ("Invalid tefPAST_SEQ", "None"));
        // With another change pending outside a Batch, which the overlay does take.
        let set_x = single(tx("SetRegularKey", &a, 9, 100, json!({"RegularKey": x.addr()})), &a);
        t.row("B12 the Batch's key, while a plain SetRegularKey sets another", &[&b, &set_x], &by_r, &w,
              ("Held tefBAD_AUTH", "None", Some("in a validated ledger")), ("Invalid tefBAD_AUTH", "None"));
        let taken = if overlay { "Valid" } else { "Held tefBAD_AUTH" };
        t.row("B13 the plain one's key", &[&b, &set_x], &by_x, &w, (taken, "None", Some("in a validated ledger")),
              ("Invalid tefBAD_AUTH", "None"));
        let n = t.rows;
        assert!(t.bad.is_empty(), "overlay {overlay}: {} of {n} rows differ:\n{}", t.bad.len(), t.bad.join("\n"));
        println!("overlay {overlay}: {n} rows as expected");
    }
    done();
}

#[test]
fn predictions_in_flight() {
    let _g = serial();
    let (p, w) = lattice();
    let mut t = Table::default();
    let id = h(&mptid(&p.i));
    let bad = ("Valid", "Code tecBAD_PROOF");

    // Two Sends in a row: the second reads the counter, version and balances the first changes.
    t.row("P1 two Sends in a row", &[&send(&p, 5, json!({}))], &send(&p, 6, json!({})), &w,
          ("Valid", "Unknown in flight: ConfidentialMPTSend", Some("MPToken")), bad);
    // MergeInbox then a Send.
    let merge = single(tx("ConfidentialMPTMergeInbox", &p.a, 5, 100, json!({"MPTokenIssuanceID": id})), &p.a);
    t.row("P2 MergeInbox, then a Send", &[&merge], &send(&p, 6, json!({})), &w,
          ("Valid", "Unknown in flight: ConfidentialMPTMergeInbox", Some("MPToken")), bad);
    // CredentialAccept then a Send with it: B preauthorizes (I, LETHER), the credential is not accepted yet.
    let ck = keylet::credential_key(&p.a.id(), &p.i.id(), b"LETHER").0;
    let cred = json!({"LedgerEntryType": "Credential", "Subject": p.a.addr(), "Issuer": p.i.addr(),
                      "CredentialType": h(b"LETHER"), "Flags": 0, "IssuerNode": "0", "SubjectNode": "0"});
    let pairs = vec![(p.i.id(), b"LETHER".to_vec())];
    let cp = json!({"LedgerEntryType": "DepositPreauth", "Account": p.b.addr(), "OwnerNode": "0",
                    "AuthorizeCredentials": [{"Credential": {"Issuer": p.i.addr(), "CredentialType": h(b"LETHER")}}]});
    let mut wc = w.clone().put(ck, cred).put(keylet::deposit_preauth_credentials_key(&p.b.id(), &pairs).0, cp);
    wc.entries.remove(&keylet::deposit_preauth_key(&p.b.id(), &p.a.id()).0);
    let accept = single(tx("CredentialAccept", &p.a, 5, 100, json!({"Issuer": p.i.addr(), "CredentialType": h(b"LETHER")})), &p.a);
    let with_cred = send(&p, 6, json!({"CredentialIDs": [h(&ck)]}));
    t.row("P3 CredentialAccept, then a Send with it", &[&accept], &with_cred, &wc,
          ("Valid", "Unknown in flight: CredentialAccept", Some("credential")), ("Valid", "Code tecBAD_CREDENTIALS"));
    // DepositPreauth then a Send: B has DepositAuth and has not preauthorized A yet.
    let mut wn = w.clone();
    wn.entries.remove(&keylet::deposit_preauth_key(&p.b.id(), &p.a.id()).0);
    let preauth = single(tx("DepositPreauth", &p.b, 5, 100, json!({"Authorize": p.a.addr()})), &p.b);
    t.row("P4 DepositPreauth, then a Send", &[&preauth], &send(&p, 5, json!({})), &wn,
          ("Valid", "Unknown in flight: DepositPreauth", Some("DepositPreauth")), ("Valid", "Code tecNO_PERMISSION"));
    // AccountSet asfDepositAuth (9) then a Send: a lattice destination needs DepositAuth.
    let wf = w.clone().root(&p.b, 0, json!({}));
    let deposit_auth = single(tx("AccountSet", &p.b, 5, 100, json!({"SetFlag": 9})), &p.b);
    t.row("P5 DepositAuth set, then a Send", &[&deposit_auth], &send(&p, 5, json!({})), &wf,
          ("Valid", "Unknown in flight: AccountSet", Some("flags")), ("Valid", "Code tecNO_PERMISSION"));
    // An unrelated transaction changes nothing the Send reads.
    let c_pays = single(payment(&p.c, 5), &p.c);
    t.row("P6 an unrelated Payment in flight", &[&c_pays], &send(&p, 5, json!({})), &w, (bad.0, bad.1, None), bad);
    // Coarse: a Payment to the destination changes its root (its balance), and the Send reads the root (its flags).
    let to_b = single(tx("Payment", &p.c, 5, 100, json!({"Destination": p.b.addr(), "Amount": "1000000"})), &p.c);
    t.row("P7 a Payment to the destination in flight", &[&to_b], &send(&p, 5, json!({})), &w,
          ("Valid", "Unknown in flight: Payment", Some("destination")), bad);
    t.finish();
}

/// A token named in an amount, an issue or an inner transaction, and a type that does not name what it writes. Until
/// 2026-12-22 the record saw none of these: it read a token's name from `MPTokenIssuanceID` alone.
#[test]
fn tokens_named_in_amounts_and_types_that_name_nothing() {
    let _g = serial();
    let on = ["MPTokensV1", "fixCleanup3_4_0", "ConfidentialTransfer", "ConfidentialMPTKeyRotation",
              "ConfidentialTransferLattice", "Credentials", "BatchV1_1"];
    context::force_amendments(Some(on.iter().map(|n| context::amendment_id(n)).collect()));
    let (p, w) = lattice();
    let mut t = Table::default();
    let token = json!({"mpt_issuance_id": h(&mptid(&p.i)), "value": "5"});
    let other = json!({"mpt_issuance_id": h(&mptid(&p.c)), "value": "5"});
    let usd = json!({"currency": "USD", "issuer": p.c.addr(), "value": "5"});
    let far = addr(&[0x99; 20]);
    let s = send(&p, 5, json!({}));
    let bad = ("Valid", "Code tecBAD_PROOF");
    let by = |k: &Key, kind: &str, extra: Value| single(tx(kind, k, 5, 100, extra), k);
    let (holding, issuance) = (Some("an MPToken"), Some("the issuance"));

    let issue = by(&p.i, "Payment", json!({"Destination": far, "Amount": token}));
    t.row("T1 the issuer pays the token (Amount)", &[&issue], &s, &w, ("Valid", "Unknown in flight: Payment", issuance), bad);
    let max = by(&p.c, "Payment", json!({"Destination": far, "Amount": usd, "SendMax": token}));
    t.row("T2 a Payment that spends the token (SendMax)", &[&max], &s, &w, ("Valid", "Unknown in flight: Payment", issuance), bad);
    let min = by(&p.c, "Payment", json!({"Destination": far, "Amount": token, "DeliverMin": token, "Flags": 0x0002_0000}));
    t.row("T3 a partial Payment of the token (DeliverMin)", &[&min], &s, &w, ("Valid", "Unknown in flight: Payment", issuance), bad);
    for (n, field, rest) in [("T4", "TakerPays", "TakerGets"), ("T5", "TakerGets", "TakerPays")] {
        let offer = by(&p.c, "OfferCreate", json!({field: token, rest: "1000000"}));
        t.row(&format!("{n} an offer ({field})"), &[&offer], &s, &w, ("Valid", "Unknown in flight: transaction type 7", issuance), bad);
    }
    let claw = by(&p.i, "Clawback", json!({"Amount": token, "Holder": p.a.addr()}));
    t.row("T6 a Clawback from A (Amount, Holder)", &[&claw], &s, &w, ("Valid", "Unknown in flight: transaction type 30", holding), bad);
    let cash = by(&p.c, "CheckCash", json!({"CheckID": h(&[7; 32]), "Amount": token}));
    t.row("T7 a CheckCash (Amount)", &[&cash], &s, &w, ("Valid", "Unknown in flight: transaction type 17", issuance), bad);
    let create = by(&p.a, "MPTokenIssuanceCreate", json!({}));
    let set = by(&p.a, "MPTokenIssuanceSet", json!({"MPTokenIssuanceID": h(&[&5u32.to_be_bytes()[..], &p.a.id()].concat()),
        "IssuerEncryptionKey": h(&vec![0x11; KEY]), "ZKProof": h(&vec![0xAB; 2000]), "Sequence": 6}));
    t.row("T8 MPTokenIssuanceCreate, then its key", &[&create], &set, &w, ("Valid", "Unknown in flight: transaction type 54", issuance),
          ("Valid", "Code tecOBJECT_NOT_FOUND"));

    let inside = batch(&p.c, ALL_OR_NOTHING, vec![(&p.c, tx("Payment", &p.c, 6, 0, json!({"Destination": p.a.addr(), "Amount": token}))),
                                                  (&p.c, payment(&p.c, 7))]);
    t.row("T16 a Payment of the token inside a Batch", &[&inside], &s, &w, ("Valid", "Unknown in flight: Batch", holding), bad);
    let inside = batch(&p.c, ALL_OR_NOTHING, vec![(&p.c, tx("OfferCreate", &p.c, 6, 0, json!({"TakerGets": token, "TakerPays": "1000000"}))),
                                                  (&p.c, payment(&p.c, 7))]);
    t.row("T17 an offer of the token inside a Batch", &[&inside], &s, &w, ("Valid", "Unknown in flight: Batch", issuance), bad);

    // What the fields do not name.
    let names_nothing = Some("do not name every entry");
    let finish = by(&p.c, "EscrowFinish", json!({"Owner": p.c.addr(), "OfferSequence": 3}));
    t.row("T9 an EscrowFinish", &[&finish], &s, &w, ("Valid", "Unknown in flight: transaction type 2", names_nothing), bad);
    let claim = by(&p.c, "PaymentChannelClaim", json!({"Channel": h(&[8; 32])}));
    t.row("T10 a PaymentChannelClaim", &[&claim], &s, &w, ("Valid", "Unknown in flight: PaymentChannelClaim", names_nothing), bad);
    let paths = by(&p.c, "Payment", json!({"Destination": far, "Amount": usd, "SendMax": "1000000",
        "Paths": [[{"currency": "USD", "issuer": p.c.addr()}]]}));
    t.row("T11 a Payment with Paths", &[&paths], &s, &w, ("Valid", "Unknown in flight: Payment", Some("paths")), bad);

    // What stays as it was: another token, a payment in another asset, and an answer that is not a confidential
    // prediction.
    let elsewhere = by(&p.c, "Payment", json!({"Destination": far, "Amount": other}));
    t.row("T12 a Payment of another token", &[&elsewhere], &s, &w, (bad.0, bad.1, None), bad);
    let iou = by(&p.c, "Payment", json!({"Destination": far, "Amount": usd}));
    t.row("T13 a Payment of an IOU", &[&iou], &s, &w, (bad.0, bad.1, None), bad);
    let pays = single(payment(&p.a, 5), &p.a);
    t.row("T14 a Payment judged while an EscrowFinish is pending", &[&finish], &pays, &w, ("Valid", "None", None), ("Valid", "None"));
    let r = key(60);
    let wrong = single(payment(&p.a, 5), &r);
    t.row("T15 a refusal while it is pending stays final", &[&finish], &wrong, &w,
          ("Invalid tefBAD_AUTH", "None", None), ("Invalid tefBAD_AUTH", "None"));
    t.finish();
}

#[test]
fn the_open_ledger_and_what_a_validated_ledger_settles() {
    let _g = serial();
    let (p, w) = lattice();
    let first = send(&p, 5, json!({}));
    let second = send(&p, 6, json!({}));
    set_in_flight(true);
    assert!(note_in_flight(&first));
    assert!(!note_in_flight(&first), "a transaction is noted once");
    assert_eq!(in_flight_count(), 1);
    // Against xrpld's open ledger the in-flight transactions are already there: the record is not consulted.
    set_in_flight_considered(false);
    let (v, pr, n) = judge(&second, &w);
    assert_eq!((v.as_str(), pr.as_str(), n), ("Valid", "Code tecBAD_PROOF", None));
    set_in_flight_considered(true);
    assert!(judge(&second, &w).1.starts_with("Unknown in flight"));
    // A validated ledger whose A has used sequence 5 settles the first Send.
    prune_in_flight(9, &w.state());
    assert_eq!(in_flight_count(), 1, "sequence 5 is not used yet");
    let w6 = w.clone().root(&p.a, 0, json!({"Sequence": 6}));
    prune_in_flight(9, &w6.state());
    assert_eq!(in_flight_count(), 0, "sequence 5 is used");
    assert_eq!(judge(&second, &w6).1, "Code tecBAD_PROOF");
    // A LastLedgerSequence behind the validated ledger settles a transaction too.
    let mut late = payment(&p.c, 5);
    late["LastLedgerSequence"] = json!(10);
    assert!(note_in_flight(&single(late, &p.c)));
    prune_in_flight(10, &w.state());
    assert_eq!(in_flight_count(), 1, "ledger 10 may still hold it");
    prune_in_flight(11, &w.state());
    assert_eq!(in_flight_count(), 0, "past its LastLedgerSequence");
    done();
}

/// A transaction that uses a ticket leaves the record when a validated ledger has used the ticket, as a sequence does:
/// xrpld's own rule (`Transactor.cpp`, `checkSeqProxy`): with the account's sequence past the ticket's number, a ticket
/// that is not in the ledger is used (`tefNO_TICKET`); before that it is not created yet (`terPRE_TICKET`).
/// (The drill of 2026-12-23: a QuantumRecover on a ticket, in a ledger already, made the next one's answer `Unknown`.)
#[test]
fn a_used_ticket_settles_its_transaction() {
    let _g = serial();
    let c = key(54);
    let mut t = payment(&c, 0);
    t["TicketSequence"] = json!(7);
    t["LastLedgerSequence"] = json!(30);
    let blob = single(t, &c);
    let ticket = json!({"LedgerEntryType": "Ticket", "Account": c.addr(), "Flags": 0, "OwnerNode": "0", "TicketSequence": 7});
    let gone = World::new().root(&c, 0, json!({"Sequence": 10}));
    let there = gone.clone().put(keylet::ticket_key(&c.id(), 7).0, ticket);
    let not_created = World::new().root(&c, 0, json!({"Sequence": 7}));
    set_in_flight(true);
    assert!(note_in_flight(&blob));
    for (why, w) in [("the ticket is there", &there), ("the ticket is not created yet", &not_created),
                     ("nothing can be read", &World::default())] {
        prune_in_flight(9, &w.state());
        assert_eq!(in_flight_count(), 1, "{why}");
    }
    prune_in_flight(9, &gone.state());
    assert_eq!(in_flight_count(), 0, "a validated ledger used the ticket");
    // Its LastLedgerSequence settles it too, used or not.
    assert!(note_in_flight(&blob));
    prune_in_flight(30, &there.state());
    assert_eq!(in_flight_count(), 1, "ledger 30 may still hold it");
    prune_in_flight(31, &there.state());
    assert_eq!(in_flight_count(), 0, "past its LastLedgerSequence");
    done();
}

/// `t` with `second`'s CounterpartySignature, signed by `k` last.
fn cosigned(mut t: Value, k: &Key, second: &Key) -> Vec<u8> {
    t["SigningPubKey"] = json!(h(&k.pk));
    let data = DEFS.encode_for_signing(&t).expect("encodes for signing");
    let sig = secp256k1::sign(&second.sk, &sha512_half(&[&b"CPT\0"[..], &data[4..]].concat())).unwrap();
    t["CounterpartySignature"] = json!({"SigningPubKey": h(&second.pk), "TxnSignature": h(&sig)});
    single(t, k)
}

/// Whose second signature a transaction needs is in flight too: a FirewallSet that names another counterparty, a
/// FirewallDelete, a DelegateSet that grants what a later one grants again, a LoanTransfer that moves the loan. xrpld's
/// open ledger has applied them; the last validated one has not, so a refusal that reads what they change is held. The
/// same with the overlay, which holds none of these.
#[test]
fn whose_second_signature_in_flight() {
    let _g = serial();
    let on = ["Firewall", "FirewallLimits", "PermissionDelegationV1_1", "StructuredCredit", "LendingProtocol", "fixCleanup3_4_0"];
    context::force_amendments(Some(on.iter().map(|n| context::amendment_id(n)).collect()));
    let (a, c, n, d) = (key(61), key(62), key(63), key(64));
    let fw = sha512_half(&[&[0x00, 0x55][..], &a.id()[..]].concat());
    let mut w = World::new();
    for k in [&a, &c, &n, &d] {
        w = w.root(k, 0, json!({}));
    }
    let broker = |k: &Key| {
        json!({"LedgerEntryType": "LoanBroker", "Owner": k.addr(), "Account": addr(&[0x77; 20]), "Flags": 0, "Sequence": 3,
               "LoanSequence": 1, "OwnerNode": "0", "VaultNode": "0", "VaultID": h(&[0xCD; 32])})
    };
    let (loan, b1, b2, b3) = ([0xA1; 32], [0xA2; 32], [0xA3; 32], [0xA4; 32]);
    let w = w
        .put(b1, broker(&a))
        .put(b2, broker(&c))
        .put(b3, broker(&n))
        .put(loan, json!({"LedgerEntryType": "Loan", "Borrower": d.addr(), "LoanBrokerID": h(&b1), "Flags": 0, "LoanSequence": 1}))
        .put(fw, json!({"LedgerEntryType": "Firewall", "Owner": a.addr(), "Counterparty": c.addr(), "Backup": d.addr(), "Flags": 0,
                        "OwnerNode": "0"}));
    let id = h(&fw);
    let to_n = cosigned(tx("FirewallSet", &a, 5, 100, json!({"FirewallID": id, "Counterparty": n.addr()})), &a, &c);
    let fee = cosigned(tx("FirewallSet", &a, 5, 100, json!({"FirewallID": id, "MaxFee": "5000"})), &a, &c);
    let gone = cosigned(tx("FirewallDelete", &a, 5, 100, json!({"FirewallID": id})), &a, &c);
    let by_n = cosigned(tx("FirewallDelete", &a, 6, 100, json!({"FirewallID": id})), &a, &n);
    let regkey = single(tx("SetRegularKey", &a, 6, 100, json!({"RegularKey": d.addr()})), &a);
    let grant = json!({"Authorize": d.addr(), "Permissions": [{"Permission": {"PermissionValue": 1}}]});
    let granted = cosigned(tx("DelegateSet", &a, 5, 100, grant.clone()), &a, &c);
    let again = single(tx("DelegateSet", &a, 6, 100, grant), &a);
    let moved = cosigned(tx("LoanTransfer", &a, 5, 100, json!({"LoanID": h(&loan), "LoanBrokerID": h(&b2)})), &a, &c);
    // The next buyer sends: before `moved` its other party is a, after it c.
    let next = cosigned(tx("LoanTransfer", &n, 5, 100, json!({"LoanID": h(&loan), "LoanBrokerID": h(&b3)})), &n, &c);
    let (bad, blocked) = ("Invalid tefBAD_AUTH", "Invalid tefFIREWALL_BLOCK");
    for overlay in [false, true] {
        let mut t = Table { overlay, ..Table::default() };
        t.row("S1 a new counterparty, then it signs", &[&to_n], &by_n, &w,
              ("Held tefBAD_AUTH", "None", Some("FirewallSet")), (bad, "None"));
        t.row("S2 another change of the firewall, then a stranger signs", &[&fee], &by_n, &w,
              (bad, "None", Some("FirewallSet")), (bad, "None"));
        t.row("S3 the firewall deleted, then a new RegularKey", &[&gone], &regkey, &w,
              ("Held tefFIREWALL_BLOCK", "None", Some("FirewallDelete")), (blocked, "None"));
        t.row("S4 a permission granted, then granted again", &[&granted], &again, &w,
              ("Held tefFIREWALL_BLOCK", "None", Some("DelegateSet")), (blocked, "None"));
        t.row("S5 the loan moved, then its new owner signs", &[&moved], &next, &w,
              ("Held tefBAD_AUTH", "None", Some("LoanTransfer")), (bad, "None"));
        let bad = t.bad.clone();
        set_signing_authority(true);
        assert!(bad.is_empty(), "overlay {overlay}: {} rows differ:\n{}", bad.len(), bad.join("\n"));
    }
    done();
}

/// What a firewall lets out is in flight too: its fee cap, a destination it allows, a limit, a line that no longer ripples,
/// a new channel; and what a delegate may do. A refusal that reads what they change is held; one they cannot change is
/// final.
#[test]
fn what_a_firewall_lets_out_in_flight() {
    let _g = serial();
    let on = ["Firewall", "FirewallLimits", "PermissionDelegationV1_1", "SingleAssetVault", "fixCleanup3_4_0"];
    context::force_amendments(Some(on.iter().map(|n| context::amendment_id(n)).collect()));
    set_parent_close_time(Some(10_000));
    let (a, c, n, d, i) = (key(71), key(72), key(73), key(74), key(75));
    let fw = sha512_half(&[&[0x00, 0x55][..], &a.id()[..]].concat());
    let allowed = sha512_half(&[&[0x00, 0x57][..], &a.id()[..], &d.id()[..], &0u32.to_be_bytes()].concat());
    let limit = json!({"FirewallLimit": {"LimitAmount": "5000000", "Period": 3_600, "Spent": "0", "StartDate": 9_000}});
    let w = [&c, &n, &d, &i].iter().fold(World::new(), |w, k| w.root(k, 0, json!({})));
    let w = w
        .root(&a, 0, limit)
        .put(fw, json!({"LedgerEntryType": "Firewall", "Owner": a.addr(), "Counterparty": c.addr(), "Backup": i.addr(), "Flags": 0,
                        "OwnerNode": "0", "MaxFee": "5000", "LimitCount": 1}))
        .put(allowed, json!({"LedgerEntryType": "WithdrawPreauth", "Account": a.addr(), "Authorize": d.addr(), "Flags": 0,
                             "OwnerNode": "0"}));
    let id = h(&fw);
    let by_c = |kind: &str, x: Value| cosigned(tx(kind, &a, 5, 100, x), &a, &c);
    let pay = |to: &Key, fee: u64, drops: &str| single(tx("Payment", &a, 6, fee, json!({"Destination": to.addr(), "Amount": drops})), &a);
    let cap = by_c("FirewallSet", json!({"FirewallID": id, "MaxFee": "9000"}));
    let allow = by_c("WithdrawPreauth", json!({"FirewallID": id, "Authorize": n.addr()}));
    let xrp = json!({"currency": "XRP"});
    let raise = by_c("FirewallLimitSet", json!({"Asset": xrp, "LimitAmount": "9000000", "Period": 3_600}));
    let trust = |seq: u32, flags: u32| {
        let usd = json!({"currency": "USD", "issuer": i.addr(), "value": "10"});
        single(tx("TrustSet", &a, seq, 100, json!({"LimitAmount": usd, "Flags": flags})), &a)
    };
    let channel = keylet::pay_channel_key(&a.id(), &d.id(), 5).0;
    let opened = json!({"Destination": d.addr(), "Amount": "5", "SettleDelay": 60, "PublicKey": h(&a.pk)});
    let opened = single(tx("PaymentChannelCreate", &a, 5, 100, opened), &a);
    let fund = single(tx("PaymentChannelFund", &a, 6, 100, json!({"Channel": h(&channel), "Amount": "5"})), &a);
    let grant = json!({"Authorize": n.addr(), "Permissions": [{"Permission": {"PermissionValue": 1}}]});
    let grant = by_c("DelegateSet", grant);
    let mut acts = tx("Payment", &a, 6, 100, json!({"Destination": d.addr(), "Amount": "5", "Delegate": n.addr()}));
    acts["Flags"] = json!(0);
    let acts = single(acts, &n);
    let earlier = single(tx("Payment", &a, 5, 100, json!({"Destination": d.addr(), "Amount": "5"})), &a);
    let (held, blocked, over) = ("Held tefFIREWALL_BLOCK", "Invalid tefFIREWALL_BLOCK", "Invalid tefFIREWALL_LIMIT");
    let none = "Held terNO_DELEGATE_PERMISSION";
    for overlay in [false, true] {
        let mut t = Table { overlay, ..Table::default() };
        t.row("F1 a higher fee cap, then a fee above the old one", &[&cap], &pay(&d, 6_000, "5"), &w,
              (held, "None", Some("FirewallSet")), (blocked, "None"));
        t.row("F2 a destination allowed, then paid", &[&allow], &pay(&n, 100, "5"), &w,
              (held, "None", Some("WithdrawPreauth")), (blocked, "None"));
        t.row("F3 a destination allowed, another paid", &[&allow], &pay(&i, 100, "5"), &w,
              (blocked, "None", Some("WithdrawPreauth")), (blocked, "None"));
        t.row("F4 a higher limit, then more than the old one", &[&raise], &pay(&d, 100, "6000000"), &w,
              ("Held tefFIREWALL_LIMIT", "None", Some("FirewallLimitSet")), (over, "None"));
        t.row("F5 a line that does not ripple, then its limit again", &[&trust(5, 0x0002_0000)], &trust(6, 0), &w,
              (held, "None", Some("TrustSet")), (blocked, "None"));
        t.row("F6 a channel opened, then funded", &[&opened], &fund, &w,
              (held, "None", Some("PaymentChannelCreate")), (blocked, "None"));
        t.row("F7 a delegate named, then it acts", &[&grant], &acts, &w,
              (none, "None", Some("DelegateSet")), (none, "None"));
        t.row("F8 a payment, then one to a destination not allowed", &[&earlier], &pay(&n, 100, "5"), &w,
              (blocked, "None", Some("Payment")), (blocked, "None"));
        let bad = t.bad.clone();
        set_signing_authority(true);
        assert!(bad.is_empty(), "overlay {overlay}: {} rows differ:\n{}", bad.len(), bad.join("\n"));
    }
    set_parent_close_time(None);
    done();
}
