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
//! all) is a `"source": "disagree"` receipt. A watch soak showing 0/0/0 there is the evidence enforce needs. Our
//! `tecUNSUPPORTED` placeholder (a transaction type the engine does not implement: fee and sequence only) is not
//! compared: the sandbox check never runs on it (`post_apply::enforce_invariants`), so it is not a disagreement.
//!
//! The sandbox and disagree receipts are written to their own file, `XRPL_INVARIANTS_SANDBOX_LOG` (default
//! `<data>/invariants_sandbox.jsonl`), under their own per-ledger cap and size stop, and printed under their own
//! per-ledger cap ([`PRINT_SANDBOX`]): however many there are, they never take a record-check receipt's place in
//! `invariants.jsonl` or on stderr. The `/api/engine` counters count every receipt, written or not.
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
    /// The newest record-check (or enforce-mode) receipt, and the newest sandbox / disagree one.
    last: Mutex<Option<Value>>,
    last_sandbox: Mutex<Option<Value>>,
}

impl Stats {
    fn new() -> Stats {
        Stats {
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
            last_sandbox: Mutex::new(None),
        }
    }
}

fn stats() -> &'static Stats {
    static S: OnceLock<Stats> = OnceLock::new();
    S.get_or_init(Stats::new)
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
    if let Some(log) = shadow.as_mut().filter(|_| sandbox_checks(&tc.result)) {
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
                if let Some(log) = shadow.as_mut().filter(|_| sandbox_checks(&inner.result)) {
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

/// Whether watch mode's sandbox check runs on a filed `result`, as `post_apply::enforce_invariants` decides it: not on
/// our `tecUNSUPPORTED` placeholder (native_apply's and dispatch's unsupported branch files the fee claim without
/// it). Such a transaction has no sandbox entry to compare, and its missing entry is no disagreement.
fn sandbox_checks(result: &str) -> bool {
    result != xrpl_ledger::ledger::transactor::TxResult::Unsupported.code_str()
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

/// Receipts printed to stderr per ledger: the record check's (enforce mode's too), and apart from them watch mode's
/// sandbox and disagree ones. The rest of a ledger's receipts are one summary line; every one is counted.
pub const PRINT_RECORD: usize = 32;
pub const PRINT_SANDBOX: usize = 4;

/// Where a receipt comes from: `record` (the record check, or enforce mode's), `sandbox` or `disagree`.
fn source_of(r: &Value) -> &str {
    r["source"].as_str().unwrap_or("record")
}

/// The files [`publish`] writes.
struct Logs {
    /// Record-check (and enforce-mode) receipts: `XRPL_INVARIANTS_LOG`, default `<data>/invariants.jsonl`.
    record: String,
    /// Watch mode's sandbox and disagree receipts: `XRPL_INVARIANTS_SANDBOX_LOG`, default
    /// `<data>/invariants_sandbox.jsonl`.
    sandbox: String,
    /// [`TABLE_SIZE_LOG_MIN`]'s lines: `XRPL_TABLE_SIZE_LOG`, default `<data>/table_size.jsonl`.
    sizes: String,
}

impl Logs {
    fn from_env() -> Logs {
        let at = |var: &str, name: &str| std::env::var(var).unwrap_or_else(|_| format!("{}/{name}", crate::paths::data_dir()));
        Logs {
            record: at("XRPL_INVARIANTS_LOG", "invariants.jsonl"),
            sandbox: at("XRPL_INVARIANTS_SANDBOX_LOG", "invariants_sandbox.jsonl"),
            sizes: at("XRPL_TABLE_SIZE_LOG", "table_size.jsonl"),
        }
    }
}

/// The kept walk's findings for ledger `seq`: count them, keep the newest, write the receipts.
pub fn publish(seq: u32, batch: Batch) {
    publish_with(stats(), &Logs::from_env(), seq, batch);
}

fn publish_with(st: &Stats, logs: &Logs, seq: u32, batch: Batch) {
    if !batch.sizes.is_empty() {
        for s in &batch.sizes {
            eprintln!("[invariants] #{seq} {} {} {}: table size {} (cap {}; AffectedNodes {}, unchanged {})", s["tx"].as_str().unwrap_or(""), s["type"].as_str().unwrap_or(""), s["result"].as_str().unwrap_or(""), s["table_size"], s["cap"], s["affected_nodes"], s["unchanged"]);
        }
        append_jsonl(&logs.sizes, &batch.sizes);
    }
    if !enabled() {
        return;
    }
    st.ledgers.fetch_add(1, Ordering::Relaxed);
    st.last_seq.store(u64::from(seq), Ordering::Relaxed);
    st.txs_checked.fetch_add(batch.txs_checked, Ordering::Relaxed);
    st.sandbox_checked.fetch_add(batch.sandbox_checked, Ordering::Relaxed);
    if batch.receipts.is_empty() {
        return;
    }
    // Every receipt is counted; the printing is capped per source ([`PRINT_RECORD`], [`PRINT_SANDBOX`]).
    let (mut printed_record, mut printed_sandbox) = (0usize, 0usize);
    let mut unprinted: HashMap<&str, u64> = HashMap::new();
    for r in &batch.receipts {
        let name = r["check"].as_str().unwrap_or("");
        let source = source_of(r);
        if source == "disagree" {
            st.disagree.fetch_add(1, Ordering::Relaxed);
        } else if let Some(i) = CATALOGUE.iter().position(|e| e.name == name) {
            let crashed = r["crashed"].as_bool().unwrap_or(false);
            let (failed, crash) = if source == "sandbox" { (&st.sandbox_failed, &st.sandbox_crashed) } else { (&st.failed, &st.crashed) };
            if crashed { &crash[i] } else { &failed[i] }.fetch_add(1, Ordering::Relaxed);
        }
        let (printed, cap) = if source == "record" { (&mut printed_record, PRINT_RECORD) } else { (&mut printed_sandbox, PRINT_SANDBOX) };
        if *printed >= cap {
            *unprinted.entry(source).or_default() += 1;
            continue;
        }
        *printed += 1;
        let enforced = r["enforced"].as_str().map(|o| format!(" -> {o}")).unwrap_or_default();
        let label = if source == "record" { String::new() } else { format!(" [{source}]") };
        eprintln!("[invariants]{label} #{seq} {} {} {}{enforced}: {} FAILED — {}", r["tx"].as_str().unwrap_or(""), r["type"].as_str().unwrap_or(""), r["result"].as_str().unwrap_or(""), name, r["why"].as_str().unwrap_or(""));
    }
    if !unprinted.is_empty() {
        let n = |s: &str| unprinted.get(s).copied().unwrap_or(0);
        eprintln!(
            "[invariants] #{seq}: {} more receipts not printed (record {}, sandbox {}, disagree {}); all are counted in /api/engine",
            unprinted.values().sum::<u64>(),
            n("record"),
            n("sandbox"),
            n("disagree")
        );
    }
    let (record, sandbox): (Vec<&Value>, Vec<&Value>) = batch.receipts.iter().partition(|r| source_of(r) == "record");
    for (newest, slot) in [(record.last(), &st.last), (sandbox.last(), &st.last_sandbox)] {
        if let (Some(r), Ok(mut l)) = (newest, slot.lock()) {
            *l = Some((*r).clone());
        }
    }
    append_jsonl(&logs.record, record);
    append_jsonl(&logs.sandbox, sandbox);
}

/// The most lines [`append_jsonl`] writes to one file for one ledger, and the size past which it writes none.
pub const LOG_LINES_PER_LEDGER: usize = 32;
pub const LOG_MAX_BYTES: u64 = 20 << 20;

/// Append at most [`LOG_LINES_PER_LEDGER`] lines a ledger to `path`, while it is under [`LOG_MAX_BYTES`]: one per
/// check (or large transaction), so something that fires on every transaction can't flood the disk.
fn append_jsonl<'a>(path: &str, lines: impl IntoIterator<Item = &'a Value>) {
    let mut lines = lines.into_iter().peekable();
    if lines.peek().is_none() || std::fs::metadata(path).map(|m| m.len() > LOG_MAX_BYTES).unwrap_or(false) {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        for r in lines.take(LOG_LINES_PER_LEDGER) {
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
            "disagree": l(&st.disagree), "last": st.last_sandbox.lock().ok().and_then(|g| g.clone()),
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
        std::env::set_var("XRPL_INVARIANTS_SANDBOX_LOG", "/dev/null");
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
        std::env::set_var("XRPL_INVARIANTS_SANDBOX_LOG", "/dev/null");
        publish(9, batch);
        let written = std::fs::read_to_string(&path).unwrap_or_default();
        let _ = std::fs::remove_file(&path);
        assert_eq!(written.lines().count(), 1, "{written}");
        assert!(written.contains("\"table_size\":3"));
    }

    /// Watch mode's sandbox and disagree receipts have their own file, per-ledger cap and size stop: forty
    /// disagreements and five sandbox failures ahead of three record-check failures in one ledger leave all three
    /// record receipts in invariants.jsonl (the shared 32-line cap kept the first 32 and dropped them), and a
    /// sandbox file past its size stop does not stop the record file. Every receipt is counted either way, and the
    /// newest record receipt stays `last`.
    #[test]
    fn sandbox_receipts_never_displace_record_receipts() {
        let dir = std::env::temp_dir().join(format!("invariant_watch_sep_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let logs = Logs {
            record: dir.join("invariants.jsonl").to_string_lossy().into_owned(),
            sandbox: dir.join("invariants_sandbox.jsonl").to_string_lossy().into_owned(),
            sizes: dir.join("table_size.jsonl").to_string_lossy().into_owned(),
        };
        let receipt = |i: usize, source: Option<&str>, check: &str| {
            let mut r = json!({"seq": 9, "tx": format!("{i:064X}"), "type": "Payment", "result": "tesSUCCESS",
                               "check": check, "why": "test", "crashed": false});
            if let Some(s) = source {
                r["source"] = json!(s);
            }
            r
        };
        let (a, b) = (CATALOGUE[3].name, CATALOGUE[4].name);
        let mut receipts: Vec<Value> = (0..40).map(|i| receipt(i, Some("disagree"), "record_vs_sandbox")).collect();
        receipts.extend((40..45).map(|i| receipt(i, Some("sandbox"), a)));
        receipts.extend((45..48).map(|i| receipt(i, None, b)));
        let batch = || Batch { txs_checked: 48, sandbox_checked: 45, receipts: receipts.clone(), sizes: Vec::new() };
        let lines = |p: &str| std::fs::read_to_string(p).unwrap_or_default().lines().map(|l| serde_json::from_str::<Value>(l).unwrap()).collect::<Vec<_>>();
        let st = Stats::new();
        invariants::with_mode(Mode::Watch, || publish_with(&st, &logs, 9, batch()));
        let rec = lines(&logs.record);
        assert_eq!(rec.len(), 3, "the three record receipts, none displaced");
        assert!(rec.iter().all(|r| r.get("source").is_none() && r["check"] == b));
        let side = lines(&logs.sandbox);
        assert_eq!(side.len(), LOG_LINES_PER_LEDGER, "the sandbox file's own cap");
        assert!(side.iter().all(|r| r["source"] == "disagree" || r["source"] == "sandbox"));
        let l = |x: &AtomicU64| x.load(Ordering::Relaxed);
        assert_eq!((l(&st.disagree), l(&st.sandbox_failed[3]), l(&st.failed[4])), (40, 5, 3), "every receipt counted");
        assert_eq!((l(&st.txs_checked), l(&st.sandbox_checked)), (48, 45));
        assert_eq!(st.last.lock().unwrap().as_ref().map(|r| r["tx"].clone()), Some(json!(format!("{:064X}", 47))));
        assert_eq!(st.last_sandbox.lock().unwrap().as_ref().map(|r| r["source"].clone()), Some(json!("sandbox")));

        // The sandbox file past its size stop: nothing more goes there, the record file still gets its receipts.
        std::fs::OpenOptions::new().append(true).open(&logs.sandbox).unwrap().set_len(LOG_MAX_BYTES + 1).unwrap();
        invariants::with_mode(Mode::Watch, || publish_with(&st, &logs, 10, batch()));
        assert_eq!(lines(&logs.record).len(), 6);
        assert_eq!(std::fs::metadata(&logs.sandbox).unwrap().len(), LOG_MAX_BYTES + 1);
        assert_eq!((l(&st.disagree), l(&st.sandbox_failed[3]), l(&st.failed[4])), (80, 10, 6), "still counted");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Our tecUNSUPPORTED placeholder files a fee claim the sandbox check never runs on (`enforce_invariants` skips
    /// it): it is not compared, so a missing sandbox entry is no disagreement there, where it is for a tesSUCCESS.
    #[test]
    fn an_unsupported_result_is_not_compared_with_the_sandbox_check() {
        use xrpl_ledger::ledger::header::LedgerHeader;
        let state = LedgerState::new_unverified(LedgerHeader {
            sequence: 199,
            total_coins: 100_000_000_000_000_000,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 0,
            close_time: 0,
            close_time_resolution: 10,
            close_flags: 0,
        });
        let txv = json!({"hash": "ab".repeat(32), "TransactionType": "Payment"});
        let txf = TxFields::from_json(&json!({"TransactionType": "Payment", "Account": "11".repeat(20), "Fee": "0", "Sequence": 1})).unwrap();
        let run = |result: &str| {
            let tc = crate::native_apply::TxChanges {
                result: result.into(),
                mods: HashMap::new(),
                changes: Vec::new(),
                delivered: None,
                inners: Vec::new(),
                unchanged: Vec::new(),
            };
            invariants::with_mode(Mode::Watch, || {
                invariants::with_sandbox_shadow(true, || {
                    let _ = invariants::take_shadow();
                    let mut batch = Batch::default();
                    check(&mut batch, &state, 200, &txv, &txf, &tc, 0);
                    let disagree = batch.receipts.iter().filter(|r| r["source"] == "disagree").count();
                    (batch.txs_checked, batch.sandbox_checked, disagree)
                })
            })
        };
        assert_eq!(run("tecUNSUPPORTED"), (1, 0, 0));
        assert_eq!(run("tesSUCCESS"), (1, 0, 1), "a tesSUCCESS with no sandbox entry is a disagreement");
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
        std::env::set_var("XRPL_INVARIANTS_SANDBOX_LOG", "/dev/null");
        publish(9, batch);
        assert_eq!(stats().failed[5].load(Ordering::Relaxed), before + 1);
    }
}
