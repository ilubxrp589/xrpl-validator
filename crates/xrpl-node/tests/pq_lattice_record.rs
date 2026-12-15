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
//! Expected (phase L2, no verifier): 13 `Valid`; the two plain merges predicted `tesSUCCESS`; the five with a proof
//! `Unknown` ("proof not verified"); the six classic ones nothing.
//!   cargo test -p xrpl-node --features pq --test pq_lattice_record -- --nocapture
#![cfg(feature = "pq")]

use std::collections::HashMap;
use std::sync::LazyLock;

use serde_json::{json, Value};
use xrpl_core::codec::definitions::Definitions;
use xrpl_node::mempool::{context, validate_transaction_predicted, Prediction, ValidationResult};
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
        "issuance-set" | "convert-alice" | "convert-bob" | "send" | "convertback" => "unknown proof not verified",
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

#[test]
fn alphanets_lattice_record_is_judged_as_alphanet_applied_it() {
    pq::force_profile(Some(Profile::AlphaNet));
    for f in [pq::force_quantum, pq::force_quantum_uov, pq::force_quantum_falcon, pq::force_on_chain_manifests] {
        f(Some(true));
    }
    context::set_network_id(24100);
    context::set_max_fee_drops(None);
    let r = record();
    let mut lines = Vec::new();
    let mut wrong = Vec::new();
    // With and without ConfidentialMPTKeyRotation (XRPLF lists it `Supported::No`; the mirrors here are at epoch 0,
    // current either way).
    for rotation in [false, true] {
        let mut names = vec!["MPTokensV1", "ConfidentialTransfer", "ConfidentialTransferLattice", "Credentials"];
        if rotation {
            names.push("ConfidentialMPTKeyRotation");
        }
        context::force_amendments(Some(names.iter().map(|n| context::amendment_id(n)).collect()));
        let mut entries: HashMap<String, Value> = HashMap::new();
        for step in r["steps"].as_array().unwrap() {
            let name = step["name"].as_str().unwrap();
            assert_eq!(step["result"], "tesSUCCESS", "{name}");
            // The state before this step: what earlier steps left, and an entry first seen here as it was before.
            for node in step["affected"].as_array().unwrap() {
                let (kind, n) = node.as_object().unwrap().iter().next().unwrap();
                let index = n["LedgerIndex"].as_str().unwrap().to_string();
                if kind == "ModifiedNode" && !entries.contains_key(&index) {
                    let mut before = merged(&n["FinalFields"], n.get("PreviousFields"));
                    before["LedgerEntryType"] = n["LedgerEntryType"].clone();
                    entries.insert(index, before);
                }
            }
            let mut state: HashMap<[u8; 32], Vec<u8>> = HashMap::new();
            let fees = json!({"LedgerEntryType": "FeeSettings", "BaseFeeDrops": "10", "ReserveBaseDrops": "1000000",
                              "ReserveIncrementDrops": "200000", "Flags": 0});
            state.insert(xrpl_ledger::ledger::keylet::fee_settings_key().0, DEFS.encode(&fees).unwrap());
            for (index, e) in &entries {
                state.insert(key_of(index), DEFS.encode(e).unwrap_or_else(|err| panic!("{name}: {index}: {err}")));
            }
            // The transaction, re-encoded: it must be the bytes AlphaNet applied.
            let mut tx = step["tx"].clone();
            tx.as_object_mut().unwrap().remove("DeliverMax");
            let blob = DEFS.encode(&tx).unwrap_or_else(|e| panic!("{name}: {e}"));
            let (verdict, hash, _, predicted) = validate_transaction_predicted(&blob, &|k: &[u8; 32]| state.get(k).cloned());
            assert_eq!(hex::encode_upper(hash.0), step["hash"].as_str().unwrap(), "{name}: the re-encoded transaction");
            let got = shown(&predicted);
            let ok = verdict == ValidationResult::Valid && got.starts_with(expected(name));
            let line = format!("{} | rotation {rotation} | {name} | {verdict:?} | {got}", if ok { "same" } else { "DIFF" });
            println!("{line}");
            if !ok {
                wrong.push(line.clone());
            }
            lines.push(line);
            // The state after it.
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
    }
    pq::force_profile(None);
    for f in [pq::force_quantum, pq::force_quantum_uov, pq::force_quantum_falcon, pq::force_on_chain_manifests] {
        f(None);
    }
    context::force_amendments(None);
    context::set_network_id(0);
    println!("record: {} judgments, {} differ", lines.len(), wrong.len());
    assert!(wrong.is_empty(), "{} of {} differ:\n{}", wrong.len(), lines.len(), wrong.join("\n"));
}
