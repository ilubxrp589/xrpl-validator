//! The engine's own transaction-tree check, run on saved `ledger` answers (test branch `pq/verify-dilithium`).
//!
//! For each file (an xrpld `ledger` answer with `"transactions": true, "expand": true, "binary": true`), this makes
//! the check `ws_sync` makes on every ledger it gates (`ws_sync.rs`, the `compute_tx_tree_root` block):
//!   1. root: `xrpl_ledger::shamap::tx_tree::compute_tx_tree_root` over the (tx_blob, meta) pairs equals the
//!      header's `transaction_hash` (bytes 44..76 of `ledger_data`);
//!   2. ids: `tx_tree::tx_id(tx_blob)` of every blob is the transaction ID the server names beside it (`hash`;
//!      `ws_sync` compares with the IDs of the ledger's JSON transactions, which are the same IDs).
//! It changes nothing and makes no network call.
//!   cargo run -p xrpl-node --example pq_tx_tree_check -- --out tree-check.json ledger-*.json
//! Under WitnessSeparation (xrplf/quantum @683bd971f0) a ledger stores each transaction without its signatures,
//! keyed by the full transaction's ID (`Ledger.cpp:582-593`), so both checks fail on any ledger holding a signed
//! transaction until the engine learns that rule (review item "WitnessSeparation", engine item 1). Exit 0 only when
//! every ledger passes both.

use serde_json::{json, Value};
use xrpl_ledger::shamap::tx_tree::{compute_tx_tree_root, tx_id};

fn check(path: &str) -> Result<Value, Box<dyn std::error::Error>> {
    let answer: Value = serde_json::from_str(&std::fs::read_to_string(path)?)?;
    let ledger = answer.get("result").unwrap_or(&answer).get("ledger").ok_or("no ledger in the answer")?;
    let header = hex::decode(ledger.get("ledger_data").and_then(Value::as_str).ok_or("no ledger_data (not binary?)")?)?;
    let seq = header.get(0..4).and_then(|b| <[u8; 4]>::try_from(b).ok()).map(u32::from_be_bytes).ok_or("short header")?;
    let tx_hash: [u8; 32] = header.get(44..76).and_then(|b| b.try_into().ok()).ok_or("short header")?;
    let empty = Vec::new();
    let txs = ledger.get("transactions").and_then(Value::as_array).unwrap_or(&empty);
    let mut pairs = Vec::with_capacity(txs.len());
    let mut id_mismatch = Vec::new();
    for tx in txs {
        let blob = hex::decode(tx.get("tx_blob").and_then(Value::as_str).ok_or("no tx_blob")?)?;
        let meta = hex::decode(tx.get("meta").and_then(Value::as_str).ok_or("no meta")?)?;
        let named = tx.get("hash").and_then(Value::as_str).unwrap_or_default().to_uppercase();
        let ours = hex::encode_upper(tx_id(&blob).0);
        if ours != named {
            id_mismatch.push(json!({"named": named, "blob_hashes_to": ours}));
        }
        pairs.push((blob, meta));
    }
    let root = compute_tx_tree_root(&pairs);
    let root_ok = root.0 == tx_hash;
    Ok(json!({
        "file": path,
        "ledger_index": seq,
        "transactions": pairs.len(),
        "header_transaction_hash": hex::encode_upper(tx_hash),
        "engine_root": hex::encode_upper(root.0),
        "root_ok": root_ok,
        "ids_ok": id_mismatch.is_empty(),
        "id_mismatches": id_mismatch,
    }))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut out = None;
    let mut files = Vec::new();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == "--out" {
            out = it.next().cloned();
        } else {
            files.push(a.clone());
        }
    }
    let mut results = Vec::new();
    let (mut pass, mut fail, mut errors) = (0, 0, 0);
    for f in &files {
        match check(f) {
            Ok(r) => {
                let ok = r["root_ok"] == true && r["ids_ok"] == true;
                println!(
                    "ledger {:>6}  {:>3} tx  root {}  ids {}",
                    r["ledger_index"],
                    r["transactions"],
                    if r["root_ok"] == true { "ok  " } else { "FAIL" },
                    if r["ids_ok"] == true { "ok" } else { "FAIL" }
                );
                if ok { pass += 1 } else { fail += 1 }
                results.push(r);
            }
            Err(e) => {
                println!("{f}: ERROR {e}");
                errors += 1;
                results.push(json!({"file": f, "error": e.to_string()}));
            }
        }
    }
    println!("engine tx-tree check: {pass} ledgers pass, {fail} fail, {errors} unreadable, of {}", files.len());
    if let Some(o) = out {
        std::fs::write(&o, serde_json::to_string_pretty(&json!({
            "what": "the engine's ws_sync transaction-tree check (compute_tx_tree_root vs the header's transaction_hash; tx_id(blob) vs the named ID) on xrpld ledger answers",
            "pass": pass, "fail": fail, "errors": errors, "ledgers": results,
        }))?)?;
    }
    std::process::exit(i32::from(fail + errors != 0));
}
