//! Feature `pq`: P-256 keys and passkey (WebAuthn) signatures in every place xrpld 5f17c29 checks one, on AlphaNet's
//! profile: the transaction's own signature (a plain `TxnSignature` and a `PasskeySignature`), a multi-signer, a
//! `BatchSigner`, a `CounterpartySignature`, a channel claim, and `PasskeyListSet`, each with Passkey on, off and
//! unknown, and the forgeries. The verdicts are xrpld's, each cited in `docs/post-quantum/passkey-2026-12-14.md`.
//!
//! The keys and signatures are real P-256 (OpenSSL, as xrpld verifies them); the transactions are encoded with
//! AlphaNet's numbering (the engine's [`xrpl_node::numbering::alphanet`]), which has the passkey fields. The test acts
//! as the authenticator: `authenticatorData`, a `clientDataJSON` whose `challenge` is the base64url signing data, and
//! the signature over `authenticatorData ‖ SHA-256(clientDataJSON)`.
//!
//! Every row is judged, then compared: the table of disagreements is the failure message, so a run on an engine that
//! does not have a rule says what it does instead.
//!   cargo test -p xrpl-node --features pq --test mempool_passkey -- --nocapture
#![cfg(feature = "pq")]

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use base64::Engine as _;
use openssl::bn::{BigNum, BigNumContext};
use openssl::ec::{EcGroup, EcKey, EcPoint, PointConversionForm};
use openssl::ecdsa::EcdsaSig;
use openssl::nid::Nid;
use openssl::pkey::Private;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use xrpl_core::crypto::secp256k1;
use xrpl_core::crypto::signing::{public_key_to_account_id, sha512_half};
use xrpl_node::mempool::context;
use xrpl_node::mempool::{validate_transaction_with_state, ValidationResult};
use xrpl_node::pq::{self, Profile};

static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    pq::force_profile(Some(Profile::AlphaNet));
    for f in [pq::force_quantum, pq::force_quantum_uov, pq::force_quantum_falcon, pq::force_on_chain_manifests] {
        f(Some(true));
    }
    context::force_amendments(None);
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

// ---- keys -----------------------------------------------------------------------------------------------------------

fn group() -> EcGroup {
    EcGroup::from_curve_name(Nid::X9_62_PRIME256V1).unwrap()
}

fn order() -> BigNum {
    let mut n = BigNum::new().unwrap();
    group().order(&mut n, &mut BigNumContext::new().unwrap()).unwrap();
    n
}

/// A P-256 key: the private key, and the 65-byte `F6 ‖ x ‖ y` a SigningPubKey holds (`PublicKey.h:60`).
struct P256 {
    key: EcKey<Private>,
    pk: Vec<u8>,
}

fn p256(seed: u8) -> P256 {
    let g = group();
    let mut ctx = BigNumContext::new().unwrap();
    let d0 = BigNum::from_slice(&Sha256::digest([&b"passkey test key "[..], &[seed]].concat())).unwrap();
    let mut d = BigNum::new().unwrap();
    d.nnmod(&d0, &order(), &mut ctx).unwrap();
    let mut q = EcPoint::new(&g).unwrap();
    q.mul_generator(&g, &d, &ctx).unwrap();
    let key = EcKey::from_private_components(&g, &d, &q).unwrap();
    let mut pk = q.to_bytes(&g, PointConversionForm::UNCOMPRESSED, &mut ctx).unwrap();
    assert_eq!((pk.len(), pk[0]), (65, 0x04));
    pk[0] = 0xF6;
    P256 { key, pk }
}

