//! Feature `pq`, AlphaNet's profile: the confidential MPT transactions (56, 85-89, 92, 93) with
//! `ConfidentialTransferLattice` on, off, with `ConfidentialTransfer` off, and with the rules unknown. Every rule of
//! `docs/post-quantum/lether-l2-2026-12-14.md` §1-§5 is a row: xrpld 5f17c29's verdict and, for a transaction it
//! applies, the result the engine predicts (E6). Since phase L4 the engine verifies the proofs
//! (`docs/post-quantum/lether-l4-2026-12-15.md`); the proofs here are junk, so a row whose next step is its proof
//! expects `tecBAD_PROOF` (L2 expected `Unknown("proof not verified …")`). Genuine proofs are in `pq_lattice_record.rs`
//! and in the private-network drill.
//!
//! Transactions are secp256k1-signed and encoded with the vendored 42FEACC3 numbering; the lattice fields are bytes of
//! the right lengths (0x11 everywhere is a reduced polynomial: each 44-bit coefficient is 0x111_1111_1111 < q), the
//! proofs junk. The ledger state is built from JSON entries with the same numbering.
//!
//! Every row is judged, then compared; the table of disagreements is the failure message.
//!   cargo test -p xrpl-node --features pq --test mempool_lattice -- --nocapture
#![cfg(feature = "pq")]

use std::collections::{BTreeMap, HashMap};
use std::sync::{LazyLock, Mutex, MutexGuard};

use serde_json::{json, Value};
use xrpl_core::codec::definitions::Definitions;
use xrpl_core::crypto::secp256k1;
use xrpl_core::crypto::signing::{public_key_to_account_id, sha512_half};
use xrpl_ledger::ledger::keylet;
use xrpl_node::mempool::{context, validate_transaction_predicted, Prediction, ValidationResult};
use xrpl_node::pq::{self, Profile};

static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    pq::force_profile(Some(Profile::AlphaNet));
    for f in [pq::force_quantum, pq::force_quantum_uov, pq::force_quantum_falcon, pq::force_on_chain_manifests] {
        f(Some(true));
    }
    context::force_amendments(None);
    xrpl_node::mempool::set_parent_close_time(None);
    context::set_network_id(0);
    context::set_max_fee_drops(None);
    g
}

fn done() {
    pq::force_profile(None);
    for f in [pq::force_quantum, pq::force_quantum_uov, pq::force_quantum_falcon, pq::force_on_chain_manifests] {
        f(None);
    }
    context::force_amendments(None);
}

/// xrpld 5f17c29's numbering (the vendored `server_definitions`, hash 42FEACC3…).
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

// ---- accounts -------------------------------------------------------------------------------------------------------

struct Secp {
    sk: Vec<u8>,
    pk: Vec<u8>,
}

