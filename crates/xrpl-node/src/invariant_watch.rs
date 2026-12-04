//! invariant_watch: rippled's 32 invariant checks (`xrpl_ledger::ledger::invariants`) run on the live writer after
//! every transaction it settles, in WATCH mode. A failure changes nothing: it is counted per check, logged, and
//! written as a receipt to `XRPL_INVARIANTS_LOG` (default `<data>/invariants.jsonl`). rippled would turn it into
//! tecINVARIANT_FAILED; for us it means the engine left a state rippled's own code refuses, an engine bug to drill.
//!
//! On by default; `XRPL_INVARIANTS=0` turns it off. The walk that runs the checks may be one the writer later
//! discards (an order it tried and dropped), so a walk collects its findings in a [`Batch`] and only the walk the
//! writer keeps publishes them ([`publish`]).

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};
use xrpl_core::types::Hash256;
use xrpl_ledger::ledger::invariants::{self, CATALOGUE};
use xrpl_ledger::ledger::state::LedgerState;
use xrpl_ledger::ledger::transactor::TxFields;

pub fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("XRPL_INVARIANTS").map(|v| v != "0").unwrap_or(true))
}

struct Stats {
    txs_checked: AtomicU64,
    ledgers: AtomicU64,
    last_seq: AtomicU64,
    /// Per check, in [`CATALOGUE`] order: the transactions it failed, and the times it crashed instead of answering.
    failed: Vec<AtomicU64>,
    crashed: Vec<AtomicU64>,
    last: Mutex<Option<Value>>,
}

fn stats() -> &'static Stats {
    static S: OnceLock<Stats> = OnceLock::new();
    S.get_or_init(|| Stats {
        txs_checked: AtomicU64::new(0),
        ledgers: AtomicU64::new(0),
        last_seq: AtomicU64::new(0),
        failed: CATALOGUE.iter().map(|_| AtomicU64::new(0)).collect(),
        crashed: CATALOGUE.iter().map(|_| AtomicU64::new(0)).collect(),
        last: Mutex::new(None),
    })
}

/// One walk's findings, held until the writer keeps or drops the walk.
#[derive(Default)]
pub struct Batch {
    pub txs_checked: u64,
    pub receipts: Vec<Value>,
}

/// Check one settled transaction and its Batch inners. `state` is the ledger the transaction applied on (its writes
/// not yet landed); `fee_drops` what it burned. Only a tes or tec result is checked: anything else applied nothing,
/// as in rippled, whose checks run only on an applied transaction.
#[allow(clippy::too_many_arguments)]
pub fn check(
    batch: &mut Batch,
    state: &LedgerState,
    seq: u32,
    tx: &Value,
    txf: &TxFields,
    tc: &crate::native_apply::TxChanges,
    fee_drops: u64,
) {
    if !enabled() || !(tc.result.starts_with("tes") || tc.result.starts_with("tec")) {
        return;
    }
    let parent_close = Some(state.header.close_time);
    let mut overlay: HashMap<Hash256, Option<Value>> = HashMap::new();
    let hash = tx["hash"].as_str().unwrap_or("").to_uppercase();
    let failures = invariants::check_transaction(state, &overlay, &tc.changes, &tc.unchanged, txf, &tc.result, fee_drops, seq, parent_close);
    batch.txs_checked += 1;
    note(batch, seq, &hash, &txf.tx_type, &tc.result, None, &failures);
    if tc.inners.is_empty() {
        return;
    }
    // A Batch: each applied inner is checked as rippled checks it, as its own transaction (fee 0) over the view the
    // outer and the earlier inners left.
    invariants::fold_into(&mut overlay, &tc.changes);
    let raws = inner_txs(tx);
    for inner in &tc.inners {
        let Some(itxf) = raws.get(&inner.id.to_uppercase()) else { continue };
        if inner.result.starts_with("tes") || inner.result.starts_with("tec") {
            let f = invariants::check_transaction(state, &overlay, &inner.changes, &inner.unchanged, itxf, &inner.result, 0, seq, parent_close);
            batch.txs_checked += 1;
            note(batch, seq, &inner.id.to_uppercase(), &itxf.tx_type, &inner.result, Some(&hash), &f);
        }
        invariants::fold_into(&mut overlay, &inner.changes);
    }
}

/// A Batch outer's inner transactions by id, as TxFields.
fn inner_txs(tx: &Value) -> HashMap<String, TxFields> {
    let ids = crate::native_apply::batch_inner_ids(tx);
    let raws = tx["RawTransactions"].as_array().cloned().unwrap_or_default();
    let mut out = HashMap::new();
    for (id, raw) in ids.iter().zip(raws.iter()) {
        let mut r = raw.get("RawTransaction").cloned().unwrap_or_else(|| raw.clone());
        crate::native_apply::hexify_addresses(&mut r);
        if let Some(mut f) = TxFields::from_json(&r) {
            f.inner_batch = true;
            out.insert(id.to_uppercase(), f);
        }
    }
    out
}

