//! Feature `pq`: XRPLF's lattice drill on AlphaNet (2026-12-11, `ConfidentialTransferLattice`, xrpld 5f17c29), the 13
//! transactions AlphaNet applied (all `tesSUCCESS`), judged by the engine as AlphaNet judged them
//! (`docs/post-quantum/lether-l2-2026-12-14.md`, Tests).
//!
//! The vector (`tests/vectors/lattice_drill_alphanet_2026-12-11.json`) is the record's transactions and the metadata
//! of the entries the engine reads, without the record's decrypted amounts. Each transaction is re-encoded from its
//! JSON with xrpld 5f17c29's numbering (42FEACC3) and must hash to the recorded hash; the state before each is the
//! metadata replayed in order (an entry first seen modified starts as its final fields with the previous ones put
//! back); the fees are AlphaNet's (base 10 drops). Signatures are Falcon-512, as on AlphaNet.
//!
//! Expected (phase L4, the engine verifies the proofs; `docs/post-quantum/lether-l4-2026-12-15.md`): 13 `Valid`; the
//! two plain merges and the five with a proof predicted `tesSUCCESS` (L2, without a verifier, said `Unknown` for the
//! five); the six classic ones nothing.
//!
//! The forgeries (`forged_proofs_and_wrong_contexts_are_bad_proofs`) change a recorded transaction or the state before
//! it and ask for the prediction alone (`predict_unchecked`: a changed transaction no longer matches its signature):
//! a flipped proof byte, another sequence, a ticket, a moved version, swapped parts, another account's proof, another
//! amount. Each is `tecBAD_PROOF`, except the ticket with the same number, which is the same context.
//!   cargo test -p xrpl-node --features pq --test pq_lattice_record -- --nocapture
#![cfg(feature = "pq")]

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard};

use serde_json::{json, Value};
use xrpl_core::codec::definitions::Definitions;
use xrpl_node::mempool::{context, lattice_verify_timing, predict_unchecked, validate_transaction_predicted, Prediction, ValidationResult};
use xrpl_node::pq::{self, Profile};

static DEFS: LazyLock<Definitions> = LazyLock::new(|| {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/server_definitions_alphanet_5f17c29_2026-12-14.json");
    let v: Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    Definitions::from_server_definitions(&v).unwrap()
});

fn record() -> Value {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/lattice_drill_alphanet_2026-12-11.json");
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn key_of(index: &str) -> [u8; 32] {
    hex::decode(index).unwrap().try_into().unwrap()
}

fn merged(base: &Value, over: Option<&Value>) -> Value {
    let mut out = base.clone();
    if let (Some(o), Some(over)) = (out.as_object_mut(), over.and_then(Value::as_object)) {
        for (k, v) in over {
            o.insert(k.clone(), v.clone());
        }
    }
    out
}

/// What the engine should predict for each step (by name).
fn expected(name: &str) -> &'static str {
    match name {
        "merge-alice" | "merge-bob" => "code tesSUCCESS",
        "issuance-set" | "convert-alice" | "convert-bob" | "send" | "convertback" => "code tesSUCCESS",
        _ => "none",
    }
}

fn shown(p: &Prediction) -> String {
    match p {
        Prediction::None => "none".into(),
        Prediction::Code(c) => format!("code {c}"),
        Prediction::Unknown(w) => format!("unknown {w}"),
    }
}

/// The two tests set process-wide rules; one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn setup(rotation: bool) {
    pq::force_profile(Some(Profile::AlphaNet));
    for f in [pq::force_quantum, pq::force_quantum_uov, pq::force_quantum_falcon, pq::force_on_chain_manifests] {
        f(Some(true));
    }
    context::set_network_id(24100);
    context::set_max_fee_drops(None);
    let mut names = vec!["MPTokensV1", "ConfidentialTransfer", "ConfidentialTransferLattice", "Credentials"];
    if rotation {
        names.push("ConfidentialMPTKeyRotation");
    }
    context::force_amendments(Some(names.iter().map(|n| context::amendment_id(n)).collect()));
}