fn secp(seed: u8) -> Secp {
    let (sk, pk) = secp256k1::derive_keypair(&[seed; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    Secp { sk, pk }
}

impl Secp {
    fn id(&self) -> [u8; 20] {
        public_key_to_account_id(&self.pk)
    }
    fn addr(&self) -> String {
        xrpl_core::address::encode_account_id(&self.id())
    }
}

struct People {
    i: Secp,
    a: Secp,
    b: Secp,
    c: Secp,
    d: Secp,
}

fn people() -> People {
    People { i: secp(1), a: secp(2), b: secp(3), c: secp(4), d: secp(5) }
}

/// The issuance: sequence 1 of the issuer.
fn mptid(issuer: &[u8; 20]) -> [u8; 24] {
    let mut id = [0u8; 24];
    id[..4].copy_from_slice(&1u32.to_be_bytes());
    id[4..].copy_from_slice(issuer);
    id
}

// ---- the lattice bytes ------------------------------------------------------------------------------------------------

const KEY: usize = 8_800;
const CT: usize = 10_208;
const PART: usize = 352;

fn fill(n: usize) -> Vec<u8> {
    vec![0x11; n]
}

/// `n` bytes whose first coefficient is 2^44 - 1 (not below q).
fn unreduced(n: usize) -> Vec<u8> {
    let mut v = fill(n);
    v[..6].fill(0xFF);
    v
}

fn proof(n: usize) -> Vec<u8> {
    vec![0xAB; n]
}

/// A Clawback's ZKProof: a proof of `n` bytes then the 64-byte message whose value is `v` (`m_j = 23 + bit j`).
fn claw_field(n: usize, v: u32) -> Vec<u8> {
    let mut m = [23u8; 64];
    for (j, x) in m.iter_mut().enumerate().take(32) {
        *x = 23 + ((v >> j) & 1) as u8;
    }
    [proof(n), m.to_vec()].concat()
}

fn point(seed: u8) -> Vec<u8> {
    secp256k1::derive_keypair(&[seed; 16]).unwrap().1
}

fn off_curve() -> Vec<u8> {
    let mut p = vec![0x02];
    p.extend_from_slice(&[0xFF; 32]);
    p
}

// ---- transactions ---------------------------------------------------------------------------------------------------

fn tx(kind: &str, from: &Secp, fee: u64, extra: Value) -> Value {
    let mut t = json!({"TransactionType": kind, "Account": from.addr(), "Fee": fee.to_string(), "Sequence": 5,
                       "Flags": 0, "SigningPubKey": h(&from.pk)});
    for (k, v) in extra.as_object().unwrap() {
        t[k] = v.clone();
    }
    t
}

fn sign(mut t: Value, k: &Secp) -> Vec<u8> {
    let data = DEFS.encode_for_signing(&t).expect("encodes for signing");
    t["TxnSignature"] = json!(h(&secp256k1::sign(&k.sk, &sha512_half(&data)).unwrap()));
    DEFS.encode(&t).expect("encodes")
}

fn set(mut t: Value, k: &str, v: Value) -> Value {
    t[k] = v;
    t
}

fn drop_field(mut t: Value, k: &str) -> Value {
    t.as_object_mut().unwrap().remove(k);
    t
}

// ---- ledger state ---------------------------------------------------------------------------------------------------

type State = HashMap<[u8; 32], Vec<u8>>;

/// A ledger, as JSON entries by name, turned into bytes by key.
#[derive(Clone)]
struct World {
    roots: BTreeMap<String, ([u8; 20], u32)>,
    issuance: Option<Value>,
    mpts: BTreeMap<String, ([u8; 20], Value)>,
    preauth: Vec<([u8; 20], [u8; 20])>,
    issuer: [u8; 20],
    /// Credentials (L7), by key.
    creds: Vec<([u8; 32], Value)>,
    /// DepositPreauth by credentials (L7): the destination, the (Issuer, CredentialType) pairs.
    cred_preauth: Vec<([u8; 20], Vec<([u8; 20], Vec<u8>)>)>,

    /// Other entries (GAP E: a Ballot), by key.
    entries: Vec<([u8; 32], Value)>,
}

impl World {
    fn state(&self) -> State {
        let mut s = State::new();
        let fees = json!({"LedgerEntryType": "FeeSettings", "BaseFeeDrops": "10", "ReserveBaseDrops": "1000000",
                          "ReserveIncrementDrops": "200000", "Flags": 0});
        s.insert(keylet::fee_settings_key().0, DEFS.encode(&fees).unwrap());
        for (id, flags) in self.roots.values() {
            let r = json!({"LedgerEntryType": "AccountRoot", "Account": xrpl_core::address::encode_account_id(id),
                           "Balance": "1000000000", "Flags": flags, "OwnerCount": 0, "Sequence": 5});
            s.insert(keylet::account_root_key(id).0, DEFS.encode(&r).unwrap());
        }
        let id = mptid(&self.issuer);
        let ik = keylet::mpt_issuance_key(&id);
        if let Some(i) = &self.issuance {
            s.insert(ik.0, DEFS.encode(i).expect("issuance encodes"));
        }
        for (holder, m) in self.mpts.values() {
            s.insert(keylet::mptoken_key(&ik, holder).0, DEFS.encode(m).expect("MPToken encodes"));
        }
        for (dst, src) in &self.preauth {
            let p = json!({"LedgerEntryType": "DepositPreauth", "Account": xrpl_core::address::encode_account_id(dst),
                           "Authorize": xrpl_core::address::encode_account_id(src), "OwnerNode": "0"});
            s.insert(keylet::deposit_preauth_key(dst, src).0, DEFS.encode(&p).unwrap());
        }
        for (key, c) in &self.creds {
            s.insert(*key, DEFS.encode(c).expect("Credential encodes"));
        }
        for (key, e) in &self.entries {
            s.insert(*key, DEFS.encode(e).expect("entry encodes"));
        }
        for (dst, pairs) in &self.cred_preauth {
            let mut sorted = pairs.clone();
            sorted.sort();
            let list: Vec<Value> = sorted
                .iter()
                .map(|(i, t)| json!({"Credential": {"Issuer": xrpl_core::address::encode_account_id(i), "CredentialType": h(t)}}))
                .collect();
            let p = json!({"LedgerEntryType": "DepositPreauth", "Account": xrpl_core::address::encode_account_id(dst),
                           "AuthorizeCredentials": list, "OwnerNode": "0"});
            s.insert(keylet::deposit_preauth_credentials_key(dst, &sorted).0, DEFS.encode(&p).unwrap());
        }
        s
    }
    fn iss(mut self, f: impl FnOnce(&mut Value)) -> Self {
        f(self.issuance.as_mut().unwrap());
        self
    }
    fn mpt(mut self, who: &str, f: impl FnOnce(&mut Value)) -> Self {
        f(&mut self.mpts.get_mut(who).unwrap().1);
        self
    }
    fn root_flags(mut self, who: &str, flags: u32) -> Self {
        self.roots.get_mut(who).unwrap().1 = flags;
        self
    }
    fn no_mpt(mut self, who: &str) -> Self {
        self.mpts.remove(who);
        self
    }
}

const DEPOSIT_AUTH: u32 = 0x0100_0000;

/// The lattice world: issuer I with a registered key (COA 100); A and B registered (B with DepositAuth, A
/// preauthorized), each with spending, inbox, mirror, adds 1, version 1; C holding 50 MPT, nothing confidential; D has
/// a root only.
fn world(p: &People) -> World {
    let id = h(&mptid(&p.i.id()));
    let mut roots = BTreeMap::new();
    for (n, k, f) in [("I", &p.i, 0), ("A", &p.a, 0), ("B", &p.b, DEPOSIT_AUTH), ("C", &p.c, 0), ("D", &p.d, 0)] {
        roots.insert(n.to_string(), (k.id(), f));
    }
    let issuance = json!({"LedgerEntryType": "MPTokenIssuance", "Issuer": p.i.addr(), "Sequence": 1, "Flags": 0xE2,
        "OutstandingAmount": "250", "ConfidentialOutstandingAmount": "100", "OwnerNode": "0",
        "IssuerEncryptionKey": h(&fill(KEY))});
    let registered = |k: &Secp| {
        json!({"LedgerEntryType": "MPToken", "Account": k.addr(), "MPTokenIssuanceID": id, "Flags": 0, "OwnerNode": "0",
               "MPTAmount": "50", "HolderEncryptionKey": h(&fill(KEY)), "ConfidentialBalanceSpending": h(&fill(CT)),
               "ConfidentialBalanceInbox": h(&fill(CT)), "IssuerEncryptedBalance": h(&fill(CT)), "ConfidentialAdds": 1,
               "ConfidentialBalanceVersion": 1})
    };
    let mut mpts = BTreeMap::new();
    mpts.insert("A".to_string(), (p.a.id(), registered(&p.a)));
    mpts.insert("B".to_string(), (p.b.id(), registered(&p.b)));
    mpts.insert(
        "C".to_string(),
        (p.c.id(), json!({"LedgerEntryType": "MPToken", "Account": p.c.addr(), "MPTokenIssuanceID": id, "Flags": 0,
                          "OwnerNode": "0", "MPTAmount": "50"})),
    );
    World {
        roots,
        issuance: Some(issuance),
        mpts,
        preauth: vec![(p.b.id(), p.a.id())],
        issuer: p.i.id(),
        creds: vec![],
        cred_preauth: vec![],
        entries: vec![],
    }
}

const ACCEPTED: u32 = 0x0001_0000;

/// A Credential (L7) of `subject` from `issuer`, with its key (`keylet::credential`).
fn cred(subject: &Secp, issuer: &Secp, ty: &[u8], flags: u32, expiration: Option<u32>) -> ([u8; 32], Value) {
    let mut c = json!({"LedgerEntryType": "Credential", "Subject": subject.addr(), "Issuer": issuer.addr(),
                       "CredentialType": h(ty), "Flags": flags, "IssuerNode": "0", "SubjectNode": "0"});
    if let Some(e) = expiration {
        c["Expiration"] = json!(e);
    }
    (keylet::credential_key(&subject.id(), &issuer.id(), ty).0, c)
}

// ---- verdicts -------------------------------------------------------------------------------------------------------

/// xrpld's answer, and for an applied transaction what the engine should predict.
#[derive(Clone, Copy, Debug)]
enum X {
    /// Applied; the engine predicts this (`P`).
    Valid(P),
    /// Refused by preflight with this code.
    Tem(&'static str),
    /// Refused while built (`invalidTransaction`), with these words.
    Ingress(&'static str),
    /// Not applied for now (`tel`, `ter`).
    Held(&'static str),
}

#[derive(Clone, Copy, Debug)]
enum P {
    None,
    /// The predicted code (the start of `Prediction::Code`).
    Code(&'static str),
    /// Why the engine stops (the start of `Prediction::Unknown`).
    Unknown(&'static str),
}

/// A junk proof at the end of preclaim (L4; L2 expected `Unknown("proof not verified")` here).
const BAD: P = P::Code("tecBAD_PROOF");
const OFF: P = P::Unknown("the lattice rules are off");

fn agrees(x: X, r: &ValidationResult, p: &Prediction) -> bool {
    match (x, r) {
        (X::Valid(want), ValidationResult::Valid) => match (want, p) {
            (P::None, Prediction::None) => true,
            (P::Code(c), Prediction::Code(g)) => g == c || g.starts_with(&format!("{c}:")),
            (P::Unknown(w), Prediction::Unknown(g)) => g.starts_with(w),
            _ => false,
        },
        (X::Tem(c), ValidationResult::Invalid(m)) => m.starts_with(c),
        (X::Ingress(w), ValidationResult::Invalid(m)) => m.starts_with("invalidTransaction") && m.contains(w),
        (X::Held(c), ValidationResult::Held(m)) => m.starts_with(c),
        _ => false,
    }
}

/// The rule sets. `On`: the lattice rules (AlphaNet's); `Off`: ConfidentialTransfer without the lattice; `CtOff`:
/// neither; `NoCreds`: `On` without Credentials; `RotOnly`: ConfidentialMPTKeyRotation without ConfidentialTransfer;
/// `Unknown`: no ledger read; `Vote`: `On` with ConfidentialVoting (GAP E).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum R {
    On,
    Vote,
    Off,
    CtOff,
    NoCreds,
    RotOnly,
    Unknown,
}

fn set_rules(r: R) {
    let base = ["MPTokensV1", "fixCleanup3_4_0"];
    let more: &[&str] = match r {
        R::Unknown => return context::force_amendments(None),
        R::On => &["ConfidentialTransfer", "ConfidentialMPTKeyRotation", "ConfidentialTransferLattice", "Credentials"],
        R::Vote => &["ConfidentialTransfer", "ConfidentialMPTKeyRotation", "ConfidentialTransferLattice", "Credentials",
                     "ConfidentialVoting"],
        R::Off => &["ConfidentialTransfer", "ConfidentialMPTKeyRotation", "Credentials"],
        R::CtOff => &["Credentials"],
        R::NoCreds => &["ConfidentialTransfer", "ConfidentialMPTKeyRotation", "ConfidentialTransferLattice"],
        R::RotOnly => &["ConfidentialMPTKeyRotation", "Credentials"],
    };
    context::force_amendments(Some(base.iter().chain(more).map(|n| context::amendment_id(n)).collect()));
}

struct Table {
    rows: usize,
    wrong: Vec<String>,
}

impl Table {
    fn new() -> Self {
        Table { rows: 0, wrong: Vec::new() }
    }
    fn row(&mut self, name: &str, blob: &[u8], w: &World, want: &[(R, X)]) {
        let s = w.state();
        for (rules, x) in want {
            set_rules(*rules);
            let (got, _, _, p) = validate_transaction_predicted(blob, &|k: &[u8; 32]| s.get(k).cloned());
            self.rows += 1;
            if !agrees(*x, &got, &p) {
                let line = format!("DIFF | {name} | {rules:?} | xrpld {x:?} | engine {got:?} {p:?}");
                println!("{line}");
                self.wrong.push(line);
            }
        }
    }
    fn finish(self, what: &str) {
        println!("{what}: {} rows, {} differ", self.rows, self.wrong.len());
        assert!(self.wrong.is_empty(), "{what}: {} of {} rows differ:\n{}", self.wrong.len(), self.rows, self.wrong.join("\n"));
    }
}

fn on(x: X) -> [(R, X); 1] {
    [(R::On, x)]
}

// ---- E1, E2: the template and the gates -------------------------------------------------------------------------------

#[test]
fn the_template_and_the_gates() {
    let _g = serial();
    let p = people();
    let w = world(&p);
    let id = h(&mptid(&p.i.id()));
    let mut t = Table::new();
    let convert = |fee: u64| {
        tx("ConfidentialMPTConvert", &p.c, fee, json!({"MPTokenIssuanceID": id, "MPTAmount": "50",
            "HolderEncryptionKey": h(&fill(KEY)), "ZKProof": h(&proof(1000))}))
    };
    let send = |extra: Value| {
        let mut s = tx("ConfidentialMPTSend", &p.a, 350, json!({"MPTokenIssuanceID": id, "Destination": p.b.addr(),
            "SenderEncryptedAmount": h(&fill(CT)), "DestinationEncryptedAmount": h(&fill(PART)),
            "IssuerEncryptedAmount": h(&fill(PART)), "ZKProof": h(&proof(2000))}));
        for (k, v) in extra.as_object().unwrap() {
            s[k] = v.clone();
        }
        s
    };

    // E1 (`STObject.cpp:160-205`): ConfidentialAdds is in no transaction format; a confidential type's own format.
    let pay = tx("Payment", &p.a, 10, json!({"Destination": p.d.addr(), "Amount": "1000", "ConfidentialAdds": 1}));
    t.row("Payment with ConfidentialAdds", &sign(pay, &p.a), &w,
        &[(R::On, X::Ingress("'ConfidentialAdds' found in disallowed location")), (R::Unknown, X::Ingress("ConfidentialAdds"))]);
    let plain_pay = tx("Payment", &p.a, 10, json!({"Destination": p.d.addr(), "Amount": "1000"}));
    t.row("a Payment (not confidential)", &sign(plain_pay, &p.a), &w, &[(R::On, X::Valid(P::None)), (R::Unknown, X::Valid(P::None))]);
    t.row("Convert with ConfidentialAdds", &sign(set(convert(100), "ConfidentialAdds", json!(1)), &p.c), &w,
        &on(X::Ingress("'ConfidentialAdds' found in disallowed location")));
    t.row("Send without ZKProof", &sign(drop_field(send(json!({})), "ZKProof"), &p.a), &w,
        &on(X::Ingress("'ZKProof' is required but missing")));
    t.row("Convert with a Destination", &sign(set(convert(100), "Destination", json!(p.d.addr())), &p.c), &w,
        &on(X::Ingress("'Destination' found in disallowed location")));
    let claw = tx("ConfidentialMPTClawback", &p.i, 350, json!({"MPTokenIssuanceID": id, "MPTAmount": "10",
        "ZKProof": h(&claw_field(1000, 10))}));
    t.row("Clawback without Holder", &sign(claw, &p.i), &w, &on(X::Ingress("'Holder' is required but missing")));

    // E2: the type's amendment, checkExtraFeatures.
    t.row("Convert, ConfidentialTransfer off", &sign(convert(100), &p.c), &w,
        &[(R::CtOff, X::Tem("temDISABLED")), (R::On, X::Valid(BAD)), (R::Unknown, X::Valid(P::Unknown("the rules are unknown")))]);
    let cred = json!([h(&[7; 32])]);
    t.row("Send with CredentialIDs, Credentials off", &sign(send(json!({"CredentialIDs": cred})), &p.a), &w,
        &[(R::NoCreds, X::Tem("temDISABLED")), (R::On, X::Valid(P::Code("tecBAD_CREDENTIALS")))]);
    let mirror = tx("ConfidentialMPTMirrorUpdate", &p.a, 100, json!({"MPTokenIssuanceID": id, "ZKProof": h(&proof(64))}));
    t.row("MirrorUpdate", &sign(mirror, &p.a), &w,
        &[(R::RotOnly, X::Tem("temDISABLED")), (R::On, X::Tem("temDISABLED")), (R::Off, X::Valid(OFF))]);
    let hku = tx("ConfidentialMPTHolderKeyUpdate", &p.a, 100, json!({"MPTokenIssuanceID": id, "Flags": 1}));
    t.row("HolderKeyUpdate", &sign(hku, &p.a), &w, &[(R::On, X::Tem("temDISABLED")), (R::Off, X::Valid(OFF))]);
    t.finish("template and gates");
    done();
}

// ---- E2, E3, E4, E5 per type ------------------------------------------------------------------------------------------

#[test]
fn convert() {
    let _g = serial();
    let p = people();
    let w = world(&p);
    let id = h(&mptid(&p.i.id()));
    let mut t = Table::new();
    let reg = |who: &Secp, amount: &str, fee: u64| {
        tx("ConfidentialMPTConvert", who, fee, json!({"MPTokenIssuanceID": id, "MPTAmount": amount,
            "HolderEncryptionKey": h(&fill(KEY)), "ZKProof": h(&proof(1000))}))
    };
    let plain = |who: &Secp, amount: &str| {
        tx("ConfidentialMPTConvert", who, 100, json!({"MPTokenIssuanceID": id, "MPTAmount": amount}))
    };
    let c = |t: Value| sign(t, &p.c);
    let a = |t: Value| sign(t, &p.a);

    // Preflight, lattice on (`T/ConfidentialMPTConvert.cpp:118-152`) and off (`:154-184`).
    t.row("C register 50", &c(reg(&p.c, "50", 100)), &w,
        &[(R::On, X::Valid(BAD)), (R::Off, X::Tem("temMALFORMED")), (R::Unknown, X::Valid(P::Unknown("the rules")))]);
    t.row("the issuer converts", &sign(reg(&p.i, "50", 100), &p.i), &w, &on(X::Tem("temMALFORMED")));
    t.row("2^32", &c(reg(&p.c, "4294967296", 100)), &w, &on(X::Tem("temBAD_AMOUNT")));
    t.row("2^63", &c(reg(&p.c, "9223372036854775808", 100)), &w, &[(R::On, X::Tem("temBAD_AMOUNT")), (R::Off, X::Tem("temBAD_AMOUNT"))]);
    t.row("with BlindingFactor", &c(set(reg(&p.c, "50", 100), "BlindingFactor", json!(h(&[1; 32])))), &w, &on(X::Tem("temMALFORMED")));
    t.row("with HolderEncryptedAmount", &c(set(reg(&p.c, "50", 100), "HolderEncryptedAmount", json!(h(&fill(66))))), &w, &on(X::Tem("temMALFORMED")));
    t.row("key without proof", &c(drop_field(reg(&p.c, "50", 100), "ZKProof")), &w, &on(X::Tem("temMALFORMED")));
    t.row("proof without key", &c(drop_field(reg(&p.c, "50", 100), "HolderEncryptionKey")), &w, &on(X::Tem("temMALFORMED")));
    t.row("key with a coefficient >= q", &c(set(reg(&p.c, "50", 100), "HolderEncryptionKey", json!(h(&unreduced(KEY))))), &w, &on(X::Tem("temMALFORMED")));
    t.row("key 8,799 bytes", &c(set(reg(&p.c, "50", 100), "HolderEncryptionKey", json!(h(&fill(KEY - 1))))), &w, &on(X::Tem("temMALFORMED")));
    t.row("proof 49,153 bytes", &c(set(reg(&p.c, "50", 100), "ZKProof", json!(h(&proof(49_153))))), &w, &on(X::Tem("temMALFORMED")));
    t.row("proof 49,152 bytes", &c(set(reg(&p.c, "50", 100), "ZKProof", json!(h(&proof(49_152))))), &w, &on(X::Valid(BAD)));
    // E3: base 10 + 9 × 10.
    t.row("fee 99", &c(reg(&p.c, "50", 99)), &w, &[(R::On, X::Held("telINSUF_FEE_P")), (R::Unknown, X::Held("telINSUF_FEE_P"))]);
    // The EC form (lattice off).
    let ec_json = |extra: Value| {
        let mut x = tx("ConfidentialMPTConvert", &p.c, 100, json!({"MPTokenIssuanceID": id, "MPTAmount": "50",
            "HolderEncryptedAmount": h(&[point(1), point(2)].concat()), "IssuerEncryptedAmount": h(&[point(3), point(4)].concat()),
            "BlindingFactor": h(&[5; 32])}));
        for (k, v) in extra.as_object().unwrap() {
            x[k] = v.clone();
        }
        x
    };
    let ec = |extra: Value| c(ec_json(extra));
    t.row("EC form", &ec(json!({})), &w, &[(R::Off, X::Valid(OFF)), (R::On, X::Tem("temMALFORMED"))]);
    t.row("EC form, an amount off the curve", &ec(json!({"IssuerEncryptedAmount": h(&[point(3), off_curve()].concat())})), &w,
        &[(R::Off, X::Tem("temBAD_CIPHERTEXT"))]);
    t.row("EC form, an amount of 65 bytes", &ec(json!({"IssuerEncryptedAmount": h(&fill(65))})), &w, &[(R::Off, X::Tem("temBAD_CIPHERTEXT"))]);
    t.row("EC form with a key and a 64-byte proof", &ec(json!({"HolderEncryptionKey": h(&point(6)), "ZKProof": h(&proof(64))})), &w,
        &[(R::Off, X::Valid(OFF))]);
    t.row("EC form with a key and a 63-byte proof", &ec(json!({"HolderEncryptionKey": h(&point(6)), "ZKProof": h(&proof(63))})), &w,
        &[(R::Off, X::Tem("temMALFORMED"))]);
    t.row("EC form with a key off the curve", &ec(json!({"HolderEncryptionKey": h(&off_curve()), "ZKProof": h(&proof(64))})), &w,
        &[(R::Off, X::Tem("temMALFORMED"))]);
    t.row("EC form without BlindingFactor", &c(drop_field(ec_json(json!({})), "BlindingFactor")), &w, &[(R::Off, X::Tem("temMALFORMED"))]);

    // Preclaim, lattice on (`T/ConfidentialMPTConvert.cpp:196-289`, `:37-73`).
    let cases: Vec<(&str, World, Vec<u8>, &'static str)> = vec![
        ("no issuance", World { issuance: None, ..w.clone() }, c(reg(&p.c, "50", 100)), "tecOBJECT_NOT_FOUND"),
        ("not CanHold", w.clone().iss(|i| i["Flags"] = json!(0x62)), c(reg(&p.c, "50", 100)), "tecNO_PERMISSION"),
        ("no issuer key", w.clone().iss(|i| drop_in(i, "IssuerEncryptionKey")), c(reg(&p.c, "50", 100)), "tecNO_PERMISSION"),
        ("no MPToken", w.clone().no_mpt("C"), c(reg(&p.c, "50", 100)), "tecOBJECT_NOT_FOUND"),
        ("issuance locked", w.clone().iss(|i| i["Flags"] = json!(0xE3)), c(reg(&p.c, "50", 100)), "tecLOCKED"),
        ("MPToken locked", w.clone().mpt("C", |m| m["Flags"] = json!(1)), c(reg(&p.c, "50", 100)), "tecLOCKED"),
        ("RequireAuth, not authorized", w.clone().iss(|i| i["Flags"] = json!(0xE6)), c(reg(&p.c, "50", 100)), "tecNO_AUTH"),
        ("more than MPTAmount", w.clone(), c(reg(&p.c, "51", 100)), "tecINSUFFICIENT_FUNDS"),
        ("key already registered", w.clone(), a(reg(&p.a, "10", 100)), "tecDUPLICATE"),
        ("no key anywhere", w.clone(), c(plain(&p.c, "10")), "tecNO_PERMISSION"),
        ("COA + amount > 2^32 - 1", w.clone().iss(|i| i["ConfidentialOutstandingAmount"] = json!("4294967250")), c(reg(&p.c, "50", 100)), "tecLIMIT_EXCEEDED"),
        ("issuer key with a coefficient >= q", w.clone().iss(|i| i["IssuerEncryptionKey"] = json!(h(&unreduced(KEY)))), c(reg(&p.c, "50", 100)), "tecNO_PERMISSION"),
        ("adds 23", w.clone().mpt("A", |m| m["ConfidentialAdds"] = json!(23)), a(plain(&p.a, "10")), "tecLIMIT_EXCEEDED"),
        ("inbox with a coefficient >= q", w.clone().mpt("A", |m| m["ConfidentialBalanceInbox"] = json!(h(&unreduced(CT)))), a(plain(&p.a, "10")), "tecNO_PERMISSION"),
        ("mirror not current (KeyRotation)", w.clone().iss(|i| i["IssuerKeyEpoch"] = json!(1)), a(plain(&p.a, "10")), "tecNO_PERMISSION"),
        ("registered holder converts 10", w.clone(), a(plain(&p.a, "10")), "tesSUCCESS"),
    ];
    for (name, world, blob, code) in cases {
        t.row(name, &blob, &world, &on(X::Valid(P::Code(code))));
    }
    t.row("a domain on the issuance", &a(plain(&p.a, "10")), &w.clone().iss(|i| i["DomainID"] = json!(h(&[9; 32]))), &on(X::Valid(P::Unknown("a domain"))));
    // GAP E: a VoteLockedAmount without a BallotID is no lock (`TH:423-425`); the lock's own rows are in vote_lock().
    t.row("a VoteLockedAmount, no BallotID", &a(plain(&p.a, "10")), &w.clone().mpt("A", |m| m["VoteLockedAmount"] = json!("5")),
        &on(X::Valid(P::Code("tesSUCCESS"))));
    t.finish("Convert");
    done();
}

// ---- GAP E: ConfidentialVoting's vote lock (`docs/post-quantum/vote-lock-2026-12-17.md` §4) -----------------------------

/// A token-mode Ballot (`ledger_entries.macro`, ltBALLOT 0x0206) of `owner` on `issuance`, closing at `close`.
fn ballot(owner: &Secp, issuance: &str, close: u32) -> Value {
    json!({"LedgerEntryType": "Ballot", "Flags": 0, "Owner": owner.addr(), "Sequence": 7, "MPTokenIssuanceID": issuance,
           "Digest": h(&[0xAA; 32]), "OptionCount": 2, "TallyPublicKey": h(&point(7)),
           "EncryptedTally": [{"BallotOption": {"EncryptedVote": h(&[point(1), point(2)].concat())}},
                              {"BallotOption": {"EncryptedVote": h(&[point(3), point(4)].concat())}}],
           "OpenTime": 100, "CloseTime": close, "VoteCount": 1, "OwnerNode": "0", "PreviousTxnID": h(&[0; 32]),
           "PreviousTxnLgrSeq": 1})
}

/// xrpld 5f17c29's `activeVoteLock` (`TH:417-438`) in `accountHolds` (`TH:506-512`), which Convert's balance check
/// calls (`T/ConfidentialMPTConvert.cpp:264-273`): the MPToken's `VoteLockedAmount` comes off its `MPTAmount` while
/// ConfidentialVoting is on, the MPToken names a `BallotID`, that Ballot exists and the parent close time is before its
/// `CloseTime`. The parent close time here is 1,000.
#[test]
fn vote_lock() {
    let _g = serial();
    let p = people();
    let id = h(&mptid(&p.i.id()));
    let key = [0xB1; 32];
    let open = World { entries: vec![(key, ballot(&p.i, &id, 1_001))], ..world(&p) };
    let locked = |w: &World, who: &str, n: &str| {
        w.clone().mpt(who, |m| {
            m["VoteLockedAmount"] = json!(n);
            m["BallotID"] = json!(h(&key));
        })
    };
    let closing = |close: u32| World { entries: vec![(key, ballot(&p.i, &id, close))], ..world(&p) };
    let plain = |who: &Secp, amount: &str| {
        sign(tx("ConfidentialMPTConvert", who, 100, json!({"MPTokenIssuanceID": id, "MPTAmount": amount})), who)
    };
    let reg = |amount: &str| {
        sign(tx("ConfidentialMPTConvert", &p.c, 100, json!({"MPTokenIssuanceID": id, "MPTAmount": amount,
            "HolderEncryptionKey": h(&fill(KEY)), "ZKProof": h(&proof(1000))})), &p.c)
    };
    let vote = |x: X| [(R::Vote, x)];
    let code = |c: &'static str| X::Valid(P::Code(c));
    let mut t = Table::new();
    xrpl_node::mempool::set_parent_close_time(Some(1_000));

    // A registered holder (A: MPTAmount 50, a key on the ledger) converts.
    t.row("lock 5, open: converts 46", &plain(&p.a, "46"), &locked(&open, "A", "5"), &vote(code("tecINSUFFICIENT_FUNDS")));
    t.row("lock 5, open: converts 45", &plain(&p.a, "45"), &locked(&open, "A", "5"), &vote(code("tesSUCCESS")));
    t.row("lock 50, open: converts 1", &plain(&p.a, "1"), &locked(&open, "A", "50"), &vote(code("tecINSUFFICIENT_FUNDS")));
    t.row("lock 60 above MPTAmount 50: converts 1", &plain(&p.a, "1"), &locked(&open, "A", "60"),
        &vote(code("tecINSUFFICIENT_FUNDS")));
    t.row("lock 5, closes at 1,001 (now + 1): converts 50", &plain(&p.a, "50"), &locked(&closing(1_001), "A", "5"),
        &vote(code("tecINSUFFICIENT_FUNDS")));
    t.row("lock 5, closes at 1,000 (now): released", &plain(&p.a, "50"), &locked(&closing(1_000), "A", "5"),
        &vote(code("tesSUCCESS")));
    t.row("lock 5, closed at 999: released", &plain(&p.a, "50"), &locked(&closing(999), "A", "5"), &vote(code("tesSUCCESS")));
    t.row("lock 5, the ballot deleted: released", &plain(&p.a, "50"), &locked(&world(&p), "A", "5"), &vote(code("tesSUCCESS")));
    let elsewhere = world(&p).mpt("A", |m| {
        m["VoteLockedAmount"] = json!("5");
        m["BallotID"] = json!(h(&keylet::fee_settings_key().0));
    });
    t.row("lock 5, BallotID names FeeSettings: no Ballot, released", &plain(&p.a, "50"), &elsewhere, &vote(code("tesSUCCESS")));
    t.row("VoteLockedAmount without BallotID", &plain(&p.a, "50"), &open.clone().mpt("A", |m| m["VoteLockedAmount"] = json!("5")),
        &vote(code("tesSUCCESS")));
    t.row("BallotID without VoteLockedAmount", &plain(&p.a, "50"), &open.clone().mpt("A", |m| m["BallotID"] = json!(h(&key))),
        &vote(code("tesSUCCESS")));
    t.row("ConfidentialVoting off: lock 5, open, converts 50", &plain(&p.a, "50"), &locked(&open, "A", "5"),
        &on(code("tesSUCCESS")));
    t.row("lock 5, MPToken locked: tecLOCKED first", &plain(&p.a, "46"),
        &locked(&open, "A", "5").mpt("A", |m| m["Flags"] = json!(1)), &vote(code("tecLOCKED")));
    // An unregistered holder (C: MPTAmount 50) registers its key: the balance check comes before the proof.
    t.row("C registers 50, lock 5, open", &reg("50"), &locked(&open, "C", "5"), &vote(code("tecINSUFFICIENT_FUNDS")));
    t.row("C registers 45, lock 5, open: to the (junk) proof", &reg("45"), &locked(&open, "C", "5"), &vote(X::Valid(BAD)));
    t.row("C registers 50, lock 5, closed at 999: to the (junk) proof", &reg("50"), &locked(&closing(999), "C", "5"),
        &vote(X::Valid(BAD)));

    // Without the parent close time a lock that may apply cannot be judged; one that cannot apply needs none.
    xrpl_node::mempool::set_parent_close_time(None);
    t.row("close time unknown: lock 5, open", &plain(&p.a, "46"), &locked(&open, "A", "5"),
        &vote(X::Valid(P::Unknown("a vote lock needs the parent close time"))));
    t.row("close time unknown: the ballot deleted", &plain(&p.a, "50"), &locked(&world(&p), "A", "5"), &vote(code("tesSUCCESS")));
    t.row("close time unknown: ConfidentialVoting off", &plain(&p.a, "50"), &locked(&open, "A", "5"), &on(code("tesSUCCESS")));
    t.finish("vote lock");
    done();
}

fn drop_in(v: &mut Value, k: &str) {
    v.as_object_mut().unwrap().remove(k);
}

#[test]
fn merge_inbox() {
    let _g = serial();
    let p = people();
    let w = world(&p);
    let id = h(&mptid(&p.i.id()));
    let mut t = Table::new();
    let plain = |who: &Secp, fee: u64| sign(tx("ConfidentialMPTMergeInbox", who, fee, json!({"MPTokenIssuanceID": id})), who);
    let refresh = |holder: Vec<u8>, issuer: Vec<u8>, fee: u64, drop: Option<&str>| {
        let mut x = tx("ConfidentialMPTMergeInbox", &p.a, fee, json!({"MPTokenIssuanceID": id,
            "HolderEncryptedAmount": h(&holder), "IssuerEncryptedAmount": h(&issuer), "ZKProof": h(&proof(3000))}));
        if let Some(d) = drop {
            x = drop_field(x, d);
        }
        sign(x, &p.a)
    };
    // `T/ConfidentialMPTMergeInbox.cpp:66-108`.
    t.row("plain merge", &plain(&p.a, 100), &w, &[(R::On, X::Valid(P::Code("tesSUCCESS"))), (R::Off, X::Valid(OFF))]);
    t.row("plain merge, fee 99", &plain(&p.a, 99), &w, &[(R::On, X::Held("telINSUF_FEE_P")), (R::Off, X::Held("telINSUF_FEE_P"))]);
    t.row("refresh", &refresh(fill(CT), fill(PART), 350, None), &w, &[(R::On, X::Valid(BAD)), (R::Off, X::Tem("temMALFORMED"))]);
    t.row("refresh, fee 349", &refresh(fill(CT), fill(PART), 349, None), &w, &on(X::Held("telINSUF_FEE_P")));
    t.row("refresh without ZKProof", &refresh(fill(CT), fill(PART), 350, Some("ZKProof")), &w, &on(X::Tem("temMALFORMED")));
    t.row("refresh without IssuerEncryptedAmount", &refresh(fill(CT), fill(PART), 350, Some("IssuerEncryptedAmount")), &w, &on(X::Tem("temMALFORMED")));
    t.row("issuer part 351", &refresh(fill(CT + 1), fill(PART - 1), 350, None), &w, &on(X::Tem("temBAD_CIPHERTEXT")));
    t.row("holder part with a coefficient >= q", &refresh(unreduced(CT), fill(PART), 350, None), &w, &on(X::Tem("temBAD_CIPHERTEXT")));
    t.row("the issuer merges", &plain(&p.i, 100), &w, &on(X::Tem("temMALFORMED")));
    // Preclaim (`:110-165`).
    t.row("no confidential balance (C)", &plain(&p.c, 100), &w, &on(X::Valid(P::Code("tecNO_PERMISSION"))));
    t.row("no MPToken (D)", &plain(&p.d, 100), &w, &on(X::Valid(P::Code("tecOBJECT_NOT_FOUND"))));
    t.row("not CanHold", &plain(&p.a, 100), &w.clone().iss(|i| i["Flags"] = json!(0x62)), &on(X::Valid(P::Code("tecNO_PERMISSION"))));
    t.row("spending with a coefficient >= q", &plain(&p.a, 100),
        &w.clone().mpt("A", |m| m["ConfidentialBalanceSpending"] = json!(h(&unreduced(CT)))), &on(X::Valid(P::Code("tecNO_PERMISSION"))));
    t.row("refresh, issuer key with a coefficient >= q", &refresh(fill(CT), fill(PART), 350, None),
        &w.clone().iss(|i| i["IssuerEncryptionKey"] = json!(h(&unreduced(KEY)))), &on(X::Valid(P::Code("tecNO_PERMISSION"))));
    t.row("MPToken locked", &plain(&p.a, 100), &w.clone().mpt("A", |m| m["Flags"] = json!(1)), &on(X::Valid(P::Code("tecLOCKED"))));
    t.finish("MergeInbox");
    done();
}

#[test]
fn convert_back() {
    let _g = serial();
    let p = people();
    let w = world(&p);
    let id = h(&mptid(&p.i.id()));
    let mut t = Table::new();
    let back = |who: &Secp, amount: &str, fee: u64, n: usize| {
        sign(tx("ConfidentialMPTConvertBack", who, fee, json!({"MPTokenIssuanceID": id, "MPTAmount": amount, "ZKProof": h(&proof(n))})), who)
    };
    // `T/ConfidentialMPTConvertBack.cpp:29-92`.
    t.row("A 15", &back(&p.a, "15", 350, 2000), &w, &[(R::On, X::Valid(BAD)), (R::Off, X::Tem("temMALFORMED"))]);
    t.row("fee 349", &back(&p.a, "15", 349, 2000), &w, &on(X::Held("telINSUF_FEE_P")));
    t.row("0", &back(&p.a, "0", 350, 2000), &w, &[(R::On, X::Tem("temBAD_AMOUNT")), (R::Off, X::Tem("temBAD_AMOUNT"))]);
    t.row("2^32", &back(&p.a, "4294967296", 350, 2000), &w, &on(X::Tem("temBAD_AMOUNT")));
    t.row("proof 49,153", &back(&p.a, "15", 350, 49_153), &w, &on(X::Tem("temMALFORMED")));
    let with_bc = sign(tx("ConfidentialMPTConvertBack", &p.a, 350, json!({"MPTokenIssuanceID": id, "MPTAmount": "15",
        "ZKProof": h(&proof(2000)), "BalanceCommitment": h(&point(1))})), &p.a);
    t.row("with BalanceCommitment", &with_bc, &w, &on(X::Tem("temMALFORMED")));
    t.row("the issuer", &back(&p.i, "15", 350, 2000), &w, &on(X::Tem("temMALFORMED")));
    // Preclaim (`:219-313`, `:98-123`).
    t.row("COA 10 < 15", &back(&p.a, "15", 350, 2000), &w.clone().iss(|i| i["ConfidentialOutstandingAmount"] = json!("10")),
        &on(X::Valid(P::Code("tecINSUFFICIENT_FUNDS"))));
    t.row("adds 23", &back(&p.a, "15", 350, 2000), &w.clone().mpt("A", |m| m["ConfidentialAdds"] = json!(23)), &on(X::Valid(P::Code("tecLIMIT_EXCEEDED"))));
    t.row("no holder key (C)", &back(&p.c, "15", 350, 2000), &w, &on(X::Valid(P::Code("tecNO_PERMISSION"))));
    t.row("no issuer key", &back(&p.a, "15", 350, 2000), &w.clone().iss(|i| drop_in(i, "IssuerEncryptionKey")), &on(X::Valid(P::Code("tecNO_PERMISSION"))));
    t.row("mirror with a coefficient >= q", &back(&p.a, "15", 350, 2000),
        &w.clone().mpt("A", |m| m["IssuerEncryptedBalance"] = json!(h(&unreduced(CT)))), &on(X::Valid(P::Code("tecNO_PERMISSION"))));
    t.row("RequireAuth, A not authorized", &back(&p.a, "15", 350, 2000), &w.clone().iss(|i| i["Flags"] = json!(0xE6)), &on(X::Valid(P::Code("tecNO_AUTH"))));
    t.finish("ConvertBack");
    done();
}

#[test]
fn send() {
    let _g = serial();
    let p = people();
    let w = world(&p);
    let id = h(&mptid(&p.i.id()));
    let mut t = Table::new();
    let send_x = |from: &Secp, to: &Secp, fee: u64, extra: Value| {
        let mut s = tx("ConfidentialMPTSend", from, fee, json!({"MPTokenIssuanceID": id, "Destination": to.addr(),
            "SenderEncryptedAmount": h(&fill(CT)), "DestinationEncryptedAmount": h(&fill(PART)),
            "IssuerEncryptedAmount": h(&fill(PART)), "ZKProof": h(&proof(2000))}));
        for (k, v) in extra.as_object().unwrap() {
            s[k] = v.clone();
        }
        sign(s, from)
    };
    let ab = |extra: Value| send_x(&p.a, &p.b, 350, extra);
    // `T/ConfidentialMPTSend.cpp:34-129`.
    t.row("A to B", &ab(json!({})), &w, &[(R::On, X::Valid(BAD)), (R::Off, X::Tem("temMALFORMED"))]);
    t.row("fee 349", &send_x(&p.a, &p.b, 349, json!({})), &w, &on(X::Held("telINSUF_FEE_P")));
    t.row("fee 100, rules unknown (the lower floor)", &send_x(&p.a, &p.b, 100, json!({})), &w, &[(R::Unknown, X::Valid(P::Unknown("the rules")))]);
    t.row("destination part 351", &ab(json!({"DestinationEncryptedAmount": h(&fill(PART - 1)), "SenderEncryptedAmount": h(&fill(CT + 1))})), &w, &on(X::Tem("temBAD_CIPHERTEXT")));
    t.row("issuer part 353", &ab(json!({"IssuerEncryptedAmount": h(&fill(PART + 1)), "SenderEncryptedAmount": h(&fill(CT - 1))})), &w, &on(X::Tem("temBAD_CIPHERTEXT")));
    t.row("sender part 10,207", &ab(json!({"SenderEncryptedAmount": h(&fill(CT - 1))})), &w, &on(X::Tem("temBAD_CIPHERTEXT")));
    t.row("destination part with a coefficient >= q", &ab(json!({"DestinationEncryptedAmount": h(&unreduced(PART))})), &w, &on(X::Tem("temBAD_CIPHERTEXT")));
    t.row("with AmountCommitment", &ab(json!({"AmountCommitment": h(&point(1))})), &w, &on(X::Tem("temMALFORMED")));
    t.row("with AuditorEncryptedAmount", &ab(json!({"AuditorEncryptedAmount": h(&fill(PART))})), &w, &on(X::Tem("temMALFORMED")));
    t.row("proof 49,153", &ab(json!({"ZKProof": h(&proof(49_153))})), &w, &on(X::Tem("temMALFORMED")));
    t.row("A to A", &send_x(&p.a, &p.a, 350, json!({})), &w, &on(X::Tem("temMALFORMED")));
    t.row("A to the issuer", &send_x(&p.a, &p.i, 350, json!({})), &w, &on(X::Tem("temMALFORMED")));
    t.row("the issuer to B", &send_x(&p.i, &p.b, 350, json!({})), &w, &on(X::Tem("temMALFORMED")));
    t.row("CredentialIDs empty", &ab(json!({"CredentialIDs": []})), &w, &on(X::Tem("temMALFORMED")));
    t.row("CredentialIDs duplicated", &ab(json!({"CredentialIDs": [h(&[7; 32]), h(&[7; 32])]})), &w, &on(X::Tem("temMALFORMED")));
    t.row("CredentialIDs nine", &ab(json!({"CredentialIDs": (1..=9u8).map(|i| h(&[i; 32])).collect::<Vec<_>>()})), &w, &on(X::Tem("temMALFORMED")));
    t.row("CredentialIDs zero (fixCleanup3_4_0)", &ab(json!({"CredentialIDs": [h(&[0; 32])]})), &w, &on(X::Tem("temMALFORMED")));
    // Preclaim (`:248-394`, `:136-186`).
    let code = |x: &'static str| on(X::Valid(P::Code(x)));
    t.row("to C (no key)", &send_x(&p.a, &p.c, 350, json!({})), &w.clone().root_flags("C", DEPOSIT_AUTH), &code("tecNO_PERMISSION"));
    let w_no_d = World { roots: w.roots.iter().filter(|(k, _)| *k != "D").map(|(k, v)| (k.clone(), *v)).collect(), ..w.clone() };
    t.row("to D (no account)", &send_x(&p.a, &p.d, 350, json!({})), &w_no_d, &code("tecNO_TARGET"));
    t.row("B requires a tag", &ab(json!({})), &w.clone().root_flags("B", DEPOSIT_AUTH | 0x0002_0000), &code("tecDST_TAG_NEEDED"));
    t.row("B requires a tag, tag given", &ab(json!({"DestinationTag": 7})), &w.clone().root_flags("B", DEPOSIT_AUTH | 0x0002_0000), &on(X::Valid(BAD)));
    t.row("not CanTransfer", &ab(json!({})), &w.clone().iss(|i| i["Flags"] = json!(0xC2)), &code("tecNO_AUTH"));
    t.row("a transfer fee", &ab(json!({})), &w.clone().iss(|i| i["TransferFee"] = json!(10)), &code("tecNO_PERMISSION"));
    t.row("no issuer key", &ab(json!({})), &w.clone().iss(|i| drop_in(i, "IssuerEncryptionKey")), &code("tecNO_PERMISSION"));
    t.row("no sender MPToken", &ab(json!({})), &w.clone().no_mpt("A"), &code("tecOBJECT_NOT_FOUND"));
    t.row("no destination MPToken", &ab(json!({})), &w.clone().no_mpt("B"), &code("tecOBJECT_NOT_FOUND"));
    t.row("B locked", &ab(json!({})), &w.clone().mpt("B", |m| m["Flags"] = json!(1)), &code("tecLOCKED"));
    t.row("B without DepositAuth (lattice)", &ab(json!({})), &w.clone().root_flags("B", 0), &code("tecNO_PERMISSION"));
    t.row("B with DepositAuth, no preauth", &ab(json!({})), &World { preauth: vec![], ..w.clone() }, &code("tecNO_PERMISSION"));
    t.row("B at adds 23", &ab(json!({})), &w.clone().mpt("B", |m| m["ConfidentialAdds"] = json!(23)), &code("tecLIMIT_EXCEEDED"));
    t.row("A at adds 23", &ab(json!({})), &w.clone().mpt("A", |m| m["ConfidentialAdds"] = json!(23)), &code("tecLIMIT_EXCEEDED"));
    t.row("A's spending with a coefficient >= q", &ab(json!({})),
        &w.clone().mpt("A", |m| m["ConfidentialBalanceSpending"] = json!(h(&unreduced(CT)))), &code("tecNO_PERMISSION"));
    t.row("the mirrors' epoch stale", &ab(json!({})), &w.clone().iss(|i| i["IssuerKeyEpoch"] = json!(2)), &code("tecNO_PERMISSION"));
    // L7: CredentialIDs in preclaim (`T/ConfidentialMPTSend.cpp:376-386`): credentials::valid (`CH:167-206`), then
    // checkDepositPreauth (`CH:372-401`, authorizedDepositPreauth `CH:226-252`), then the lattice rules and the proof.
    // The proofs here are junk, so a Send that passes them is tecBAD_PROOF; an expired credential is judged after the
    // proof (doApply), so it is tecBAD_PROOF here too (the genuine cases: tests/pq_lattice_record.rs).
    let (ka, ca) = cred(&p.a, &p.i, b"LETHER", ACCEPTED, None);
    let (kb, cb) = cred(&p.b, &p.i, b"LETHER", ACCEPTED, None);
    let (kp, cp) = cred(&p.a, &p.i, b"PENDING", 0, None);
    let (ke, ce) = cred(&p.a, &p.i, b"SOON", ACCEPTED, Some(100));
    let wc = World { creds: vec![(ka, ca), (kb, cb), (kp, cp), (ke, ce)], ..w.clone() };
    let ids = |ks: &[[u8; 32]]| json!({"CredentialIDs": ks.iter().map(|k| h(k)).collect::<Vec<_>>()});
    let w_np = World { preauth: vec![], ..wc.clone() };
    let cp_of = |pairs: &[&[u8]]| World {
        cred_preauth: vec![(p.b.id(), pairs.iter().map(|t| (p.i.id(), t.to_vec())).collect())],
        ..w_np.clone()
    };
    t.row("credential missing", &ab(ids(&[[9; 32]])), &wc, &code("tecBAD_CREDENTIALS"));
    t.row("credential ID of an AccountRoot", &ab(ids(&[keylet::account_root_key(&p.a.id()).0])), &wc, &code("tecBAD_CREDENTIALS"));
    t.row("credential of another subject (B's)", &ab(ids(&[kb])), &wc, &code("tecBAD_CREDENTIALS"));
    t.row("credential not accepted", &ab(ids(&[kp])), &wc, &code("tecBAD_CREDENTIALS"));
    t.row("a good and a missing credential", &ab(ids(&[ka, [9; 32]])), &wc, &code("tecBAD_CREDENTIALS"));
    t.row("credential not accepted, no preauth (valid first)", &ab(ids(&[kp])), &w_np, &code("tecBAD_CREDENTIALS"));
    t.row("credential valid, A preauthorized by account", &ab(ids(&[ka])), &wc, &on(X::Valid(BAD)));
    t.row("credential valid, no preauth of A or of it", &ab(ids(&[ka])), &w_np, &code("tecNO_PERMISSION"));
    t.row("credential valid, B preauthorizes (I, LETHER)", &ab(ids(&[ka])), &cp_of(&[b"LETHER".as_slice()]), &on(X::Valid(BAD)));
    t.row("credential valid, B preauthorizes (I, PENDING) only", &ab(ids(&[ka])), &cp_of(&[b"PENDING".as_slice()]), &code("tecNO_PERMISSION"));
    t.row("two credentials, B preauthorizes one of them", &ab(ids(&[ka, ke])), &cp_of(&[b"LETHER".as_slice()]), &code("tecNO_PERMISSION"));
    t.row("two credentials, B preauthorizes both (sorted)", &ab(ids(&[ke, ka])), &cp_of(&[b"SOON".as_slice(), b"LETHER".as_slice()]), &on(X::Valid(BAD)));
    t.row("an expired credential, preauthorized: the proof first", &ab(ids(&[ke])), &cp_of(&[b"SOON".as_slice()]), &on(X::Valid(BAD)));
    t.row("credential valid, B without DepositAuth (lattice)", &ab(ids(&[ka])), &wc.clone().root_flags("B", 0), &code("tecNO_PERMISSION"));
    t.row("credential valid, B at adds 23", &ab(ids(&[ka])), &wc.clone().mpt("B", |m| m["ConfidentialAdds"] = json!(23)), &code("tecLIMIT_EXCEEDED"));
    t.row("credential missing, B locked (the lock first)", &ab(ids(&[[9; 32]])), &wc.clone().mpt("B", |m| m["Flags"] = json!(1)), &code("tecLOCKED"));
    t.finish("Send");
    done();
}

#[test]
fn clawback() {
    let _g = serial();
    let p = people();
    let w = world(&p);
    let id = h(&mptid(&p.i.id()));
    let mut t = Table::new();
    let claw = |from: &Secp, holder: &Secp, amount: &str, field: Vec<u8>, fee: u64| {
        sign(tx("ConfidentialMPTClawback", from, fee, json!({"MPTokenIssuanceID": id, "Holder": holder.addr(),
            "MPTAmount": amount, "ZKProof": h(&field)})), from)
    };
    // `T/ConfidentialMPTClawback.cpp:44-98`.
    t.row("I claws 10 from B", &claw(&p.i, &p.b, "10", claw_field(1000, 10), 350), &w, &[(R::On, X::Valid(BAD)), (R::Off, X::Tem("temMALFORMED"))]);
    t.row("fee 349", &claw(&p.i, &p.b, "10", claw_field(1000, 10), 349), &w, &on(X::Held("telINSUF_FEE_P")));
    t.row("message value 11, amount 10", &claw(&p.i, &p.b, "10", claw_field(1000, 11), 350), &w, &on(X::Tem("temBAD_AMOUNT")));
    let mut byte47 = claw_field(1000, 10);
    *byte47.last_mut().unwrap() = 47;
    t.row("a message byte 47", &claw(&p.i, &p.b, "10", byte47, 350), &w, &on(X::Tem("temMALFORMED")));
    t.row("64 bytes only", &claw(&p.i, &p.b, "10", proof(64), 350), &w, &on(X::Tem("temMALFORMED")));
    t.row("proof part 49,153", &claw(&p.i, &p.b, "10", claw_field(49_153, 10), 350), &w, &on(X::Tem("temMALFORMED")));
    t.row("amount 0", &claw(&p.i, &p.b, "0", claw_field(1000, 0), 350), &w, &[(R::On, X::Tem("temBAD_AMOUNT")), (R::Off, X::Tem("temBAD_AMOUNT"))]);
    t.row("not the issuer", &claw(&p.a, &p.b, "10", claw_field(1000, 10), 350), &w, &on(X::Tem("temMALFORMED")));
    t.row("from the issuer", &claw(&p.i, &p.i, "10", claw_field(1000, 10), 350), &w, &on(X::Tem("temMALFORMED")));
    t.row("EC proof (64 bytes), lattice off", &claw(&p.i, &p.b, "10", proof(64), 100), &w, &[(R::Off, X::Valid(OFF))]);
    // Preclaim (`:100-192`).
    let code = |x: &'static str| on(X::Valid(P::Code(x)));
    let w_no_d = World { roots: w.roots.iter().filter(|(k, _)| *k != "D").map(|(k, v)| (k.clone(), *v)).collect(), ..w.clone() };
    t.row("holder D has no account", &claw(&p.i, &p.d, "10", claw_field(1000, 10), 350), &w_no_d, &code("tecNO_TARGET"));
    t.row("not CanClawback", &claw(&p.i, &p.b, "10", claw_field(1000, 10), 350), &w.clone().iss(|i| i["Flags"] = json!(0xA2)), &code("tecNO_PERMISSION"));
    t.row("200 > COA", &claw(&p.i, &p.b, "200", claw_field(1000, 200), 350), &w, &code("tecINSUFFICIENT_FUNDS"));
    t.row("C has no mirror", &claw(&p.i, &p.c, "10", claw_field(1000, 10), 350), &w, &code("tecNO_PERMISSION"));
    t.row("D has no MPToken", &claw(&p.i, &p.d, "10", claw_field(1000, 10), 350), &w, &code("tecOBJECT_NOT_FOUND"));
    t.finish("Clawback");
    done();
}

#[test]
fn issuance_set() {
    let _g = serial();
    let p = people();
    let fresh = world(&p).iss(|i| drop_in(i, "IssuerEncryptionKey")).iss(|i| i["ConfidentialOutstandingAmount"] = json!("0"));
    let id = h(&mptid(&p.i.id()));
    let mut t = Table::new();
    let set_key = |fee: u64, extra: Value| {
        let mut x = tx("MPTokenIssuanceSet", &p.i, fee, json!({"MPTokenIssuanceID": id, "IssuerEncryptionKey": h(&fill(KEY)),
            "ZKProof": h(&proof(1000))}));
        for (k, v) in extra.as_object().unwrap() {
            x[k] = v.clone();
        }
        x
    };
    let s = |x: Value| sign(x, &p.i);
    // `T/MPTokenIssuanceSet.cpp:47-191`.
    t.row("register the issuer key", &s(set_key(100, json!({}))), &fresh,
        &[(R::On, X::Valid(BAD)), (R::Off, X::Tem("temMALFORMED")), (R::CtOff, X::Tem("temDISABLED"))]);
    t.row("fee 99", &s(set_key(99, json!({}))), &fresh, &on(X::Held("telINSUF_FEE_P")));
    t.row("key without proof", &s(drop_field(set_key(100, json!({})), "ZKProof")), &fresh, &[(R::On, X::Tem("temMALFORMED")), (R::Off, X::Tem("temMALFORMED"))]);
    t.row("proof without key", &s(drop_field(set_key(100, json!({})), "IssuerEncryptionKey")), &fresh, &[(R::On, X::Tem("temMALFORMED")), (R::Off, X::Tem("temMALFORMED"))]);
    t.row("with an auditor key", &s(set_key(100, json!({"AuditorEncryptionKey": h(&fill(KEY))}))), &fresh, &on(X::Tem("temMALFORMED")));
    t.row("key with a coefficient >= q", &s(set_key(100, json!({"IssuerEncryptionKey": h(&unreduced(KEY))}))), &fresh, &on(X::Tem("temMALFORMED")));
    t.row("Holder with a key", &s(set_key(100, json!({"Holder": p.a.addr()}))), &fresh, &on(X::Tem("temMALFORMED")));
    t.row("EC key, lattice off", &s(drop_field(set_key(10, json!({"IssuerEncryptionKey": h(&point(1))})), "ZKProof")), &fresh, &[(R::Off, X::Valid(OFF))]);
    // Preclaim (`:193-404`).
    let code = |x: &'static str| on(X::Valid(P::Code(x)));
    t.row("a key there already", &s(set_key(100, json!({}))), &world(&p).iss(|i| i["ConfidentialOutstandingAmount"] = json!("0")), &code("tecNO_PERMISSION"));
    t.row("not CanHold", &s(set_key(100, json!({}))), &fresh.clone().iss(|i| i["Flags"] = json!(0x62)), &code("tecNO_PERMISSION"));
    t.row("COA > 0", &s(set_key(100, json!({}))), &fresh.clone().iss(|i| i["ConfidentialOutstandingAmount"] = json!("1")), &code("tecNO_PERMISSION"));
    t.row("cannot lock (SingleAssetVault, DynamicMPT off)", &s(set_key(100, json!({}))), &fresh.clone().iss(|i| i["Flags"] = json!(0xE0)), &code("tecNO_PERMISSION"));
    t.row("no issuance", &s(set_key(100, json!({}))), &World { issuance: None, ..fresh.clone() }, &code("tecOBJECT_NOT_FOUND"));
    let lock = sign(tx("MPTokenIssuanceSet", &p.i, 10, json!({"MPTokenIssuanceID": id, "Flags": 1})), &p.i);
    t.row("a lock (not confidential)", &lock, &fresh, &on(X::Valid(P::Unknown("MPTokenIssuanceSet's other rules"))));
    t.finish("MPTokenIssuanceSet");
    done();
}

/// Without `pq`'s AlphaNet profile (xrplf/quantum's), nothing here applies: a lattice Send is judged as before.
#[test]
fn other_profiles_are_untouched() {
    let _g = serial();
    pq::force_profile(Some(Profile::Quantum));
    let p = people();
    let w = world(&p);
    set_rules(R::On);
    let id = h(&mptid(&p.i.id()));
    let blob = sign(tx("ConfidentialMPTSend", &p.a, 10, json!({"MPTokenIssuanceID": id, "Destination": p.b.addr(),
        "SenderEncryptedAmount": h(&fill(CT)), "DestinationEncryptedAmount": h(&fill(1)),
        "IssuerEncryptedAmount": h(&fill(PART)), "ZKProof": h(&proof(2000))})), &p.a);
    let s = w.state();
    let (r, _, _, pr) = validate_transaction_predicted(&blob, &|k: &[u8; 32]| s.get(k).cloned());
    // Whatever its verdict in the develop numbering, no lattice rule spoke: no prediction, no lattice reason.
    assert_eq!(pr, Prediction::None, "{r:?}");
    assert!(!matches!(&r, ValidationResult::Invalid(m) if m.contains("temBAD_CIPHERTEXT")), "{r:?}");
    done();
}
