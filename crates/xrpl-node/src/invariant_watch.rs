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
//! In watch mode the apply also runs the enforce-mode check log-only (`invariants::sandbox_shadow_on`,
//! `XRPL_INVARIANTS_SANDBOX`, on by default): `check_sandbox` over the apply's own sandbox, the code enforce mode would
//! run, which the record check here never exercises. [`check`] compares the two per transaction: the sandbox check's
//! failures and crashes are counted apart (`sandbox` in [`json`], receipts with `"source": "sandbox"`), and a
//! transaction where the two checks disagree (other checks failed or crashed, another result, or no sandbox check at
//! all) is a `"source": "disagree"` receipt. A watch soak showing 0/0/0 there is the evidence enforce needs.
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
    /// Watch mode's log-only sandbox check: the transactions it ran on, its failures and crashes per check, and the
    /// transactions where it and the record check disagreed.
    sandbox_checked: AtomicU64,
    sandbox_failed: Vec<AtomicU64>,
    sandbox_crashed: Vec<AtomicU64>,
    disagree: AtomicU64,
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
        sandbox_checked: AtomicU64::new(0),
        sandbox_failed: CATALOGUE.iter().map(|_| AtomicU64::new(0)).collect(),
        sandbox_crashed: CATALOGUE.iter().map(|_| AtomicU64::new(0)).collect(),
        disagree: AtomicU64::new(0),
        last: Mutex::new(None),
    })
}

/// One walk's findings, held until the writer keeps or drops the walk.
#[derive(Default)]
pub struct Batch {
    pub txs_checked: u64,
    /// Transactions watch mode's sandbox check ran on.
    pub sandbox_checked: u64,
    pub receipts: Vec<Value>,
    /// Transactions whose table reached [`TABLE_SIZE_LOG_MIN`] entries ([`note_table_size`]).
    pub sizes: Vec<Value>,
}

/// A transaction (or Batch inner) whose apply table reaches this many entries is logged, one line each in
/// `XRPL_TABLE_SIZE_LOG` (default `<data>/table_size.jsonl`): evidence for the 5,200-entry cap's count
/// (`kOversizeMetaDataCap`, Transactor.cpp:1732-1733 at 3.5.0; ours `post_apply::over_cap`). rippled's
/// `ApplyStateTable::size()` counts every insert, modify and erase in the table, an `update()` that changed nothing
/// included; ours counts the keys whose sandbox entry the transaction wrote (`invariants::table_size`). The line
/// carries that size, the record's AffectedNodes and the unchanged write-backs, so a transaction near the cap shows
/// how its count was made.
pub const TABLE_SIZE_LOG_MIN: usize = 3000;

/// [`TABLE_SIZE_LOG_MIN`]'s log for one settled transaction: from its record inputs, the table size is every key the
/// transactor wrote (`NodeChange::written`, threaded-only owner roots aside) and every key it wrote back unchanged.
pub fn note_table_size(batch: &mut Batch, seq: u32, tx: &Value, txf: &TxFields, tc: &crate::native_apply::TxChanges) {
    note_table_size_at(batch, seq, tx, txf, tc, TABLE_SIZE_LOG_MIN);
}