fn teardown() {
    pq::force_profile(None);
    for f in [pq::force_quantum, pq::force_quantum_uov, pq::force_quantum_falcon, pq::force_on_chain_manifests] {
        f(None);
    }
    context::force_amendments(None);
    context::set_network_id(0);
}

/// One step of the record: its name, its transaction (JSON, `DeliverMax` removed), the ledger entries before it (by
/// index, JSON) and its recorded hash.
struct Step {
    name: String,
    tx: Value,
    entries: HashMap<String, Value>,
    hash: String,
}

/// The record replayed: the state before each step is the metadata applied in order (an entry first seen modified
/// starts as its final fields with the previous ones put back).
fn replay() -> Vec<Step> {
    let r = record();
    let mut out = Vec::new();
    let mut entries: HashMap<String, Value> = HashMap::new();
    for step in r["steps"].as_array().unwrap() {
        let name = step["name"].as_str().unwrap().to_string();
        assert_eq!(step["result"], "tesSUCCESS", "{name}");
        for node in step["affected"].as_array().unwrap() {
            let (kind, n) = node.as_object().unwrap().iter().next().unwrap();
            let index = n["LedgerIndex"].as_str().unwrap().to_string();
            if kind == "ModifiedNode" && !entries.contains_key(&index) {
                let mut before = merged(&n["FinalFields"], n.get("PreviousFields"));
                before["LedgerEntryType"] = n["LedgerEntryType"].clone();
                entries.insert(index, before);
            }
        }
        let mut tx = step["tx"].clone();
        tx.as_object_mut().unwrap().remove("DeliverMax");
        out.push(Step { name, tx, entries: entries.clone(), hash: step["hash"].as_str().unwrap().to_string() });
        for node in step["affected"].as_array().unwrap() {
            let (kind, n) = node.as_object().unwrap().iter().next().unwrap();
            let index = n["LedgerIndex"].as_str().unwrap().to_string();
            match kind.as_str() {
                "CreatedNode" => {
                    let mut e = n["NewFields"].clone();
                    e["LedgerEntryType"] = n["LedgerEntryType"].clone();
                    entries.insert(index, e);
                }
                "ModifiedNode" => {
                    let mut e = n["FinalFields"].clone();
                    e["LedgerEntryType"] = n["LedgerEntryType"].clone();
                    entries.insert(index, e);
                }
                _ => {
                    entries.remove(&index);
                }
            }
        }
    }
    out
}

/// The state the engine reads: the entries, and AlphaNet's fees (base 10 drops).
fn state_of(name: &str, entries: &HashMap<String, Value>) -> HashMap<[u8; 32], Vec<u8>> {
    let mut state: HashMap<[u8; 32], Vec<u8>> = HashMap::new();
    let fees = json!({"LedgerEntryType": "FeeSettings", "BaseFeeDrops": "10", "ReserveBaseDrops": "1000000",
                      "ReserveIncrementDrops": "200000", "Flags": 0});
    state.insert(xrpl_ledger::ledger::keylet::fee_settings_key().0, DEFS.encode(&fees).unwrap());
    for (index, e) in entries {
        state.insert(key_of(index), DEFS.encode(e).unwrap_or_else(|err| panic!("{name}: {index}: {err}")));
    }
    state
}

