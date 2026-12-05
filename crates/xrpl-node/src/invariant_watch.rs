//! invariant_watch: rippled's 32 invariant checks (`xrpl_ledger::ledger::invariants`) on the live writer, for
//! every transaction it settles. `XRPL_INVARIANTS` picks the mode (`invariants::mode`):
//! - `watch` (the default): the checks run here, beside the records, and a failure changes nothing: it is counted
//!   per check, logged, and written as a receipt to `XRPL_INVARIANTS_LOG` (default `<data>/invariants.jsonl`). For
//!   us it means the engine left a state rippled's own code refuses, an engine bug to drill.
//! - `enforce`: the checks run inside the apply (`ledger::post_apply`), as rippled runs them, and a failure IS the
//!   result: tecINVARIANT_FAILED (a fee claim), or tefINVARIANT_FAILED when the claim fails too. This module then
//!   only reports what the apply did ([`note_enforced`]), with the original result and the outcome in each receipt.
//! - `0` / `off`: nothing.
//!
//! The walk that runs the checks may be one the writer later discards (an order it tried and dropped), so a walk
//! collects its findings in a [`Batch`] and only the walk the writer keeps publishes them ([`publish`]).

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};
use xrpl_core::types::Hash256;
use xrpl_ledger::ledger::invariants::{self, Mode, CATALOGUE};
use xrpl_ledger::ledger::state::LedgerState;
use xrpl_ledger::ledger::transactor::TxFields;

/// The checks run at all (watch or enforce).
pub fn enabled() -> bool {
    invariants::mode() != Mode::Off
}

/// The apply itself checks and turns failures into results ([`Mode::Enforce`]).
pub fn enforcing() -> bool {
    invariants::mode() == Mode::Enforce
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
    if enforcing() {
        // The apply checked already (and its result may be the reset's): report that, don't check twice.
        note_enforced(batch, seq, tx, txf);
        return;
    }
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

/// [`Mode::Enforce`]: what the apply of the settled transaction `tx` checked and did (`invariants::take_enforced`,
/// one entry per transaction checked: the outer and each inner), as receipts. Each receipt names the result the
/// transaction came to (`result`) and what enforcing made of it (`enforced`); a check that failed on the fee
/// claim it was reset to carries `"on_claim": true`.
pub fn note_enforced(batch: &mut Batch, seq: u32, tx: &Value, txf: &TxFields) {
    let log = invariants::take_enforced();
    if log.is_empty() {
        return;
    }
    let hash = tx["hash"].as_str().unwrap_or("").to_uppercase();
    let inner_ids = if txf.tx_type == "Batch" { crate::native_apply::batch_inner_ids(tx) } else { Vec::new() };
    let raws = if txf.tx_type == "Batch" { inner_txs(tx) } else { HashMap::new() };
    for e in log {
        batch.txs_checked += 1;
        let (id, ty, outer) = match e.inner {
            None => (hash.clone(), txf.tx_type.clone(), None),
            Some(i) => {
                let id = inner_ids.get(i).cloned().unwrap_or_default().to_uppercase();
                let ty = raws.get(&id).map(|f| f.tx_type.clone()).unwrap_or_default();
                (id, ty, Some(hash.as_str()))
            }
        };
        let first = batch.receipts.len();
        note(batch, seq, &id, &ty, &e.result, outer, &e.failures);
        note(batch, seq, &id, &ty, &e.result, outer, &e.claim_failures);
        let on_claim_from = first + e.failures.len();
        for (n, r) in batch.receipts[first..].iter_mut().enumerate() {
            r["enforced"] = json!(e.outcome);
            if first + n >= on_claim_from {
                r["on_claim"] = json!(true);
            }
        }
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
        let enforced = r["enforced"].as_str().map(|o| format!(" -> {o}")).unwrap_or_default();
        eprintln!("[invariants] #{seq} {} {} {}{enforced}: {} FAILED — {}", r["tx"].as_str().unwrap_or(""), r["type"].as_str().unwrap_or(""), r["result"].as_str().unwrap_or(""), name, r["why"].as_str().unwrap_or(""));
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
        "enabled": enabled(), "mode": invariants::mode().name(), "ledgers": l(&st.ledgers), "last_seq": l(&st.last_seq),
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
        ("xrpl_invariants_txs_checked_total", "Transactions the 32 invariant checks ran over (watch or enforce mode).", l(&st.txs_checked)),
        ("xrpl_invariants_failed_total", "Invariant checks that failed (an engine state rippled would refuse; enforced: the transaction was reset).", failed),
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