fn note_table_size_at(batch: &mut Batch, seq: u32, tx: &Value, txf: &TxFields, tc: &crate::native_apply::TxChanges, min: usize) {
    let size = |changes: &[xrpl_ledger::ledger::tx_meta::NodeChange], unchanged: &[Hash256]| -> usize {
        let mut keys: std::collections::HashSet<Hash256> = changes.iter().filter(|n| n.written).map(|n| n.key).collect();
        keys.extend(unchanged.iter().copied());
        keys.len()
    };
    let hash = tx["hash"].as_str().unwrap_or("").to_uppercase();
    let line = |id: &str, ty: &str, result: &str, outer: Option<&str>, n: usize, affected: usize, unchanged: usize| {
        let mut v = json!({
            "seq": seq, "tx": id, "type": ty, "result": result, "table_size": n, "affected_nodes": affected,
            "unchanged": unchanged, "cap": xrpl_ledger::ledger::post_apply::OVERSIZE_META_DATA_CAP,
        });
        if let Some(o) = outer {
            v["outer"] = json!(o);
        }
        v
    };
    let n = size(&tc.changes, &tc.unchanged);
    if n >= min {
        batch.sizes.push(line(&hash, &txf.tx_type, &tc.result, None, n, tc.changes.len(), tc.unchanged.len()));
    }
    if tc.inners.is_empty() {
        return;
    }
    let raws = inner_txs(tx);
    for inner in &tc.inners {
        let n = size(&inner.changes, &inner.unchanged);
        if n >= min {
            let id = inner.id.to_uppercase();
            let ty = raws.get(&id).map(|f| f.tx_type.clone()).unwrap_or_default();
            batch.sizes.push(line(&id, &ty, &inner.result, Some(&hash), n, inner.changes.len(), inner.unchanged.len()));
        }
    }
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
    // What the apply's log-only sandbox check found (watch mode), taken before anything else can apply.
    let mut shadow = if invariants::sandbox_shadow_on() { Some(invariants::take_shadow()) } else { None };
    let hash = tx["hash"].as_str().unwrap_or("").to_uppercase();
    if !enabled() || !(tc.result.starts_with("tes") || tc.result.starts_with("tec")) {
        if let Some(rest) = shadow {
            shadow_only(batch, seq, tx, txf, rest);
        }
        return;
    }
    let parent_close = Some(state.header.close_time);
    let mut overlay: HashMap<Hash256, Option<Value>> = HashMap::new();
    let failures = invariants::check_transaction(state, &overlay, &tc.changes, &tc.unchanged, txf, &tc.result, fee_drops, seq, parent_close);
    batch.txs_checked += 1;
    note(batch, seq, &hash, &txf.tx_type, &tc.result, None, &failures);
    if let Some(log) = shadow.as_mut() {
        compare(batch, seq, &hash, &txf.tx_type, &tc.result, None, &failures, take_entry(log, None));
    }
    if !tc.inners.is_empty() {
        // A Batch: each applied inner is checked as rippled checks it, as its own transaction (fee 0) over the view
        // the outer and the earlier inners left.
        invariants::fold_into(&mut overlay, &tc.changes);
        let raws = inner_txs(tx);
        let ids = crate::native_apply::batch_inner_ids(tx);
        for inner in &tc.inners {
            let Some(itxf) = raws.get(&inner.id.to_uppercase()) else { continue };
            if inner.result.starts_with("tes") || inner.result.starts_with("tec") {
                let f = invariants::check_transaction(state, &overlay, &inner.changes, &inner.unchanged, itxf, &inner.result, 0, seq, parent_close);
                batch.txs_checked += 1;
                let id = inner.id.to_uppercase();
                note(batch, seq, &id, &itxf.tx_type, &inner.result, Some(&hash), &f);
                if let Some(log) = shadow.as_mut() {
                    let position = ids.iter().position(|x| x.eq_ignore_ascii_case(&id));
                    let entry = position.and_then(|p| take_entry(log, Some(p)));
                    compare(batch, seq, &id, &itxf.tx_type, &inner.result, Some(&hash), &f, entry);
                }
            }
            invariants::fold_into(&mut overlay, &inner.changes);
        }
    }
    // Inners the sandbox check saw that no record holds (an AllOrNothing Batch rolled back after them): rippled checks
    // each inner in its own operator(), so their findings count, with nothing to compare.
    if let Some(rest) = shadow {
        shadow_only(batch, seq, tx, txf, rest);
    }
}

/// Take `inner`'s entry (None: the transaction itself) out of the shadow log.
fn take_entry(log: &mut Vec<invariants::Enforced>, inner: Option<usize>) -> Option<invariants::Enforced> {
    let i = log.iter().position(|e| e.inner == inner)?;
    Some(log.remove(i))
}

/// Watch mode, records off (or a result the record check skips): report what the apply's sandbox check found (`log`,
/// `invariants::take_shadow`), with nothing to compare it with.
pub fn shadow_only(batch: &mut Batch, seq: u32, tx: &Value, txf: &TxFields, log: Vec<invariants::Enforced>) {
    if log.is_empty() {
        return;
    }
    let hash = tx["hash"].as_str().unwrap_or("").to_uppercase();
    let inner_ids = if txf.tx_type == "Batch" { crate::native_apply::batch_inner_ids(tx) } else { Vec::new() };
    let raws = if txf.tx_type == "Batch" { inner_txs(tx) } else { HashMap::new() };
    for e in log {
        let (id, ty, outer) = match e.inner {
            None => (hash.clone(), txf.tx_type.clone(), None),
            Some(i) => {
                let id = inner_ids.get(i).cloned().unwrap_or_default().to_uppercase();
                let ty = raws.get(&id).map(|f| f.tx_type.clone()).unwrap_or_default();
                (id, ty, Some(hash.as_str()))
            }
        };
        batch.sandbox_checked += 1;
        note_source(batch, seq, &id, &ty, &e.result, outer, &e.failures, "sandbox");
    }
}