#[test]
fn alphanets_lattice_record_is_judged_as_alphanet_applied_it() {
    let _g: MutexGuard<'_, ()> = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let mut lines = Vec::new();
    let mut wrong = Vec::new();
    // With and without ConfidentialMPTKeyRotation (XRPLF lists it `Supported::No`; the mirrors here are at epoch 0,
    // current either way).
    for rotation in [false, true] {
        setup(rotation);
        for step in replay() {
            let name = step.name.as_str();
            let state = state_of(name, &step.entries);
            // The transaction, re-encoded: it must be the bytes AlphaNet applied.
            let blob = DEFS.encode(&step.tx).unwrap_or_else(|e| panic!("{name}: {e}"));
            let before = lattice_verify_timing();
            let (verdict, hash, _, predicted) = validate_transaction_predicted(&blob, &|k: &[u8; 32]| state.get(k).cloned());
            let after = lattice_verify_timing();
            assert_eq!(hex::encode_upper(hash.0), step.hash, "{name}: the re-encoded transaction");
            let got = shown(&predicted);
            let ok = verdict == ValidationResult::Valid && got.starts_with(expected(name));
            let timed = if after.count > before.count { format!(" | verify {} us", after.last_ns / 1000) } else { String::new() };
            let line = format!("{} | rotation {rotation} | {name} | {verdict:?} | {got}{timed}", if ok { "same" } else { "DIFF" });
            println!("{line}");
            if !ok {
                wrong.push(line.clone());
            }
            lines.push(line);
        }
        teardown();
    }
    println!("record: {} judgments, {} differ", lines.len(), wrong.len());
    assert!(wrong.is_empty(), "{} of {} differ:\n{}", wrong.len(), lines.len(), wrong.join("\n"));
}

/// The bytes of a hex string field.
fn bytes(tx: &Value, field: &str) -> Vec<u8> {
    hex::decode(tx[field].as_str().unwrap_or_else(|| panic!("no {field}"))).unwrap()
}

fn flipped(tx: &Value, at: usize) -> Value {
    let mut t = tx.clone();
    let mut p = bytes(tx, "ZKProof");
    let i = at.min(p.len() - 1);
    p[i] ^= 0x01;
    t["ZKProof"] = json!(hex::encode_upper(p));
    t
}

/// The MPToken of `account` in `entries`, made to hold `version` (None: the field removed, version 0).
fn with_version(entries: &HashMap<String, Value>, account: &str, version: Option<u32>) -> HashMap<String, Value> {
    let mut e = entries.clone();
    let m = e
        .values_mut()
        .find(|v| v["LedgerEntryType"] == "MPToken" && v["Account"] == account)
        .unwrap_or_else(|| panic!("no MPToken of {account}"));
    match version {
        Some(n) => m["ConfidentialBalanceVersion"] = json!(n),
        None => {
            m.as_object_mut().unwrap().remove("ConfidentialBalanceVersion");
        }
    }
    e
}

fn version_of(entries: &HashMap<String, Value>, account: &str) -> u32 {
    entries
        .values()
        .find(|v| v["LedgerEntryType"] == "MPToken" && v["Account"] == account)
        .and_then(|m| m["ConfidentialBalanceVersion"].as_u64())
        .map_or(0, |v| u32::try_from(v).unwrap())
}

