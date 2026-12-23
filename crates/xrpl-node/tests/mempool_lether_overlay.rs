//! Feature `pq`, AlphaNet's profile: the Lether half of option B (`docs/post-quantum/open-ledger-2026-12-15.md` §10):
//! a confidential prediction made on the validated state and what the pending transactions write, in the order they
//! arrived (`set_in_flight_overlay(true)`).
//!
//! - `pairs_and_chains`, `what_stays_unknown`: tables. Each row notes some transactions as pending, then judges one more
//!   three times: through the overlay, with the record alone (option A) and with neither. The Sends' proofs are junk,
//!   so a Send that passes everything else predicts `tecBAD_PROOF`: a row shows what the pending transactions changed
//!   by the code before it.
//! - `the_overlay_holds_what_xrpld_wrote`: two runs of a private network of xrpld 5f17c29, 32 transactions with genuine
//!   proofs. Each is judged with every one before it pending, and must be `tesSUCCESS` as it was in xrpld; the entries
//!   the overlay then holds are compared, field by field, with those xrpld's metadata says it left.
//! - `every_lab_record` (ignored: it reads the lab's own records, named by `LETHER_DRILL_RECORDS`): the same comparison
//!   over whole drills, one transaction at a time on the ledger before it, and in chains.
//!
//!   cargo test -p xrpl-node --features pq --test mempool_lether_overlay -- --nocapture
#![cfg(feature = "pq")]

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard};

use serde_json::{json, Value};
use xrpl_core::codec::definitions::Definitions;
use xrpl_core::crypto::secp256k1;
use xrpl_core::crypto::signing::{public_key_to_account_id, sha512_half};
use xrpl_ledger::ledger::keylet;
use xrpl_node::mempool::{
    context, in_flight_count, in_flight_note, lattice_verify_timing, note_in_flight, overlay_entry, prune_in_flight,
    set_in_flight, set_in_flight_considered, set_in_flight_overlay, set_parent_close_time, set_signing_authority,
    validate_transaction_predicted, Prediction, ValidationResult,
};
use xrpl_node::pq::{self, Profile};

static SERIAL: Mutex<()> = Mutex::new(());

const QUANTUM: [fn(Option<bool>); 6] = [pq::force_quantum, pq::force_quantum_uov, pq::force_quantum_falcon,
    pq::force_quantum_sphincs, pq::force_quantum_mldsa65, pq::force_on_chain_manifests];

fn rules(names: &[&str]) {
    context::force_amendments(Some(names.iter().map(|n| context::amendment_id(n)).collect()));
}

fn serial() -> MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    pq::force_profile(Some(Profile::AlphaNet));
    for f in QUANTUM {
        f(Some(true));
    }
    rules(&["MPTokensV1", "fixCleanup3_4_0", "ConfidentialTransfer", "ConfidentialMPTKeyRotation",
            "ConfidentialTransferLattice", "Credentials", "ConfidentialVoting"]);
    context::set_network_id(0);
    context::set_max_fee_drops(None);
    set_parent_close_time(Some(1_000));
    set_signing_authority(true);
    g
}

fn done() {
    set_in_flight(false);
    set_in_flight_overlay(false);
    set_in_flight_considered(true);
    set_signing_authority(false);
    set_parent_close_time(None);
    pq::force_profile(None);
    for f in QUANTUM {
        f(None);
    }
    context::force_amendments(None);
    context::set_network_id(0);
}