impl P256 {
    fn id(&self) -> [u8; 20] {
        public_key_to_account_id(&self.pk)
    }
    fn addr(&self) -> String {
        xrpl_core::address::encode_account_id(&self.id())
    }
    /// ECDSA over SHA-256 of `msg`, DER, low-S (xrpld refuses a high S, `PublicKey.cpp:598-602`), or high-S on request.
    fn sign_with(&self, msg: &[u8], high_s: bool) -> Vec<u8> {
        let sig = EcdsaSig::sign(&Sha256::digest(msg), &self.key).unwrap();
        let (r, s) = (sig.r().to_owned().unwrap(), sig.s().to_owned().unwrap());
        let n = order();
        let mut half = BigNum::new().unwrap();
        half.rshift1(&n).unwrap();
        let flip = |v: &BigNum| {
            let mut t = BigNum::new().unwrap();
            t.checked_sub(&n, v).unwrap();
            t
        };
        let low = if s.ucmp(&half) == std::cmp::Ordering::Greater { flip(&s) } else { s };
        let s = if high_s { flip(&low) } else { low };
        EcdsaSig::from_private_components(r, s).unwrap().to_der().unwrap()
    }
    fn sign(&self, msg: &[u8]) -> Vec<u8> {
        self.sign_with(msg, false)
    }
}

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
    fn sign(&self, msg: &[u8]) -> Vec<u8> {
        secp256k1::sign(&self.sk, &sha512_half(msg)).unwrap()
    }
}

fn h(b: &[u8]) -> String {
    hex::encode_upper(b)
}

fn flip_hex(v: &mut Value, at: usize) {
    let mut b = hex::decode(v.as_str().unwrap()).unwrap();
    b[at] ^= 1;
    *v = json!(h(&b));
}

// ---- encoding (AlphaNet's numbering) --------------------------------------------------------------------------------

fn blob(tx: &Value) -> Vec<u8> {
    xrpl_node::numbering::alphanet().encode(tx).expect("encodes")
}

/// The signed fields without the prefix (the codec leaves out the non-signing ones).
fn signing(tx: &Value) -> Vec<u8> {
    let data = xrpl_node::numbering::alphanet().encode_for_signing(tx).expect("encodes for signing");
    assert_eq!(&data[..4], b"STX\0");
    data[4..].to_vec()
}

fn dest() -> String {
    xrpl_core::address::encode_account_id(&[0x99; 20])
}

fn payment(account: &str, fee: u64) -> Value {
    json!({"TransactionType": "Payment", "Account": account, "Destination": dest(), "Amount": "1000000",
           "Fee": fee.to_string(), "Sequence": 5, "Flags": 0})
}

fn without(mut tx: Value, fields: &[&str]) -> Value {
    for f in fields {
        tx.as_object_mut().unwrap().remove(*f);
    }
    tx
}

/// Signed by a P-256 key with a plain TxnSignature: DER over SHA-256(`STX\0` ‖ fields) (`verifySigObject`,
/// `STTx.cpp:751-752`; `verify`, `PublicKey.cpp:594-606`).
fn plain(tx: Value, k: &P256, high_s: bool) -> Value {
    let mut tx = without(tx, &["TxnSignature", "PasskeySignature"]);
    tx["SigningPubKey"] = json!(h(&k.pk));
    tx["TxnSignature"] = json!(h(&k.sign_with(&[&b"STX\0"[..], &signing(&tx)].concat(), high_s)));
    tx
}

fn secp_single(tx: Value, k: &Secp) -> Value {
    let mut tx = without(tx, &["TxnSignature"]);
    tx["SigningPubKey"] = json!(h(&k.pk));
    tx["TxnSignature"] = json!(h(&k.sign(&[&b"STX\0"[..], &signing(&tx)].concat())));
    tx
}

/// A multi-signer.
enum Signer<'a> {
    P(&'a P256),
    S(&'a Secp),
}

impl Signer<'_> {
    fn id(&self) -> [u8; 20] {
        match self {
            Signer::P(k) => k.id(),
            Signer::S(k) => k.id(),
        }
    }
    fn pk(&self) -> &[u8] {
        match self {
            Signer::P(k) => &k.pk,
            Signer::S(k) => &k.pk,
        }
    }
    fn sign(&self, m: &[u8]) -> Vec<u8> {
        match self {
            Signer::P(k) => k.sign(m),
            Signer::S(k) => k.sign(m),
        }
    }
}

