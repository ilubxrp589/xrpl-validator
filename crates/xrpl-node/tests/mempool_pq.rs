//! Feature `pq`: the mempool's multi-signature, role-signature and batch-signature checks with every post-quantum key
//! type (ML-DSA-44, Falcon-512, UOV by its `F1` account reference resolved in the state), the `PQKeySet` fee and
//! preflight under both profiles, and the gates, as XRPLF `xrplf/alphanet-uov-falcon` @8b755aec22 ("AUF") and
//! `xrplf/quantum` @683bd971f0 decide them.
//!
//! The transactions are made here with real keys and signatures; the signing data is built with the engine's codec
//! (and, for the two types it cannot encode, field by field), apart from the byte reader the mempool uses.
//!   cargo test -p xrpl-node --features pq --test mempool_pq -- --nocapture
#![cfg(feature = "pq")]

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use ml_dsa::{ExpandedSigningKey, MlDsa44, B32};
use serde_json::{json, Value};
use sha2::{Digest, Sha512};
use xrpl_core::codec::{encode_for_signing, encode_transaction_json};
use xrpl_core::crypto::signing::{public_key_to_account_id, sha512_half};
use xrpl_core::crypto::secp256k1;
use xrpl_node::mempool::context;
use xrpl_node::mempool::{validate_transaction_with_state, ValidationResult};
use xrpl_node::pq::{self, Profile};

static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    pq::force_profile(Some(Profile::AlphaNet));
    pq::force_quantum(Some(true));
    pq::force_quantum_uov(Some(true));
    pq::force_quantum_falcon(Some(true));
    pq::force_on_chain_manifests(Some(true));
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

// ---- keys -------------------------------------------------------------------------------------------------------

/// A signer of any type the mempool verifies, as a transaction names it (its SigningPubKey) and as its account.
enum Key {
    Secp(Vec<u8>, Vec<u8>),
    Ml(Box<ExpandedSigningKey<MlDsa44>>, Vec<u8>),
    Falcon(xrpl_falcon::Keypair, Vec<u8>),
    /// A UOV key: its secret and key form; it signs by its F1 reference.
    Uov(Box<xrpl_uov::SecretKey>, Vec<u8>),
}