/// The two checks of one transaction side by side: the record check's `record` failures and the apply's sandbox check
/// (`sandbox`, None when it did not run). The sandbox check's own failures become `"source": "sandbox"` receipts;
/// a disagreement (a check failing or crashing in one and not the other, another result, or no sandbox check at all)
/// one `"source": "disagree"` receipt.
#[allow(clippy::too_many_arguments)]
fn compare(
    batch: &mut Batch,
    seq: u32,
    id: &str,
    ty: &str,
    result: &str,
    outer: Option<&str>,
    record: &[invariants::Failure],
    sandbox: Option<invariants::Enforced>,
) {
    let names = |f: &[invariants::Failure]| -> Vec<String> {
        let mut v: Vec<String> = f.iter().map(|x| if x.crashed { format!("{} (crashed)", x.check) } else { x.check.to_string() }).collect();
        v.sort();
        v
    };
    let why = match &sandbox {
        None => Some(format!("record check [{}]; no sandbox check ran", names(record).join(", "))),
        Some(e) => {
            batch.sandbox_checked += 1;
            note_source(batch, seq, id, ty, &e.result, outer, &e.failures, "sandbox");
            let (r, s) = (names(record), names(&e.failures));
            (r != s || e.result != result).then(|| format!("record check {result} [{}]; sandbox check {} [{}]", r.join(", "), e.result, s.join(", ")))
        }
    };
    if let Some(why) = why {
        let mut r = json!({
            "seq": seq, "tx": id, "type": ty, "result": result,
            "check": "record_vs_sandbox", "why": why, "crashed": false, "source": "disagree",
        });
        if let Some(o) = outer {
            r["outer"] = json!(o);
        }
        batch.receipts.push(r);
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

/// [`note`], each receipt marked with where it comes from (`"source": "sandbox"`: watch mode's sandbox check).
#[allow(clippy::too_many_arguments)]
fn note_source(batch: &mut Batch, seq: u32, hash: &str, tx_type: &str, result: &str, outer: Option<&str>, failures: &[invariants::Failure], source: &str) {
    let first = batch.receipts.len();
    note(batch, seq, hash, tx_type, result, outer, failures);
    for r in &mut batch.receipts[first..] {
        r["source"] = json!(source);
    }
}

/// The kept walk's findings for ledger `seq`: count them, keep the newest, write the receipts.
pub fn publish(seq: u32, batch: Batch) {
    if !batch.sizes.is_empty() {
        for s in &batch.sizes {
            eprintln!("[invariants] #{seq} {} {} {}: table size {} (cap {}; AffectedNodes {}, unchanged {})", s["tx"].as_str().unwrap_or(""), s["type"].as_str().unwrap_or(""), s["result"].as_str().unwrap_or(""), s["table_size"], s["cap"], s["affected_nodes"], s["unchanged"]);
        }
        let path = std::env::var("XRPL_TABLE_SIZE_LOG").unwrap_or_else(|_| format!("{}/table_size.jsonl", crate::paths::data_dir()));
        append_jsonl(&path, &batch.sizes);
    }
    if !enabled() {
        return;
    }
    let st = stats();
    st.ledgers.fetch_add(1, Ordering::Relaxed);
    st.last_seq.store(u64::from(seq), Ordering::Relaxed);
    st.txs_checked.fetch_add(batch.txs_checked, Ordering::Relaxed);
    st.sandbox_checked.fetch_add(batch.sandbox_checked, Ordering::Relaxed);
    if batch.receipts.is_empty() {
        return;
    }
    for r in &batch.receipts {
        let name = r["check"].as_str().unwrap_or("");
        let source = r["source"].as_str().unwrap_or("record");
        if source == "disagree" {
            st.disagree.fetch_add(1, Ordering::Relaxed);
        } else if let Some(i) = CATALOGUE.iter().position(|e| e.name == name) {
            let crashed = r["crashed"].as_bool().unwrap_or(false);
            let (failed, crash) = if source == "sandbox" { (&st.sandbox_failed, &st.sandbox_crashed) } else { (&st.failed, &st.crashed) };
            if crashed { &crash[i] } else { &failed[i] }.fetch_add(1, Ordering::Relaxed);
        }
        let enforced = r["enforced"].as_str().map(|o| format!(" -> {o}")).unwrap_or_default();
        let label = if source == "record" { String::new() } else { format!(" [{source}]") };
        eprintln!("[invariants]{label} #{seq} {} {} {}{enforced}: {} FAILED — {}", r["tx"].as_str().unwrap_or(""), r["type"].as_str().unwrap_or(""), r["result"].as_str().unwrap_or(""), name, r["why"].as_str().unwrap_or(""));
    }
    if let Ok(mut l) = st.last.lock() {
        *l = batch.receipts.last().cloned();
    }
    log_receipts(&batch.receipts);
}

fn log_receipts(receipts: &[Value]) {
    let path = std::env::var("XRPL_INVARIANTS_LOG").unwrap_or_else(|_| format!("{}/invariants.jsonl", crate::paths::data_dir()));
    append_jsonl(&path, receipts);
}

/// Append at most 32 lines a ledger to `path`, while it is under 20 MB: one per check (or large transaction), so
/// something that fires on every transaction can't flood the disk.
fn append_jsonl(path: &str, lines: &[Value]) {
    if std::fs::metadata(path).map(|m| m.len() > 20 << 20).unwrap_or(false) {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        for r in lines.iter().take(32) {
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
        .map(|(i, e)| {
            json!({"name": e.name, "about": e.about, "ported": e.ported, "failed": l(&st.failed[i]), "crashed": l(&st.crashed[i]),
                   "sandbox_failed": l(&st.sandbox_failed[i]), "sandbox_crashed": l(&st.sandbox_crashed[i])})
        })
        .collect();
    let failed: u64 = st.failed.iter().map(l).sum();
    let crashed: u64 = st.crashed.iter().map(l).sum();
    json!({
        "enabled": enabled(), "mode": invariants::mode().name(), "ledgers": l(&st.ledgers), "last_seq": l(&st.last_seq),
        "txs_checked": l(&st.txs_checked), "failed": failed, "crashed": crashed,
        "sandbox": {
            "on": invariants::sandbox_shadow_on(), "txs_checked": l(&st.sandbox_checked),
            "failed": st.sandbox_failed.iter().map(l).sum::<u64>(), "crashed": st.sandbox_crashed.iter().map(l).sum::<u64>(),
            "disagree": l(&st.disagree),
        },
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
        ("xrpl_invariants_sandbox_txs_checked_total", "Transactions watch mode's log-only sandbox check (the enforce-mode code) ran over.", l(&st.sandbox_checked)),
        ("xrpl_invariants_sandbox_failed_total", "Invariant checks that failed in watch mode's sandbox check.", st.sandbox_failed.iter().map(l).sum::<u64>()),
        ("xrpl_invariants_sandbox_crashed_total", "Invariant checks that crashed in watch mode's sandbox check.", st.sandbox_crashed.iter().map(l).sum::<u64>()),
        ("xrpl_invariants_sandbox_disagree_total", "Transactions where the record check and the sandbox check disagreed.", l(&st.disagree)),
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

    /// The record check and the sandbox check side by side: the same findings agree; another check failing, a
    /// crash in one only, another result or a missing sandbox check is one disagreement receipt each. A published
    /// walk counts them apart from the record check's own.
    #[test]
    fn the_two_checks_disagree_when_their_findings_differ() {
        let f = |check: &'static str, crashed: bool| invariants::Failure { check, why: "w".into(), crashed };
        let entry = |result: &str, failures: Vec<invariants::Failure>| invariants::Enforced {
            inner: None,
            result: result.into(),
            failures,
            outcome: result.into(),
            claim_failures: Vec::new(),
        };
        let (a, b) = (CATALOGUE[1].name, CATALOGUE[2].name);
        let run = |record: Vec<invariants::Failure>, sandbox: Option<invariants::Enforced>| {
            let mut batch = Batch::default();
            compare(&mut batch, 9, "AB", "Payment", "tesSUCCESS", None, &record, sandbox);
            let n = |s: &str| batch.receipts.iter().filter(|r| r["source"] == s).count();
            (batch.sandbox_checked, n("sandbox"), n("disagree"))
        };
        assert_eq!(run(vec![], Some(entry("tesSUCCESS", vec![]))), (1, 0, 0));
        assert_eq!(run(vec![f(a, false)], Some(entry("tesSUCCESS", vec![f(a, false)]))), (1, 1, 0));
        assert_eq!(run(vec![f(a, false)], Some(entry("tesSUCCESS", vec![f(b, false)]))), (1, 1, 1));
        assert_eq!(run(vec![f(a, false)], Some(entry("tesSUCCESS", vec![f(a, true)]))), (1, 1, 1), "a crash in one only");
        assert_eq!(run(vec![], Some(entry("tecPATH_DRY", vec![]))), (1, 0, 1), "another result");
        assert_eq!(run(vec![], None), (0, 0, 1), "no sandbox check ran");

        let before = (stats().disagree.load(Ordering::Relaxed), stats().sandbox_failed[1].load(Ordering::Relaxed), stats().failed[1].load(Ordering::Relaxed));
        let mut batch = Batch::default();
        compare(&mut batch, 9, "AB", "Payment", "tesSUCCESS", None, &[], Some(entry("tesSUCCESS", vec![f(a, false)])));
        std::env::set_var("XRPL_INVARIANTS_LOG", "/dev/null");
        publish(9, batch);
        let after = (stats().disagree.load(Ordering::Relaxed), stats().sandbox_failed[1].load(Ordering::Relaxed), stats().failed[1].load(Ordering::Relaxed));
        assert_eq!(after, (before.0 + 1, before.1 + 1, before.2), "the sandbox's failure is counted apart from the record check's");
        assert!(json()["sandbox"]["disagree"].as_u64().unwrap_or(0) >= 1);
        assert!(metrics_text().contains("xrpl_invariants_sandbox_disagree_total "));
    }

    /// The table size the log reports: the keys the transactor wrote (a threaded-only owner root aside) and the
    /// ones it wrote back unchanged, each once; logged only from the threshold up, and published to its own file.
    #[test]
    fn a_large_table_is_logged_with_how_it_was_counted() {
        use xrpl_ledger::ledger::tx_meta::{NodeChange, NodeKind};
        let node = |b: u8, written: bool| NodeChange {
            key: Hash256([b; 32]),
            kind: NodeKind::Modified,
            before: Some(json!({})),
            after: json!({}),
            written,
            thread_from: None,
        };
        let tc = crate::native_apply::TxChanges {
            result: "tesSUCCESS".into(),
            mods: HashMap::new(),
            // 1 and 2 written, 3 threaded only; 2 is also an unchanged write-back that threading gave a node; 4 one
            // that has none.
            changes: vec![node(1, true), node(2, true), node(3, false)],
            delivered: None,
            inners: Vec::new(),
            unchanged: vec![Hash256([2; 32]), Hash256([4; 32])],
        };
        let txv = json!({"hash": "ab".repeat(32), "TransactionType": "Payment"});
        let txf = TxFields::from_json(&json!({"TransactionType": "Payment", "Account": "11".repeat(20), "Fee": "10", "Sequence": 1})).unwrap();
        let mut batch = Batch::default();
        note_table_size_at(&mut batch, 9, &txv, &txf, &tc, 4);
        assert!(batch.sizes.is_empty(), "3 is under 4");
        note_table_size_at(&mut batch, 9, &txv, &txf, &tc, 3);
        assert_eq!(batch.sizes.len(), 1);
        let s = &batch.sizes[0];
        assert_eq!((s["table_size"].as_u64(), s["affected_nodes"].as_u64(), s["unchanged"].as_u64()), (Some(3), Some(3), Some(2)));
        assert_eq!(s["cap"], 5200);
        let path = std::env::temp_dir().join(format!("table_size_test_{}.jsonl", std::process::id()));
        std::env::set_var("XRPL_TABLE_SIZE_LOG", &path);
        std::env::set_var("XRPL_INVARIANTS_LOG", "/dev/null");
        publish(9, batch);
        let written = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        assert_eq!(written.lines().count(), 1, "{written}");
        assert!(written.contains("\"table_size\":3"));
    }

    #[test]
    fn a_kept_walk_counts_its_failures_by_check() {
        let name = CATALOGUE[5].name;
        let before = stats().failed[5].load(Ordering::Relaxed);
        let batch = Batch {
            txs_checked: 3,
            sandbox_checked: 0,
            sizes: Vec::new(),
            receipts: vec![json!({"seq": 9, "tx": "AB", "type": "Payment", "result": "tesSUCCESS", "check": name, "why": "test", "crashed": false})],
        };
        std::env::set_var("XRPL_INVARIANTS_LOG", "/dev/null");
        publish(9, batch);
        assert_eq!(stats().failed[5].load(Ordering::Relaxed), before + 1);
    }
}