#[test]
fn forged_proofs_and_wrong_contexts_are_bad_proofs() {
    let _g: MutexGuard<'_, ()> = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    setup(false);
    let steps = replay();
    let by = |n: &str| steps.iter().find(|s| s.name == n).unwrap_or_else(|| panic!("no step {n}"));
    // (step, what, the transaction, the entries, the expected prediction)
    let mut cases: Vec<(String, String, Value, HashMap<String, Value>, &str)> = Vec::new();
    for name in ["issuance-set", "convert-alice", "convert-bob", "send", "convertback"] {
        let s = by(name);
        let n = bytes(&s.tx, "ZKProof").len();
        let seq = s.tx["Sequence"].as_u64().unwrap();
        cases.push((name.into(), "genuine (prediction alone)".into(), s.tx.clone(), s.entries.clone(), "code tesSUCCESS"));
        for (what, at) in [("first", 0), ("middle", n / 2), ("last", n - 1)] {
            cases.push((name.into(), format!("{what} proof byte flipped"), flipped(&s.tx, at), s.entries.clone(), "code tecBAD_PROOF"));
        }
        let mut t = s.tx.clone();
        t["Sequence"] = json!(seq + 1);
        cases.push((name.into(), "sequence + 1".into(), t, s.entries.clone(), "code tecBAD_PROOF"));
        // A ticket: Sequence 0 and TicketSequence; the context takes the ticket's number (STTx::getSeqProxy).
        let mut t = s.tx.clone();
        t["Sequence"] = json!(0);
        t["TicketSequence"] = json!(seq);
        cases.push((name.into(), "ticket, the same number".into(), t, s.entries.clone(), "code tesSUCCESS"));
        let mut t = s.tx.clone();
        t["Sequence"] = json!(0);
        t["TicketSequence"] = json!(seq + 1);
        cases.push((name.into(), "ticket, another number".into(), t, s.entries.clone(), "code tecBAD_PROOF"));
    }
    // The version: the Send's (the sender's) and the ConvertBack's (the holder's) are in their contexts.
    for name in ["send", "convertback"] {
        let s = by(name);
        let account = s.tx["Account"].as_str().unwrap();
        let v = version_of(&s.entries, account);
        assert!(v >= 1, "{name}: version {v}");
        cases.push((name.into(), format!("version {v} moved to {}", v + 1), s.tx.clone(), with_version(&s.entries, account, Some(v + 1)), "code tecBAD_PROOF"));
        cases.push((name.into(), format!("version {v} back to 0 (stale)"), s.tx.clone(), with_version(&s.entries, account, None), "code tecBAD_PROOF"));
    }
    // A register proof has no version: moving it changes nothing.
    {
        let s = by("convert-bob");
        let account = s.tx["Account"].as_str().unwrap();
        cases.push(("convert-bob".into(), "version moved (not in a register context)".into(), s.tx.clone(), with_version(&s.entries, account, Some(7)), "code tesSUCCESS"));
    }
    // Swapped parts: the Send's destination and issuer parts.
    {
        let s = by("send");
        let mut t = s.tx.clone();
        t["DestinationEncryptedAmount"] = s.tx["IssuerEncryptedAmount"].clone();
        t["IssuerEncryptedAmount"] = s.tx["DestinationEncryptedAmount"].clone();
        cases.push(("send".into(), "destination and issuer parts swapped".into(), t, s.entries.clone(), "code tecBAD_PROOF"));
    }
    // Another amount: the ConvertBack's statement holds MPTAmount.
    {
        let s = by("convertback");
        let mut t = s.tx.clone();
        let a: u64 = s.tx["MPTAmount"].as_str().unwrap().parse().unwrap();
        t["MPTAmount"] = json!((a - 1).to_string());
        cases.push(("convertback".into(), format!("amount {a} as {}", a - 1), t, s.entries.clone(), "code tecBAD_PROOF"));
    }
    // Another account's proof: Bob's Convert carrying Alice's key and proof.
    {
        let (a, b) = (by("convert-alice"), by("convert-bob"));
        let mut t = b.tx.clone();
        t["HolderEncryptionKey"] = a.tx["HolderEncryptionKey"].clone();
        t["ZKProof"] = a.tx["ZKProof"].clone();
        cases.push(("convert-bob".into(), "Alice's key and proof".into(), t, b.entries.clone(), "code tecBAD_PROOF"));
    }
    let mut wrong = Vec::new();
    for (name, what, tx, entries, want) in &cases {
        let state = state_of(name, entries);
        let blob = DEFS.encode(tx).unwrap_or_else(|e| panic!("{name}: {what}: {e}"));
        let got = shown(&predict_unchecked(&blob, &|k: &[u8; 32]| state.get(k).cloned()));
        let ok = got.starts_with(want);
        let line = format!("{} | {name} | {what} | {got}", if ok { "same" } else { "DIFF" });
        println!("{line}");
        if !ok {
            wrong.push(line);
        }
    }
    let t = lattice_verify_timing();
    println!(
        "forgeries: {} cases, {} differ; verifications in this process {}, longest {} us, mean {} us",
        cases.len(),
        wrong.len(),
        t.count,
        t.max_ns / 1000,
        if t.count > 0 { t.total_ns / t.count / 1000 } else { 0 }
    );
    teardown();
    assert!(t.count > 0 && t.max_ns > 0, "no verification was timed");
    assert!(wrong.is_empty(), "{} of {} differ:\n{}", wrong.len(), cases.len(), wrong.join("\n"));
}
