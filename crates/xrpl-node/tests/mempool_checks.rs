//! The mempool's checks beyond the transaction's own signature, with classic keys (secp256k1, Ed25519), in every
//! build: multi-signatures, role signatures (`CounterpartySignature`), batch signers and the inner rules of a `Batch`,
//! the preflight subset (amendments, `NetworkID`, flags, fields, a channel claim's signature), the local checks, the
//! preclaim subset (the account, a used sequence, the fee floor at the base load, the balance) and the fee cap, each as
//! xrpld decides it (rippled 3.5.0; the same rules in `xrplf/alphanet-uov-falcon` @8b755aec22, which the citations in
//! `src/mempool/*.rs` name).
//!
//! The transactions are made here: real keys, real signatures, the signing data built with the engine's codec
//! (`Definitions::encode_for_signing`), apart from the byte reader the mempool uses.
//!   cargo test -p xrpl-node --test mempool_checks -- --nocapture

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use serde_json::{json, Value};
use xrpl_core::codec::encode_transaction_json;
use xrpl_core::crypto::signing::{public_key_to_account_id, sha512_half};
use xrpl_core::crypto::{ed25519, secp256k1};
use xrpl_node::mempool::context;
use xrpl_node::mempool::{validate_transaction_with_state, ValidationResult};

/// The mempool's switches are process-wide: one test at a time, each from the defaults.
static SERIAL: Mutex<()> = Mutex::new(());
fn serial() -> MutexGuard<'static, ()> {
    let g = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    context::force_amendments(None);
    context::set_network_id(0);
    context::set_max_fee_drops(None);
    g
}

// ---- keys and transactions --------------------------------------------------------------------------------------

struct K {
    sk: Vec<u8>,
    pk: Vec<u8>,
    ed: bool,
}