fn note(batch: &mut Batch, seq: u32, hash: &str, tx_type: &str, result: &str, outer: Option<&str>, failures: &[invariants::Failure]) {
    for f in failures {
        let mut r = json!({
            "seq": seq, "tx": hash, "type": tx_type, "result": result,
            "check": f.check, "why": f.why, "crashed": f.crashed,
        });
        if let Some(o) = outer {
            r["outer"] = json!(o);
        }
        batch.receipts.push(r);
    }
}

/// The kept walk's findings for ledger `seq`: count them, keep the newest, write the receipts.
pub fn publish(seq: u32, batch: Batch) {
    if !enabled() {
        return;
    }
    let st = stats();
    st.ledgers.fetch_add(1, Ordering::Relaxed);
    st.last_seq.store(u64::from(seq), Ordering::Relaxed);
    st.txs_checked.fetch_add(batch.txs_checked, Ordering::Relaxed);
    if batch.receipts.is_empty() {
        return;
    }
    for r in &batch.receipts {
        let name = r["check"].as_str().unwrap_or("");
        if let Some(i) = CATALOGUE.iter().position(|e| e.name == name) {
            let crashed = r["crashed"].as_bool().unwrap_or(false);
            if crashed { &st.crashed[i] } else { &st.failed[i] }.fetch_add(1, Ordering::Relaxed);
        }
        eprintln!("[invariants] #{seq} {} {} {}: {} FAILED — {}", r["tx"].as_str().unwrap_or(""), r["type"].as_str().unwrap_or(""), r["result"].as_str().unwrap_or(""), name, r["why"].as_str().unwrap_or(""));
    }
    if let Ok(mut l) = st.last.lock() {
        *l = batch.receipts.last().cloned();
    }
    log_receipts(&batch.receipts);
}

fn log_receipts(receipts: &[Value]) {
    let path = std::env::var("XRPL_INVARIANTS_LOG").unwrap_or_else(|_| format!("{}/invariants.jsonl", crate::paths::data_dir()));
    if std::fs::metadata(&path).map(|m| m.len() > 20 << 20).unwrap_or(false) {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        // At most 32 lines a ledger: one per check, so a check that fires on every transaction can't flood the disk.
        for r in receipts.iter().take(32) {
            let _ = writeln!(f, "{r}");
        }
    }
}

/// The `/api/engine` section: every check in rippled's order with its counts.
pub fn json() -> Value {
    let st = stats();
    let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
    let checks: Vec<Value> = CATALOGUE
        .iter()
        .enumerate()
        .map(|(i, e)| json!({"name": e.name, "about": e.about, "ported": e.ported, "failed": l(&st.failed[i]), "crashed": l(&st.crashed[i])}))
        .collect();
    let failed: u64 = st.failed.iter().map(l).sum();
    let crashed: u64 = st.crashed.iter().map(l).sum();
    json!({
        "enabled": enabled(), "mode": "watch", "ledgers": l(&st.ledgers), "last_seq": l(&st.last_seq),
        "txs_checked": l(&st.txs_checked), "failed": failed, "crashed": crashed,
        "ported": CATALOGUE.iter().filter(|e| e.ported).count(), "total": CATALOGUE.len(),
        "checks": checks, "last": st.last.lock().ok().and_then(|g| g.clone()),
    })
}

/// Extra /metrics lines.
pub fn metrics_text() -> String {
    let st = stats();
    let l = |a: &AtomicU64| a.load(Ordering::Relaxed);
    let failed: u64 = st.failed.iter().map(l).sum();
    let crashed: u64 = st.crashed.iter().map(l).sum();
    let mut s = String::new();
    for (name, help, v) in [
        ("xrpl_invariants_txs_checked_total", "Transactions the 32 invariant checks ran over (watch mode).", l(&st.txs_checked)),
        ("xrpl_invariants_failed_total", "Invariant checks that failed (an engine state rippled would refuse).", failed),
        ("xrpl_invariants_crashed_total", "Invariant checks that crashed instead of answering.", crashed),
    ] {
        s.push_str(&format!("# HELP {name} {help}\n# TYPE {name} counter\n{name} {v}\n"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_api_section_lists_all_32_checks() {
        let j = json();
        assert_eq!(j["checks"].as_array().map(Vec::len), Some(32));
        assert_eq!(j["total"], 32);
        assert!(metrics_text().contains("xrpl_invariants_failed_total "));
    }

    #[test]
    fn a_kept_walk_counts_its_failures_by_check() {
        let name = CATALOGUE[5].name;
        let before = stats().failed[5].load(Ordering::Relaxed);
        let batch = Batch {
            txs_checked: 3,
            receipts: vec![json!({"seq": 9, "tx": "AB", "type": "Payment", "result": "tesSUCCESS", "check": name, "why": "test", "crashed": false})],
        };
        std::env::set_var("XRPL_INVARIANTS_LOG", "/dev/null");
        publish(9, batch);
        assert_eq!(stats().failed[5].load(Ordering::Relaxed), before + 1);
    }
}