/// A Payment from `account` multi-signed by `signers` over `SMT\0` ‖ fields ‖ each signer's account.
fn multi(account: &str, signers: &[Signer<'_>], fee: u64) -> Value {
    let mut tx = payment(account, fee);
    tx["SigningPubKey"] = json!("");
    let start = [&b"SMT\0"[..], &signing(&tx)].concat();
    let mut e: Vec<([u8; 20], Value)> = signers
        .iter()
        .map(|k| {
            let sig = k.sign(&[&start[..], &k.id()[..]].concat());
            let addr = xrpl_core::address::encode_account_id(&k.id());
            (k.id(), json!({"Signer": {"Account": addr, "SigningPubKey": h(k.pk()), "TxnSignature": h(&sig)}}))
        })
        .collect();
    e.sort_by(|x, y| x.0.cmp(&y.0));
    tx["Signers"] = json!(e.into_iter().map(|(_, v)| v).collect::<Vec<_>>());
    tx
}

// ---- the authenticator ----------------------------------------------------------------------------------------------

fn b64url(b: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

/// authenticatorData: SHA-256 of the relying party's ID, flags UP|UV, a sign count of 1.
fn auth_data() -> Vec<u8> {
    [Sha256::digest(b"wallet.example").to_vec(), vec![0x05], vec![0, 0, 0, 1]].concat()
}

/// A browser's clientDataJSON for `challenge`: `{"type":…,"challenge":…,"origin":…,"crossOrigin":false}`.
fn client_data(kind: &str, challenge: &str) -> String {
    format!(r#"{{"type":"{kind}","challenge":"{challenge}","origin":"https://wallet.example","crossOrigin":false}}"#)
}

/// The parts of one assertion, before they are put in a PasskeySignature.
struct Assertion {
    auth: Vec<u8>,
    cdj: Vec<u8>,
    sig: Vec<u8>,
}

/// `k` signs `authenticatorData ‖ SHA-256(clientDataJSON)` (`STTx.cpp:705-716`).
fn assert_with(k: &P256, auth: Vec<u8>, cdj: Vec<u8>, high_s: bool) -> Assertion {
    let sig = k.sign_with(&[&auth[..], &Sha256::digest(&cdj)[..]].concat(), high_s);
    Assertion { auth, cdj, sig }
}

fn put(mut tx: Value, a: &Assertion) -> Value {
    tx["PasskeySignature"] = json!({"PasskeyID": h(b"credential-1"), "AuthenticatorData": h(&a.auth),
                                    "ClientDataJSON": h(&a.cdj), "Signature": h(&a.sig)});
    tx
}

/// The transaction with the SigningPubKey of `pk` and the signing data its challenge must decode to (the whole
/// `STX\0` ‖ fields, not a hash: `STTx.cpp:698-701`).
fn prepare(tx: Value, pk: &[u8]) -> (Value, Vec<u8>) {
    let mut tx = without(tx, &["TxnSignature", "PasskeySignature"]);
    tx["SigningPubKey"] = json!(h(pk));
    let data = [&b"STX\0"[..], &signing(&tx)].concat();
    (tx, data)
}

/// Signed by `k`'s passkey, with the clientDataJSON `cdj` makes from the base64url challenge.
fn passkey_with(tx: Value, k: &P256, cdj: impl Fn(&str) -> String) -> Value {
    let (tx, data) = prepare(tx, &k.pk);
    let a = assert_with(k, auth_data(), cdj(&b64url(&data)).into_bytes(), false);
    put(tx, &a)
}

fn passkey(tx: Value, k: &P256) -> Value {
    passkey_with(tx, k, |c| client_data("webauthn.get", c))
}

// ---- state ----------------------------------------------------------------------------------------------------------

type State = HashMap<[u8; 32], Vec<u8>>;

fn keylet(space: u8, id: &[u8]) -> [u8; 32] {
    sha512_half(&[&[0x00, space][..], id].concat())
}

fn amount(drops: u64) -> [u8; 8] {
    (0x4000_0000_0000_0000u64 | drops).to_be_bytes()
}

/// FeeSettings with XRPFees: base 10 drops, reserve 1 XRP, increment 0.2 XRP; and these accounts at sequence 5.
fn ledger(accounts: &[[u8; 20]]) -> State {
    let mut s = State::new();
    let mut fees = vec![0x11, 0x00, 0x73, 0x22, 0, 0, 0, 0];
    for (f, d) in [(0x16, 10), (0x17, 1_000_000), (0x18, 200_000)] {
        fees.extend_from_slice(&[0x60, f]);
        fees.extend_from_slice(&amount(d));
    }
    s.insert(keylet(0x65, &[]), fees);
    for id in accounts {
        let mut e = vec![0x11, 0x00, 0x61, 0x22, 0, 0, 0, 0, 0x24, 0, 0, 0, 5, 0x20, 0x13, 0, 0, 0, 0, 0x62];
        e.extend_from_slice(&amount(1_000_000_000));
        e.extend_from_slice(&[0x81, 0x14]);
        e.extend_from_slice(id);
        s.insert(keylet(0x61, id), e);
    }
    s
}

// ---- verdicts -------------------------------------------------------------------------------------------------------

/// xrpld's verdict: accepted, refused at ingress (`checkValidity` / deserialization: `invalidTransaction`) with words
/// the engine's reason must contain, or refused by `preflight` with a code.
#[derive(Clone, Copy, Debug)]
enum X {
    Valid,
    Ingress(&'static str),
    Code(&'static str),
}

fn agrees(x: X, r: &ValidationResult) -> bool {
    match (x, r) {
        (X::Valid, ValidationResult::Valid) => true,
        (X::Ingress(w), ValidationResult::Invalid(m)) => m.contains(w) && !m.starts_with("te"),
        (X::Code(c), ValidationResult::Invalid(m)) => m.starts_with(c),
        _ => false,
    }
}

/// The rule sets: Passkey on, off, or unknown (no ledger read; the mempool refuses nothing for a rule it cannot see).
/// The other amendments these transactions need are on in each.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Rules {
    On,
    Off,
    Unknown,
}

fn set_rules(r: Rules) {
    let mut names = vec!["BatchV1_1", "LendingProtocol", "SingleAssetVault", "MPTokensV1", "fixCleanup3_4_0"];
    match r {
        Rules::Unknown => return context::force_amendments(None),
        Rules::On => names.push("Passkey"),
        Rules::Off => {}
    }
    context::force_amendments(Some(names.iter().map(|n| context::amendment_id(n)).collect()));
}

struct Table {
    rows: usize,
    wrong: Vec<String>,
    lines: Vec<String>,
}

impl Table {
    fn new() -> Self {
        Table { rows: 0, wrong: Vec::new(), lines: Vec::new() }
    }
    /// Judges `tx` under each rule set given and compares with xrpld's verdict for it.
    fn row(&mut self, name: &str, tx: &Value, s: &State, want: &[(Rules, X)]) {
        let b = blob(tx);
        for (rules, x) in want {
            set_rules(*rules);
            let got = validate_transaction_with_state(&b, &|k: &[u8; 32]| s.get(k).cloned()).0;
            self.rows += 1;
            let ok = agrees(*x, &got);
            let mark = if ok { "same" } else { "DIFF" };
            let line = format!("{mark} | {name} | Passkey {rules:?} | xrpld {x:?} | engine {got:?}");
            if !ok {
                self.wrong.push(line.clone());
            }
            self.lines.push(line);
        }
    }
}

const ON_OFF_UNKNOWN_VALID: [(Rules, X); 3] =
    [(Rules::On, X::Valid), (Rules::Off, X::Code("temDISABLED")), (Rules::Unknown, X::Valid)];

fn bad_sig_everywhere(w: &'static str) -> [(Rules, X); 2] {
    // A P-256 signature is verified whatever the rules (`STTx.cpp:760-768`): a forgery is refused at ingress, before
    // preflight's temDISABLED.
    [(Rules::On, X::Ingress(w)), (Rules::Off, X::Ingress(w))]
}

#[test]
fn passkey_and_p256_signatures_in_every_place() {
    let _g = serial();
    let (p, q) = (p256(1), p256(2));
    let (a, b) = (secp(1), secp(2));
    let s = ledger(&[p.id(), a.id(), b.id()]);
    let mut t = Table::new();
    let pay = || payment(&p.addr(), 10);

    // ---- the transaction's own signature: a plain TxnSignature ----
    t.row("single, P-256 TxnSignature (DER, low S)", &plain(pay(), &p, false), &s, &ON_OFF_UNKNOWN_VALID);
    t.row("single, P-256 TxnSignature, high S", &plain(pay(), &p, true), &s, &bad_sig_everywhere("signature"));
    let mut other = plain(pay(), &q, false);
    other["SigningPubKey"] = json!(h(&p.pk));
    t.row("single, P-256 TxnSignature by another key", &other, &s, &bad_sig_everywhere("signature"));
    let mut trailing = plain(pay(), &p, false);
    let mut sig = hex::decode(trailing["TxnSignature"].as_str().unwrap()).unwrap();
    sig.push(0);
    trailing["TxnSignature"] = json!(h(&sig));
    t.row("single, P-256 TxnSignature with a byte after the DER", &trailing, &s, &bad_sig_everywhere("signature"));
    let mut flipped = plain(pay(), &p, false);
    flip_hex(&mut flipped["TxnSignature"], 10);
    t.row("single, P-256 TxnSignature, a byte of r flipped", &flipped, &s, &bad_sig_everywhere("signature"));
    let mut raw = plain(pay(), &p, false);
    let der = hex::decode(raw["TxnSignature"].as_str().unwrap()).unwrap();
    let sig = EcdsaSig::from_der(&der).unwrap();
    let rs = [sig.r().to_vec_padded(32).unwrap(), sig.s().to_vec_padded(32).unwrap()].concat();
    raw["TxnSignature"] = json!(h(&rs));
    t.row("single, P-256 TxnSignature as raw r ‖ s (64 bytes, not DER)", &raw, &s, &bad_sig_everywhere("signature"));

    // ---- the transaction's own signature: a passkey ----
    t.row("passkey (webauthn.get, the signing data as challenge)", &passkey(pay(), &p), &s, &ON_OFF_UNKNOWN_VALID);
    let (tx, _) = prepare(pay(), &p.pk);
    let (_, other_data) = prepare(payment(&p.addr(), 11), &p.pk);
    let cdj_of = |data: &[u8]| client_data("webauthn.get", &b64url(data)).into_bytes();
    let replay = put(tx, &assert_with(&p, auth_data(), cdj_of(&other_data), false));
    t.row("passkey, the challenge of another transaction", &replay, &s, &bad_sig_everywhere("signature"));
    let create = passkey_with(pay(), &p, |c| client_data("webauthn.create", c));
    t.row("passkey, type webauthn.create", &create, &s, &bad_sig_everywhere("signature"));
    // The signature byte is inside r; the authenticatorData byte inside the RP ID hash; the clientDataJSON byte the
    // origin's first letter ('w' to 'v'), so the JSON and its challenge stay good and only the signature fails.
    let challenge_len = b64url(&prepare(pay(), &p.pk).1).len();
    let origin_at = client_data("webauthn.get", "x").find("wallet").unwrap() - 1 + challenge_len;
    for (field, at) in [("Signature", 10), ("AuthenticatorData", 3), ("ClientDataJSON", origin_at)] {
        let mut f = passkey(pay(), &p);
        flip_hex(&mut f["PasskeySignature"][field], at);
        t.row(&format!("passkey, a byte of {field} flipped"), &f, &s, &bad_sig_everywhere("signature"));
    }
    // P's key and signing data, Q's assertion over them.
    let (tx_p, data_p) = prepare(pay(), &p.pk);
    let by_q = put(tx_p.clone(), &assert_with(&q, auth_data(), cdj_of(&data_p), false));
    t.row("passkey, signed by another key", &by_q, &s, &bad_sig_everywhere("signature"));
    let high = put(tx_p, &assert_with(&p, auth_data(), cdj_of(&data_p), true));
    t.row("passkey, high S", &high, &s, &bad_sig_everywhere("signature"));
    let mut both = passkey(pay(), &p);
    both["TxnSignature"] = plain(pay(), &p, false)["TxnSignature"].clone();
    let malformed_or_disabled = [(Rules::On, X::Code("temMALFORMED")), (Rules::Off, X::Code("temDISABLED"))];
    t.row("passkey and a TxnSignature", &both, &s, &malformed_or_disabled);
    let mut beside = secp_single(payment(&a.addr(), 10), &a);
    beside["PasskeySignature"] = passkey(pay(), &p)["PasskeySignature"].clone();
    t.row("a secp256k1 signature with a PasskeySignature beside it", &beside, &s, &malformed_or_disabled);
    let mut missing = passkey(pay(), &p);
    missing["PasskeySignature"].as_object_mut().unwrap().remove("PasskeyID");
    t.row("a PasskeySignature without PasskeyID", &missing, &s, &bad_sig_everywhere("invalidTransaction"));
    // A secp256k1 account whose PasskeyList holds P's key, signing with the passkey: the signature verifies, and the
    // list gives P's key the account's authority at preclaim (`Transactor.cpp:1703-1717`), which the mempool does not
    // check for any key.
    t.row("passkey for a secp256k1 account (its PasskeyList's key)", &passkey(payment(&a.addr(), 10), &p), &s,
          &ON_OFF_UNKNOWN_VALID);

    // ---- clientDataJSON as xrpld's json::Reader reads it ----
    // `get(c, extra)`: a webauthn.get clientDataJSON with challenge `c` and `extra` before its closing brace.
    let get = |c: &str, extra: &str| format!("{{\"type\":\"webauthn.get\",\"challenge\":\"{c}\"{extra}}}");
    let nested = |n: usize| format!(",\"n\":{}0{}", "[".repeat(n), "]".repeat(n));
    let bad = X::Ingress("signature");
    let cdj_rows: Vec<(&str, String, X)> = vec![
        ("comments and spaces", "{ /* c */ \"type\" : \"webauthn.get\" , // x\n \"challenge\":\"@\" }".into(), X::Valid),
        ("text after the object", format!("{} trailing ][", get("@", "")), X::Valid),
        ("the challenge padded, then other text", get("@==!x", ""), X::Valid),
        ("the challenge in base64's alphabet ('+', '/')", get("@std", ""), X::Valid),
        ("type escaped (\\u002e)", client_data("webauthn\\u002eget", "@"), X::Valid),
        ("type cut at an escaped NUL", client_data("webauthn.get\\u0000junk", "@"), X::Valid),
        ("a raw newline in a string", client_data("webauthn.get", "@").replace("wallet.", "wallet\n."), X::Valid),
        ("a member named \"\" then a trailing comma", get("@", ",\"\":0,"), X::Valid),
        ("numbers 007, -0, 1.5, 1e5, 4294967295", get("@", ",\"n\":[007,-0,1.5,1e5,4294967295]"), X::Valid),
        ("24 nested arrays", get("@", &nested(24)), X::Valid),
        ("type twice", format!("{{\"type\":\"webauthn.get\",{}", &get("@", "")[1..]), bad),
        ("a trailing comma", get("@", ","), bad),
        ("an integer above 4294967295", get("@", ",\"n\":4294967296"), bad),
        ("1e400", get("@", ",\"n\":1e400"), bad),
        ("1e-400", get("@", ",\"n\":1e-400"), bad),
        ("25 nested arrays", get("@", &nested(25)), bad),
        ("an array at the root", format!("[{}]", get("@", "")), bad),
        ("the challenge a number", "{\"type\":\"webauthn.get\",\"challenge\":7}".to_string(), bad),
        ("the challenge with a byte more", get("@AA", ""), bad),
        ("a bad escape", client_data("webauthn.get", "@").replace("wallet.example", "wallet\\x.example"), bad),
        ("single quotes", client_data("webauthn.get", "@").replace('"', "'"), bad),
    ];
    // '@' stands for the challenge; "@std" for it in base64's alphabet.
    for (name, template, x) in &cdj_rows {
        let make = |c: &str| template.replace("@std", &c.replace('-', "+").replace('_', "/")).replace('@', c);
        t.row(&format!("clientDataJSON: {name}"), &passkey_with(pay(), &p, make), &s, &[(Rules::On, *x)]);
    }

    // ---- a multi-signer ----
    let ms = multi(&a.addr(), &[Signer::P(&p), Signer::S(&b)], 30);
    t.row("multi-signed: a P-256 signer and a secp256k1 signer", &ms, &s, &ON_OFF_UNKNOWN_VALID);
    let mut msf = ms.clone();
    let at = msf["Signers"].as_array().unwrap().iter().position(|v| v["Signer"]["Account"] == p.addr()).unwrap();
    flip_hex(&mut msf["Signers"][at]["Signer"]["TxnSignature"], 10);
    let on_account = bad_sig_everywhere("Invalid signature on account");
    t.row("multi-signed: the P-256 signer's signature flipped", &msf, &s, &on_account);
    let mut mspk = ms.clone();
    mspk["Signers"][at]["Signer"]["PasskeySignature"] = passkey(pay(), &p)["PasskeySignature"].clone();
    t.row("multi-signed: a Signer carrying a PasskeySignature", &mspk, &s, &bad_sig_everywhere("invalidTransaction"));

    // ---- a BatchSigner ----
    let inner = |acct: &str, seq: u32| {
        json!({"RawTransaction": {"TransactionType": "Payment", "Account": acct, "Destination": dest(),
               "Amount": "1000000", "Fee": "0", "Sequence": seq, "Flags": 0x4000_0000u32, "SigningPubKey": ""}})
    };
    let inners = vec![inner(&a.addr(), 6), inner(&p.addr(), 5)];
    let mut bdata = b"BCH\0".to_vec();
    bdata.extend_from_slice(&a.id());
    bdata.extend_from_slice(&5u32.to_be_bytes());
    bdata.extend_from_slice(&0x0001_0000u32.to_be_bytes());
    bdata.extend_from_slice(&(inners.len() as u32).to_be_bytes());
    for i in &inners {
        bdata.extend_from_slice(&sha512_half(&[&b"TXN\0"[..], &blob(&i["RawTransaction"])].concat()));
    }
    let batch = |signer: Value| {
        let tx = json!({"TransactionType": "Batch", "Account": a.addr(), "Sequence": 5, "Flags": 0x0001_0000u32,
                        "Fee": "50", "RawTransactions": inners.clone(), "BatchSigners": [signer]});
        secp_single(tx, &a)
    };
    let bsig = p.sign(&[&bdata[..], &p.id()].concat());
    let bs = batch(json!({"BatchSigner": {"Account": p.addr(), "SigningPubKey": h(&p.pk),
                                           "TxnSignature": h(&bsig)}}));
    t.row("a P-256 BatchSigner", &bs, &s, &ON_OFF_UNKNOWN_VALID);
    let mut bsf = bs.clone();
    flip_hex(&mut bsf["BatchSigners"][0]["BatchSigner"]["TxnSignature"], 10);
    t.row("a P-256 BatchSigner, flipped", &bsf, &s, &bad_sig_everywhere("Invalid signature."));
    let mut bspk = bs.clone();
    bspk["BatchSigners"][0]["BatchSigner"]["PasskeySignature"] = passkey(pay(), &p)["PasskeySignature"].clone();
    t.row("a BatchSigner carrying a PasskeySignature", &bspk, &s, &bad_sig_everywhere("invalidTransaction"));

    // ---- a CounterpartySignature (LoanSet; fixCleanup3_4_0 on: CPT\0) ----
    let mut loan = json!({"TransactionType": "LoanSet", "PrincipalRequested": "5", "Account": a.addr(), "Sequence": 5, "Fee": "20", "Flags": 0,
                          "LoanBrokerID": h(&[7u8; 32]), "Counterparty": p.addr(), "SigningPubKey": h(&a.pk)});
    let cdata = [&b"CPT\0"[..], &signing(&loan)].concat();
    loan["CounterpartySignature"] = json!({"SigningPubKey": h(&p.pk), "TxnSignature": h(&p.sign(&cdata))});
    let loan = secp_single(loan, &a);
    t.row("a P-256 CounterpartySignature", &loan, &s, &[(Rules::On, X::Valid), (Rules::Off, X::Code("temDISABLED"))]);
    let mut loanf = loan.clone();
    flip_hex(&mut loanf["CounterpartySignature"]["TxnSignature"], 10);
    let counterparty = bad_sig_everywhere("Counterparty: Invalid signature.");
    t.row("a P-256 CounterpartySignature, flipped", &loanf, &s, &counterparty);

    // ---- a channel claim: verify(PublicKey, CLM\0 ‖ channel ‖ drops), `PaymentChannelClaim.cpp:102-108` ----
    let channel = [0xAB; 32];
    let claim = |k: &[u8], sig: &[u8]| {
        secp_single(json!({"TransactionType": "PaymentChannelClaim", "Account": a.addr(), "Channel": h(&channel),
                           "Balance": "1000", "Amount": "1000", "PublicKey": h(k), "Signature": h(sig), "Fee": "10",
                           "Sequence": 5, "Flags": 0}), &a)
    };
    let clm = [&b"CLM\0"[..], &channel, &1000u64.to_be_bytes()].concat();
    t.row("a P-256 channel claim", &claim(&p.pk, &p.sign(&clm)), &s,
          &[(Rules::On, X::Valid), (Rules::Off, X::Code("temMALFORMED")), (Rules::Unknown, X::Valid)]);
    let mut bad = p.sign(&clm);
    bad[10] ^= 1;
    t.row("a P-256 channel claim, flipped", &claim(&p.pk, &bad), &s,
          &[(Rules::On, X::Code("temBAD_SIGNATURE")), (Rules::Off, X::Code("temMALFORMED"))]);
    let bad_claim = [(Rules::On, X::Code("temBAD_SIGNATURE"))];
    t.row("a P-256 channel claim, high S", &claim(&p.pk, &p.sign_with(&clm, true)), &s, &bad_claim);
    t.row("a P-256 channel claim by another key", &claim(&p.pk, &q.sign(&clm)), &s, &bad_claim);

    // ---- PasskeyListSet (type 201; `SetPasskeyList.cpp:17-61`) ----
    let list = |entries: Vec<(&[u8], &Vec<u8>)>| {
        let passkeys: Vec<Value> =
            entries.iter().map(|(id, pk)| json!({"Passkey": {"PasskeyID": h(id), "PublicKey": h(pk)}})).collect();
        secp_single(json!({"TransactionType": "PasskeyListSet", "Account": a.addr(), "Fee": "10", "Sequence": 5,
                           "Flags": 0, "Passkeys": passkeys}), &a)
    };
    let (c1, c2) = (&b"c1"[..], &b"c2"[..]);
    let malformed = [(Rules::On, X::Code("temMALFORMED"))];
    t.row("PasskeyListSet, one P-256 key", &list(vec![(c1, &p.pk)]), &s, &ON_OFF_UNKNOWN_VALID);
    t.row("PasskeyListSet, two keys", &list(vec![(c1, &p.pk), (c2, &q.pk)]), &s, &[(Rules::On, X::Valid)]);
    // publicKeyType reads the shape only (65 bytes, F6): a key off the curve is a P-256 key to SetPasskeyList.
    let off_curve = [vec![0xF6], vec![0x5A; 64]].concat();
    let off = list(vec![(c1, &off_curve)]);
    t.row("PasskeyListSet, a 65-byte F6 key off the curve", &off, &s, &[(Rules::On, X::Valid)]);
    t.row("PasskeyListSet, no passkeys", &list(vec![]), &s, &malformed);
    t.row("PasskeyListSet, a PasskeyID twice", &list(vec![(c1, &p.pk), (c1, &q.pk)]), &s, &malformed);
    t.row("PasskeyListSet, a key twice", &list(vec![(c1, &p.pk), (c2, &p.pk)]), &s, &malformed);
    t.row("PasskeyListSet, a secp256k1 key", &list(vec![(c1, &b.pk)]), &s, &malformed);

    done();
    for l in &t.lines {
        println!("{l}");
    }
    let (n, rows) = (t.wrong.len(), t.rows);
    assert!(t.wrong.is_empty(), "{n} of {rows} verdicts differ from xrpld 5f17c29's:\n{}", t.wrong.join("\n"));
    println!("P-256 and passkey signatures in every place: {} verdicts as xrpld 5f17c29's", t.rows);
}