fn secp(seed: u8) -> K {
    let (sk, pk) = secp256k1::derive_keypair(&[seed; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    K { sk, pk, ed: false }
}

fn ed(seed: u8) -> K {
    let (sk, pk) = ed25519::derive_keypair(&[seed; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
    K { sk, pk, ed: true }
}

impl K {
    fn id(&self) -> [u8; 20] {
        public_key_to_account_id(&self.pk)
    }
    fn addr(&self) -> String {
        xrpl_core::address::encode_account_id(&self.id())
    }
    fn hex(&self) -> String {
        hex::encode_upper(&self.pk)
    }
    /// As xrpld signs: secp256k1 over SHA-512Half of the data, Ed25519 over the data.
    fn sign(&self, data: &[u8]) -> Vec<u8> {
        if self.ed {
            ed25519::sign(&self.sk, data).unwrap()
        } else {
            secp256k1::sign(&self.sk, &sha512_half(data)).unwrap()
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
    let data = numbering_of(tx).encode_for_signing(tx).expect("encodes for signing");
    assert_eq!(&data[..4], b"STX\0");
    data[4..].to_vec()
}

fn blob(tx: &Value) -> Vec<u8> {
    numbering_of(tx).encode(tx).expect("encodes")
}

/// The numbering a transaction is written with: AlphaNet's for one of AlphaNet's network (NetworkID 24100, which the
/// SDK's codec refuses to write with any other numbering; its classic fields have the same codes in every numbering),
/// else the codec's default (the develop definitions).
fn numbering_of(tx: &Value) -> xrpl_core::codec::definitions::Definitions {
    if tx["NetworkID"] == json!(24_100) {
        xrpl_node::numbering::alphanet().clone()
    } else {
        xrpl_core::codec::definitions::Definitions::develop().clone()
    }
}

/// A destination that is no account here.
fn dest() -> String {
    secp(99).addr()
}

fn payment(from: &K, seq: u32, fee: u64) -> Value {
    json!({"TransactionType": "Payment", "Account": from.addr(), "Destination": dest(), "Amount": "1000000",
           "Fee": fee.to_string(), "Sequence": seq, "Flags": 0})
}

/// Single-signed by `k`: `STX\0` ‖ the signed fields.
fn single(mut tx: Value, k: &K) -> Value {
    tx["SigningPubKey"] = json!(k.hex());
    tx.as_object_mut().unwrap().remove("TxnSignature");
    let sig = k.sign(&[&b"STX\0"[..], &signing(&tx)].concat());
    tx["TxnSignature"] = json!(h(&sig));
    tx
}

/// A Signers array over `start` (the data before each signer's account), sorted by account.
fn signers(start: &[u8], keys: &[&K]) -> Value {
    let mut entries: Vec<([u8; 20], Value)> = keys
        .iter()
        .map(|k| {
            let sig = k.sign(&[start, &k.id()].concat());
            (k.id(), json!({"Signer": {"Account": k.addr(), "SigningPubKey": k.hex(), "TxnSignature": h(&sig)}}))
        })
        .collect();
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    json!(entries.into_iter().map(|(_, e)| e).collect::<Vec<_>>())
}

/// Multi-signed by `keys`: each signs `SMT\0` ‖ the signed fields ‖ its account.
fn multi(mut tx: Value, keys: &[&K]) -> Value {
    tx["SigningPubKey"] = json!("");
    tx.as_object_mut().unwrap().remove("TxnSignature");
    tx.as_object_mut().unwrap().remove("Signers");
    let start = [&b"SMT\0"[..], &signing(&tx)].concat();
    tx["Signers"] = signers(&start, keys);
    tx
}

// ---- the ledger state ---------------------------------------------------------------------------------------------

type State = HashMap<[u8; 32], Vec<u8>>;

fn keylet(space: u8, id: &[u8]) -> [u8; 32] {
    sha512_half(&[&[0x00, space][..], id].concat())
}

fn amount(drops: u64) -> [u8; 8] {
    (0x4000_0000_0000_0000u64 | drops).to_be_bytes()
}

/// FeeSettings with XRPFees: base 10 drops, reserve 1 XRP, increment 0.2 XRP.
fn fee_settings() -> Vec<u8> {
    let mut e = vec![0x11, 0x00, 0x73, 0x22, 0, 0, 0, 0];
    for (f, d) in [(0x16, 10), (0x17, 1_000_000), (0x18, 200_000)] {
        e.extend_from_slice(&[0x60, f]);
        e.extend_from_slice(&amount(d));
    }
    e
}

/// AccountRoot: LedgerEntryType, Flags, Sequence, OwnerCount, Balance, Account.
fn account_root(id: &[u8; 20], seq: u32, balance: u64, flags: u32) -> Vec<u8> {
    let mut e = vec![0x11, 0x00, 0x61, 0x22];
    e.extend_from_slice(&flags.to_be_bytes());
    e.push(0x24);
    e.extend_from_slice(&seq.to_be_bytes());
    e.extend_from_slice(&[0x20, 0x13, 0, 0, 0, 0, 0x62]);
    e.extend_from_slice(&amount(balance));
    e.extend_from_slice(&[0x81, 0x14]);
    e.extend_from_slice(id);
    e
}

/// A ledger with the fee settings and these accounts at sequence 5 with 1,000 XRP.
fn ledger(accounts: &[&K]) -> State {
    let mut s = State::new();
    s.insert(keylet(0x65, &[]), fee_settings());
    for k in accounts {
        s.insert(keylet(0x61, &k.id()), account_root(&k.id(), 5, 1_000_000_000, 0));
    }
    s
}

fn judge(tx: &Value, state: &State) -> ValidationResult {
    validate_transaction_with_state(&blob(tx), &|k: &[u8; 32]| state.get(k).cloned()).0
}

#[track_caller]
fn invalid(r: ValidationResult, starts: &str) {
    assert!(matches!(&r, ValidationResult::Invalid(m) if m.starts_with(starts)), "want Invalid({starts}…), got {r:?}");
}

#[track_caller]
fn held(r: ValidationResult, starts: &str) {
    assert!(matches!(&r, ValidationResult::Held(m) if m.starts_with(starts)), "want Held({starts}…), got {r:?}");
}

fn amendments(names: &[&str]) {
    context::force_amendments(Some(names.iter().map(|n| context::amendment_id(n)).collect()));
}

/// Flip one byte of a hex string field of a JSON object.
fn flip(v: &mut Value, at: usize) {
    let s = v.as_str().unwrap();
    let mut b = hex::decode(s).unwrap();
    b[at] ^= 1;
    *v = json!(h(&b));
}

// ---- multi-signatures ---------------------------------------------------------------------------------------------

/// `multiSignHelper` (STTx.cpp:689-770): every signer verified over `SMT\0` ‖ fields ‖ its account, 1 to 32 signers,
/// sorted, unique, not the account itself; and `Empty SigningPubKey.` / `Cannot both single- and multi-sign.`.
#[test]
fn multi_signatures_are_verified() {
    let _g = serial();
    let (a, s1, s2) = (secp(1), secp(2), ed(3));
    let state = ledger(&[&a]);
    let tx = multi(payment(&a, 5, 30), &[&s1, &s2]);
    assert_eq!(judge(&tx, &state), ValidationResult::Valid, "two signers, secp256k1 and Ed25519");
    assert_eq!(judge(&tx, &State::new()), ValidationResult::Valid, "no ledger: the signatures alone");
    // A flipped byte in either signer's signature names that signer.
    for (i, who) in [(0, 0), (1, 1)] {
        let mut t = tx.clone();
        let target = &mut t["Signers"][i]["Signer"];
        let account = target["Account"].as_str().unwrap().to_string();
        flip(&mut target["TxnSignature"], 10 + who);
        invalid(judge(&t, &state), &format!("Invalid signature on account {account}."));
    }
    // A signature moved to the other signer's slot (each covers its own account).
    let mut t = tx.clone();
    let other = t["Signers"][1]["Signer"]["TxnSignature"].clone();
    t["Signers"][0]["Signer"]["TxnSignature"] = other;
    invalid(judge(&t, &state), "Invalid signature on account");
    let mut t = tx.clone();
    t["Signers"].as_array_mut().unwrap().reverse();
    invalid(judge(&t, &state), "Unsorted Signers array.");
    let mut t = tx.clone();
    let first = t["Signers"][0].clone();
    t["Signers"][1] = first;
    invalid(judge(&t, &state), "Duplicate Signers not allowed.");
    invalid(judge(&multi(payment(&a, 5, 30), &[&a, &s1]), &state), "Invalid multisigner.");
    let mut t = payment(&a, 5, 30);
    t["SigningPubKey"] = json!("");
    invalid(judge(&t, &state), "Empty SigningPubKey.");
    let mut t = single(payment(&a, 5, 30), &a);
    t["Signers"] = tx["Signers"].clone();
    invalid(judge(&t, &state), "Cannot both single- and multi-sign.");
    let many: Vec<K> = (10..43).map(secp).collect();
    let mut t = payment(&a, 5, 340);
    t["SigningPubKey"] = json!("");
    let mut entries: Vec<_> = many.iter().map(|k| (k.id(), json!({"Signer": {"Account": k.addr(), "SigningPubKey": k.hex(), "TxnSignature": "00"}}))).collect();
    entries.sort_by(|x, y| x.0.cmp(&y.0));
    t["Signers"] = json!(entries.into_iter().map(|(_, e)| e).collect::<Vec<_>>());
    invalid(judge(&t, &state), "Invalid Signers array size.");
    println!("multi-signatures: secp256k1 and Ed25519 signers verified; a flipped or moved signature names its signer; unsorted, duplicate, self, empty, both ways and 33 signers refused in xrpld's words");
}

// ---- Batch ----------------------------------------------------------------------------------------------------

const TF_ALL_OR_NOTHING: u32 = 0x0001_0000;
const TF_INNER: u32 = 0x4000_0000;

fn inner(from: &K, seq: u32) -> Value {
    json!({"RawTransaction": {"TransactionType": "Payment", "Account": from.addr(), "Destination": dest(),
           "Amount": "1000000", "Fee": "0", "Sequence": seq, "Flags": TF_INNER, "SigningPubKey": ""}})
}

/// SHA-512Half(`TXN\0` ‖ the inner transaction).
fn inner_id(i: &Value) -> [u8; 32] {
    sha512_half(&[&b"TXN\0"[..], &blob(&i["RawTransaction"])].concat())
}

/// A Batch from `outer`, signed by it, with a BatchSigner per `(account, multi-signers)` (none: the account signs).
fn batch(outer: &K, seq: u32, flags: u32, fee: u64, inners: Vec<Value>, batch_signers: &[(&K, Vec<&K>)]) -> Value {
    let mut tx = json!({"TransactionType": "Batch", "Account": outer.addr(), "Sequence": seq, "Flags": flags,
                        "Fee": fee.to_string(), "RawTransactions": inners.clone()});
    // BCH\0 ‖ outer account ‖ outer sequence ‖ flags ‖ count ‖ inner IDs (Batch.h:14-28).
    let mut data = b"BCH\0".to_vec();
    data.extend_from_slice(&outer.id());
    data.extend_from_slice(&seq.to_be_bytes());
    data.extend_from_slice(&flags.to_be_bytes());
    data.extend_from_slice(&(inners.len() as u32).to_be_bytes());
    for i in &inners {
        data.extend_from_slice(&inner_id(i));
    }
    if !batch_signers.is_empty() {
        let mut entries: Vec<([u8; 20], Value)> = batch_signers
            .iter()
            .map(|(acct, keys)| {
                let start = [&data[..], &acct.id()].concat();
                let obj = if keys.is_empty() {
                    json!({"Account": acct.addr(), "SigningPubKey": acct.hex(), "TxnSignature": h(&acct.sign(&start))})
                } else {
                    json!({"Account": acct.addr(), "SigningPubKey": "", "Signers": signers(&start, keys)})
                };
                (acct.id(), json!({"BatchSigner": obj}))
            })
            .collect();
        entries.sort_by(|x, y| x.0.cmp(&y.0));
        tx["BatchSigners"] = json!(entries.into_iter().map(|(_, e)| e).collect::<Vec<_>>());
    }
    single(tx, outer)
}

/// `checkBatchSign` (STTx.cpp:332-386) and `Batch::preflight` / `preflightSigValidated` (Batch.cpp:225-537).
#[test]
fn batch_signers_and_the_inner_rules() {
    let _g = serial();
    let (a, b, c, d) = (secp(1), ed(2), secp(3), ed(4));
    let state = ledger(&[&a]);
    let two = || vec![inner(&a, 6), inner(&b, 3)];
    // Fee: a base fee for the batch, its own, one per inner transaction, one per batch signature: 10 + 10 + 20 + 10.
    let ok = batch(&a, 5, TF_ALL_OR_NOTHING, 50, two(), &[(&b, vec![])]);
    assert_eq!(judge(&ok, &state), ValidationResult::Valid);
    held(judge(&batch(&a, 5, TF_ALL_OR_NOTHING, 49, two(), &[(&b, vec![])]), &state), "telINSUF_FEE_P");
    // B's BatchSigner multi-signed by C and D: two signatures, 60 drops.
    let ms = batch(&a, 5, TF_ALL_OR_NOTHING, 60, two(), &[(&b, vec![&c, &d])]);
    assert_eq!(judge(&ms, &state), ValidationResult::Valid);
    held(judge(&batch(&a, 5, TF_ALL_OR_NOTHING, 59, two(), &[(&b, vec![&c, &d])]), &state), "telINSUF_FEE_P");
    // Forged: B's own signature; D's inside B's multi-signature.
    let mut t = ok.clone();
    flip(&mut t["BatchSigners"][0]["BatchSigner"]["TxnSignature"], 5);
    invalid(judge(&t, &state), "Invalid signature.");
    let mut t = ms.clone();
    let signers_of_b = t["BatchSigners"][0]["BatchSigner"]["Signers"].as_array_mut().unwrap();
    let at = signers_of_b.iter().position(|s| s["Signer"]["Account"] == d.addr()).unwrap();
    flip(&mut signers_of_b[at]["Signer"]["TxnSignature"], 5);
    invalid(judge(&t, &state), &format!("Invalid signature on account {}.", d.addr()));
    // The signers must be exactly the inner accounts other than the outer one.
    invalid(judge(&batch(&a, 5, TF_ALL_OR_NOTHING, 50, two(), &[]), &state), "temBAD_SIGNER");
    invalid(judge(&batch(&a, 5, TF_ALL_OR_NOTHING, 60, two(), &[(&b, vec![]), (&c, vec![])]), &state), "temBAD_SIGNER");
    invalid(judge(&batch(&a, 5, TF_ALL_OR_NOTHING, 60, two(), &[(&b, vec![]), (&a, vec![])]), &state), "temBAD_SIGNER");
    // The inner rules.
    let mut fee = inner(&b, 3);
    fee["RawTransaction"]["Fee"] = json!("1");
    invalid(judge(&batch(&a, 5, TF_ALL_OR_NOTHING, 51, vec![inner(&a, 6), fee], &[(&b, vec![])]), &state), "temBAD_FEE");
    let mut key = inner(&b, 3);
    key["RawTransaction"]["SigningPubKey"] = json!(b.hex());
    invalid(judge(&batch(&a, 5, TF_ALL_OR_NOTHING, 50, vec![inner(&a, 6), key], &[(&b, vec![])]), &state), "temBAD_REGKEY");
    let mut no_flag = inner(&b, 3);
    no_flag["RawTransaction"]["Flags"] = json!(0);
    invalid(judge(&batch(&a, 5, TF_ALL_OR_NOTHING, 50, vec![inner(&a, 6), no_flag], &[(&b, vec![])]), &state), "temINVALID_FLAG");
    invalid(
        judge(&batch(&a, 5, TF_ALL_OR_NOTHING | 0x0002_0000, 50, two(), &[(&b, vec![])]), &state),
        "temINVALID_FLAG",
    );
    invalid(judge(&batch(&a, 5, TF_ALL_OR_NOTHING, 30, vec![inner(&a, 6)], &[]), &state), "temARRAY_EMPTY");
    invalid(judge(&batch(&a, 5, TF_ALL_OR_NOTHING, 40, vec![inner(&a, 6), inner(&a, 6)], &[]), &state), "temREDUNDANT");
    let nine: Vec<Value> = (0..9).map(|i| inner(&a, 6 + i)).collect();
    invalid(judge(&batch(&a, 5, TF_ALL_OR_NOTHING, 200, nine, &[]), &state), "Batch has too many inner transactions.");
    let mut nested = inner(&b, 3);
    nested["RawTransaction"]["TransactionType"] = json!("Batch");
    invalid(judge(&batch(&a, 5, TF_ALL_OR_NOTHING, 50, vec![inner(&a, 6), nested], &[(&b, vec![])]), &state), "Batch inner transaction cannot be a Batch.");
    let mut both = inner(&b, 3);
    both["RawTransaction"]["TicketSequence"] = json!(9);
    invalid(judge(&batch(&a, 5, TF_ALL_OR_NOTHING, 50, vec![inner(&a, 6), both], &[(&b, vec![])]), &state), "temSEQ_AND_TICKET");
    // An inner transaction alone: never valid (apply.cpp:127-135), whatever the amendments.
    let alone = inner(&a, 6)["RawTransaction"].clone();
    invalid(
        validate_transaction_with_state(&blob(&alone), &|k: &[u8; 32]| state.get(k).cloned()).0,
        "Batch inner transactions are never considered validly signed.",
    );
    // The amendment: BatchV1_1 off → temDISABLED; on, or the rules unknown, it passes.
    amendments(&["fixBatchV1_2"]);
    invalid(judge(&ok, &state), "temDISABLED");
    amendments(&["BatchV1_1", "fixBatchV1_2"]);
    assert_eq!(judge(&ok, &state), ValidationResult::Valid);
    context::force_amendments(None);
    // BatchSigners or RawTransactions outside a Batch: xrpld cannot build it.
    let mut t = payment(&a, 5, 20);
    t["BatchSigners"] = ok["BatchSigners"].clone();
    invalid(judge(&single(t, &a), &state), "invalidTransaction: RawTransactions and BatchSigners belong to a Batch");
    println!("Batch: secp256k1 and Ed25519 batch signers, single and multi-signed, verified; the fee floor; missing, extra and outer signers, inner fee, key, flag, count, duplicates, nesting and sequence rules, an inner alone, BatchV1_1 off: refused as xrpld refuses them");
}

// ---- role signatures ------------------------------------------------------------------------------------------

/// A LoanSet by `a` with `cp` as the counterparty, its `CounterpartySignature` made with `prefix` (single) or
/// `multi_prefix` by `cp_signers`, then signed by `a`.
fn loan_set(a: &K, cp: &K, fee: u64, prefix: &[u8; 4], cp_signers: &[&K]) -> Value {
    let mut tx = json!({"TransactionType": "LoanSet", "Account": a.addr(), "Sequence": 5, "Fee": fee.to_string(),
                        "Flags": 0, "LoanBrokerID": h(&[7u8; 32]), "Counterparty": cp.addr(),
                        "SigningPubKey": a.hex()});
    let data = signing(&tx);
    tx["CounterpartySignature"] = if cp_signers.is_empty() {
        json!({"SigningPubKey": cp.hex(), "TxnSignature": h(&cp.sign(&[&prefix[..], &data].concat()))})
    } else {
        json!({"SigningPubKey": "", "Signers": signers(&[&prefix[..], &data].concat(), cp_signers)})
    };
    single(tx, a)
}

/// `signingPrefix` (Sign.cpp:53-73): a counterparty signs `CPT\0`/`CPM\0` once fixCleanup3_4_0 is on, else the
/// transaction's own `STX\0`/`SMT\0`; the rules unknown, either is taken.
#[test]
fn role_signatures_take_their_eras_prefix() {
    let _g = serial();
    let (a, cp, c1, c2) = (secp(1), ed(2), secp(3), ed(4));
    let state = ledger(&[&a]);
    let new_single = loan_set(&a, &cp, 20, b"CPT\0", &[]);
    let old_single = loan_set(&a, &cp, 20, b"STX\0", &[]);
    let new_multi = loan_set(&a, &cp, 30, b"CPM\0", &[&c1, &c2]);
    let old_multi = loan_set(&a, &cp, 30, b"SMT\0", &[&c1, &c2]);
    amendments(&["LendingProtocol", "fixCleanup3_4_0"]);
    assert_eq!(judge(&new_single, &state), ValidationResult::Valid);
    assert_eq!(judge(&new_multi, &state), ValidationResult::Valid);
    invalid(judge(&old_single, &state), "Counterparty: Invalid signature.");
    invalid(judge(&old_multi, &state), "Counterparty: Invalid signature on account");
    amendments(&["LendingProtocol"]);
    assert_eq!(judge(&old_single, &state), ValidationResult::Valid);
    assert_eq!(judge(&old_multi, &state), ValidationResult::Valid);
    invalid(judge(&new_single, &state), "Counterparty: Invalid signature.");
    context::force_amendments(None);
    for t in [&new_single, &old_single, &new_multi, &old_multi] {
        assert_eq!(judge(t, &state), ValidationResult::Valid, "rules unknown: either era");
    }
    // The fee counts each counterparty signature (LoanSet.cpp:190-215): single 20, two signers 30.
    held(judge(&loan_set(&a, &cp, 19, b"CPT\0", &[]), &state), "telINSUF_FEE_P");
    held(judge(&loan_set(&a, &cp, 29, b"CPM\0", &[&c1, &c2]), &state), "telINSUF_FEE_P");
    // A forged counterparty signature; LendingProtocol off; a CounterpartySignature on a Payment.
    let mut t = new_single.clone();
    flip(&mut t["CounterpartySignature"]["TxnSignature"], 3);
    invalid(judge(&single(t, &a), &state), "Counterparty: Invalid signature.");
    amendments(&["fixCleanup3_4_0"]);
    invalid(judge(&new_single, &state), "temDISABLED");
    context::force_amendments(None);
    let mut t = payment(&a, 5, 20);
    t["CounterpartySignature"] = new_single["CounterpartySignature"].clone();
    invalid(judge(&single(t, &a), &state), "invalidTransaction: CounterpartySignature");
    println!("counterparty signatures: CPT/CPM after fixCleanup3_4_0, STX/SMT before, either with the rules unknown; single and multi-signed; their fee; forged, LendingProtocol off, on a Payment: refused");
}

// ---- the fee floor, the account, the sequence -------------------------------------------------------------------

/// `calculateBaseFee` and `checkFee` at the base load (Transactor.cpp:455-626): one drop under the floor is
/// `telINSUF_FEE_P` (held), the floor is enough.
#[test]
fn the_fee_floor_at_the_base_load() {
    let _g = serial();
    let (a, b) = (secp(1), ed(2));
    let state = ledger(&[&a]);
    for (label, under, at) in [
        ("Payment", single(payment(&a, 5, 9), &a), single(payment(&a, 5, 10), &a)),
        ("two signers", multi(payment(&a, 5, 29), &[&b, &secp(3)]), multi(payment(&a, 5, 30), &[&b, &secp(3)])),
    ] {
        held(judge(&under, &state), "telINSUF_FEE_P: Fee insufficient.");
        assert_eq!(judge(&at, &state), ValidationResult::Valid, "{label}");
    }
    // AccountDelete: one owner reserve (0.2 XRP), signers or not.
    let del = |fee: u64| single(json!({"TransactionType": "AccountDelete", "Account": a.addr(), "Destination": dest(),
                                       "Fee": fee.to_string(), "Sequence": 5, "Flags": 0}), &a);
    held(judge(&del(199_999), &state), "telINSUF_FEE_P");
    assert_eq!(judge(&del(200_000), &state), ValidationResult::Valid);
    // EscrowFinish with a 40-byte fulfillment: base + base × (32 + 40 / 16) = 350.
    let fin = |fee: u64| single(json!({"TransactionType": "EscrowFinish", "Account": a.addr(), "Owner": a.addr(),
                                       "OfferSequence": 1, "Fulfillment": h(&[0xA0; 40]), "Condition": h(&[0xA0; 39]),
                                       "Fee": fee.to_string(), "Sequence": 5, "Flags": 0}), &a);
    held(judge(&fin(349), &state), "telINSUF_FEE_P");
    assert_eq!(judge(&fin(350), &state), ValidationResult::Valid);
    // SetRegularKey signed by the master key: free while lsfPasswordSpent is clear.
    let srk = single(json!({"TransactionType": "SetRegularKey", "Account": a.addr(), "RegularKey": b.addr(), "Fee": "0",
                            "Sequence": 5, "Flags": 0}), &a);
    assert_eq!(judge(&srk, &state), ValidationResult::Valid);
    let mut spent = state.clone();
    spent.insert(keylet(0x61, &a.id()), account_root(&a.id(), 5, 1_000_000_000, 0x0001_0000));
    held(judge(&srk, &spent), "telINSUF_FEE_P");
    println!("fee floor: Payment 10, two signers 30, AccountDelete 0.2 XRP, EscrowFinish with a fulfillment 350, SetRegularKey free once; one drop under held");
}

/// `checkSeqProxy` (Transactor.cpp:704-786) and the balance in `checkFee`: the account must exist (held), a used
/// sequence is final, a later one is not checked (the open ledger may hold the ones before it), and the fee must be
/// payable (held). With no FeeSettings in the state (no ledger), none of it runs.
#[test]
fn the_account_its_sequence_and_its_balance() {
    let _g = serial();
    let (a, b) = (secp(1), ed(2));
    let state = ledger(&[&a]);
    held(judge(&single(payment(&b, 5, 10), &b), &state), "terNO_ACCOUNT: The source account does not exist.");
    invalid(judge(&single(payment(&a, 4, 10), &a), &state), "tefPAST_SEQ");
    assert_eq!(judge(&single(payment(&a, 9, 10), &a), &state), ValidationResult::Valid, "a later sequence: not checked");
    let mut t = payment(&a, 5, 10);
    t["TicketSequence"] = json!(3);
    invalid(judge(&single(t, &a), &state), "temSEQ_AND_TICKET");
    let mut poor = state.clone();
    poor.insert(keylet(0x61, &a.id()), account_root(&a.id(), 5, 15, 0));
    held(judge(&single(payment(&a, 5, 20), &a), &poor), "terINSUF_FEE_B");
    assert_eq!(judge(&single(payment(&a, 5, 15), &a), &poor), ValidationResult::Valid);
    for t in [single(payment(&b, 5, 10), &b), single(payment(&a, 4, 9), &a)] {
        assert_eq!(judge(&t, &State::new()), ValidationResult::Valid, "no ledger: no state checks");
    }
    println!("account: missing held (terNO_ACCOUNT), a used sequence tefPAST_SEQ, a later one not checked, Sequence and TicketSequence temSEQ_AND_TICKET, a fee above the balance held (terINSUF_FEE_B); no FeeSettings: skipped");
}

// ---- preflight ------------------------------------------------------------------------------------------------

/// `preflight0` and `preflight1` (Transactor.cpp:68-300) and the type gates (`invokePreflight`).
#[test]
fn preflight_network_flags_fields_and_amendments() {
    let _g = serial();
    let (a, b) = (secp(1), ed(2));
    let state = ledger(&[&a]);
    // NetworkID: none at or below 1024; present and equal above (local codes: held).
    let mut t = payment(&a, 5, 10);
    t["NetworkID"] = json!(24_199);
    held(judge(&single(t.clone(), &a), &state), "telNETWORK_ID_MAKES_TX_NON_CANONICAL");
    context::set_network_id(24_199);
    assert_eq!(judge(&single(t.clone(), &a), &state), ValidationResult::Valid);
    held(judge(&single(payment(&a, 5, 10), &a), &state), "telREQUIRES_NETWORK_ID");
    t["NetworkID"] = json!(24_100);
    held(judge(&single(t, &a), &state), "telWRONG_NETWORK");
    context::set_network_id(0);
    // Flags: a type without flags of its own takes the universal mask.
    let mut t = json!({"TransactionType": "AccountDelete", "Account": a.addr(), "Destination": dest(), "Fee": "200000",
                       "Sequence": 5, "Flags": 0x0001_0000});
    invalid(judge(&single(t.clone(), &a), &state), "temINVALID_FLAG");
    t["Flags"] = json!(0x8000_0000u32);
    assert_eq!(judge(&single(t, &a), &state), ValidationResult::Valid, "tfFullyCanonicalSig is universal");
    // A Ticket with AccountTxnID; a regular key that is the account; a Delegate that is the account.
    let mut t = payment(&a, 0, 10);
    t["TicketSequence"] = json!(3);
    t["AccountTxnID"] = json!(h(&[1; 32]));
    invalid(judge(&single(t, &a), &state), "temINVALID");
    let srk = json!({"TransactionType": "SetRegularKey", "Account": a.addr(), "RegularKey": a.addr(), "Fee": "10",
                     "Sequence": 5, "Flags": 0});
    invalid(judge(&single(srk, &a), &state), "temBAD_REGKEY");
    let mut t = payment(&a, 5, 10);
    t["Delegate"] = json!(a.addr());
    invalid(judge(&single(t, &a), &state), "temBAD_SIGNER");
    // A type whose amendment is off: temDISABLED; the rules unknown, not checked.
    let did = single(json!({"TransactionType": "DIDSet", "Account": a.addr(), "URI": "AB", "Fee": "10", "Sequence": 5,
                            "Flags": 0}), &a);
    amendments(&["BatchV1_1"]);
    invalid(judge(&did, &state), "temDISABLED: The transaction requires logic that is currently disabled.");
    amendments(&["DID"]);
    assert_eq!(judge(&did, &state), ValidationResult::Valid);
    context::force_amendments(None);
    assert_eq!(judge(&did, &state), ValidationResult::Valid);
    let _ = b;
    println!("preflight: NetworkID rules (three tel codes, held), the universal flag mask, Ticket with AccountTxnID, a regular key or delegate that is the account, a type's amendment off: as xrpld");
}

/// `PaymentChannelClaim::preflight` (PaymentChannelClaim.cpp:42-89): the claim signature over `CLM\0` ‖ channel ‖
/// drops is checked before any state is read.
#[test]
fn a_channel_claims_signature_is_checked() {
    let _g = serial();
    let (a, owner) = (secp(1), ed(2));
    let state = ledger(&[&a]);
    let channel = [0x5C; 32];
    let claim_sig = |amt: u64| owner.sign(&[&b"CLM\0"[..], &channel, &amt.to_be_bytes()].concat());
    let claim = |sig: Vec<u8>, balance: u64, amount: u64, flags: u32, key: Option<String>| {
        let mut t = json!({"TransactionType": "PaymentChannelClaim", "Account": a.addr(), "Channel": h(&channel),
                           "Balance": balance.to_string(), "Amount": amount.to_string(), "Signature": h(&sig),
                           "Fee": "10", "Sequence": 5, "Flags": flags});
        if let Some(k) = key {
            t["PublicKey"] = json!(k);
        }
        single(t, &a)
    };
    let pk = Some(owner.hex());
    assert_eq!(judge(&claim(claim_sig(2_000_000), 2_000_000, 2_000_000, 0, pk.clone()), &state), ValidationResult::Valid);
    let mut bad = claim_sig(2_000_000);
    bad[7] ^= 1;
    invalid(judge(&claim(bad, 2_000_000, 2_000_000, 0, pk.clone()), &state), "temBAD_SIGNATURE");
    invalid(judge(&claim(claim_sig(2_000_000), 2_000_000, 2_000_000, 0, None), &state), "temMALFORMED");
    invalid(judge(&claim(claim_sig(3_000_000), 3_000_000, 2_000_000, 0, pk.clone()), &state), "temBAD_AMOUNT");
    invalid(judge(&claim(claim_sig(2_000_000), 2_000_000, 2_000_000, 0x0003_0000, pk.clone()), &state), "temMALFORMED");
    invalid(judge(&claim(claim_sig(2_000_000), 2_000_000, 2_000_000, 0, Some(format!("04{}", "11".repeat(32)))), &state), "temMALFORMED");
    println!("channel claim: a good claim signature passes; flipped temBAD_SIGNATURE; no key, close with renew, an unknown key temMALFORMED; balance above the amount temBAD_AMOUNT");
}

/// `passesLocalChecks` (STTx.cpp:1092-1120).
#[test]
fn the_local_checks() {
    let _g = serial();
    let a = secp(1);
    let state = ledger(&[&a]);
    let with_memo = |memo: Value| {
        let mut t = payment(&a, 5, 10);
        t["Memos"] = json!([{"Memo": memo}]);
        single(t, &a)
    };
    assert_eq!(judge(&with_memo(json!({"MemoType": h(b"text/plain"), "MemoData": h(&[0xFF; 100])})), &state), ValidationResult::Valid);
    invalid(judge(&with_memo(json!({"MemoData": h(&[0; 1100])})), &state), "The memo exceeds the maximum allowed size.");
    invalid(judge(&with_memo(json!({"MemoType": h(b"text plain")})), &state), "The MemoType and MemoFormat fields may only contain characters");
    let pseudo = single(json!({"TransactionType": "EnableAmendment", "Account": a.addr(), "Amendment": h(&[1; 32]),
                               "LedgerSequence": 7, "Fee": "0", "Sequence": 5, "Flags": 0}), &a);
    invalid(judge(&pseudo, &state), "Cannot submit pseudo transactions.");
    println!("local checks: a 1,100-byte memo, a MemoType outside RFC 3986, a pseudo-transaction refused");
}

/// The fee cap: a local policy (10 XRP by default, `XRPL_MEMPOOL_MAX_FEE_DROPS`), not an xrpld rule.
#[test]
fn the_fee_cap_is_a_local_policy() {
    let _g = serial();
    let a = secp(1);
    let state = ledger(&[&a]);
    let t = single(payment(&a, 5, 10_000_001), &a);
    invalid(judge(&t, &state), "fee too high: 10000001 drops (local policy");
    assert_eq!(judge(&single(payment(&a, 5, 10_000_000), &a), &state), ValidationResult::Valid);
    context::set_max_fee_drops(Some(None));
    assert_eq!(judge(&t, &state), ValidationResult::Valid, "no cap: as xrpld");
    context::set_max_fee_drops(Some(Some(100)));
    invalid(judge(&single(payment(&a, 5, 101), &a), &state), "fee too high: 101 drops");
    context::set_max_fee_drops(None);
    assert_eq!(context::max_fee_drops(), Some(context::DEFAULT_MAX_FEE_DROPS));
    println!("fee cap: 10 XRP by default (a local policy), off as xrpld, or any other cap");
}

// ---- the transaction's own signature over its bytes, and a field the engine cannot read (2026-12-09) ---------------

/// A field's header (`STObject` field ID): type and field codes, each in the low nibble or a byte of its own.
fn header(t: u8, f: u8) -> Vec<u8> {
    match (t < 16, f < 16) {
        (true, true) => vec![(t << 4) | f],
        (false, true) => vec![f, t],
        (true, false) => vec![t << 4, f],
        (false, false) => vec![0, t, f],
    }
}

/// A transaction from fields (type, field, value with any length prefix), in canonical order, single-signed by `k`.
fn assembled(mut fields: Vec<(u8, u8, Vec<u8>)>, k: &K) -> Vec<u8> {
    let sorted = |f: &mut Vec<(u8, u8, Vec<u8>)>| {
        f.sort_by_key(|x| (x.0, x.1));
        f.iter().flat_map(|(t, n, v)| [header(*t, *n), v.clone()].concat()).collect::<Vec<u8>>()
    };
    fields.push((7, 3, [vec![33], k.pk.clone()].concat()));
    let sig = k.sign(&[&b"STX\0"[..], &sorted(&mut fields.clone())].concat());
    fields.push((7, 4, [vec![sig.len() as u8], sig].concat()));
    sorted(&mut fields)
}

/// The AlphaNet soak's findings 1 and 2, made here with classic keys in every build. Finding 1: an
/// `MPTokenIssuanceCreate` with a `MaximumAmount` (MPTokensV1, enabled on mainnet) is `Valid`: its signature is checked
/// over the transaction's own bytes. The old codec (0.1) read `MaximumAmount` base 10 and wrote every UInt64 as hex, so
/// checked over its re-encoding (as until d7286d7e) 1,000,000 failed to encode and 1,000,000,000,000,000 encoded as
/// another number: a genuine signature called forged. Since the switch to the SDK's 0.9 codec (2026-12-09) the codec
/// writes it back as signed too. Finding 2: a field the
/// engine cannot read, at the top or inside an object, is refused as xrpld refuses a field it does not know ("Unknown
/// field", `invalidTransaction`), before any signature, and no fields are reported (it is not a transaction the engine
/// read); until 2026-12-09 the codec skipped it and the genuine signature failed.
#[test]
fn the_signature_covers_the_bytes_and_an_unknown_field_is_refused() {
    let _g = serial();
    let a = secp(1);
    let state = ledger(&[&a]);
    let base = |extra: Vec<(u8, u8, Vec<u8>)>, tt: u16| {
        let mut f = vec![
            (1, 2, tt.to_be_bytes().to_vec()),
            (2, 2, vec![0, 0, 0, 0]),
            (2, 4, 5u32.to_be_bytes().to_vec()),
            (6, 8, amount(10).to_vec()),
            (8, 1, [vec![20], a.id().to_vec()].concat()),
        ];
        f.extend(extra);
        f
    };
    let judge_bytes = |b: &[u8]| validate_transaction_with_state(b, &|k: &[u8; 32]| state.get(k).cloned());
    for max in [1_000_000u64, 1_000_000_000_000_000] {
        let tx = assembled(base(vec![(3, 24, max.to_be_bytes().to_vec())], 54), &a);
        let decoded = xrpl_core::codec::decode_transaction_binary(&tx).expect("the codec decodes it");
        assert_eq!(decoded["MaximumAmount"], json!(max.to_string()), "decoded base 10");
        // The 0.9 codec writes it back as signed (the 0.1 codec could not: 1,000,000 did not encode, 16 digits encoded as
        // another number); the mempool does not rely on it either way.
        assert_eq!(encode_transaction_json(&decoded).ok(), Some(tx.clone()), "the codec writes it back");
        assert_eq!(judge_bytes(&tx).0, ValidationResult::Valid, "MaximumAmount {max}");
        let mut forged = tx.clone();
        let at = tx.len() - 10;
        forged[at] ^= 1;
        invalid(judge_bytes(&forged).0, "signature verification failed");
    }
    // A Blob the engine cannot read (7, 99): at the top, and inside a Memo.
    let top = assembled(base(vec![(8, 3, [vec![20], [9u8; 20].to_vec()].concat()), (6, 1, amount(1_000_000).to_vec()), (7, 99, vec![2, 0xAB, 0xCD])], 0), &a);
    let memo = [&[0xEA][..], &[0x7D, 0x01, 0xAB], &[0x70, 0x63, 0x01, 0xCD], &[0xE1]].concat();
    let nested = assembled(base(vec![(8, 3, [vec![20], [9u8; 20].to_vec()].concat()), (6, 1, amount(1_000_000).to_vec()), (15, 9, [memo, vec![0xF1]].concat())], 0), &a);
    for tx in [&top, &nested] {
        let (r, _, fields) = judge_bytes(tx);
        assert_eq!(r, ValidationResult::Invalid("invalidTransaction: Unknown field (type 7, field 99)".into()));
        assert!(fields.is_none(), "not a transaction the engine read");
    }
    // The same Payment without the field: Valid (the refusal is the field's, not the signature's).
    let plain = assembled(base(vec![(8, 3, [vec![20], [9u8; 20].to_vec()].concat()), (6, 1, amount(1_000_000).to_vec())], 0), &a);
    assert_eq!(judge_bytes(&plain).0, ValidationResult::Valid);
    println!("MPTokenIssuanceCreate with MaximumAmount 1,000,000 and 1,000,000,000,000,000: Valid, forged refused; a field the engine cannot read, top-level or in a Memo: invalidTransaction: Unknown field");
}