fn secp(seed: u8) -> Key {
    let (sk, pk) = secp256k1::derive_keypair(&[seed; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    Key::Secp(sk, pk)
}

fn ml(seed: u8) -> Key {
    let mut xi = B32::default();
    xi.copy_from_slice(&[seed; 32]);
    let sk = ExpandedSigningKey::<MlDsa44>::from_seed(&xi);
    let pk = sk.verifying_key().encode().to_vec();
    Key::Ml(Box::new(sk), pk)
}

fn falcon(seed: u8) -> Key {
    let pair = xrpl_falcon::keypair_from_xrpl_seed(&[seed; 16]).unwrap();
    let pk = pair.1.to_vec();
    Key::Falcon(pair, pk)
}

fn uov(seed: u8) -> Key {
    let (pk, secret) = xrpl_uov::keypair(&[seed; 32]);
    Key::Uov(Box::new(secret), xrpl_uov::key_form(&pk).unwrap())
}

impl Key {
    /// What a SigningPubKey holds: the key, or for UOV the 21-byte `F1 ‖ key id`.
    fn spk(&self) -> Vec<u8> {
        match self {
            Key::Secp(_, pk) | Key::Ml(_, pk) | Key::Falcon(_, pk) => pk.clone(),
            Key::Uov(_, form) => [&[0xF1][..], &pq::uov_key_id(form)].concat(),
        }
    }
    /// The account this key signs for: the account ID of the key (of the key form for UOV).
    fn id(&self) -> [u8; 20] {
        match self {
            Key::Secp(_, pk) | Key::Ml(_, pk) | Key::Falcon(_, pk) => public_key_to_account_id(pk),
            Key::Uov(_, form) => pq::uov_key_id(form),
        }
    }
    fn addr(&self) -> String {
        xrpl_core::address::encode_account_id(&self.id())
    }
    fn sign(&self, msg: &[u8]) -> Vec<u8> {
        let h = Sha512::digest([b"mempool test ".as_slice(), msg].concat());
        match self {
            Key::Secp(sk, _) => secp256k1::sign(sk, &sha512_half(msg)).unwrap(),
            Key::Ml(sk, _) => sk.sign_deterministic(msg, &[]).unwrap().encode().to_vec(),
            Key::Falcon(pair, _) => {
                xrpl_falcon::sign(&*pair.0, msg, &h[..40].try_into().unwrap(), &h[16..64].try_into().unwrap()).unwrap().to_vec()
            }
            Key::Uov(sk, _) => sk.sign_with_salt(msg, &h[..16].try_into().unwrap()).unwrap(),
        }
    }
    fn algo(&self) -> &'static str {
        match self {
            Key::Secp(..) => "secp256k1",
            Key::Ml(..) => "ML-DSA-44",
            Key::Falcon(..) => "Falcon-512",
            Key::Uov(..) => "UOV (F1)",
        }
    }
}

fn h(b: &[u8]) -> String {
    hex::encode_upper(b)
}

/// The fields a signature covers (the codec leaves out the non-signing ones), without the prefix: the callers add `STX\0`
/// or `SMT\0`. The 0.9 codec's `encode_for_signing` returns `STX\0` and the fields (0.1's `encode_transaction_json(…,
/// true)` returned the fields alone).
fn signing(tx: &Value) -> Vec<u8> {
    let data = encode_for_signing(tx).expect("encodes for signing");
    assert_eq!(&data[..4], b"STX\0");
    data[4..].to_vec()
}

fn blob(tx: &Value) -> Vec<u8> {
    encode_transaction_json(tx).expect("encodes")
}

fn single(mut tx: Value, k: &Key) -> Value {
    tx["SigningPubKey"] = json!(h(&k.spk()));
    tx.as_object_mut().unwrap().remove("TxnSignature");
    tx["TxnSignature"] = json!(h(&k.sign(&[&b"STX\0"[..], &signing(&tx)].concat())));
    tx
}

fn signers(start: &[u8], keys: &[&Key]) -> Value {
    let mut entries: Vec<([u8; 20], Value)> = keys
        .iter()
        .map(|k| {
            let sig = k.sign(&[start, &k.id()].concat());
            (k.id(), json!({"Signer": {"Account": k.addr(), "SigningPubKey": h(&k.spk()), "TxnSignature": h(&sig)}}))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    json!(entries.into_iter().map(|(_, e)| e).collect::<Vec<_>>())
}

fn multi(mut tx: Value, keys: &[&Key]) -> Value {
    tx["SigningPubKey"] = json!("");
    tx.as_object_mut().unwrap().remove("TxnSignature");
    let start = [&b"SMT\0"[..], &signing(&tx)].concat();
    tx["Signers"] = signers(&start, keys);
    tx
}

fn dest() -> String {
    xrpl_core::address::encode_account_id(&[0x99; 20])
}

fn payment(from: &Key, fee: u64) -> Value {
    json!({"TransactionType": "Payment", "Account": from.addr(), "Destination": dest(), "Amount": "1000000",
           "Fee": fee.to_string(), "Sequence": 5, "Flags": 0})
}

// ---- state ------------------------------------------------------------------------------------------------------

type State = HashMap<[u8; 32], Vec<u8>>;

fn keylet(space: u8, id: &[u8]) -> [u8; 32] {
    sha512_half(&[&[0x00, space][..], id].concat())
}

fn amount(drops: u64) -> [u8; 8] {
    (0x4000_0000_0000_0000u64 | drops).to_be_bytes()
}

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

/// A UOV key's PQPublicKey entry on AlphaNet's numbers (0x0214, space '8'), as `tests/pq_uov.rs` builds it.
fn publish(s: &mut State, k: &Key) {
    let Key::Uov(_, form) = k else { panic!("a UOV key") };
    let data = &form[2..];
    let mut e = vec![0x11, 0x02, 0x14, 0x22, 0, 0, 0, 0, 0x25, 0, 0, 0, 1, 0x34, 0, 0, 0, 0, 0, 0, 0, 0, 0x55];
    e.extend_from_slice(&[0; 32]);
    e.extend_from_slice(&[0x70, 0xF5]);
    e.extend(vl(data.len()));
    e.extend_from_slice(data);
    e.extend_from_slice(&[0x82, 0x14]);
    e.extend_from_slice(&k.id());
    e.extend_from_slice(&[0x00, 0x10, 0xF7, 0x01]);
    s.insert(keylet(0x38, &k.id()), e);
}

fn judge(tx: &Value, s: &State) -> ValidationResult {
    validate_transaction_with_state(&blob(tx), &|k: &[u8; 32]| s.get(k).cloned()).0
}

fn judge_bytes(tx: &[u8], s: &State) -> ValidationResult {
    validate_transaction_with_state(tx, &|k: &[u8; 32]| s.get(k).cloned()).0
}

#[track_caller]
fn invalid(r: ValidationResult, starts: &str) {
    assert!(matches!(&r, ValidationResult::Invalid(m) if m.starts_with(starts)), "want Invalid({starts}…), got {r:?}");
}

#[track_caller]
fn held(r: ValidationResult, starts: &str) {
    assert!(matches!(&r, ValidationResult::Held(m) if m.starts_with(starts)), "want Held({starts}…), got {r:?}");
}

fn flip(v: &mut Value, at: usize) {
    let mut b = hex::decode(v.as_str().unwrap()).unwrap();
    b[at] ^= 1;
    *v = json!(h(&b));
}

// ---- multi-signatures, batch signers and counterparties of every post-quantum type ------------------------------

#[test]
fn multi_signers_of_every_post_quantum_type() {
    let _g = serial();
    let (a, m, f, u) = (secp(1), ml(2), falcon(3), uov(4));
    let mut state = ledger(&[a.id()]);
    publish(&mut state, &u);
    let tx = multi(payment(&a, 40), &[&m, &f, &u]);
    assert_eq!(judge(&tx, &state), ValidationResult::Valid, "ML-DSA-44, Falcon-512 and UOV F1 signers");
    for k in [&m, &f, &u] {
        let mut t = tx.clone();
        let at = t["Signers"].as_array().unwrap().iter().position(|s| s["Signer"]["Account"] == k.addr()).unwrap();
        flip(&mut t["Signers"][at]["Signer"]["TxnSignature"], 20);
        invalid(judge(&t, &state), &format!("Invalid signature on account {}.", k.addr()));
    }
    // The UOV signer's key not published: not verified, held (terNO_PQ_KEY); another key at its keylet: refused.
    let unpublished = ledger(&[a.id()]);
    held(judge(&tx, &unpublished), "terNO_PQ_KEY");
    let mut wrong = ledger(&[a.id()]);
    let other = uov(5);
    publish(&mut wrong, &other);
    let moved = wrong.remove(&keylet(0x38, &other.id())).unwrap();
    wrong.insert(keylet(0x38, &u.id()), moved);
    invalid(judge(&tx, &wrong), &format!("PQ key reference does not match key. Account {}.", u.addr()));
    // The fee: base × (1 + 3) = 40.
    held(judge(&multi(payment(&a, 39), &[&m, &f, &u]), &state), "telINSUF_FEE_P");
    // The gates still refuse first: a Falcon signer before QuantumFalcon, a UOV signer before QuantumUOV.
    pq::force_quantum_falcon(Some(false));
    invalid(judge(&tx, &state), pq::BEFORE_QUANTUM_FALCON);
    pq::force_quantum_falcon(Some(true));
    pq::force_quantum_uov(Some(false));
    invalid(judge(&tx, &state), pq::BEFORE_QUANTUM_UOV);
    done();
    println!("multi-signers ML-DSA-44, Falcon-512, UOV F1: Valid; each forged signature names its signer; an unpublished UOV key held, another key at its keylet refused; the fee counts them; the gates first");
}

const TF_ALL_OR_NOTHING: u32 = 0x0001_0000;

fn inner(from: &Key, seq: u32) -> Value {
    json!({"RawTransaction": {"TransactionType": "Payment", "Account": from.addr(), "Destination": dest(),
           "Amount": "1000000", "Fee": "0", "Sequence": seq, "Flags": 0x4000_0000u32, "SigningPubKey": ""}})
}

#[test]
fn batch_signers_of_every_post_quantum_type() {
    let _g = serial();
    let (a, m, f, u, m2, f2) = (secp(1), ml(2), falcon(3), uov(4), ml(6), falcon(7));
    let mut state = ledger(&[a.id()]);
    publish(&mut state, &u);
    let inners = vec![inner(&a, 6), inner(&m, 1), inner(&f, 1), inner(&u, 1)];
    let mut data = b"BCH\0".to_vec();
    data.extend_from_slice(&a.id());
    data.extend_from_slice(&5u32.to_be_bytes());
    data.extend_from_slice(&TF_ALL_OR_NOTHING.to_be_bytes());
    data.extend_from_slice(&(inners.len() as u32).to_be_bytes());
    for i in &inners {
        data.extend_from_slice(&sha512_half(&[&b"TXN\0"[..], &blob(&i["RawTransaction"])].concat()));
    }
    // M and F sign for themselves; U's batch signer is multi-signed by M2 and F2.
    let one = |k: &Key| {
        let sig = k.sign(&[&data[..], &k.id()].concat());
        (k.id(), json!({"BatchSigner": {"Account": k.addr(), "SigningPubKey": h(&k.spk()), "TxnSignature": h(&sig)}}))
    };
    let start = [&data[..], &u.id()].concat();
    let mut entries = vec![one(&m), one(&f), (u.id(), json!({"BatchSigner": {"Account": u.addr(), "SigningPubKey": "", "Signers": signers(&start, &[&m2, &f2])}}))];
    entries.sort_by(|x, y| x.0.cmp(&y.0));
    // Fee: 10 + 10 + 4 × 10 + 4 batch signatures × 10 = 100.
    let tx = json!({"TransactionType": "Batch", "Account": a.addr(), "Sequence": 5, "Flags": TF_ALL_OR_NOTHING,
                    "Fee": "100", "RawTransactions": inners,
                    "BatchSigners": entries.into_iter().map(|(_, e)| e).collect::<Vec<_>>()});
    let tx = single(tx, &a);
    assert_eq!(judge(&tx, &state), ValidationResult::Valid, "batch signers ML-DSA-44, Falcon-512, and a UOV account multi-signed");
    for i in 0..3 {
        let mut t = tx.clone();
        let bs = &mut t["BatchSigners"][i]["BatchSigner"];
        if bs["SigningPubKey"] == "" {
            flip(&mut bs["Signers"][0]["Signer"]["TxnSignature"], 30);
            invalid(judge(&t, &state), "Invalid signature on account");
        } else {
            flip(&mut bs["TxnSignature"], 30);
            invalid(judge(&t, &state), "Invalid signature.");
        }
    }
    // A UOV key signing its own batch signer by its F1 reference (three batch signatures now: 90 drops), the key
    // published or not.
    let mut t = tx.clone();
    let list = t["BatchSigners"].as_array_mut().unwrap();
    let at = list.iter().position(|e| e["BatchSigner"]["Account"] == u.addr()).unwrap();
    list[at] = one(&u).1;
    let with_fee = |fee: &str| {
        let mut x = t.clone();
        x["Fee"] = json!(fee);
        single(x, &a)
    };
    assert_eq!(judge(&with_fee("90"), &state), ValidationResult::Valid, "U signs its own batch signer by reference");
    held(judge(&with_fee("90"), &ledger(&[a.id()])), "terNO_PQ_KEY");
    held(judge(&with_fee("89"), &state), "telINSUF_FEE_P");
    done();
    println!("batch signers ML-DSA-44, Falcon-512, UOV F1 (single and multi-signed): Valid; forged refused; an unpublished UOV key held; the fee counts every batch signature");
}

#[test]
fn counterparty_signatures_of_every_post_quantum_type() {
    let _g = serial();
    let (a, m, f, u) = (secp(1), ml(2), falcon(3), uov(4));
    let mut state = ledger(&[a.id()]);
    publish(&mut state, &u);
    let loan = |cp: &[&Key], prefix: &[u8; 4], fee: u64| {
        let mut tx = json!({"TransactionType": "LoanSet", "Account": a.addr(), "Sequence": 5, "Fee": fee.to_string(),
                            "Flags": 0, "LoanBrokerID": h(&[7u8; 32]), "Counterparty": cp[0].addr(),
                            "SigningPubKey": h(&a.spk())});
        let data = [&prefix[..], &signing(&tx)].concat();
        tx["CounterpartySignature"] = if cp.len() == 1 {
            json!({"SigningPubKey": h(&cp[0].spk()), "TxnSignature": h(&cp[0].sign(&data))})
        } else {
            json!({"SigningPubKey": "", "Signers": signers(&data, cp)})
        };
        single(tx, &a)
    };
    for era in ["fixCleanup3_4_0 on", "fixCleanup3_4_0 off"] {
        let new = era.ends_with("on");
        context::force_amendments(Some(
            if new { vec!["LendingProtocol", "fixCleanup3_4_0"] } else { vec!["LendingProtocol"] }.iter().map(|n| context::amendment_id(n)).collect(),
        ));
        let (s1, s2) = if new { (b"CPT\0", b"CPM\0") } else { (b"STX\0", b"SMT\0") };
        let (o1, o2) = if new { (b"STX\0", b"SMT\0") } else { (b"CPT\0", b"CPM\0") };
        for k in [&m, &f, &u] {
            assert_eq!(judge(&loan(&[k], s1, 20), &state), ValidationResult::Valid, "{era}: {}", k.algo());
            invalid(judge(&loan(&[k], o1, 20), &state), "Counterparty: Invalid signature.");
        }
        assert_eq!(judge(&loan(&[&m, &f, &u], s2, 40), &state), ValidationResult::Valid, "{era}: three counterparty signers");
        invalid(judge(&loan(&[&m, &f, &u], o2, 40), &state), "Counterparty: Invalid signature on account");
        held(judge(&loan(&[&m, &f, &u], s2, 39), &state), "telINSUF_FEE_P");
    }
    held(judge(&loan(&[&u], b"STX\0", 20), &ledger(&[a.id()])), "terNO_PQ_KEY");
    done();
    println!("counterparty signatures ML-DSA-44, Falcon-512, UOV F1, single and multi: each era's prefix verifies, the other's does not; the fee counts them; an unpublished UOV key held");
}

// ---- PQKeySet: the fee and preflight under both profiles --------------------------------------------------------

/// A field's header (`STObject` field ID): type and field codes, each in the low nibble or a byte of its own.
fn header(t: u8, f: u8) -> Vec<u8> {
    match (t < 16, f < 16) {
        (true, true) => vec![(t << 4) | f],
        (false, true) => vec![f, t],
        (true, false) => vec![t << 4, f],
        (false, false) => vec![0, t, f],
    }
}

/// A transaction from fields (type, field, value with any VL prefix), serialized in canonical order.
fn assemble(mut fields: Vec<(u8, u8, Vec<u8>)>) -> Vec<u8> {
    fields.sort_by_key(|x| (x.0, x.1));
    fields.into_iter().flat_map(|(t, f, v)| [header(t, f), v].concat()).collect()
}

fn vl_field(b: &[u8]) -> Vec<u8> {
    [vl(b.len()), b.to_vec()].concat()
}

/// A PQKeySet of the current profile: `account` publishes `form` (or names `key_id` to delete), signed by `signer`
/// (its SigningPubKey `spk`), with an optional PQKeySignature by `form`'s key.
fn pq_key_set(account: &[u8; 20], fee: u64, form: Option<&[u8]>, key_id: Option<[u8; 20]>, signer: &Key, pks: Option<&Key>) -> Vec<u8> {
    let n = pq::numbers();
    let mut fields = vec![
        (1, 2, n.pq_key_set.to_be_bytes().to_vec()),
        (2, 2, vec![0, 0, 0, 0]),
        (2, 4, 5u32.to_be_bytes().to_vec()),
        (6, 8, amount(fee).to_vec()),
        (7, 3, vl_field(&signer.spk())),
        (8, 1, vl_field(account)),
    ];
    if let Some(form) = form {
        fields.push((n.pq_public_key.0, n.pq_public_key.1, vl_field(form)));
    }
    if let Some(id) = key_id {
        fields.push((n.pq_key_id.0, n.pq_key_id.1, id.to_vec()));
    }
    let signed = assemble(fields.clone());
    if let Some(k) = pks {
        let s = k.sign(&[&b"SMT\0"[..], &signed, &account[..]].concat());
        fields.push((n.pq_key_signature.0, n.pq_key_signature.1, vl_field(&s)));
    }
    let sig = signer.sign(&[&b"STX\0"[..], &signed].concat());
    fields.push((7, 4, vl_field(&sig)));
    assemble(fields)
}

#[test]
fn pq_key_set_fee_and_preflight_under_both_profiles() {
    let _g = serial();
    // AlphaNet: a UOV key form (46,593 bytes) costs 10 + 1 drop per byte = 46,603 (AUF PQKeySet.cpp:50-60).
    let (u, u2, s) = (uov(4), uov(5), secp(1));
    let Key::Uov(_, form) = &u else { unreachable!() };
    let state = ledger(&[u.id(), s.id()]);
    let a = pq_key_set(&u.id(), 46_603, Some(&form[..]), None, &u, None);
    assert_eq!(judge_bytes(&a, &state), ValidationResult::Valid, "proof (a) at 46,603 drops");
    held(judge_bytes(&pq_key_set(&u.id(), 46_602, Some(&form[..]), None, &u, None), &state), "telINSUF_FEE_P");
    let b = pq_key_set(&s.id(), 46_603, Some(&form[..]), None, &s, Some(&u));
    assert_eq!(judge_bytes(&b, &state), ValidationResult::Valid, "proof (b): secp256k1 sender, PQKeySignature");
    // Preflight (AUF PQKeySet.cpp:62-110): a key and a key id together; signed by another key without PQKeySignature.
    invalid(judge_bytes(&pq_key_set(&u.id(), 46_603, Some(&form[..]), Some([1; 20]), &u, None), &state), "temMALFORMED");
    let mut with_u2 = state.clone();
    publish(&mut with_u2, &u2);
    invalid(judge_bytes(&pq_key_set(&u.id(), 46_603, Some(&form[..]), None, &u2, None), &with_u2), "temMALFORMED");
    // The delete form (a key id, no key): the base fee.
    assert_eq!(judge_bytes(&pq_key_set(&s.id(), 10, None, Some(u.id()), &s, None), &state), ValidationResult::Valid);
    // Before QuantumUOV: the secp256k1-signed proof (b) is temDISABLED (PQKeySet.cpp:43-47), as xrpld said in the drill.
    pq::force_quantum_uov(Some(false));
    invalid(judge_bytes(&b, &state), "temDISABLED");
    pq::force_quantum_uov(Some(true));

    // xrplf/quantum: an ML-DSA-44 key form (1,314 bytes) costs base + base × bytes / 10 = 10 + 1,314 = 1,324.
    pq::force_profile(Some(Profile::Quantum));
    let m = ml(9);
    let Key::Ml(_, raw) = &m else { unreachable!() };
    let qform = [&[0xF0, 0x02][..], raw].concat();
    let id = pq::key_id(raw);
    // Proof (a) signs by its own reference F1 ‖ key id, verified with the key it carries.
    let by_reference = |fee: u64| {
        let n = pq::numbers();
        let mut fields = vec![
            (1, 2, n.pq_key_set.to_be_bytes().to_vec()),
            (2, 2, vec![0, 0, 0, 0]),
            (2, 4, 5u32.to_be_bytes().to_vec()),
            (6, 8, amount(fee).to_vec()),
            (7, 3, vl_field(&[&[0xF1][..], &id].concat())),
            (8, 1, vl_field(&id)),
            (n.pq_public_key.0, n.pq_public_key.1, vl_field(&qform)),
        ];
        let sig = m.sign(&[&b"STX\0"[..], &assemble(fields.clone())].concat());
        fields.push((7, 4, vl_field(&sig)));
        assemble(fields)
    };
    let qstate = ledger(&[id]);
    assert_eq!(judge_bytes(&by_reference(1_324), &qstate), ValidationResult::Valid, "quantum: proof (a) at 1,324 drops");
    held(judge_bytes(&by_reference(1_323), &qstate), "telINSUF_FEE_P");
    pq::force_quantum(Some(false));
    invalid(judge_bytes(&by_reference(1_324), &qstate), "ML-DSA-44 (dilithium) key before Quantum");
    done();
    println!("PQKeySet: AlphaNet 46,603 drops for a UOV key, xrplf/quantum 1,324 for an ML-DSA-44 key, one drop under held; a key with a key id, or the wrong signer, temMALFORMED; the delete at the base fee; before QuantumUOV temDISABLED");
}

// ---- a PQKeySet inside a Batch, under both profiles (the AlphaNet soak's finding 4, 2026-12-09) -----------------

/// A Batch (all or nothing) from `outer`'s account at sequence 5, holding a PQKeySet that publishes `form` with a
/// PQKeySignature by `pks` (flipped when `forge`; left out when None) and a SetRegularKey, both from the same account,
/// as the five AlphaNet transactions had them; signed by `outer`. Built field by field (the codec cannot encode a
/// PQKeySet).
fn batch_with_pq_key_set(outer: &Key, fee: u64, form: &[u8], pks: Option<&Key>, forge: bool, sig_len: Option<usize>) -> Vec<u8> {
    batch_with_pq_key_set_signed(outer, fee, form, pks, forge, sig_len, false)
}

/// [`batch_with_pq_key_set`], with the outer signature forged (a flipped byte) when `forge_outer`.
fn batch_with_pq_key_set_signed(
    outer: &Key,
    fee: u64,
    form: &[u8],
    pks: Option<&Key>,
    forge: bool,
    sig_len: Option<usize>,
    forge_outer: bool,
) -> Vec<u8> {
    let n = pq::numbers();
    let account = outer.id();
    let inner_flags = 0x4000_0000u32.to_be_bytes().to_vec();
    let mut set = vec![
        (1, 2, n.pq_key_set.to_be_bytes().to_vec()),
        (2, 2, inner_flags.clone()),
        (2, 4, 6u32.to_be_bytes().to_vec()),
        (6, 8, amount(0).to_vec()),
        (7, 3, vec![0]),
        (8, 1, vl_field(&account)),
        (n.pq_public_key.0, n.pq_public_key.1, vl_field(form)),
    ];
    if let Some(k) = pks {
        let mut s = k.sign(&[&b"SMT\0"[..], &assemble(set.clone()), &account[..]].concat());
        if forge {
            s[40] ^= 1;
        }
        if let Some(len) = sig_len {
            s.resize(len, 0);
        }
        set.push((n.pq_key_signature.0, n.pq_key_signature.1, vl_field(&s)));
    }
    let regular_key = vec![
        (1, 2, 5u16.to_be_bytes().to_vec()),
        (2, 2, inner_flags),
        (2, 4, 7u32.to_be_bytes().to_vec()),
        (6, 8, amount(0).to_vec()),
        (7, 3, vec![0]),
        (8, 1, vl_field(&account)),
        (8, 8, vl_field(&[0x77; 20])),
    ];
    let member = |f: Vec<(u8, u8, Vec<u8>)>| [vec![0xE0, 34], assemble(f), vec![0xE1]].concat();
    let raw = [vec![0xF0, 30], member(set), member(regular_key), vec![0xF1]].concat();
    let mut fields = vec![
        (1, 2, 71u16.to_be_bytes().to_vec()),
        (2, 2, TF_ALL_OR_NOTHING.to_be_bytes().to_vec()),
        (2, 4, 5u32.to_be_bytes().to_vec()),
        (6, 8, amount(fee).to_vec()),
        (7, 3, vl_field(&outer.spk())),
        (8, 1, vl_field(&account)),
    ];
    // RawTransactions (15,30), written whole (header, members, end marker), sorts after every other field here.
    let signed = [assemble(fields.clone()), raw.clone()].concat();
    let mut sig = outer.sign(&[&b"STX\0"[..], &signed].concat());
    if forge_outer {
        sig[10] ^= 1;
    }
    fields.push((7, 4, vl_field(&sig)));
    [assemble(fields), raw].concat()
}

/// xrpld lets a Batch hold a PQKeySet (only SetManifest is refused as an inner transaction, AUF `Batch.cpp:320-336`) and
/// runs its whole preflight there (`Batch.cpp:375-391`): `PQKeySet::preflight` (a key form of the profile's algorithm, a
/// PQKeySignature of its length, or else the key's own reference as the signer, which an inner transaction cannot be),
/// then `preflightSigValidated`, which verifies the PQKeySignature (AUF `PQKeySet.cpp:112-128`; `xrplf/quantum`
/// `PQKeySet.cpp:114-131`, for an inner one only). Any failure: the Batch is `temINVALID_INNER_BATCH`. The fee counts
/// the inner PQKeySet's surcharge. Until 2026-12-09 the engine called every such Batch forged: its codec skipped the
/// inner PQKeySet's fields and the outer signature was checked over the transaction without them.
#[test]
fn a_pq_key_set_inside_a_batch_under_both_profiles() {
    let _g = serial();
    // AlphaNet: a UOV key form; the Batch's floor 10 + 10 + (10 + 46,593) + 10 = 46,633 drops, the five live ones' fee.
    let (s, u) = (secp(1), uov(4));
    let Key::Uov(_, form) = &u else { unreachable!() };
    let state = ledger(&[s.id()]);
    let good = batch_with_pq_key_set(&s, 46_633, form, Some(&u), false, None);
    assert_eq!(judge_bytes(&good, &state), ValidationResult::Valid, "AlphaNet: a UOV PQKeySet inside a Batch");
    held(judge_bytes(&batch_with_pq_key_set(&s, 46_632, form, Some(&u), false, None), &state), "telINSUF_FEE_P");
    invalid(judge_bytes(&batch_with_pq_key_set(&s, 46_633, form, Some(&u), true, None), &state), "temINVALID_INNER_BATCH");
    invalid(judge_bytes(&batch_with_pq_key_set(&s, 46_633, form, None, false, None), &state), "temINVALID_INNER_BATCH");
    invalid(judge_bytes(&batch_with_pq_key_set(&s, 46_633, form, Some(&u), false, Some(134)), &state), "temINVALID_INNER_BATCH");
    // Signed by another UOV key than the one published: the PQKeySignature does not verify.
    invalid(judge_bytes(&batch_with_pq_key_set(&s, 46_633, form, Some(&uov(5)), false, None), &state), "temINVALID_INNER_BATCH");
    // The outer signature over the bytes: a flipped byte of it is the forgery it always was.
    let forged = batch_with_pq_key_set_signed(&s, 46_633, form, Some(&u), false, None, true);
    invalid(judge_bytes(&forged, &state), "signature verification failed");
    // Before QuantumUOV the inner PQKeySet's own preflight refuses (temDISABLED), so the Batch is temINVALID_INNER_BATCH.
    pq::force_quantum_uov(Some(false));
    invalid(judge_bytes(&good, &state), "temINVALID_INNER_BATCH");
    pq::force_quantum_uov(Some(true));

    // xrplf/quantum: an ML-DSA-44 key form and a 2,420-byte PQKeySignature; the floor 10 + 10 + (10 + 1,314) + 10.
    pq::force_profile(Some(Profile::Quantum));
    let m = ml(9);
    let Key::Ml(_, raw) = &m else { unreachable!() };
    let qform = [&[0xF0, 0x02][..], raw].concat();
    let good = batch_with_pq_key_set(&s, 1_354, &qform, Some(&m), false, None);
    assert_eq!(judge_bytes(&good, &state), ValidationResult::Valid, "quantum: an ML-DSA-44 PQKeySet inside a Batch");
    held(judge_bytes(&batch_with_pq_key_set(&s, 1_353, &qform, Some(&m), false, None), &state), "telINSUF_FEE_P");
    invalid(judge_bytes(&batch_with_pq_key_set(&s, 1_354, &qform, Some(&m), true, None), &state), "temINVALID_INNER_BATCH");
    invalid(judge_bytes(&batch_with_pq_key_set(&s, 1_354, &qform, None, false, None), &state), "temINVALID_INNER_BATCH");
    invalid(judge_bytes(&batch_with_pq_key_set(&s, 1_354, &qform, Some(&ml(10)), false, None), &state), "temINVALID_INNER_BATCH");
    // A UOV key form is not the quantum profile's algorithm (PQKeySet::preflight: temMALFORMED inside).
    invalid(judge_bytes(&batch_with_pq_key_set(&s, 46_633, form, Some(&u), false, None), &state), "temINVALID_INNER_BATCH");
    done();
    println!("a PQKeySet inside a Batch: AlphaNet (UOV) and quantum (ML-DSA-44) Valid at the floor; one drop under held; a forged, missing, short or other key's PQKeySignature temINVALID_INNER_BATCH; the outer signature forged refused; before QuantumUOV temINVALID_INNER_BATCH; a UOV key under the quantum profile temINVALID_INNER_BATCH");
}

// ---- RPC submit: a post-quantum signature that does not verify, answered as xrpld answers it --------------------

fn rpc_state() -> xrpl_node::rpc::handlers::AppState {
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;
    xrpl_node::rpc::handlers::AppState {
        mempool: Arc::new(xrpl_node::mempool::TransactionQueue::new(100)),
        start_time: std::time::Instant::now(),
        peer_count: Arc::new(AtomicUsize::new(0)),
        latest_ledger: Arc::new(parking_lot::RwLock::new(None)),
    }
}

fn submit(rpc: &xrpl_node::rpc::handlers::AppState, blob: &[u8]) -> Value {
    xrpl_node::rpc::handlers::handle_rpc("submit", &json!([{"tx_blob": h(blob)}]), rpc)
}

/// xrpld's `submit` result for a transaction it refuses before applying it (`Submit.cpp`, the same in rippled 3.5.0,
/// AUF and `xrplf/quantum`): `error` `invalidTransaction`, the exception, `error_message` null, the request echoed,
/// `status` "error", no `error_code` (`tests/mempool_codec.rs` has the classic keys).
fn xrpld_refusal(exception: &str, blob: &[u8]) -> Value {
    json!({"error": "invalidTransaction", "error_exception": exception, "error_message": null,
           "request": {"command": "submit", "tx_blob": h(blob)}, "status": "error"})
}

/// An ML-DSA-44 key's PQPublicKey entry on the develop numbers (0x0092, space 'k': `xrplf/quantum`), as
/// `tests/pq_verify.rs` builds it: LedgerEntryType, Flags, PreviousTxnLgrSeq, OwnerNode, PreviousTxnID,
/// PQPublicKeyData (VL 51), Owner, PQPublicKeyType (UInt8 23) = 2.
fn publish_ml(s: &mut State, k: &Key) {
    let Key::Ml(_, pk) = k else { panic!("an ML-DSA-44 key") };
    let mut e = vec![0x11, 0x00, 0x92, 0x22, 0, 0, 0, 0, 0x25, 0, 0, 0, 1, 0x34, 0, 0, 0, 0, 0, 0, 0, 0, 0x55];
    e.extend_from_slice(&[0; 32]);
    e.extend_from_slice(&[0x70, 0x33]);
    e.extend(vl(pk.len()));
    e.extend_from_slice(pk);
    e.extend_from_slice(&[0x82, 0x14]);
    e.extend_from_slice(&k.id());
    e.extend_from_slice(&[0x00, 0x10, 0x17, 0x02]);
    s.insert(keylet(0x6B, &k.id()), e);
}

/// Production's 7c1319a (`codec/halcyon-0.9`), for the post-quantum key types, under both profiles: a transaction whose
/// own signature does not verify is answered by RPC `submit` as xrpld answers it (`checkValidity` → `STTx::checkSign`:
/// "fails local checks: Invalid signature."), whatever signs it: an ML-DSA-44 key, a Falcon-512 key, or an account
/// reference (`F1`) resolved in the state, UOV on AlphaNet's rules (`verifyAnyKey`, AUF `STTx.cpp:487-541`) and ML-DSA-44
/// under `xrplf/quantum` (`STTx.cpp:452-488` there). The genuine transaction is applied to the mempool. Under
/// `xrplf/quantum` a UOV reference names no key of its numbering (its keylet is in space 'k', AlphaNet's UOV entry in
/// '8'): not checked, held `terNO_PQ_KEY` (code −80 there), forged or not, as that xrpld holds it.
#[test]
fn submit_answers_a_bad_post_quantum_signature_as_xrpld() {
    let _g = serial();
    let want = |b: &[u8]| xrpld_refusal("fails local checks: Invalid signature.", b);
    let (m, f, u, r) = (ml(41), falcon(42), uov(43), ml(44));
    let mut checked = Vec::new();
    for profile in [Profile::AlphaNet, Profile::Quantum] {
        pq::force_profile(Some(profile));
        let rpc = rpc_state();
        let mut state = ledger(&[m.id(), f.id(), u.id(), r.id()]);
        publish(&mut state, &u);
        publish_ml(&mut state, &r);
        let reader = state.clone();
        context::set_state_reader(Some(Box::new(move |k: &[u8; 32]| reader.get(k).cloned())));
        // The ML-DSA-44 key `r` signing by its F1 reference (a reference is the Quantum profile's; on AlphaNet's rules
        // an F1 reference is UOV's, and `r`'s is checked as UOV's reference would be: no UOV entry, held).
        let by_reference = |k: &Key| {
            let mut tx = payment(k, 12);
            tx["SigningPubKey"] = json!(h(&[&[0xF1][..], &k.id()].concat()));
            tx.as_object_mut().unwrap().remove("TxnSignature");
            tx["TxnSignature"] = json!(h(&k.sign(&[&b"STX\0"[..], &signing(&tx)].concat())));
            tx
        };
        let cases: Vec<(&str, Value)> = match profile {
            Profile::AlphaNet => vec![
                ("ML-DSA-44", single(payment(&m, 12), &m)),
                ("Falcon-512", single(payment(&f, 12), &f)),
                ("UOV F1 reference", single(payment(&u, 12), &u)),
            ],
            _ => vec![
                ("ML-DSA-44", single(payment(&m, 12), &m)),
                ("Falcon-512", single(payment(&f, 12), &f)),
                ("ML-DSA-44 F1 reference", by_reference(&r)),
            ],
        };
        for (what, tx) in cases {
            let genuine = blob(&tx);
            let r1 = submit(&rpc, &genuine);
            assert_eq!(r1["engine_result"], json!("tesSUCCESS"), "{profile:?} {what}: {r1}");
            let mut t = tx.clone();
            let len = hex::decode(t["TxnSignature"].as_str().unwrap()).unwrap().len();
            flip(&mut t["TxnSignature"], len / 2);
            let forged = blob(&t);
            assert_eq!(judge_bytes(&forged, &state), ValidationResult::Invalid(xrpl_node::mempool::BAD_SIGNATURE.into()), "{profile:?} {what}");
            assert_eq!(submit(&rpc, &forged), want(&forged), "{profile:?} {what}");
            // The same answer again: no verdict cache (xrpld's HashRouter would say "Transaction has bad signature.").
            assert_eq!(submit(&rpc, &forged), want(&forged), "{profile:?} {what}");
            checked.push(format!("{profile:?} {what}"));
        }
        if profile == Profile::Quantum {
            // A UOV reference under xrplf/quantum's numbering: no key there; held, not called forged.
            let tx = single(payment(&u, 12), &u);
            let mut forged = tx.clone();
            flip(&mut forged["TxnSignature"], 60);
            for b in [blob(&tx), blob(&forged)] {
                let a = submit(&rpc, &b);
                assert_eq!((&a["engine_result"], &a["engine_result_code"], &a["applied"]), (&json!("terNO_PQ_KEY"), &json!(-80), &json!(false)), "{a}");
            }
        }
        // An unknown field, the same shape (the profile's numbering: VL 99 is no field in either).
        let mut odd = blob(&single(payment(&m, 12), &m));
        odd.extend_from_slice(&[0x70, 0x63, 0x01, 0xAB]);
        assert_eq!(submit(&rpc, &odd), xrpld_refusal("Unknown field (type 7, field 99)", &odd), "{profile:?}");
    }
    context::set_state_reader(None);
    done();
    println!("RPC submit, a flipped signature answered as xrpld: {checked:?}; a UOV reference under xrplf/quantum held terNO_PQ_KEY");
}

// ---- every key type in the fields xrpld holds to `enabledPublicKeyType` ------------------------------------------

/// xrpld 5f17c29 holds three transaction fields to `enabledPublicKeyType(key, rules)` (`PublicKey.cpp:320-336`): a
/// `PaymentChannelCreate`'s `PublicKey` (`temMALFORMED`, `PaymentChannelCreate.cpp:96-97`), a `PaymentChannelClaim`'s
/// `PublicKey` when it carries a `Signature` (`temMALFORMED`, `PaymentChannelClaim.cpp:102-103`, then the signature:
/// `temBAD_SIGNATURE`) and a non-empty `AccountSet` `MessageKey` (`telBAD_PUBLIC_KEY`, `AccountSet.cpp:143-150`). The
/// function takes secp256k1 and Ed25519 always; ML-DSA-44 under Quantum; Falcon-512 under QuantumFalcon; ML-DSA-65,
/// SLH-DSA and SHRINCS under their own amendments; P-256 under Passkey; never a UOV reference or key form, never
/// anything else. `xrplf/quantum` @683bd971f0 (the quantum profile) takes only its table's rows: secp256k1, Ed25519,
/// ML-DSA-44 under Quantum (`key_algorithms.macro:35-68`, `PublicKey.cpp:201-207`). The keys here are of the right
/// shape only (these checks read no more); every mismatch is collected, then reported together.
#[test]
fn channel_and_message_keys_of_every_key_type() {
    let _g = serial();
    let a = secp(1);
    let s = ledger(&[a.id(), [0x99; 20]]);
    let shaped = |len: usize, first: u8| {
        let mut k = vec![0x5A; len];
        k[0] = first;
        k
    };
    let ed = shaped(33, 0xED);
    let ml44 = shaped(1312, 0x31);
    let fal = shaped(897, 0x09);
    let uov_account_ref = shaped(21, 0xF1);
    let uov_validator_ref = shaped(33, 0xF2);
    let mut uov_form = shaped(46_593, 0xF0);
    uov_form[1] = 0x01;
    let ml65 = shaped(1952, 0x32);
    let slh = shaped(33, 0xF5);
    let shr = shaped(49, 0xF7);
    let p256 = shaped(65, 0xF6);
    let not_a_key = shaped(33, 0x05);
    let keys: Vec<(&str, Vec<u8>)> = vec![
        ("secp256k1", a.spk()),
        ("Ed25519", ed),
        ("ML-DSA-44", ml44),
        ("Falcon-512", fal),
        ("UOV account reference", uov_account_ref),
        ("UOV validator reference", uov_validator_ref),
        ("UOV key form", uov_form),
        ("ML-DSA-65", ml65),
        ("SLH-DSA", slh),
        ("SHRINCS", shr),
        ("P-256", p256),
        ("not a key (33 bytes, 0x05)", not_a_key),
    ];
    let create = |k: &[u8]| {
        json!({"TransactionType": "PaymentChannelCreate", "Account": a.addr(), "Destination": dest(),
               "Amount": "1000000", "SettleDelay": 86400, "PublicKey": h(k), "Fee": "10", "Sequence": 5, "Flags": 0})
    };
    let claim = |k: &[u8]| {
        json!({"TransactionType": "PaymentChannelClaim", "Account": a.addr(), "Channel": "AB".repeat(32),
               "Balance": "1000", "Amount": "1000", "PublicKey": h(k), "Signature": "CD".repeat(64), "Fee": "10",
               "Sequence": 5, "Flags": 0})
    };
    let message = |k: &[u8]| {
        json!({"TransactionType": "AccountSet", "Account": a.addr(), "MessageKey": h(k), "Fee": "10", "Sequence": 5,
               "Flags": 0})
    };
    let passkey = |on: bool| {
        let id = xrpl_node::amendment_guard::amendment_id("Passkey");
        let mut b = [0u8; 32];
        hex::decode_to_slice(&id, &mut b).unwrap();
        context::force_amendments(Some(if on { vec![b] } else { vec![] }));
    };
    let switches = |all: bool| {
        let gates: [fn(Option<bool>); 5] = [
            pq::force_quantum,
            pq::force_quantum_falcon,
            pq::force_quantum_mldsa65,
            pq::force_quantum_sphincs,
            pq::force_quantum_shrincs,
        ];
        for f in gates {
            f(Some(all));
        }
        pq::force_quantum_uov(Some(true));
        passkey(all);
    };
    // What xrpld answers for a key of each type, the three fields at once: enabled or not.
    let mut wrong: Vec<String> = Vec::new();
    let mut check = |rules: &str, name: &str, k: &[u8], enabled: bool| {
        let got = [create(k), claim(k), message(k)].map(|tx| judge(&single(tx, &a), &s));
        let p256_held = name == "P-256" && enabled;
        let refused_as =
            |r: &ValidationResult, code: &str| matches!(r, ValidationResult::Invalid(m) if m.starts_with(code));
        let ok = [
            if enabled { got[0] == ValidationResult::Valid } else { refused_as(&got[0], "temMALFORMED") },
            if p256_held {
                // The engine verifies no P-256 signature: held, never relayed (not xrpld's answer; mapping §10.4).
                matches!(&got[1], ValidationResult::Held(m) if m.contains("P-256"))
            } else if enabled {
                refused_as(&got[1], "temBAD_SIGNATURE")
            } else {
                refused_as(&got[1], "temMALFORMED")
            },
            if enabled {
                got[2] == ValidationResult::Valid
            } else {
                matches!(&got[2], ValidationResult::Held(m) if m.starts_with("telBAD_PUBLIC_KEY"))
            },
        ];
        for (i, field) in ["channel create", "channel claim", "MessageKey"].iter().enumerate() {
            if !ok[i] {
                let want = if enabled { "taken" } else { "refused" };
                wrong.push(format!("{rules}: {name} in a {field}: want {want}, got {:?}", got[i]));
            }
        }
    };

    // AlphaNet's profile (xrpld 5f17c29): every gate on, then each gate off alone (the others on: independent).
    let gate: [(&str, fn(Option<bool>)); 5] = [
        ("ML-DSA-44", pq::force_quantum),
        ("Falcon-512", pq::force_quantum_falcon),
        ("ML-DSA-65", pq::force_quantum_mldsa65),
        ("SLH-DSA", pq::force_quantum_sphincs),
        ("SHRINCS", pq::force_quantum_shrincs),
    ];
    let never = |n: &str| n.starts_with("UOV") || n.starts_with("not a key");
    switches(true);
    for (n, k) in &keys {
        check("AlphaNet, all on", n, k, !never(n));
    }
    for (g, f) in gate {
        switches(true);
        f(Some(false));
        for (n, k) in &keys {
            check(&format!("AlphaNet, {g}'s amendment off"), n, k, !never(n) && *n != g);
        }
    }
    switches(true);
    passkey(false);
    for (n, k) in &keys {
        check("AlphaNet, Passkey off", n, k, !never(n) && *n != "P-256");
    }
    switches(false);
    for (n, k) in &keys {
        check("AlphaNet, all off", n, k, matches!(*n, "secp256k1" | "Ed25519"));
    }
    let empty = judge(&single(message(&[]), &a), &s);

    // xrplf/quantum's profile: its table's rows only, whatever the other switches say.
    pq::force_profile(Some(Profile::Quantum));
    switches(true);
    for (n, k) in &keys {
        check("quantum profile, all on", n, k, matches!(*n, "secp256k1" | "Ed25519" | "ML-DSA-44"));
    }
    pq::force_quantum(Some(false));
    for (n, k) in &keys {
        check("quantum profile, Quantum off", n, k, matches!(*n, "secp256k1" | "Ed25519"));
    }

    if empty != ValidationResult::Valid {
        wrong.push(format!("AlphaNet, all off: an empty MessageKey (it clears the key): want Valid, got {empty:?}"));
    }
    for f in [pq::force_quantum_mldsa65, pq::force_quantum_sphincs, pq::force_quantum_shrincs] {
        f(None);
    }
    done();
    let n = 3 * keys.len() * 10;
    assert!(wrong.is_empty(), "{} of {n} answers differ from xrpld's rule:\n{}", wrong.len(), wrong.join("\n"));
    println!("every key type, three fields, ten rule sets: {n} answers as xrpld's enabledPublicKeyType");
}
