//! The engine's mempool check, one transaction per line, for a drill against xrpld (2026-12-09: the codec switch to
//! the SDK's 0.9 core; the post-quantum lab's `privnet/mainline-codec-drill-2026-12-09.md`).
//!
//! Reads `{"id": …, "blob": "<hex>"}` or a bare hex blob per line on stdin and writes one JSON line per input: the
//! mempool's verdict (`validate_transaction`: `Valid`, or `Invalid` and its reason; whether it read the fields, which
//! is what `live_viewer` shows as `sig=OK`/`sig=FAIL` or "undecoded") and what the engine's RPC `submit` answers for
//! the same blob (`handle_rpc`, one mempool for the whole run). The file builds unchanged on the engine before the
//! switch, for the before-and-after columns.
//!
//!     cargo run -p xrpl-node --example mempool_check < blobs.txt
use std::io::{BufRead, Write};
use std::sync::atomic::AtomicUsize;
use std::sync::Arc;
use std::time::Instant;

use serde_json::{json, Value};
use xrpl_node::mempool::{validate_transaction, TransactionQueue, ValidationResult};
use xrpl_node::rpc::handlers::{handle_rpc, AppState};

fn main() {
    let state = AppState {
        mempool: Arc::new(TransactionQueue::new(100_000)),
        start_time: Instant::now(),
        peer_count: Arc::new(AtomicUsize::new(0)),
        latest_ledger: Arc::new(parking_lot::RwLock::new(None)),
    };
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let (id, blob_hex) = match serde_json::from_str::<Value>(line) {
            Ok(v) if v.is_object() => (v["id"].clone(), v["blob"].as_str().unwrap_or("").to_string()),
            _ => (Value::Null, line.to_string()),
        };
        let answer = match hex::decode(&blob_hex) {
            Err(e) => json!({"id": id, "error": format!("not hex: {e}")}),
            Ok(blob) => {
                let (result, tx_hash, fields) = validate_transaction(&blob);
                let (verdict, reason) = match result {
                    ValidationResult::Valid => ("Valid", None),
                    ValidationResult::Invalid(r) => ("Invalid", Some(r)),
                    ValidationResult::Held(r) => ("Held", Some(r)),
                };
                let submit = handle_rpc("submit", &json!([{ "tx_blob": blob_hex }]), &state);
                json!({
                    "id": id,
                    "tx_hash": hex::encode_upper(tx_hash.0),
                    "verdict": verdict,
                    "reason": reason,
                    "fields_read": fields.is_some(),
                    "feed": match (&fields, verdict) {
                        (None, _) => "undecoded",
                        (Some(_), "Valid") => "sig=OK",
                        (Some(_), _) => "sig=FAIL",
                    },
                    "rpc_submit": submit,
                })
            }
        };
        let _ = writeln!(out, "{answer}");
        let _ = out.flush();
    }
}
