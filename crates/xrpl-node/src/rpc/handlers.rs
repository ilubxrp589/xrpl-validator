//! JSON-RPC request handlers.

use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};

use crate::mempool::queue::MempoolEntry;
use crate::mempool::{validate_transaction, TransactionQueue, ValidationResult, BAD_SIGNATURE};

/// Shared application state for RPC handlers.
pub struct AppState {
    pub mempool: Arc<TransactionQueue>,
    pub start_time: Instant,
    pub peer_count: Arc<std::sync::atomic::AtomicUsize>,
    pub latest_ledger: Arc<parking_lot::RwLock<Option<u32>>>,
}

/// Route a JSON-RPC method to the appropriate handler.
pub fn handle_rpc(method: &str, params: &Value, state: &AppState) -> Value {
    match method {
        "submit" => handle_submit(params, state),
        "server_info" => handle_server_info(state),
        "fee" => handle_fee(),
        "ledger" => handle_ledger(state),
        "peers" => handle_peers(state),
        _ => json!({
            "error": "unknownCmd",
            "error_message": format!("Unknown method: {method}"),
        }),
    }
}

fn handle_submit(params: &Value, state: &AppState) -> Value {
    let tx_blob_hex = params
        .get(0)
        .and_then(|p| p.get("tx_blob"))
        .and_then(|v| v.as_str())
        .or_else(|| params.get("tx_blob").and_then(|v| v.as_str()));

    let tx_blob_hex = match tx_blob_hex {
        Some(h) => h,
        None => {
            return json!({
                "error": "invalidParams",
                "error_message": "Missing tx_blob parameter",
            });
        }
    };

    let tx_blob = match hex::decode(tx_blob_hex) {
        Ok(b) => b,
        Err(e) => {
            return json!({
                "error": "invalidParams",
                "error_message": format!("Invalid hex in tx_blob: {e}"),
            });
        }
    };

    let (result, tx_hash, fields) = validate_transaction(&tx_blob);
    let hash_hex = hex::encode_upper(tx_hash.0);

    match result {
        ValidationResult::Valid => {
            let entry = MempoolEntry {
                tx_blob: tx_blob.clone(),
                tx_hash,
                fee: fields.as_ref().map(|f| f.fee).unwrap_or(0),
                added_at: Instant::now(),
                last_ledger_seq: fields.as_ref().and_then(|f| f.last_ledger_seq),
            };

            let added = state.mempool.add(entry);

            json!({
                "status": "success",
                "engine_result": if added { "tesSUCCESS" } else { "tefPAST_SEQ" },
                "engine_result_code": if added { 0 } else { -190 },
                "engine_result_message": if added { "The transaction was applied." } else { "Duplicate transaction." },
                "tx_blob": tx_blob_hex,
                "tx_hash": hash_hex,
            })
        }
        // What xrpld refuses when it builds the transaction (a field it does not know): its `submit` answers the
        // exception as `invalidTransaction` (rippled 3.5.0 `Submit.cpp`), and so does this one, for a reason that
        // says `invalidTransaction: …` (2026-12-09; before, `temMALFORMED`).
        ValidationResult::Invalid(reason) if reason.starts_with("invalidTransaction: ") => {
            invalid_transaction(reason.trim_start_matches("invalidTransaction: "), tx_blob_hex)
        }
        // A signature that does not verify: xrpld's `submit` runs `checkValidity` before anything else, and answers
        // `invalidTransaction` with "fails local checks: " and `STTx::checkSign`'s reason, "Invalid signature."
        // (`Submit.cpp`, `apply.cpp`, `STTx.cpp` `singleSignHelper`: a key of no known type and a bad signature alike).
        // xrpld answers a second submission of the same ID "Transaction has bad signature." (its HashRouter remembers
        // the verdict); this engine keeps no such cache, so every submission gets the first answer. (Until 2026-12-09:
        // `temMALFORMED`.)
        ValidationResult::Invalid(reason) if reason == BAD_SIGNATURE => {
            invalid_transaction("fails local checks: Invalid signature.", tx_blob_hex)
        }
        ValidationResult::Invalid(reason) => {
            json!({
                "status": "error",
                "engine_result": "temMALFORMED",
                "engine_result_code": -299,
                "engine_result_message": reason,
                "tx_hash": hash_hex,
            })
        }
    }
}

/// xrpld 3.5.0's `submit` answer for a transaction it refuses before it is applied (`Submit.cpp`: `error`
/// `invalidTransaction` and `error_exception`), field for field as its JSON-RPC result reads (captured from the released
/// xrpld 3.5.0, 2026-12-09): no `error_code`, an `error_message` of null, the request echoed and `status` "error".
fn invalid_transaction(exception: &str, tx_blob_hex: &str) -> Value {
    json!({
        "error": "invalidTransaction",
        "error_exception": exception,
        "error_message": null,
        "request": { "command": "submit", "tx_blob": tx_blob_hex },
        "status": "error",
    })
}

fn handle_server_info(state: &AppState) -> Value {
    let uptime = state.start_time.elapsed().as_secs();
    let peers = state.peer_count.load(std::sync::atomic::Ordering::Relaxed);
    let ledger = state.latest_ledger.read().unwrap_or(0);

    json!({
        "status": "success",
        "info": {
            "build_version": crate::version::PEER_VERSION,
            "server_state": "connected",
            "peers": peers,
            "validated_ledger": {
                "seq": ledger,
            },
            "uptime": uptime,
            "mempool_size": state.mempool.len(),
        }
    })
}

fn handle_fee() -> Value {
    json!({
        "status": "success",
        "current_ledger_size": 0,
        "expected_ledger_size": 0,
        "drops": {
            "base_fee": "10",
            "median_fee": "5000",
            "minimum_fee": "10",
            "open_ledger_fee": "10",
        }
    })
}

fn handle_ledger(state: &AppState) -> Value {
    let ledger = state.latest_ledger.read().unwrap_or(0);
    json!({
        "status": "success",
        "ledger_index": ledger,
        "closed": true,
        "validated": true,
    })
}

fn handle_peers(state: &AppState) -> Value {
    let peers = state.peer_count.load(std::sync::atomic::Ordering::Relaxed);
    json!({
        "status": "success",
        "peers": peers,
    })
}