/// xrpld 5f17c29's numbering (`42FEACC3…`), the lab's.
static DEFS: LazyLock<Definitions> = LazyLock::new(|| {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/server_definitions_alphanet_5f17c29_2026-12-14.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    Definitions::from_server_definitions(&v).unwrap()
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

/// `t` signed by `k` alone.
fn single(mut t: Value, k: &Key) -> Vec<u8> {
    t["SigningPubKey"] = json!(h(&k.pk));
    let data = DEFS.encode_for_signing(&t).expect("encodes for signing");
    t["TxnSignature"] = json!(h(&k.sign(&data)));
    DEFS.encode(&t).expect("encodes")
}

// ---- ledger state ---------------------------------------------------------------------------------------------------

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

/// The issuance of the lattice world, and an MPToken of it.
fn iss_key(p: &Lattice) -> [u8; 32] {
    keylet::mpt_issuance_key(&mptid(&p.i)).0
}

fn token_key(p: &Lattice, who: &Key) -> [u8; 32] {
    keylet::mptoken_key(&keylet::mpt_issuance_key(&mptid(&p.i)), &who.id()).0
}

/// `w` with fields of the entry at `k` changed.
fn with(w: &World, k: [u8; 32], change: Value) -> World {
    let mut w = w.clone();
    let mut v = DEFS.decode(&w.entries[&k]).expect("entry decodes");
    for (n, x) in change.as_object().unwrap() {
        v[n] = x.clone();
    }
    w.entries.insert(k, DEFS.encode(&v).expect("entry encodes"));
    w
}

fn without(w: &World, k: [u8; 32]) -> World {
    let mut w = w.clone();
    w.entries.remove(&k);
    w
}

fn preauth_key(p: &Lattice) -> [u8; 32] {
    keylet::deposit_preauth_key(&p.b.id(), &p.a.id()).0
}

fn cred_key(p: &Lattice) -> [u8; 32] {
    keylet::credential_key(&p.a.id(), &p.i.id(), b"LETHER").0
}

// ---- the tables -----------------------------------------------------------------------------------------------------

/// The verdict, the prediction and the note, short.
fn judge(blob: &[u8], state: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>) -> (String, String, Option<String>) {
    let (r, _, _, p) = validate_transaction_predicted(blob, state);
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

#[derive(Default)]
struct Table {
    rows: usize,
    bad: Vec<String>,
}

impl Table {
    /// `blob` judged on `w` with `flight` pending: through the overlay, a prediction that starts as `on.0` says (an
    /// `Unknown` holds each word of `on.1`) and a note that holds them (none: no note); with the record alone
    /// `record`; with neither `off`. The verdict is `Valid` each time.
    fn row(&mut self, name: &str, flight: &[&[u8]], blob: &[u8], w: &World, on: (&str, &[&str]), record: &str, off: &str) {
        self.rows += 1;
        let state = w.state();
        for (mode, want) in [("overlay", on.0), ("record", record), ("off", off)] {
            set_in_flight(mode != "off");
            set_in_flight_overlay(mode == "overlay");
            for f in flight {
                assert_eq!(note_in_flight(f), mode != "off", "{name}: noted");
            }
            let got = judge(blob, &state);
            let words = |s: &str| on.1.iter().all(|x| s.contains(x));
            let detail = match mode {
                "overlay" => (want != "Unknown" || words(&got.1)) && got.2.as_deref().map_or(on.1.is_empty(), words),
                "off" => got.2.is_none(),
                _ => true,
            };
            if got.0 != "Valid" || !got.1.starts_with(want) || !detail {
                self.bad.push(format!("{name}: {mode}: {got:?}; want {want} {:?}", on.1));
            }
        }
        set_in_flight(false);
        set_in_flight_overlay(false);
    }
    fn finish(self) {
        done();
        assert!(self.bad.is_empty(), "{} of {} rows differ:\n{}", self.bad.len(), self.rows, self.bad.join("\n"));
        println!("{} rows as expected", self.rows);
    }
}

const BAD: &str = "Code tecBAD_PROOF";
const THROUGH: &str = "through the overlay of pending transactions";

fn signed(kind: &str, from: &Key, seq: u32, extra: Value) -> Vec<u8> {
    single(tx(kind, from, seq, 100, extra), from)
}

fn convert(p: &Lattice, from: &Key, seq: u32, amount: u32) -> Vec<u8> {
    signed("ConfidentialMPTConvert", from, seq, json!({"MPTokenIssuanceID": h(&mptid(&p.i)), "MPTAmount": amount.to_string()}))
}

fn merge(p: &Lattice, from: &Key, seq: u32) -> Vec<u8> {
    signed("ConfidentialMPTMergeInbox", from, seq, json!({"MPTokenIssuanceID": h(&mptid(&p.i))}))
}

fn lether(p: &Lattice) -> Value {
    json!({"Issuer": p.i.addr(), "CredentialType": h(b"LETHER")})
}

const ACCEPTED: u32 = 0x0001_0000;

/// A credential of A's from I, of type `kind`.
fn credential(p: &Lattice, kind: &[u8], extra: Value) -> Value {
    let mut v = json!({"LedgerEntryType": "Credential", "Subject": p.a.addr(), "Issuer": p.i.addr(),
                       "CredentialType": h(kind), "Flags": 0, "IssuerNode": "0", "SubjectNode": "0"});
    for (n, x) in extra.as_object().unwrap() {
        v[n] = x.clone();
    }
    v
}

fn pair_key(p: &Lattice) -> [u8; 32] {
    keylet::deposit_preauth_credentials_key(&p.b.id(), &[(p.i.id(), b"LETHER".to_vec())]).0
}

/// The lattice world with (I, LETHER) preauthorized by B in place of A, and A's credential when `cred` is given.
fn credential_world(p: &Lattice, w: &World, cred: Option<Value>) -> World {
    let list = json!([{"Credential": {"Issuer": p.i.addr(), "CredentialType": h(b"LETHER")}}]);
    let out = without(w, preauth_key(p)).put(
        pair_key(p),
        json!({"LedgerEntryType": "DepositPreauth", "Account": p.b.addr(), "OwnerNode": "0", "AuthorizeCredentials": list}),
    );
    match cred {
        Some(c) => out.put(cred_key(p), credential(p, b"LETHER", c)),
        None => out,
    }
}

#[test]
fn pairs_and_chains() {
    let _g = serial();
    let (p, w) = lattice();
    let mut t = Table::default();
    let full = |n: u8| with(&w, token_key(&p, &p.a), json!({"ConfidentialAdds": n}));
    let s = |seq: u32| send(&p, seq, json!({}));
    let with_cred = |seq: u32| send(&p, seq, json!({"CredentialIDs": [h(&cred_key(&p))]}));

    // The counter and the version. A's counter at 22: one Convert fills it.
    t.row("C1 Convert, then a Send: A's counter is full", &[&convert(&p, &p.a, 5, 1)], &s(6), &full(22),
          ("Code tecLIMIT_EXCEEDED", &[THROUGH, "ConfidentialMPTConvert"]), "Unknown", BAD);
    t.row("C2 Convert, then a Send: a counter of 21 has room", &[&convert(&p, &p.a, 5, 1)], &s(6), &full(21),
          (BAD, &[THROUGH, "ConfidentialMPTConvert"]), "Unknown", BAD);
    t.row("C3 Convert, Merge, then a Send", &[&convert(&p, &p.a, 5, 1), &merge(&p, &p.a, 6)], &s(7), &full(21),
          (BAD, &["ConfidentialMPTConvert", "ConfidentialMPTMergeInbox"]), "Unknown", BAD);
    t.row("C4 a merge does not empty the counter", &[&convert(&p, &p.a, 5, 1), &merge(&p, &p.a, 6), &convert(&p, &p.a, 7, 1)],
          &s(8), &full(21), ("Code tecLIMIT_EXCEEDED", &["ConfidentialMPTConvert"]), "Unknown", BAD);
    t.row("C5 B's Convert fills B's counter: A's Send", &[&convert(&p, &p.b, 5, 1)], &s(5),
          &with(&w, token_key(&p, &p.b), json!({"ConfidentialAdds": 22})),
          ("Code tecLIMIT_EXCEEDED", &["ConfidentialMPTConvert"]), "Unknown", BAD);
    // The public amounts: A holds 50; the issuance's confidential amount may reach 2^32 - 1.
    t.row("C6 Convert 40, then Convert 20 of 50", &[&convert(&p, &p.a, 5, 40)], &convert(&p, &p.a, 6, 20), &w,
          ("Code tecINSUFFICIENT_FUNDS", &["ConfidentialMPTConvert"]), "Unknown", "Code tesSUCCESS");
    t.row("C7 Convert 40, then Convert 10 of 50", &[&convert(&p, &p.a, 5, 40)], &convert(&p, &p.a, 6, 10), &w,
          ("Code tesSUCCESS", &["ConfidentialMPTConvert"]), "Unknown", "Code tesSUCCESS");
    let near = with(&w, iss_key(&p), json!({"ConfidentialOutstandingAmount": "4294967290"}));
    t.row("C8 A's Convert 5, then B's Convert 1: the confidential supply is full", &[&convert(&p, &p.a, 5, 5)],
          &convert(&p, &p.b, 5, 1), &near, ("Code tecLIMIT_EXCEEDED", &["ConfidentialMPTConvert"]), "Unknown", "Code tesSUCCESS");

    // Credentials.
    let accept = signed("CredentialAccept", &p.a, 5, lether(&p));
    t.row("C9 CredentialAccept, then a Send with it", &[&accept], &with_cred(6), &credential_world(&p, &w, Some(json!({}))),
          (BAD, &[THROUGH, "CredentialAccept"]), "Unknown", "Code tecBAD_CREDENTIALS");
    let create = signed("CredentialCreate", &p.i, 5, json!({"Subject": p.a.addr(), "CredentialType": h(b"LETHER")}));
    t.row("C10 CredentialCreate, then a Send with it: not accepted", &[&create], &with_cred(5), &credential_world(&p, &w, None),
          ("Code tecBAD_CREDENTIALS", &["CredentialCreate"]), "Unknown", "Code tecBAD_CREDENTIALS");
    t.row("C11 CredentialCreate, CredentialAccept, then a Send", &[&create, &accept], &with_cred(6), &credential_world(&p, &w, None),
          (BAD, &["CredentialCreate", "CredentialAccept"]), "Unknown", "Code tecBAD_CREDENTIALS");
    let held = credential_world(&p, &w, Some(json!({"Flags": ACCEPTED})));
    let delete = signed("CredentialDelete", &p.i, 5, json!({"Subject": p.a.addr(), "CredentialType": h(b"LETHER")}));
    t.row("C12 CredentialDelete, then a Send with it", &[&delete], &with_cred(5), &held,
          ("Code tecBAD_CREDENTIALS", &["CredentialDelete"]), "Unknown", BAD);

    // DepositPreauth and the account flags.
    let closed = without(&w, preauth_key(&p));
    let authorize = signed("DepositPreauth", &p.b, 5, json!({"Authorize": p.a.addr()}));
    t.row("C13 DepositPreauth, then a Send", &[&authorize], &s(5), &closed,
          (BAD, &[THROUGH, "DepositPreauth"]), "Unknown", "Code tecNO_PERMISSION");
    let unauthorize = signed("DepositPreauth", &p.b, 5, json!({"Unauthorize": p.a.addr()}));
    t.row("C14 DepositPreauth withdrawn, then a Send", &[&unauthorize], &s(5), &w,
          ("Code tecNO_PERMISSION", &["DepositPreauth"]), "Unknown", BAD);
    let pairs = json!([{"Credential": {"Issuer": p.i.addr(), "CredentialType": h(b"OTHER")}},
                       {"Credential": {"Issuer": p.i.addr(), "CredentialType": h(b"LETHER")}}]);
    let two = signed("DepositPreauth", &p.b, 5, json!({"AuthorizeCredentials": pairs}));
    let other = keylet::credential_key(&p.a.id(), &p.i.id(), b"OTHER").0;
    let both = without(&held, pair_key(&p)).put(other, credential(&p, b"OTHER", json!({"Flags": ACCEPTED})));
    t.row("C15 DepositPreauth of two credentials, then a Send with both", &[&two],
          &send(&p, 5, json!({"CredentialIDs": [h(&cred_key(&p)), h(&other)]})), &both,
          (BAD, &["DepositPreauth"]), "Unknown", "Code tecNO_PERMISSION");
    let set = |f: Value| signed("AccountSet", &p.b, 5, f);
    let open = w.clone().root(&p.b, 0, json!({}));
    t.row("C16 DepositAuth set, then a Send", &[&set(json!({"SetFlag": 9}))], &s(5), &open,
          (BAD, &["AccountSet"]), "Unknown", "Code tecNO_PERMISSION");
    t.row("C17 DepositAuth cleared, then a Send", &[&set(json!({"ClearFlag": 9}))], &s(5), &w,
          ("Code tecNO_PERMISSION", &["AccountSet"]), "Unknown", BAD);
    t.row("C18 RequireDest set, then a Send without a tag", &[&set(json!({"SetFlag": 1}))], &s(5), &w,
          ("Code tecDST_TAG_NEEDED", &["AccountSet"]), "Unknown", BAD);
    t.row("C19 DepositAuth set, then DepositPreauth, then a Send",
          &[&set(json!({"SetFlag": 9})), &signed("DepositPreauth", &p.b, 6, json!({"Authorize": p.a.addr()}))], &s(5),
          &without(&open, preauth_key(&p)), (BAD, &["AccountSet", "DepositPreauth"]), "Unknown", "Code tecNO_PERMISSION");

    // What does not touch what the Send reads.
    let pays = signed("Payment", &p.a, 5, json!({"Destination": p.c.addr(), "Amount": "1000000"}));
    t.row("C20 an XRP Payment by the sender, then a Send", &[&pays], &s(6), &w, (BAD, &[THROUGH, "Payment"]), "Unknown", BAD);
    // The note of these two is the record's: the verdict read a root they change, the prediction nothing they write.
    let to_b = signed("Payment", &p.c, 5, json!({"Destination": p.b.addr(), "Amount": "1000000"}));
    t.row("C21 an XRP Payment to the destination, then a Send", &[&to_b], &s(5), &w,
          (BAD, &["Payment", "the destination's account"]), "Unknown", BAD);
    let offer = signed("OfferCreate", &p.b, 5, json!({"TakerPays": "1000000", "TakerGets":
        {"currency": "USD", "issuer": p.c.addr(), "value": "1"}}));
    t.row("C22 an offer by the destination, then a Send", &[&offer], &s(5), &w,
          (BAD, &["the account's sequence and balance"]), "Unknown", BAD);
    t.finish();
}

#[test]
fn what_stays_unknown() {
    let _g = serial();
    let (p, w) = lattice();
    let mut t = Table::default();
    let s = |seq: u32| send(&p, seq, json!({}));
    let id = h(&mptid(&p.i));
    let token = |v: u32| json!({"mpt_issuance_id": id, "value": v.to_string()});
    let u = "Unknown";

    let pays = signed("Payment", &p.c, 5, json!({"Destination": p.a.addr(), "Amount": token(5)}));
    t.row("U1 a Payment of the token to A, then A's Convert", &[&pays], &convert(&p, &p.a, 5, 1), &w,
          (u, &["Payment", "a payment of a token is not ported"]), u, "Code tesSUCCESS");
    let issues = signed("Payment", &p.i, 5, json!({"Destination": p.c.addr(), "Amount": token(5)}));
    t.row("U2 the issuer pays the token to C, then A's Convert: the outstanding amount", &[&issues], &convert(&p, &p.a, 5, 1), &w,
          (u, &["Payment"]), u, "Code tesSUCCESS");
    t.row("U3 a Send whose own prediction is tecBAD_PROOF, then another", &[&s(5)], &s(6), &w,
          (u, &["ConfidentialMPTSend", "its own prediction is tecBAD_PROOF"]), u, BAD);
    t.row("U4 that Send, then B's MergeInbox", &[&s(5)], &merge(&p, &p.b, 5), &w,
          (u, &["ConfidentialMPTSend"]), u, "Code tesSUCCESS");
    let lock = signed("MPTokenIssuanceSet", &p.i, 5, json!({"MPTokenIssuanceID": id, "Flags": 1}));
    t.row("U5 the issuance locked, then a Send", &[&lock], &s(5), &w, (u, &["MPTokenIssuanceSet", "not ported"]), u, BAD);
    let lock_a = signed("MPTokenIssuanceSet", &p.i, 5, json!({"MPTokenIssuanceID": id, "Flags": 1, "Holder": p.a.addr()}));
    t.row("U6 A's MPToken locked, then a Send", &[&lock_a], &s(5), &w, (u, &["MPTokenIssuanceSet"]), u, BAD);
    t.row("U7 A's MPToken locked, then B's Convert: another MPToken", &[&lock_a], &convert(&p, &p.b, 5, 1), &w,
          ("Code tesSUCCESS", &["MPTokenIssuanceSet"]), u, "Code tesSUCCESS");
    let ticket = {
        let mut x = tx("ConfidentialMPTMergeInbox", &p.b, 0, 100, json!({"MPTokenIssuanceID": id}));
        x["TicketSequence"] = json!(3);
        single(x, &p.b)
    };
    t.row("U8 a MergeInbox by a ticket, then a Send to B", &[&ticket], &s(5), &w,
          (u, &["ConfidentialMPTMergeInbox", "ticket"]), u, BAD);
    t.row("U9 a gap: B's sequence 6 pending without 5, then a Send to B", &[&merge(&p, &p.b, 6)], &s(5), &w,
          (u, &["ConfidentialMPTMergeInbox", "its sequence is 6"]), u, BAD);
    t.row("U10 a gap before the one judged", &[&merge(&p, &p.a, 5)], &s(7), &w,
          (u, &["ConfidentialMPTMergeInbox", "leaves a gap"]), u, BAD);
    t.row("U11 the one judged has a pending one's sequence", &[&merge(&p, &p.a, 5)], &s(5), &w,
          (u, &["ConfidentialMPTMergeInbox", "has this sequence"]), u, BAD);
    t.row("U12 two pending with one sequence", &[&merge(&p, &p.b, 5), &convert(&p, &p.b, 5, 1)], &s(5), &w,
          (u, &["another pending transaction has its sequence"]), u, BAD);
    let offer = signed("OfferCreate", &p.b, 5, json!({"TakerPays": "1000000", "TakerGets":
        {"currency": "USD", "issuer": p.c.addr(), "value": "1"}}));
    t.row("U13 an offer by B, B's MergeInbox after it, then a Send to B", &[&offer, &merge(&p, &p.b, 6)], &s(5), &w,
          (u, &["ConfidentialMPTMergeInbox", "it follows transaction type 7"]), u, BAD);
    let token_offer = signed("OfferCreate", &p.c, 5, json!({"TakerPays": "1000000", "TakerGets": token(1)}));
    t.row("U14 an offer of the token by C: it may cross anyone's", &[&token_offer], &s(5), &w, (u, &["transaction type 7"]), u, BAD);
    let finish = signed("EscrowFinish", &p.c, 5, json!({"Owner": p.b.addr(), "OfferSequence": 3}));
    t.row("U15 an EscrowFinish: its fields do not name the token", &[&finish], &s(5), &w,
          (u, &["EscrowFinish", "do not name"]), u, BAD);
    let ballot = signed("BallotCastVote", &p.b, 5, json!({"BallotID": h(&[7; 32]), "BallotWeight": "1", "ZKProof": h(&[1; 64])}));
    t.row("U16 a vote by B, then a Send to B", &[&ballot], &s(5), &w, (u, &["BallotCastVote"]), u, BAD);
    let drain = signed("Payment", &p.a, 5, json!({"Destination": p.c.addr(), "Amount": "999999800"}));
    t.row("U17 A's XRP goes, then a Send A may not pay for", &[&drain], &s(6), &w,
          (u, &["Payment", "may not be able to pay the fee"]), u, BAD);
    // The reserve is 1 XRP and 0.2 XRP for each object; B is one drop short of the first.
    let poor = without(&w.clone().root(&p.b, DEPOSIT_AUTH, json!({"Balance": "1199999"})), preauth_key(&p));
    t.row("U18 a DepositPreauth B may not have the reserve for",
          &[&signed("DepositPreauth", &p.b, 5, json!({"Authorize": p.a.addr()}))], &s(5), &poor,
          (u, &["DepositPreauth", "may not meet the reserve"]), u, "Code tecNO_PERMISSION");
    let set = |f: Value| signed("AccountSet", &p.b, 5, f);
    t.row("U19 an AccountSet of another flag by B", &[&set(json!({"SetFlag": 8}))], &s(5), &w,
          (u, &["AccountSet", "not ported"]), u, BAD);
    t.row("U20 an AccountSet with a Domain", &[&set(json!({"SetFlag": 9, "Domain": "AA"}))], &s(5), &w,
          (u, &["AccountSet", "a field or a flag"]), u, BAD);
    let cheap = single(tx("ConfidentialMPTMergeInbox", &p.b, 5, 99, json!({"MPTokenIssuanceID": id})), &p.b);
    t.row("U21 a held transaction (its fee is below the floor), then a Send to B", &[&cheap], &s(5), &w,
          (u, &["ConfidentialMPTMergeInbox", "does not call it Valid"]), u, BAD);
    let limited = credential_world(&p, &w, Some(json!({"Expiration": 999})));
    t.row("U22 CredentialAccept of an expired credential", &[&signed("CredentialAccept", &p.a, 5, lether(&p))],
          &send(&p, 6, json!({"CredentialIDs": [h(&cred_key(&p))]})), &limited,
          (u, &["CredentialAccept", "tecEXPIRED"]), u, "Code tecBAD_CREDENTIALS");
    let authorize = signed("MPTokenAuthorize", &p.c, 5, json!({"MPTokenIssuanceID": id}));
    t.row("U23 C opts in: another holder's MPToken", &[&authorize], &s(5), &w, (BAD, &["MPTokenAuthorize"]), u, BAD);
    let rekey = signed("SetRegularKey", &p.a, 5, json!({"RegularKey": p.c.addr()}));
    t.row("U24 SetRegularKey by A, then its Send", &[&rekey], &s(6), &w, (u, &["SetRegularKey"]), u, BAD);
    let made = signed("Payment", &p.c, 5, json!({"Destination": addr(&[0x77; 20]), "Amount": "1000000"}));
    let to_new = send(&p, 5, json!({"Destination": addr(&[0x77; 20])}));
    t.row("U25 a Payment may create the destination", &[&made], &to_new, &w,
          (u, &["Payment", "may create this account"]), u, "Code tecNO_TARGET");
    // A ballot type's prediction is the record's, with the overlay on too.
    let no_ballot = signed("BallotDelete", &p.b, 5, json!({"BallotID": h(&[7; 32])}));
    t.row("U26 an EscrowFinish, then a ballot type", &[&finish], &no_ballot, &w,
          (u, &["EscrowFinish", "do not name"]), u, "Code tecNO_ENTRY");
    t.finish();
}

/// Noted before the overlay was on; judged again while pending; the open ledger; a validated ledger; the bound.
#[test]
fn the_record_the_ledger_and_the_bounds() {
    let _g = serial();
    let (p, w) = lattice();
    let state = w.state();
    let s5 = send(&p, 5, json!({}));
    let s6 = send(&p, 6, json!({}));
    let first = convert(&p, &p.a, 5, 40);
    set_in_flight(true);
    assert!(note_in_flight(&first));
    set_in_flight_overlay(true);
    assert!(judge(&s6, &state).1.contains("noted before the overlay was on"));

    set_in_flight(true);
    assert!(note_in_flight(&first));
    assert_eq!(judge(&s6, &state).1, BAD);
    // The pending one judged again: against what came before it, which is nothing.
    assert_eq!(judge(&first, &state), ("Valid".into(), "Code tesSUCCESS".into(), None));
    // xrpld's open ledger holds it already.
    let more = convert(&p, &p.a, 6, 20);
    set_in_flight_considered(false);
    assert_eq!(judge(&more, &state).1, "Code tesSUCCESS");
    assert!(overlay_entry(&token_key(&p, &p.a), &state).is_none());
    set_in_flight_considered(true);
    // A refusal that turns on a pending transaction is a prediction: the verdict stays Valid (so in every row above).
    let got = judge(&more, &state);
    assert_eq!((got.0.as_str(), got.1.as_str()), ("Valid", "Code tecINSUFFICIENT_FUNDS"));

    // A state that moved on before the caller said so: A's 40 are converted there, and are not converted twice.
    let after = with(&w, token_key(&p, &p.a), json!({"MPTAmount": "10", "ConfidentialAdds": 2})).root(&p.a, 0, json!({"Sequence": 6}));
    let later = after.state();
    let ten = convert(&p, &p.a, 6, 10);
    let got = judge(&ten, &later);
    assert!(got.1 == "Code tesSUCCESS" && !got.2.clone().unwrap_or_default().contains(THROUGH), "{got:?}");
    prune_in_flight(9, &later);
    assert_eq!(in_flight_count(), 0);
    assert_eq!(judge(&ten, &later).1, "Code tesSUCCESS");

    // Past the last ledger that may hold it, a pending transaction can no longer apply.
    let mut ends = tx("ConfidentialMPTConvert", &p.a, 5, 100, json!({"MPTokenIssuanceID": h(&mptid(&p.i)), "MPTAmount": "40"}));
    ends["LastLedgerSequence"] = json!(20);
    assert!(note_in_flight(&single(ends, &p.a)));
    prune_in_flight(19, &state);
    assert_eq!(judge(&more, &state).1, "Code tecINSUFFICIENT_FUNDS");
    prune_in_flight(20, &state);
    assert_eq!(in_flight_count(), 1, "the record keeps it one ledger more");
    assert!(judge(&more, &state).1.contains("its last ledger is behind"));

    // The bound: 256 are applied, and the one after them is not.
    set_in_flight(true);
    let noop = |n: u32| signed("AccountSet", &p.b, 5 + n, json!({}));
    for n in 0..256 {
        assert!(note_in_flight(&noop(n)));
        // Each check judges the few noted since the last: none is left for want of budget.
        if n % 32 == 31 {
            judge(&s5, &state);
        }
    }
    let at = std::time::Instant::now();
    assert_eq!(judge(&s5, &state).1, BAD);
    println!("a check with 256 pending, applied already: {} us", at.elapsed().as_micros());
    prune_in_flight(10, &state);
    let at = std::time::Instant::now();
    assert_eq!(judge(&s5, &state).1, BAD);
    println!("the same after a validated ledger: {} us", at.elapsed().as_micros());
    assert!(note_in_flight(&noop(256)));
    assert!(judge(&s5, &state).1.contains("more are pending than the overlay applies"));
    done();
}

// ---- what xrpld wrote -------------------------------------------------------------------------------------------------

/// The fields the overlay does not write: threading, and the directory page of a new entry.
const NOT_WRITTEN: [&str; 5] = ["PreviousTxnID", "PreviousTxnLgrSeq", "OwnerNode", "IssuerNode", "SubjectNode"];
/// The entries it writes.
const WRITTEN: [&str; 4] = ["MPToken", "MPTokenIssuance", "Credential", "DepositPreauth"];

fn is_hash(v: &Value) -> bool {
    v.as_str().is_some_and(|s| s.starts_with("sha256:"))
}

/// A long blob as the vector keeps it: its SHA-256.
fn short(v: &Value) -> Value {
    use sha2::{Digest, Sha256};
    match v {
        Value::String(s) if s.len() > 200 && !is_hash(v) => {
            json!(format!("sha256:{}", hex::encode_upper(Sha256::digest(hex::decode(s).unwrap()))))
        }
        v => v.clone(),
    }
}

fn key_of(index: &str) -> [u8; 32] {
    hex::decode(index).unwrap().try_into().unwrap()
}

/// The overlay's entry `ours` against xrpld's (null: deleted): how many fields were compared, and a line for each that
/// differs.
fn differences(what: &str, ours: Option<&[u8]>, xrplds: &Value) -> (usize, Vec<String>) {
    let Some(ours) = ours.filter(|_| !xrplds.is_null()) else {
        let same = xrplds.is_null() && ours.is_none();
        return (1, if same { vec![] } else { vec![format!("{what}: here {}, in xrpld {}", ours.is_some(), !xrplds.is_null())] });
    };
    let ours = DEFS.decode(ours).expect("the overlay's entry decodes");
    // xrpld's in the codec's own form, but for the blobs the vector holds as hashes.
    let whole: serde_json::Map<_, _> = xrplds.as_object().unwrap().iter().filter(|(_, v)| !is_hash(v)).map(|(k, v)| (k.clone(), v.clone())).collect();
    let theirs = DEFS.decode(&DEFS.encode(&whole.into()).unwrap()).unwrap();
    let names: std::collections::BTreeSet<&String> = ours.as_object().unwrap().keys().chain(xrplds.as_object().unwrap().keys()).collect();
    let (mut n, mut out) = (0, vec![]);
    for f in names.into_iter().filter(|f| !NOT_WRITTEN.contains(&f.as_str())) {
        n += 1;
        let o = ours.get(f).map(short);
        let t = xrplds.get(f).filter(|v| is_hash(v)).or_else(|| theirs.get(f)).map(short);
        if o != t {
            out.push(format!("{what}: {f}: here {o:?}, in xrpld {t:?}"));
        }
    }
    (n, out)
}

fn state_of(entries: &HashMap<String, Value>, fees: &Value) -> HashMap<[u8; 32], Vec<u8>> {
    let f = json!({"LedgerEntryType": "FeeSettings", "BaseFeeDrops": fees["base_fee"].to_string(), "Flags": 0,
                   "ReserveBaseDrops": fees["reserve_base"].to_string(), "ReserveIncrementDrops": fees["reserve_inc"].to_string()});
    let mut s = HashMap::from([(keylet::fee_settings_key().0, DEFS.encode(&f).unwrap())]);
    for (k, v) in entries {
        s.insert(key_of(k), DEFS.encode(v).unwrap_or_else(|e| panic!("{k}: {e}")));
    }
    s
}

/// The rules of a lab network: the amendments its record names, and fixCleanup3_4_0; nothing pending.
fn network(id: u32, amendments: &[&str]) {
    context::set_network_id(id);
    rules(&[amendments, &["fixCleanup3_4_0"]].concat());
    set_in_flight(true);
    set_in_flight_overlay(true);
}

fn vector() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/lether_overlay_chains_2026-12-15.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn chain_state(c: &Value) -> HashMap<[u8; 32], Vec<u8>> {
    let on: Vec<&str> = c["amendments"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
    network(u32::try_from(c["network_id"].as_u64().unwrap()).unwrap(), &on);
    let base: HashMap<String, Value> = serde_json::from_value(c["base"].clone()).unwrap();
    state_of(&base, &c["fees"])
}

#[test]
fn the_overlay_holds_what_xrpld_wrote() {
    let _g = serial();
    let (mut rows, mut fields, mut bad) = (0, 0, Vec::new());
    for c in vector()["chains"].as_array().unwrap() {
        let state = chain_state(c);
        let read = |k: &[u8; 32]| state.get(k).cloned();
        let mut last: HashMap<&String, &Value> = HashMap::new();
        for step in c["steps"].as_array().unwrap() {
            rows += 1;
            let id = step["id"].as_str().unwrap();
            let blob = hex::decode(step["blob"].as_str().unwrap()).unwrap();
            let before = lattice_verify_timing();
            let at = std::time::Instant::now();
            let got = judge(&blob, &read);
            let us = at.elapsed().as_micros();
            let made = lattice_verify_timing();
            let verify = if made.count > before.count { made.last_ns / 1_000 } else { 0 };
            println!("{} {id} {}: {} {} | {us} us, of them the proof {verify} us | {}", c["rows"], step["type"], got.0, got.1,
                     got.2.as_deref().unwrap_or("no note").chars().take(200).collect::<String>());
            let kind = step["type"].as_str().unwrap();
            let want = if kind.starts_with("Confidential") || kind == "MPTokenIssuanceSet" { "Code tesSUCCESS" } else { "Code tesSUCCESS, or what is in flight" };
            // The types the main network has are told by its rules, unless something in flight has a part in them.
            let told = got.1 == "Code tesSUCCESS" || (want.contains(", or") && got.1.starts_with("Unknown in flight"));
            if got.0 != "Valid" || !told {
                bad.push(format!("{id}: {got:?}; want Valid {want}"));
            }
            if made.count - before.count > 1 {
                bad.push(format!("{id}: {} proofs verified in its check", made.count - before.count));
            }
            assert!(note_in_flight(&blob), "{id}: noted");
            // Every entry it left, right after it.
            for (index, after) in step["after"].as_object().unwrap() {
                last.insert(index, after);
                let o = overlay_entry(&key_of(index), &read);
                if after["LedgerEntryType"] == "AccountRoot" {
                    // Of a root the overlay writes the flags alone.
                    let now = o.and_then(|o| o.bytes).or_else(|| read(&key_of(index))).unwrap();
                    let flags = DEFS.decode(&now).unwrap()["Flags"].clone();
                    fields += 1;
                    if flags != after["Flags"] {
                        bad.push(format!("{id}: {index}: Flags: here {flags}, in xrpld {}", after["Flags"]));
                    }
                    continue;
                }
                let Some(o) = o else {
                    bad.push(format!("{id}: {index}: the overlay does not write it"));
                    continue;
                };
                bad.extend(o.unclear.map(|why| format!("{id}: {index}: unclear: {why}")));
                let (n, d) = differences(&format!("{id}: {}", after["LedgerEntryType"]), o.bytes.as_deref(), after);
                fields += n;
                bad.extend(d);
            }
        }
        // After a validated ledger that settled none of them: built again without one verification, the same entries.
        let count = lattice_verify_timing().count;
        prune_in_flight(1, &read);
        let at = std::time::Instant::now();
        for (index, after) in last {
            if WRITTEN.contains(&after["LedgerEntryType"].as_str().unwrap_or_default()) {
                let o = overlay_entry(&key_of(index), &read).and_then(|o| o.bytes);
                bad.extend(differences("built again", o.as_deref(), after).1);
            }
        }
        println!("{}: built again and read in {} us", c["rows"], at.elapsed().as_micros());
        if lattice_verify_timing().count != count {
            bad.push(format!("{}: {} proofs verified again", c["rows"], lattice_verify_timing().count - count));
        }
    }
    done();
    println!("{rows} transactions, {fields} fields compared, {} differ", bad.len());
    assert!(bad.is_empty(), "{} differences:\n{}", bad.len(), bad.join("\n"));
    assert_eq!(rows, 32);
}

/// Without the overlay the dependent Sends of the first run are what the drill found: option A says `Unknown`, and
/// with neither the prediction is wrong.
#[test]
fn the_same_sends_without_the_overlay() {
    let _g = serial();
    let v = vector();
    let c = &v["chains"][0];
    let state = chain_state(c);
    let read = |k: &[u8; 32]| state.get(k).cloned();
    for (record, want) in [(true, "Unknown in flight"), (false, "Code tec")] {
        set_in_flight(record);
        set_in_flight_overlay(false);
        for step in c["steps"].as_array().unwrap() {
            let blob = hex::decode(step["blob"].as_str().unwrap()).unwrap();
            let id = step["id"].as_str().unwrap();
            if ["L1b", "L2b", "L3b"].contains(&id) {
                let got = judge(&blob, &read);
                assert!(got.1.starts_with(want), "{id}: {got:?}; want {want}");
            }
            note_in_flight(&blob);
        }
    }
    done();
}

// ---- the lab's records ------------------------------------------------------------------------------------------------

/// The entries a transaction's metadata says it left, directories left out: the index, the entry (null when it was
/// deleted) and what was there before (null when it was created).
fn affected(meta: &Value) -> Vec<(String, Value, Value)> {
    let mut out = Vec::new();
    for a in meta["AffectedNodes"].as_array().unwrap() {
        let (kind, n) = a.as_object().unwrap().iter().next().unwrap();
        let ty = n["LedgerEntryType"].clone();
        if ty == "DirectoryNode" {
            continue;
        }
        let typed = |mut v: Value| {
            v["LedgerEntryType"] = ty.clone();
            if v.get("Flags").is_none() {
                v["Flags"] = json!(0);
            }
            v
        };
        let index = n["LedgerIndex"].as_str().unwrap().to_string();
        let last = n.get("FinalFields").cloned().unwrap_or_else(|| json!({}));
        let mut before = last.clone();
        for (k, v) in n.get("PreviousFields").and_then(Value::as_object).into_iter().flatten() {
            before[k] = v.clone();
        }
        out.push(match kind.as_str() {
            "CreatedNode" => (index, typed(n["NewFields"].clone()), Value::Null),
            "DeletedNode" => (index, Value::Null, typed(before)),
            _ => (index, typed(last), typed(before)),
        });
    }
    out
}

/// What the lab-record test counts.
#[derive(Default)]
struct Tally {
    alone: std::collections::BTreeMap<String, usize>,
    /// Applied, and `Unknown` here: an MPTokenIssuanceSet of something else than the key. Its entry must be unclear.
    unknown: usize,
    refused: usize,
    chains: usize,
    together: usize,
    fields: usize,
    bad: Vec<String>,
}

type Left = Vec<(String, Value, Value)>;

/// A run of transactions, each applied right after the one before: the ledger before the first.
#[derive(Default)]
struct Chain {
    base: HashMap<String, Value>,
    close: Option<u32>,
    steps: Vec<(String, Vec<u8>, Left)>,
}

impl Tally {
    fn compare(&mut self, what: &str, key: &str, after: &Value, state: &HashMap<[u8; 32], Vec<u8>>) {
        let ty = after["LedgerEntryType"].as_str().unwrap_or("a deleted entry");
        if !after.is_null() && !WRITTEN.contains(&ty) {
            return;
        }
        let o = overlay_entry(&key_of(key), &|k: &[u8; 32]| state.get(k).cloned());
        let Some(o) = o.filter(|o| o.unclear.is_none()) else {
            self.bad.push(format!("{what}: {ty}: not written, or unclear"));
            return;
        };
        let (n, d) = differences(&format!("{what}: {ty}"), o.bytes.as_deref(), after);
        self.fields += n;
        self.bad.extend(d);
    }
    /// All of a chain pending on the ledger before its first.
    fn chain(&mut self, c: &Chain, net: u32, on: &[&str], fees: &Value) {
        if c.steps.len() < 2 {
            return;
        }
        self.chains += 1;
        network(net, on);
        set_parent_close_time(c.close);
        let state = state_of(&c.base, fees);
        let mut last = HashMap::new();
        for (name, blob, left) in &c.steps {
            let got = judge(blob, &|k: &[u8; 32]| state.get(k).cloned());
            if got.0 != "Valid" || !matches!(got.1.as_str(), "Code tesSUCCESS" | "None") {
                self.bad.push(format!("together: {name}: {got:?}"));
            }
            note_in_flight(blob);
            self.together += 1;
            last.extend(left.iter().map(|(k, after, _)| (k.clone(), (name.clone(), after.clone()))));
        }
        for (k, (name, after)) in last {
            self.compare(&format!("together: {name}"), &k, &after, &state);
        }
    }
}

/// Whole drills (`drill-transactions-*.json` in `LETHER_DRILL_RECORDS`): each ported transaction xrpld applied with
/// `tesSUCCESS`, pending alone on the ledger before it, must leave what xrpld's metadata says; one it applied with a
/// `tec` must be predicted so. Then every run of consecutive ones, pending together.
#[test]
#[ignore = "reads the lab's drill records: LETHER_DRILL_RECORDS=<directory>"]
fn every_lab_record() {
    let _g = serial();
    let dir = std::env::var("LETHER_DRILL_RECORDS").expect("LETHER_DRILL_RECORDS names the records' directory");
    let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    files.retain(|p| p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("drill-transactions-")));
    files.sort();
    let mut t = Tally::default();
    for path in &files {
        let d: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let run = path.file_stem().unwrap().to_string_lossy().replace("drill-transactions-", "");
        let features = d["notes"]["features"].as_object().cloned().unwrap_or_default();
        let mut on: Vec<&str> = features.iter().filter(|(_, v)| **v == json!(true)).map(|(k, _)| k.as_str()).collect();
        // These two drills ran with ConfidentialVoting, which their list of features leaves out.
        if run.contains("ballots") || run.contains("vote-lock") {
            on.push("ConfidentialVoting");
        }
        if !on.contains(&"ConfidentialTransferLattice") {
            continue;
        }
        let net = u32::try_from(d["network_id"].as_u64().unwrap()).unwrap();
        let mut entries: HashMap<String, Value> = HashMap::new();
        let (mut chain, mut close, mut ledger) = (Chain::default(), None, 0);
        for row in d["transactions"].as_array().unwrap() {
            let Some(meta) = row["meta"].as_str() else { continue };
            let left = affected(&DEFS.decode(&hex::decode(meta).unwrap()).unwrap());
            for (k, _, before) in left.iter().filter(|x| !x.2.is_null()) {
                entries.entry(k.clone()).or_insert_with(|| before.clone());
            }
            let ty = row["tx_type"].as_str().unwrap();
            let name = format!("{run} {} {ty}", row["id"].as_str().unwrap());
            let blob = hex::decode(row["blob"].as_str().unwrap()).unwrap();
            let checks = [&row["engine"]["validated"], &row["engine"]];
            close = checks.iter().find_map(|c| c["parent_close_time"].as_u64()).and_then(|c| u32::try_from(c).ok()).or(close);
            let ported = match ty {
                "AccountSet" => {
                    let x = DEFS.decode(&blob).unwrap();
                    [&x["SetFlag"], &x["ClearFlag"]].iter().all(|f| f.is_null() || [json!(1), json!(9)].contains(f))
                }
                "DepositPreauth" | "MPTokenIssuanceSet" => true,
                ty => ty.starts_with("Credential") || ty.starts_with("ConfidentialMPT"),
            };
            let applied = row["final"] == "tesSUCCESS";
            // Transactions many ledgers apart were not pending together (a drill waited for a ballot to close).
            let before = std::mem::replace(&mut ledger, row["ledger_index"].as_u64().unwrap());
            if !ported || !applied || ledger > before + 20 {
                t.chain(&std::mem::take(&mut chain), net, &on, &d["fees"]);
            }
            if ported {
                network(net, &on);
                set_parent_close_time(close);
                let state = state_of(&entries, &d["fees"]);
                let read = |k: &[u8; 32]| state.get(k).cloned();
                let got = judge(&blob, &read);
                if applied && ty == "MPTokenIssuanceSet" && got.1.contains("other rules are not ported") {
                    t.unknown += 1;
                    note_in_flight(&blob);
                    for (k, _, _) in left.iter().filter(|x| x.1["LedgerEntryType"] == "MPTokenIssuance") {
                        assert!(overlay_entry(&key_of(k), &read).is_some_and(|o| o.unclear.is_some()), "{name}: unclear");
                    }
                    t.chain(&std::mem::take(&mut chain), net, &on, &d["fees"]);
                } else if applied {
                    assert!(note_in_flight(&blob), "{name}");
                    *t.alone.entry(ty.to_string()).or_default() += 1;
                    for (k, after, _) in &left {
                        t.compare(&format!("{name} ({}, {})", got.0, got.1), k, after, &state);
                    }
                    if chain.steps.is_empty() {
                        chain = Chain { base: entries.clone(), close, steps: vec![] };
                    }
                    chain.steps.push((name, blob, left.clone()));
                } else {
                    t.refused += 1;
                    if got.1 != format!("Code {}", row["final"].as_str().unwrap()) {
                        t.bad.push(format!("{name}: {got:?}; in xrpld {}", row["final"]));
                    }
                }
            }
            for (k, after, _) in left {
                if after.is_null() {
                    entries.remove(&k);
                } else {
                    entries.insert(k, after);
                }
            }
        }
        t.chain(&chain, net, &on, &d["fees"]);
    }
    done();
    println!("{} transactions alone {:?}; {} not ported; {} with a tec; {} in {} chains; {} fields compared, {} differ",
             t.alone.values().sum::<usize>(), t.alone, t.unknown, t.refused, t.together, t.chains, t.fields, t.bad.len());
    assert!(t.bad.is_empty(), "{} differences:\n{}", t.bad.len(), t.bad.join("\n"));
    assert!(!t.alone.is_empty(), "no record read");
}
