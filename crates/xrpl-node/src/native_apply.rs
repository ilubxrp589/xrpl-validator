//! native_apply — the native engine's per-tx apply core plus the
//! ledger-level helpers (skip list, canonical re-spelling), shared verbatim
//! by `state_replay` (the offline proof) and `native_shadow` (the in-process
//! Stage 4 leg). One implementation, two harnesses: what the replay proved
//! byte-for-byte is exactly what the shadow leg runs.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};
use xrpl_core::types::Hash256;
use xrpl_ledger::ledger::keylet;
use xrpl_ledger::ledger::sandbox::{Sandbox, SandboxChanges, SandboxEntry};
use xrpl_ledger::ledger::state::LedgerState;
use xrpl_ledger::ledger::transactor::{apply_common, TxFields, TxResult};
use xrpl_ledger::shamap::hash::{sha512_half, sha512_half_prefixed, HASH_PREFIX_TRANSACTION_ID};
use xrpl_ledger::tx::dispatch::get_transactor;

/// The longest record the transaction tree can file: rippled's `Serializer::kMaxValueOfLengthFor3ByteHeader`.
pub use xrpl_ledger::shamap::tx_tree::MAX_VL_LENGTH;

pub fn decode_address(addr: &str) -> Option<[u8; 20]> {
    const ALPHABET: &[u8] = b"rpshnaf39wBUDNEGHJKLM4PQRST7VWXYZ2bcdeCg65jkm8oFqi1tuvAxyz";
    let mut n: Vec<u8> = vec![0];
    for ch in addr.bytes() {
        let carry = ALPHABET.iter().position(|&c| c == ch)?;
        let mut c = carry;
        for byte in n.iter_mut().rev() {
            c += (*byte as usize) * 58;
            *byte = (c & 0xFF) as u8;
            c >>= 8;
        }
        while c > 0 {
            n.insert(0, (c & 0xFF) as u8);
            c >>= 8;
        }
    }
    let leading = addr.bytes().take_while(|&b| b == b'r').count();
    let mut result = vec![0u8; leading];
    result.extend_from_slice(&n);
    if result.len() < 25 {
        return None;
    }
    let mut id = [0u8; 20];
    id.copy_from_slice(&result[1..21]);
    Some(id)
}

/// Recursively rewrite any base58 classic-address string (`r…`) to 20-byte
/// hex — the native engine's account-field convention. Defect B's whole
/// story: the offline worlds (snapshot loader, probe hydration) always ran
/// this pass, the live mirror didn't, and every hex-only field parser
/// (check.rs parse_account_id and kin) read r-addresses as ABSENT —
/// tecNO_PERMISSION storms on ledgers the replay proves byte-perfect.
pub fn hexify_addresses(v: &mut Value) {
    match v {
        Value::String(s) => {
            if s.starts_with('r') && s.len() >= 25 && s.len() <= 40 {
                if let Some(id) = decode_address(s) {
                    *v = json!(hex::encode(id));
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(hexify_addresses),
        Value::Object(m) => m.values_mut().for_each(hexify_addresses),
        _ => {}
    }
}

pub fn build_txfields(txjson: &Value) -> Option<TxFields> {
    TxFields::from_json(txjson)
}

/// Native per-tx apply — identical branching to differential_probe's copy
/// (which mirrors apply.rs::apply_transaction_set). Returns (ter, mods).
/// One transaction's verdict and its finished sandbox.
type Applied = (String, xrpl_ledger::ledger::sandbox::SandboxChanges);

fn with_changes(code: String, sb: Sandbox) -> Applied {
    (code, sb.into_changes())
}

/// A result that is filed (tesSUCCESS or a claimed tec), after rippled's invariant step
/// (`xrpl_ledger::ledger::post_apply::enforce_invariants`; a no-op unless `XRPL_INVARIANTS=enforce`). A lone
/// transaction starts on an empty sandbox. When enforcing resets the transaction, REACHED_DO_APPLY becomes
/// whether rippled claims the original result under tapRETRY (`post_apply::claimed_under_retry`), so
/// `native_order::classify` keeps rippled's pass decision for tecINVARIANT_FAILED / tefINVARIANT_FAILED: the
/// checks run after `canApply`, which the original result decided.
///
/// A tecINVARIANT_FAILED the transactor itself returned (BookStep's AMM product check, fixAMMOverflowOffer) is an
/// ordinary doApply tec, retried under tapRETRY: REACHED_DO_APPLY is cleared for it, since `classify` now reads a
/// set flag on tecINVARIANT_FAILED as "claimed under tapRETRY".
fn filed(tx: &TxFields, r: TxResult, mut sb: Sandbox) -> Applied {
    use xrpl_ledger::ledger::post_apply;
    let (out, reset) = post_apply::enforce_invariants(tx, &mut sb, &HashMap::new(), r, None);
    if reset {
        reset_after_can_apply(post_apply::claimed_under_retry(r.code_str(), REACHED_DO_APPLY.with(|d| d.get())));
    } else if out == TxResult::InvariantFailed {
        REACHED_DO_APPLY.with(|d| d.set(false));
    }
    with_changes(out.code_str().to_string(), sb)
}

/// [`filed`] for a Batch outer: rippled checks the outer on its own changes (fee, sequence or ticket,
/// AccountTxnID) before any inner runs (apply.cpp `applyTransaction`: the inners apply only after the outer's
/// `apply` returned tesSUCCESS), and each inner on its own inside `tx::batch` (`dispatch::apply_on_sandbox`).
/// Our Batch applies its inners inside the outer's sandbox, so the outer is checked on the sandbox it held when
/// the inners started (`batch::outer_changes`). A failure there resets the outer to a fee claim, and the inners
/// never ran: their records and log entries go.
fn filed_batch(tx: &TxFields, state: &LedgerState, sb: Sandbox) -> Applied {
    use xrpl_ledger::ledger::invariants::{self, Mode};
    use xrpl_ledger::ledger::post_apply;
    if invariants::mode() != Mode::Enforce {
        if invariants::sandbox_shadow_on() {
            shadow_batch_outer(tx, state, &sb);
        }
        return with_changes(TxResult::Success.code_str().to_string(), sb);
    }
    let Some(outer) = xrpl_ledger::tx::batch::outer_changes() else {
        return filed(tx, TxResult::Success, sb);
    };
    let inner_log = invariants::take_enforced();
    let mut own = Sandbox::new(state);
    own.restore_snapshot(outer);
    let (out, reset) = post_apply::enforce_invariants(tx, &mut own, &HashMap::new(), TxResult::Success, None);
    let outer_log = invariants::take_enforced();
    if !reset {
        // rippled's order: the outer's check, then each inner's.
        for e in outer_log.into_iter().chain(inner_log) {
            invariants::note_enforced(e);
        }
        return with_changes(TxResult::Success.code_str().to_string(), sb);
    }
    for e in outer_log {
        invariants::note_enforced(e);
    }
    xrpl_ledger::tx::batch::discard_inners();
    reset_after_can_apply(true);
    drop(sb);
    with_changes(out.code_str().to_string(), own)
}

/// Watch mode's log-only sandbox check of a Batch outer (`invariants::sandbox_shadow_on`), as [`filed_batch`]
/// enforces it: on the outer's own changes, its entry ahead of the inners' (rippled's order).
fn shadow_batch_outer(tx: &TxFields, state: &LedgerState, sb: &Sandbox) {
    use xrpl_ledger::ledger::{invariants, post_apply};
    let inner_log = invariants::take_shadow();
    match xrpl_ledger::tx::batch::outer_changes() {
        Some(outer) => {
            let mut own = Sandbox::new(state);
            own.restore_snapshot(outer);
            post_apply::shadow_check(tx, &own, &HashMap::new(), TxResult::Success, None);
        }
        None => post_apply::shadow_check(tx, sb, &HashMap::new(), TxResult::Success, None),
    }
    let outer_log = invariants::take_shadow();
    for e in outer_log.into_iter().chain(inner_log) {
        invariants::note_shadow(e);
    }
}

pub fn native_apply_one(state: &LedgerState, tx: &TxFields) -> (String, HashMap<Hash256, SandboxEntry>) {
    apply_bounded(state, tx)
}

/// [`apply_core`] with 3.5.0's bound on the record ([`bound_record`]), for the callers that keep no record:
/// the exact record is built only for a transaction whose changes could reach the bound ([`record_bound`]).
fn apply_bounded(state: &LedgerState, tx: &TxFields) -> (String, HashMap<Hash256, SandboxEntry>) {
    let (code, own) = apply_core(state, tx);
    if !may_reach_bound(state, tx, &code, &own) {
        return (code, own.mods);
    }
    // The threading stamps the record carries are as long whatever the id; the ledger built is the state's next.
    let hash = tx.fields.get("hash").and_then(Value::as_str).map_or_else(|| "0".repeat(64), str::to_uppercase);
    let seq = state.header.sequence + 1;
    let tc = changes_of(state, tx, &hash, seq, code, own);
    let tc = bound_record(state, tx, &hash, seq, tc);
    (tc.result, tc.mods)
}

/// rippled 3.5.0's bound on a transaction's record (A1 in ~/xrpl-ops/port350/final-vs-rc1.md; ungated, so it
/// holds on mainnet whatever the amendments once the network runs 3.5.0):
/// - `ApplyStateTable::apply` (src/libxrpl/ledger/ApplyStateTable.cpp:261-273) serializes the metadata
///   (`meta.addRaw(*sMeta, ter, to.txCount())`) before writing anything. Longer than
///   `Serializer::kMaxValueOfLengthFor3ByteHeader` (918,744 bytes, [`MAX_VL_LENGTH`]): nothing is written, and
///   the outcome says `metaDataTooLarge`.
/// - `Transactor::operator()` (src/libxrpl/tx/Transactor.cpp:1802-1828) then makes it a `tecOVERSIZE` fee claim
///   with `resetToFeeClaim` (:1485-1500, ours `post_apply::claim_and_recheck`): `reset` discards every change and
///   charges the fee and consumes the sequence or ticket again on a fresh view (:1399-1483, ours [`apply_common`]),
///   with no processPersistentChanges; the protocol invariants run again on the claim (`ProtocolOnly`: enforced
///   under `XRPL_INVARIANTS=enforce`, where a failure is `tefINVARIANT_FAILED` and nothing applies; otherwise
///   invariant_watch watches the record); the fee is destroyed again. Its record is built like any claim's: no
///   DeliveredAmount, the same TransactionIndex (the first apply wrote nothing, so `to.txCount()` did not move).
/// - If even the fee claim's record is too long: `tefTOO_BIG`, nothing applied.
///
/// Only a transaction that would have been applied gets here (rippled builds the record after `canApply`).
/// The length is the exact encoded record's, the bytes the transaction tree files: [`record_len`]. A Batch
/// outer's own record is its fee and sequence only; each inner is bounded on its own inside
/// `applyBatchTransactions` (apply.cpp:214-232), ours `tx::batch::bound_inner_record`, measured by
/// [`inner_record_len`].
///
/// The first application's REACHED_DO_APPLY is replaced by whether rippled would claim the tecOVERSIZE under
/// tapRETRY (`post_apply::claimed_under_retry`): always after a tesSUCCESS (the bound is checked after
/// `canApply`); after a claimed tec, exactly when that tec was claimed under tapRETRY (doApply's
/// tecOVERSIZE/tecKILLED/tecINCOMPLETE/tecEXPIRED, `close::ALWAYS_CLAIMED`), and AFTER_CAN_APPLY is set
/// ([`reset_after_can_apply`]). So `native_order::classify` keeps rippled's pass decisions, for the
/// tefINVARIANT_FAILED and tefTOO_BIG outcomes too ([`pass_flag`]).
fn bound_record(state: &LedgerState, tx: &TxFields, tx_hash_hex: &str, ledger_seq: u32, tc: TxChanges) -> TxChanges {
    use xrpl_ledger::ledger::invariants::{self, Enforced, Mode};
    use xrpl_ledger::ledger::post_apply;
    if tx.tx_type == "Batch" || !files_record(&tc.result) || !record_len(&tc).is_some_and(|n| n > MAX_VL_LENGTH) {
        return tc;
    }
    reset_after_can_apply(post_apply::claimed_under_retry(&tc.result, REACHED_DO_APPLY.with(|r| r.get())));
    // resetToFeeClaim(tecOVERSIZE, fee) on a fresh view: a lone transaction's entry is the empty sandbox. `fee` is
    // what the payer could pay of the Fee, as `reset` caps it.
    let entry = HashMap::new();
    let mut sb = Sandbox::new(state);
    let fee = post_apply::fee_of(tx, &sb, &entry);
    let mut claim_failures = Vec::new();
    let r = post_apply::claim_and_recheck(tx, &mut sb, &entry, TxResult::Oversize, fee, &mut claim_failures);
    if invariants::mode() == Mode::Enforce {
        invariants::note_enforced(Enforced {
            inner: None,
            result: TxResult::Oversize.code_str().to_string(),
            failures: Vec::new(),
            outcome: r.code_str().to_string(),
            claim_failures,
        });
    }
    // Transactor::reset: no account to charge is tefINTERNAL (Transactor.cpp:1403-1408); the claim failing its
    // ProtocolOnly re-check is tefINVARIANT_FAILED (:1496-1497). Either way nothing applies.
    if r != TxResult::Oversize {
        post_apply::drop_shadow(None);
        return not_applied(r.code_str());
    }
    // Watch mode's log-only check (post_apply::shadow_check) follows the reset: the record filed is the claim's.
    post_apply::replace_shadow(tx, &sb, &entry, r, None);
    let claim = changes_of(state, tx, tx_hash_hex, ledger_seq, r.code_str().to_string(), sb.into_changes());
    if record_len(&claim).is_some_and(|n| n > MAX_VL_LENGTH) {
        // Transactor.cpp:1819-1825: the fee claim's record does not fit either: nothing is charged or applied.
        post_apply::drop_shadow(None);
        return not_applied("tefTOO_BIG");
    }
    claim
}

/// A result whose transaction is filed with a record: tesSUCCESS or a claimed tec.
fn files_record(code: &str) -> bool {
    code.starts_with("tes") || code.starts_with("tec")
}

/// A result that applies nothing and files nothing.
fn not_applied(code: &str) -> TxChanges {
    TxChanges {
        result: code.to_string(),
        mods: HashMap::new(),
        changes: Vec::new(),
        delivered: None,
        inners: Vec::new(),
        unchanged: Vec::new(),
    }
}

/// The length of `tc`'s record as the transaction tree files it (rippled's `sMeta->getDataLength()`): the
/// encoded metadata object. Its TransactionIndex is a UInt32, as long whatever the position, so any index
/// measures it. None when the record does not encode (it is then refused at native_meta::record).
pub fn record_len(tc: &TxChanges) -> Option<usize> {
    crate::meta_check::encode(&crate::meta_check::our_meta(tc, 0)).ok().map(|b| b.len())
}

/// Whether `own`, what [`apply_core`] left for `code`, could give a record longer than the bound: the exact
/// record is built only then.
fn may_reach_bound(state: &LedgerState, tx: &TxFields, code: &str, own: &SandboxChanges) -> bool {
    tx.tx_type != "Batch" && files_record(code) && record_bound(state, own) > MAX_VL_LENGTH
}

/// An upper bound on the length of the record `own` gives (`post_apply::record_len_bound`, the estimate a Batch
/// inner's bound uses too): every object the transaction wrote, with its length in the base and after, and every
/// object it wrote back unchanged (`own.unchanged`: threading gives it FinalFields).
fn record_bound(state: &LedgerState, own: &SandboxChanges) -> usize {
    let base_len = |k: &Hash256| state.state_map.lookup(k).map_or(0, <[u8]>::len);
    let written = own.mods.iter().map(|(k, e)| {
        let before = base_len(k);
        let after = match e {
            SandboxEntry::Created(b) | SandboxEntry::Modified(b) => b.len(),
            SandboxEntry::Deleted => own.deleted_final.get(k).map_or(before, Vec::len),
        };
        (before, after)
    });
    xrpl_ledger::ledger::post_apply::record_len_bound(written, own.unchanged.iter().map(base_len))
}

/// What one transaction did, as its metadata will record it (independence tasks 2.2 and 2.4).
pub struct TxChanges {
    /// The result code ("tesSUCCESS", "tecPATH_DRY", ...).
    pub result: String,
    /// The modifications, unstamped: what [`native_apply_one`] returns.
    pub mods: HashMap<Hash256, SandboxEntry>,
    /// Each changed object with its content before and after (threading stamped), in key order; the
    /// threadOwners roots included.
    pub changes: Vec<xrpl_ledger::ledger::tx_meta::NodeChange>,
    /// The metadata's DeliveredAmount, on a tesSUCCESS of a type that records one (Payment, CheckCash,
    /// AccountDelete; `ctx_.deliver`).
    pub delivered: Option<Value>,
    /// A Batch outer's applied inners, each with its own metadata's inputs (`changes` is then the outer's own:
    /// its fee and sequence). Empty for any other transaction.
    pub inners: Vec<InnerChanges>,
    /// Keys the transactor wrote back unchanged: no metadata, but rippled's apply table still holds them, so its
    /// invariant checks visit them (ApplyStateTable::visit). The invariant runner adds them back.
    pub unchanged: Vec<Hash256>,
}

/// One applied Batch inner: its id, result, changes and delivered amount. Its metadata names the outer as
/// ParentBatchID.
pub struct InnerChanges {
    pub id: String,
    pub result: String,
    pub changes: Vec<xrpl_ledger::ledger::tx_meta::NodeChange>,
    pub delivered: Option<Value>,
    /// As [`TxChanges::unchanged`], for this inner.
    pub unchanged: Vec<Hash256>,
}

/// [`native_apply_one`], plus what the transaction changed object by object, each with its content before
/// and after, and what it delivered: the inputs of its metadata. `tx_hash_hex` and `ledger_seq` (the ledger
/// being built) stamp the threading. A Batch outer comes back with its own changes and each applied inner's.
/// Bounded as rippled 3.5.0 bounds a record ([`bound_record`]).
pub fn native_apply_one_changes(state: &LedgerState, tx: &TxFields, tx_hash_hex: &str, ledger_seq: u32) -> TxChanges {
    let (result, own) = apply_core(state, tx);
    let check = may_reach_bound(state, tx, &result, &own);
    let tc = changes_of(state, tx, tx_hash_hex, ledger_seq, result, own);
    if check {
        bound_record(state, tx, tx_hash_hex, ledger_seq, tc)
    } else {
        tc
    }
}

/// The record inputs of what [`apply_core`] gave (`result`, `own`): the body of [`native_apply_one_changes`].
/// Reads this thread's delivered amount and, for a Batch, its views.
fn changes_of(state: &LedgerState, tx: &TxFields, tx_hash_hex: &str, ledger_seq: u32, result: String, own: SandboxChanges) -> TxChanges {
    let delivered = xrpl_ledger::tx::take_delivered()
        .filter(|_| result == "tesSUCCESS" && matches!(tx.tx_type.as_str(), "Payment" | "CheckCash" | "AccountDelete"));
    if tx.tx_type == "Batch" {
        if let Some(views) = xrpl_ledger::tx::batch::take_views() {
            let results = xrpl_ledger::tx::batch::inner_results();
            let ids = batch_inner_ids(&tx.fields);
            let (changes, inners) = batch_changes(state, tx_hash_hex, ledger_seq, &views, &ids, &results);
            return TxChanges { result, mods: own.mods, changes, delivered: None, inners, unchanged: Vec::new() };
        }
    }
    let mut stamped = own.mods.clone();
    xrpl_ledger::ledger::threading::stamp_threading(&mut stamped, &|k| state.read_json(k), tx_hash_hex, ledger_seq);
    let changes = xrpl_ledger::ledger::tx_meta::node_changes(state, &stamped, &own);
    let mut unchanged: Vec<Hash256> = own.unchanged.iter().copied().collect();
    unchanged.sort_unstable_by_key(|h| h.0);
    TxChanges { result, mods: own.mods, changes, delivered, inners: Vec::new(), unchanged }
}

/// A Batch's metadata inputs (rippled's applyBatchTransactions): the outer applied first, over the parent
/// state, then each inner over the batch view the outer and the earlier inners left, each threaded with its
/// own id. The view each one starts on is kept STAMPED, so an inner sees the earlier applications' threading
/// as rippled's does.
fn batch_changes(
    state: &LedgerState,
    outer_hash: &str,
    ledger_seq: u32,
    views: &xrpl_ledger::tx::batch::BatchViews,
    ids: &[String],
    results: &[String],
) -> (Vec<xrpl_ledger::ledger::tx_meta::NodeChange>, Vec<InnerChanges>) {
    use xrpl_ledger::ledger::sandbox::AUX_KEY;
    use xrpl_ledger::ledger::threading::{semantically_equal, stamp_threading};
    use xrpl_ledger::ledger::tx_meta::node_changes_over;
    let base = |k: &Hash256| state.read_json(k);
    let eff = |m: &HashMap<Hash256, SandboxEntry>, k: &Hash256| -> Option<Vec<u8>> {
        match m.get(k) {
            Some(SandboxEntry::Created(b)) | Some(SandboxEntry::Modified(b)) => Some(b.clone()),
            Some(SandboxEntry::Deleted) => None,
            None => base(k),
        }
    };
    // The outer: its own changes, as the sandbox held them when the inners started.
    let outer_own: HashMap<Hash256, SandboxEntry> = views
        .outer
        .iter()
        .filter(|(k, e)| **k != AUX_KEY && !matches!(e, SandboxEntry::Modified(b) if base(k).is_some_and(|p| semantically_equal(&p, b))))
        .map(|(k, e)| (*k, e.clone()))
        .collect();
    let mut stamped = outer_own.clone();
    stamp_threading(&mut stamped, &base, outer_hash, ledger_seq);
    let outer = node_changes_over(&base, &stamped, &SandboxChanges { mods: outer_own, ..Default::default() });
    let mut overlay: HashMap<Hash256, Option<Vec<u8>>> = HashMap::new();
    let lay = |overlay: &mut HashMap<Hash256, Option<Vec<u8>>>, m: &HashMap<Hash256, SandboxEntry>| {
        for (k, e) in m {
            overlay.insert(*k, match e {
                SandboxEntry::Created(b) | SandboxEntry::Modified(b) => Some(b.clone()),
                SandboxEntry::Deleted => None,
            });
        }
    };
    lay(&mut overlay, &stamped);
    let mut inners = Vec::new();
    for (i, v) in views.inners.iter().enumerate() {
        let (Some(id), Some(result)) = (ids.get(i), results.get(i)) else { continue };
        if v.before.is_empty() && v.after.is_empty() {
            continue; // never applied
        }
        let before_of = |k: &Hash256| -> Option<Vec<u8>> { overlay.get(k).cloned().unwrap_or_else(|| base(k)) };
        let threading = |b: &[u8]| -> Option<(Value, Value)> {
            let v: Value = serde_json::from_slice(b).ok()?;
            Some((v.get("PreviousTxnID")?.clone(), v.get("PreviousTxnLgrSeq")?.clone()))
        };
        // The sandbox holds no stamps: where the transactor kept the object's threading (`out` threads as the raw
        // `b` did), the inner's view carries the earlier applications' stamp instead. That includes an object an
        // earlier inner CREATED, which the sandbox holds with no threading at all (mainnet #107645179 1A229E1B: a
        // TrustSet inner's line, then a Payment inner's ModifiedNode with no PreviousTxnID), and an object a later
        // inner DELETES, whose FinalFields then named the threading from before the ledger (#107645214 94479AEC).
        let restamp = |k: &Hash256, b: &[u8], out: Vec<u8>| -> Vec<u8> {
            let t_raw = threading(b);
            let Some(t_view) = before_of(k).as_deref().and_then(threading) else { return out };
            if threading(&out) != t_raw || Some(&t_view) == t_raw.as_ref() {
                return out;
            }
            let Ok(mut ov) = serde_json::from_slice::<Value>(&out) else { return out };
            ov["PreviousTxnID"] = t_view.0;
            ov["PreviousTxnLgrSeq"] = t_view.1;
            serde_json::to_vec(&ov).unwrap_or(out)
        };
        let mut keys: Vec<Hash256> = v.before.keys().chain(v.after.keys()).filter(|k| **k != AUX_KEY).copied().collect();
        keys.sort_unstable_by_key(|h| h.0);
        keys.dedup();
        let mut own: HashMap<Hash256, SandboxEntry> = HashMap::new();
        let mut unchanged = HashSet::new();
        let mut deleted_final = v.deleted_final.clone();
        for k in keys {
            match (eff(&v.before, &k), eff(&v.after, &k)) {
                (None, Some(a)) => {
                    own.insert(k, SandboxEntry::Created(a));
                }
                (Some(b), None) => {
                    if let Some(f) = deleted_final.remove(&k) {
                        deleted_final.insert(k, restamp(&k, &b, f));
                    }
                    own.insert(k, SandboxEntry::Deleted);
                }
                // Erased and written again by this inner with no threading of its own: a fresh SLE to rippled
                // (ApplyStateTable::insert over an erased item), which `threadItem` then finds unthreaded, so the
                // ModifiedNode names no PreviousTxnID. Where the sandbox held the object unthreaded too (an earlier
                // inner created it) `restamp` could not tell it from one modified in place and gave it that inner's
                // stamp: Step 2 receipt #108499447 A8B4782985AB, an owner directory root an NFTokenAcceptOffer
                // inner emptied (its sell offer) and filled again (a new trust line). Different from the view even
                // when the content is the same, as the view's copy is threaded.
                (Some(_), Some(a)) if v.recreated.contains(&k) && threading(&a).is_none() => {
                    own.insert(k, SandboxEntry::Modified(a));
                }
                (Some(b), Some(a)) if !semantically_equal(&b, &a) => {
                    own.insert(k, SandboxEntry::Modified(restamp(&k, &b, a)));
                }
                // Written back as the inner found it (a Payment's destination, rippled's `view().update(sleDst)`):
                // no change, but rippled's inner table holds it as modified, so a threadOwners stamp before it gives
                // it FinalFields (`tx_meta::affected_node`). Mainnet #107920533 67F550DD42ED and #107920565
                // 60700BDAEF38: Batch inners redeem to the issuer and delete the line; the issuer's root had no
                // FinalFields in our record. A write of the same bytes over an earlier inner's entry leaves no trace
                // in the snapshots: the sandbox's log of the inner's writes names it (`InnerView::written`; Step 2
                // receipt #109310996 169DCBB75496, a second inner of one Batch paying the same issuer).
                (Some(_), Some(_)) if rewrote(&v.before, &v.after, &k) || v.written.contains(&k) => {
                    unchanged.insert(k);
                }
                _ => {}
            }
        }
        let mut st = own.clone();
        stamp_threading(&mut st, &before_of, id, ledger_seq);
        let mut unchanged_keys: Vec<Hash256> = unchanged.iter().copied().collect();
        unchanged_keys.sort_unstable_by_key(|h| h.0);
        let changes = node_changes_over(&before_of, &st, &SandboxChanges { mods: own, deleted_final, unchanged });
        lay(&mut overlay, &st);
        inners.push(InnerChanges { id: id.clone(), result: result.clone(), changes, delivered: v.delivered.clone(), unchanged: unchanged_keys });
    }
    (outer, inners)
}

/// The length of a Batch inner's record as the transaction tree would file it (rippled 3.5.0's per-inner bound,
/// `tx::batch::bound_inner_record`): the record [`batch_changes`] builds for the last inner in `q.views`, encoded
/// with its ParentBatchID (`meta_check::inner_meta`). Its TransactionIndex is a UInt32, as long at any position.
/// The record files the same bytes once the whole Batch is applied: an inner's record depends only on the outer
/// and the inners before it.
pub fn inner_record_len(q: &xrpl_ledger::tx::batch::InnerRecordQuery<'_>) -> Option<usize> {
    let (_, inners) = batch_changes(q.base, q.outer_hash, q.ledger_seq, q.views, q.ids, q.results);
    let want = q.ids.get(q.views.inners.len().checked_sub(1)?)?;
    let last = inners.last().filter(|i| &i.id == want)?;
    crate::meta_check::encode(&crate::meta_check::inner_meta(last, 0, q.outer_hash)).ok().map(|b| b.len())
}

/// Whether an inner wrote `k`: its sandbox entry after the inner holds other bytes than before it (or is new).
fn rewrote(before: &HashMap<Hash256, SandboxEntry>, after: &HashMap<Hash256, SandboxEntry>, k: &Hash256) -> bool {
    fn bytes(e: Option<&SandboxEntry>) -> Option<&Vec<u8>> {
        match e {
            Some(SandboxEntry::Created(b)) | Some(SandboxEntry::Modified(b)) => Some(b),
            _ => None,
        }
    }
    after.contains_key(k) && bytes(before.get(k)) != bytes(after.get(k))
}

thread_local! {
    /// Set when the transactor's doApply ran (independence 3.2): a tec from doApply and the same tec from
    /// preclaim fare differently under tapRETRY.
    static REACHED_DO_APPLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Set when the result is the post-canApply step's own ([`reset_after_can_apply`]): the invariant step's reset
    /// ([`filed`], [`filed_batch`]) or 3.5.0's record bound ([`bound_record`]). REACHED_DO_APPLY then says whether
    /// rippled claims the ORIGINAL result under tapRETRY.
    static AFTER_CAN_APPLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The post-canApply step replaced the result: mark it so, with whether rippled claims the original result under
/// tapRETRY (`post_apply::claimed_under_retry`), for [`pass_flag`].
fn reset_after_can_apply(claimed_under_retry: bool) {
    AFTER_CAN_APPLY.with(|a| a.set(true));
    REACHED_DO_APPLY.with(|d| d.set(claimed_under_retry));
}

/// Start a staged apply: neither flag set.
fn begin_staged() {
    REACHED_DO_APPLY.with(|r| r.set(false));
    AFTER_CAN_APPLY.with(|a| a.set(false));
}

/// The flag a staged apply reports beside `code`, `native_order::classify`'s `from_do_apply`:
/// - a tec: whether doApply returned it (rippled claims doApply's tecOVERSIZE / tecKILLED / tecINCOMPLETE /
///   tecEXPIRED even while a retry is certain; the same codes from preclaim wait, ledger::close), or for the
///   post-canApply step's tecINVARIANT_FAILED / tecOVERSIZE whether the original was claimed under tapRETRY;
/// - the post-canApply step's tefINVARIANT_FAILED / tefTOO_BIG: whether the original was claimed under tapRETRY.
///   Unset, rippled never got past `canApply` with the original in that pass, so `classify` lets it wait;
/// - any other tef: set. rippled fails a tef in every pass (apply.cpp:302 `applyTransaction`: `isTefFailure` →
///   Fail, at 3.4.1 and 3.5.0), and a tef from preflight, preclaim or a transactor comes from the transaction
///   itself, whatever the pass: AccountDelete's preclaim tefTOO_BIG past 1,000 directory entries
///   (AccountDelete.cpp:345-346 at 3.4.1) fails in the first pass, never waits as the record bound's does.
fn pass_flag(code: &str) -> bool {
    let reached = REACHED_DO_APPLY.with(|r| r.get());
    reached || (code.starts_with("tef") && !AFTER_CAN_APPLY.with(|a| a.get()))
}

/// [`native_apply_one`], plus its pass flag ([`pass_flag`]: chiefly whether the result came from the
/// transactor's doApply, rather than preflight, preclaim or the common checks).
pub fn native_apply_one_staged(state: &LedgerState, tx: &TxFields) -> (String, HashMap<Hash256, SandboxEntry>, bool) {
    begin_staged();
    let (code, mods) = apply_bounded(state, tx);
    let flag = pass_flag(&code);
    (code, mods, flag)
}

/// [`native_apply_one_changes`], plus its pass flag, as [`native_apply_one_staged`] reports it (the writer's own
/// order and passes with the records on, task 3.3).
pub fn native_apply_one_changes_staged(state: &LedgerState, tx: &TxFields, tx_hash_hex: &str, ledger_seq: u32) -> (TxChanges, bool) {
    begin_staged();
    let tc = native_apply_one_changes(state, tx, tx_hash_hex, ledger_seq);
    let flag = pass_flag(&tc.result);
    (tc, flag)
}

fn apply_core(state: &LedgerState, tx: &TxFields) -> Applied {
    xrpl_ledger::tx::reset_thread_state();
    xrpl_ledger::ledger::invariants::enforced_begin();
    // rippled 3.5.0 bounds each Batch inner's record inside the Batch (tx::batch); the record builder is ours.
    xrpl_ledger::tx::batch::set_inner_record_len(inner_record_len);
    // Number's mantissa scale for this transaction, from the ledger's amendments (rippled's
    // CurrentTransactionRulesGuard, Rules.cpp:35-74): Small unless SingleAssetVault or LendingProtocol is on.
    let _number_scale = xrpl_ledger::ledger::amendments::number_scale_guard(&Sandbox::new(state));
    let transactor = match get_transactor(&tx.tx_type) {
        Some(t) => t,
        None => {
            let mut sb = Sandbox::new(state);
            let r = apply_common(tx, &mut sb);
            if r.is_success() {
                return with_changes(TxResult::Unsupported.code_str().to_string(), sb);
            }
            return (r.code_str().to_string(), xrpl_ledger::ledger::sandbox::SandboxChanges::default());
        }
    };
    if xrpl_ledger::tx::dispatch::is_pseudo(&tx.tx_type) {
        let pf = transactor.preflight_in(tx, &Sandbox::new(state));
        if !pf.is_success() {
            return (pf.code_str().to_string(), xrpl_ledger::ledger::sandbox::SandboxChanges::default());
        }
        let mut sb = Sandbox::new(state);
        let applied = { REACHED_DO_APPLY.with(|r| r.set(true)); transactor.run(tx, &mut sb) };
        // A pseudo-transaction runs Transactor::operator() too (Change.cpp): the cap and the checks apply.
        if xrpl_ledger::ledger::post_apply::over_cap(&sb, &HashMap::new()) {
            let r = xrpl_ledger::ledger::post_apply::oversize_claim(tx, &mut sb, &HashMap::new());
            return if r.is_claimed() { filed(tx, r, sb) } else { not_filed(r) };
        }
        if applied.is_success() {
            return filed(tx, TxResult::Success, sb);
        }
        return (applied.code_str().to_string(), xrpl_ledger::ledger::sandbox::SandboxChanges::default());
    }
    // fixCleanup3_5_0's common preflight1 checks join the type's own here (ledger::preflight).
    let preflight = xrpl_ledger::ledger::preflight::run_preflight(&*transactor, tx, &Sandbox::new(state));
    if !preflight.is_success() {
        if preflight.is_claimed() {
            let mut sb = Sandbox::new(state);
            let common = xrpl_ledger::ledger::transactor::claim_common(tx, &mut sb);
            if common.is_success() {
                return filed(tx, preflight, sb);
            }
            return (common.code_str().to_string(), xrpl_ledger::ledger::sandbox::SandboxChanges::default());
        }
        return (preflight.code_str().to_string(), xrpl_ledger::ledger::sandbox::SandboxChanges::default());
    }
    let mut sb = Sandbox::new(state);
    // rippled's Transactor::preclaim runs the sequence / ticket / prior-tx /
    // LastLedgerSequence gates before the transactor's own (finding 312).
    // The state is the parent ledger's; the ledger being built is one on.
    let gate = xrpl_ledger::ledger::transactor::preclaim_common(tx, &sb, state.header.sequence + 1);
    if !gate.is_success() {
        return (gate.code_str().to_string(), xrpl_ledger::ledger::sandbox::SandboxChanges::default());
    }
    // rippled's checkPermission comes next (invokePreclaim, applySteps.cpp:188-190).
    // - A delegated transaction (sfDelegate) needs a Delegate object that grants its type, or
    //   granular permissions that admit it; else terNO_DELEGATE_PERMISSION, a retry, so it isn't
    //   applied.
    // - Until 10-13 only Batch inners ran it (tx/dispatch.rs); a standalone delegated
    //   transaction skipped it (the 3.3 NoAccount audit, A2).
    // - On a partial pre-state (a vector's, the probe's) a Delegate object that reads as missing
    //   may just not be loaded (campaign 22's delegated fixtures carry none). So the check refuses
    //   on a complete state (LedgerState::complete), or where the object is loaded and doesn't
    //   admit the transaction.
    let perm = xrpl_ledger::tx::delegate::check_delegate_permission(tx, &sb);
    if !perm.is_success() && (state.complete || delegate_loaded(tx, &sb)) {
        return (perm.code_str().to_string(), xrpl_ledger::ledger::sandbox::SandboxChanges::default());
    }
    // rippled's checkFee runs next, ahead of the transactor's own preclaim (invokePreclaim,
    // applySteps.cpp:204). A payer short of the Fee is tecINSUFF_FEE, claimed at what it holds
    // (Transactor::reset), or terINSUF_FEE_B, not applied, if it holds nothing.
    let fee = xrpl_ledger::ledger::transactor::check_fee(tx, &sb);
    if !fee.is_success() {
        if fee.is_claimed() {
            let common = xrpl_ledger::ledger::transactor::claim_common(tx, &mut sb);
            if common.is_success() {
                return filed(tx, fee, sb);
            }
            return (common.code_str().to_string(), xrpl_ledger::ledger::sandbox::SandboxChanges::default());
        }
        return (fee.code_str().to_string(), xrpl_ledger::ledger::sandbox::SandboxChanges::default());
    }
    let preclaim = transactor.preclaim(tx, &sb);
    if !preclaim.is_success() && !preclaim.is_claimed() {
        return (preclaim.code_str().to_string(), xrpl_ledger::ledger::sandbox::SandboxChanges::default());
    }
    if !preclaim.is_success() {
        let common = xrpl_ledger::ledger::transactor::claim_common(tx, &mut sb);
        if common.is_success() {
            return filed(tx, preclaim, sb);
        }
        return (common.code_str().to_string(), xrpl_ledger::ledger::sandbox::SandboxChanges::default());
    }
    let common = apply_common(tx, &mut sb);
    if !common.is_success() {
        return (common.code_str().to_string(), xrpl_ledger::ledger::sandbox::SandboxChanges::default());
    }
    let snap = sb.snapshot();
    // Finding 253: presence BEFORE do_apply is what rippled's stamp sees.
    let txn_id_armed = xrpl_ledger::ledger::transactor::account_txn_id_armed(tx, &sb);
    // Finding 390: a Batch outer stamps before its inners run.
    let early = xrpl_ledger::ledger::transactor::stamps_before_apply(tx);
    if early {
        xrpl_ledger::ledger::transactor::stamp_account_txn_id(tx, &mut sb, txn_id_armed);
    }
    let applied = { REACHED_DO_APPLY.with(|r| r.set(true)); transactor.run(tx, &mut sb) };
    // The 5,200-entry cap (Transactor.cpp:1604-1605 at 3.4.1, :1732-1733 at 3.5.0; ungated): counted on the
    // sandbox as doApply left it, whatever it returned, and a fee claim in every pass (post_apply). A Batch's
    // own table is its fee and sequence: its inners are capped one by one inside it.
    let own_table = if tx.tx_type == "Batch" { xrpl_ledger::tx::batch::outer_changes() } else { None };
    let over = match &own_table {
        Some(outer) => xrpl_ledger::ledger::invariants::table_size(&HashMap::new(), outer) > xrpl_ledger::ledger::post_apply::cap(),
        None => xrpl_ledger::ledger::post_apply::over_cap(&sb, &HashMap::new()),
    };
    if over {
        if tx.tx_type == "Batch" {
            xrpl_ledger::tx::batch::discard_inners();
        }
        let r = xrpl_ledger::ledger::post_apply::oversize_claim(tx, &mut sb, &HashMap::new());
        return if r.is_claimed() { filed(tx, r, sb) } else { not_filed(r) };
    }
    if applied.is_success() {
        // Success-only (Transactor.cpp:660; tec rolls the stamp back).
        if !early {
            xrpl_ledger::ledger::transactor::stamp_account_txn_id(tx, &mut sb, txn_id_armed);
        }
        if tx.tx_type == "Batch" {
            return filed_batch(tx, state, sb);
        }
        filed(tx, TxResult::Success, sb)
    } else if applied.is_claimed() {
        // tecEXPIRED keeps its NFTokenOffer / Credential erasures (finding 245,
        // rippled's processPersistentChanges) — same settlement as apply.rs.
        xrpl_ledger::ledger::post_apply::settle_claimed(tx, applied, &mut sb, snap);
        filed(tx, applied, sb)
    } else {
        (applied.code_str().to_string(), xrpl_ledger::ledger::sandbox::SandboxChanges::default())
    }
}

/// A result that applies nothing.
fn not_filed(r: TxResult) -> Applied {
    (r.code_str().to_string(), xrpl_ledger::ledger::sandbox::SandboxChanges::default())
}

/// Whether the transaction's Delegate object (Account → Delegate) is in the state. On a partial
/// pre-state, only a loaded object can refuse a delegated transaction (see apply_core).
pub fn delegate_loaded(tx: &TxFields, sb: &Sandbox) -> bool {
    tx.delegate().is_some_and(|d| sb.exists(&xrpl_ledger::ledger::keylet::delegate_key(&tx.account, &d)))
}

/// Re-spell engine-internal JSON into the canonical forms the binary codec
/// demands — now in the ledger crate (the engine hashes Batch inners with it).
pub use xrpl_ledger::ledger::canon::canon_for_encode;

/// Batch (BatchV1_1): rippled records every inner transaction as its own
/// ledger entry — own hash, own metadata carrying `ParentBatchID`, the
/// indices right after its outer — and applies it INSIDE the outer's
/// application (`applyBatchTransactions`). The native engine's
/// `BatchTransactor::do_apply` does the same, so inner entries are skipped
/// in the replay and their metadata is attributed to the outer.
pub struct BatchAttribution {
    /// Every entry to skip in the apply loop: it was applied inside its outer.
    pub skip: HashSet<String>,
    /// The ledger's OWN view of the link — outer hash to the inner hashes it
    /// FILED, in `TransactionIndex` order. Note what this cannot tell you: an
    /// inner that failed, or that a mode never reached, has no ledger entry
    /// and so appears nowhere here. Consumers that must line inner ids up with
    /// the engine's per-inner results or touched sets therefore use
    /// `batch_inner_ids`, which recomputes ALL of them from the outer's
    /// `RawTransactions`; this map remains the ledger-side cross-check.
    pub inners_of: HashMap<String, Vec<String>>,
}

pub fn batch_attribution(ordered: &[&Value]) -> BatchAttribution {
    let mut skip = HashSet::new();
    let mut inners_of: HashMap<String, Vec<String>> = HashMap::new();
    for tx in ordered {
        let flags = tx.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);
        let parent = tx["metaData"].get("ParentBatchID").and_then(|p| p.as_str());
        if flags & xrpl_ledger::tx::batch::TF_INNER_BATCH_TXN == 0 {
            continue;
        }
        // An inner is identified by the flag AND the link: a stray
        // tfInnerBatchTxn on a top-level tx is not somebody's inner.
        let Some(parent) = parent else { continue };
        let hash = tx["hash"].as_str().unwrap_or("").to_uppercase();
        skip.insert(hash.clone());
        inners_of.entry(parent.to_uppercase()).or_default().push(hash);
    }
    BatchAttribution { skip, inners_of }
}

/// A1, rippled 3.5.0's bound on a transaction's record ([`bound_record`]). A synthetic state makes the record
/// long the simple way: the two accounts of an XRP Payment carry long blobs (Domain, MessageKey), which every
/// ModifiedNode's FinalFields repeat. On mainnet it takes a transaction touching about a thousand objects (an
/// offer crossing, unfunded offers removed); the bound reads only the record's length, whatever makes it.
#[cfg(test)]
mod oversize_tests {
    use super::*;
    use xrpl_ledger::ledger::close::ApplyOutcome;
    use xrpl_ledger::ledger::header::LedgerHeader;

    const ALICE: [u8; 20] = [0x0A; 20];
    const BOB: [u8; 20] = [0x0B; 20];
    const FEE: u64 = 12;
    const PAID: u64 = 1_000_000;

    /// An account root carrying `domain` and `message_key` bytes of blob.
    fn root(account: [u8; 20], balance: u64, seq: u32, domain: usize, message_key: usize) -> Value {
        let mut v = json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode_upper(account), "Balance": balance.to_string(),
                           "Flags": 0, "OwnerCount": 0, "Sequence": seq, "PreviousTxnID": "5A".repeat(32), "PreviousTxnLgrSeq": 150});
        if domain > 0 {
            v["Domain"] = json!("AB".repeat(domain));
        }
        if message_key > 0 {
            v["MessageKey"] = json!("CD".repeat(message_key));
        }
        v
    }

    /// Ledger #200 is being built on #199, which holds Alice's and Bob's roots with blobs of the lengths given.
    fn state(alice: (usize, usize), bob: usize) -> LedgerState {
        state_with(100_000_000_000, alice, bob)
    }

    /// [`state`] with Alice holding `alice_balance` drops.
    fn state_with(alice_balance: u64, alice: (usize, usize), bob: usize) -> LedgerState {
        let mut state = LedgerState::new_unverified(LedgerHeader {
            sequence: 199,
            total_coins: 0,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 0,
            close_time: 0,
            close_time_resolution: 10,
            close_flags: 0,
        });
        for (account, v) in [(ALICE, root(ALICE, alice_balance, 7, alice.0, alice.1)), (BOB, root(BOB, 50_000_000, 1, bob, 0))] {
            state.state_map.insert(keylet::account_root_key(&account), v.to_string().into_bytes()).expect("insert");
        }
        state
    }

    fn payment() -> TxFields {
        TxFields {
            account: ALICE,
            tx_type: "Payment".to_string(),
            fee: FEE,
            sequence: 7,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: json!({"TransactionType": "Payment", "Account": hex::encode_upper(ALICE), "Destination": hex::encode_upper(BOB),
                           "Amount": PAID.to_string(), "Fee": FEE.to_string(), "Sequence": 7, "Flags": 0, "hash": "C1".repeat(32)}),
            inner_batch: false,
        }
    }

    fn at(mods: &HashMap<Hash256, SandboxEntry>, account: [u8; 20]) -> Option<Value> {
        match mods.get(&keylet::account_root_key(&account))? {
            SandboxEntry::Modified(b) | SandboxEntry::Created(b) => serde_json::from_slice(b).ok(),
            SandboxEntry::Deleted => None,
        }
    }

    /// Every way the engine applies one transaction, with its record when it keeps one: the staged apply without
    /// a record (the shadow with the records off), the staged one with (the live writer), and the plain ones.
    fn every_way(state: &LedgerState) -> (TxChanges, bool) {
        let tx = payment();
        let (code, mods, from_do_apply) = native_apply_one_staged(state, &tx);
        let (tc, from_do_apply_rec) = native_apply_one_changes_staged(state, &tx, &"C1".repeat(32), 200);
        assert_eq!((code.as_str(), from_do_apply), (tc.result.as_str(), from_do_apply_rec), "with and without the record");
        assert_eq!(writes(&mods), writes(&tc.mods), "with and without the record: the same writes");
        let (plain, plain_mods) = native_apply_one(state, &tx);
        assert_eq!((plain, writes(&plain_mods)), (code, writes(&mods)));
        (tc, from_do_apply)
    }

    /// Writes in a comparable form: key, kind, bytes, in key order.
    fn writes(mods: &HashMap<Hash256, SandboxEntry>) -> Vec<([u8; 32], u8, Vec<u8>)> {
        let mut v: Vec<_> = mods
            .iter()
            .map(|(k, e)| match e {
                SandboxEntry::Created(b) => (k.0, 0, b.clone()),
                SandboxEntry::Modified(b) => (k.0, 1, b.clone()),
                SandboxEntry::Deleted => (k.0, 2, Vec::new()),
            })
            .collect();
        v.sort();
        v
    }

    /// The exact record before the bound, and the bound's cheap estimate of it.
    fn unbounded(state: &LedgerState) -> (TxChanges, usize) {
        let tx = payment();
        let (code, own) = apply_core(state, &tx);
        let estimate = record_bound(state, &own);
        (changes_of(state, &tx, &"C1".repeat(32), 200, code, own), estimate)
    }

    fn encoded(tc: &TxChanges) -> Value {
        let bytes = crate::meta_check::encode(&crate::meta_check::our_meta(tc, 3)).expect("record encodes");
        xrpl_core::codec::decode::decode_transaction_binary(&bytes).expect("record decodes")
    }

    #[test]
    fn a_short_record_is_filed_as_it_is() {
        let s = state((16, 0), 16);
        let (raw, estimate) = unbounded(&s);
        assert!(estimate < MAX_VL_LENGTH, "the estimate leaves a short record alone: {estimate}");
        assert!(estimate >= record_len(&raw).expect("encodes"));
        let (tc, from_do_apply) = every_way(&s);
        assert_eq!(tc.result, "tesSUCCESS");
        assert!(from_do_apply);
        assert_eq!(at(&tc.mods, BOB).expect("Bob paid")["Balance"], json!((50_000_000 + PAID).to_string()));
        assert_eq!(tc.delivered, None, "a direct XRP payment records no DeliveredAmount (no ctx_.deliver)");
    }

    /// Measured, because it could be long, and under the bound: filed as it is.
    #[test]
    fn a_long_record_under_the_bound_is_filed_as_it_is() {
        let s = state((200_000, 0), 200_000);
        let (raw, estimate) = unbounded(&s);
        let len = record_len(&raw).expect("encodes");
        assert!(len > 400_000 && len <= MAX_VL_LENGTH, "{len}");
        assert!(estimate > MAX_VL_LENGTH && estimate >= len, "measured exactly: {estimate} vs {len}");
        let (tc, _) = every_way(&s);
        assert_eq!(tc.result, "tesSUCCESS");
        assert_eq!(record_len(&tc), Some(len));
        assert!(at(&tc.mods, BOB).is_some());
    }

    /// The record of the Payment is over 918,744 bytes: rippled 3.5.0 files a tecOVERSIZE fee claim, Alice's fee
    /// and sequence only, with its own short record; Bob is not paid.
    #[test]
    fn a_record_over_the_bound_is_a_tecoversize_fee_claim() {
        let s = state((300_000, 0), 700_000);
        let (raw, estimate) = unbounded(&s);
        assert_eq!(raw.result, "tesSUCCESS");
        let len = record_len(&raw).expect("encodes");
        assert!(len > MAX_VL_LENGTH && estimate >= len, "{len} {estimate}");

        let (tc, from_do_apply) = every_way(&s);
        assert_eq!(tc.result, "tecOVERSIZE");
        assert_eq!(tc.mods.len(), 1, "the fee claim alone: {:?}", tc.mods.keys().collect::<Vec<_>>());
        let alice = at(&tc.mods, ALICE).expect("Alice charged");
        assert_eq!(alice["Balance"], json!((100_000_000_000 - FEE).to_string()));
        assert_eq!(alice["Sequence"], json!(8));
        assert!(at(&tc.mods, BOB).is_none(), "Bob is not paid");
        assert_eq!(tc.delivered, None, "a claim records no DeliveredAmount");

        // The record is the claim's: it fits, names tecOVERSIZE and one node, Alice's.
        let len = record_len(&tc).expect("encodes");
        assert!(len > 300_000 && len <= MAX_VL_LENGTH, "{len}");
        let meta = encoded(&tc);
        let result = &meta["TransactionResult"];
        assert!(*result == json!("tecOVERSIZE") || *result == json!(145), "{result}");
        assert_eq!(crate::meta_check::result_code("tecOVERSIZE"), Some(145));
        assert_eq!(meta["TransactionIndex"], json!(3));
        assert!(meta.get("DeliveredAmount").is_none());
        assert_eq!(meta["AffectedNodes"].as_array().map(Vec::len), Some(1));

        // Claimed in every pass, as rippled claims it after canApply (a tesSUCCESS is always applicable).
        assert!(from_do_apply);
        for certain_retry in [true, false] {
            assert_eq!(crate::native_order::classify(&tc.result, certain_retry, from_do_apply), ApplyOutcome::Success);
        }
    }

    /// The fee claim's own record is over the bound too (Alice's root alone is longer): tefTOO_BIG, nothing
    /// charged, nothing applied.
    #[test]
    fn a_fee_claim_over_the_bound_is_tef_too_big() {
        let s = state((500_000, 450_000), 16);
        let (tc, from_do_apply) = every_way(&s);
        assert_eq!(tc.result, "tefTOO_BIG");
        assert!(tc.mods.is_empty() && tc.changes.is_empty());
        assert_eq!(crate::native_order::classify(&tc.result, false, from_do_apply), ApplyOutcome::Fail);
        assert_eq!(crate::native_order::classify(&tc.result, true, from_do_apply), ApplyOutcome::Fail, "a tesSUCCESS was applied");
        // After a tec that waits under tapRETRY, rippled never reaches the bound in that pass: tefTOO_BIG waits too,
        // and fails in the last pass (Transactor.cpp:1802-1828 runs after canApply).
        let tx = payment();
        let (_, own) = apply_core(&s, &tx);
        REACHED_DO_APPLY.with(|r| r.set(true));
        let tc = changes_of(&s, &tx, &"C1".repeat(32), 200, "tecPATH_DRY".to_string(), own);
        let out = bound_record(&s, &tx, &"C1".repeat(32), 200, tc);
        assert_eq!(out.result, "tefTOO_BIG");
        let fda = REACHED_DO_APPLY.with(|r| r.get());
        assert!(!fda, "tecPATH_DRY is not claimed under tapRETRY");
        assert_eq!(crate::native_order::classify(&out.result, true, fda), ApplyOutcome::Retry);
        assert_eq!(crate::native_order::classify(&out.result, false, fda), ApplyOutcome::Fail);
    }

    /// Under `XRPL_INVARIANTS=enforce` the fee claim the bound resets to is checked again (`resetToFeeClaim`'s
    /// ProtocolOnly pass, Transactor.cpp:1496-1497, through `post_apply::claim_and_recheck`): a claim that fails is
    /// tefINVARIANT_FAILED, nothing applied, and the log says the result checked was tecOVERSIZE. Alice's own
    /// balance is past the XRP supply, so the claim fails XRPBalanceChecks; the first apply is taken in watch mode,
    /// as if its own Full check had passed. A claim that passes is logged and filed.
    #[test]
    fn enforcing_rechecks_the_bounds_fee_claim() {
        use xrpl_ledger::ledger::invariants::{take_enforced, with_mode, Mode};
        let tx = payment();
        let unbounded = |s: &LedgerState| {
            let (code, own) = with_mode(Mode::Watch, || apply_core(s, &tx));
            assert_eq!(code, "tesSUCCESS");
            let tc = changes_of(s, &tx, &"C1".repeat(32), 200, code, own);
            assert!(record_len(&tc).is_some_and(|n| n > MAX_VL_LENGTH));
            tc
        };
        let bounded = |s: &LedgerState, m: Mode, original: &str, reached: bool| {
            let mut tc = unbounded(s);
            tc.result = original.to_string();
            with_mode(m, || {
                let _ = take_enforced();
                REACHED_DO_APPLY.with(|r| r.set(reached));
                let out = bound_record(s, &tx, &"C1".repeat(32), 200, tc);
                (out, take_enforced(), REACHED_DO_APPLY.with(|r| r.get()))
            })
        };
        let past_supply = state_with(100_000_000_000_000_000 + 1_000_000_000, (300_000, 0), 700_000);

        let (out, log, fda) = bounded(&past_supply, Mode::Enforce, "tesSUCCESS", true);
        assert_eq!(out.result, "tefINVARIANT_FAILED");
        assert!(out.mods.is_empty() && out.changes.is_empty(), "nothing applies");
        assert_eq!(log.len(), 1);
        assert_eq!((log[0].inner, log[0].result.as_str(), log[0].outcome.as_str()), (None, "tecOVERSIZE", "tefINVARIANT_FAILED"));
        assert!(log[0].failures.is_empty());
        assert!(log[0].claim_failures.iter().any(|f| f.check == "XRPBalanceChecks"), "{:?}", log[0].claim_failures.iter().map(|f| f.check).collect::<Vec<_>>());
        assert_eq!(crate::native_order::classify(&out.result, true, fda), ApplyOutcome::Fail, "the tesSUCCESS was applied");
        // A tec that waits under tapRETRY: the claim is never checked in that pass.
        let (out, _, fda) = bounded(&past_supply, Mode::Enforce, "tecPATH_DRY", true);
        assert_eq!(out.result, "tefINVARIANT_FAILED");
        assert_eq!(crate::native_order::classify(&out.result, true, fda), ApplyOutcome::Retry);
        assert_eq!(crate::native_order::classify(&out.result, false, fda), ApplyOutcome::Fail);

        // Watch mode does not enforce: the same claim is filed (invariant_watch reports it beside the record).
        let (out, log, _) = bounded(&past_supply, Mode::Watch, "tesSUCCESS", true);
        assert_eq!(out.result, "tecOVERSIZE");
        assert!(log.is_empty());

        // A claim that passes: filed, and logged as checked.
        let s = state((300_000, 0), 700_000);
        let (out, log, _) = bounded(&s, Mode::Enforce, "tesSUCCESS", true);
        assert_eq!(out.result, "tecOVERSIZE");
        assert_eq!(out.mods.len(), 1);
        assert_eq!(log.len(), 1);
        assert_eq!((log[0].result.as_str(), log[0].outcome.as_str()), ("tecOVERSIZE", "tecOVERSIZE"));
        assert!(log[0].claim_failures.is_empty());
    }

    /// A claimed tec is bounded only when rippled would have applied it, so the pass decision stays rippled's: a
    /// tec that waits under tapRETRY keeps waiting.
    #[test]
    fn the_pass_decision_after_a_bound_is_the_original_results() {
        let s = state((300_000, 0), 700_000);
        let tx = payment();
        for (code, reached, claimed_under_retry) in
            [("tecKILLED", true, true), ("tecPATH_DRY", true, false), ("tecEXPIRED", false, false), ("tecNO_DST", true, false)]
        {
            REACHED_DO_APPLY.with(|r| r.set(reached));
            let (_, own) = apply_core(&s, &tx);
            REACHED_DO_APPLY.with(|r| r.set(reached));
            let tc = changes_of(&s, &tx, &"C1".repeat(32), 200, code.to_string(), own);
            let out = bound_record(&s, &tx, &"C1".repeat(32), 200, tc);
            assert_eq!(out.result, "tecOVERSIZE");
            let fda = REACHED_DO_APPLY.with(|r| r.get());
            let expect = if claimed_under_retry { ApplyOutcome::Success } else { ApplyOutcome::Retry };
            assert_eq!(crate::native_order::classify(&out.result, true, fda), expect, "{code}");
            assert_eq!(crate::native_order::classify(&out.result, false, fda), ApplyOutcome::Success, "{code}");
        }
    }

    /// The bound's tefTOO_BIG through the staged applies themselves: a Payment to an account that does not exist,
    /// for less than the reserve, is a claimed tec (tecNO_DST_INSUF_XRP) that waits under tapRETRY; its fee claim's
    /// record (Alice's root alone) is over the bound, so it is tefTOO_BIG that waits too, and fails in the last
    /// pass. rippled never reaches the bound in a pass where the tec is not applied (Transactor.cpp:1802-1828 at
    /// 3.5.0 run after `canApply`).
    #[test]
    fn the_bounds_tef_too_big_after_a_waiting_tec_waits_through_the_staged_applies() {
        let s = state((500_000, 450_000), 16);
        let mut tx = payment();
        let carol = [0x0C; 20];
        tx.fields["Destination"] = json!(hex::encode_upper(carol));
        tx.fields["Amount"] = json!("1000");
        let (code, mods, flag) = native_apply_one_staged(&s, &tx);
        let (tc, flag_rec) = native_apply_one_changes_staged(&s, &tx, &"C1".repeat(32), 200);
        assert_eq!((code.as_str(), flag), (tc.result.as_str(), flag_rec), "with and without the record");
        assert_eq!(code, "tefTOO_BIG");
        assert!(mods.is_empty() && tc.changes.is_empty(), "nothing applied");
        assert!(!flag, "the original tec is not claimed under tapRETRY");
        assert_eq!(crate::native_order::classify(&code, true, flag), ApplyOutcome::Retry);
        assert_eq!(crate::native_order::classify(&code, false, flag), ApplyOutcome::Fail);
    }
}

/// AccountDelete's preclaim tefTOO_BIG (a 1,001st deletable owner-directory entry, AccountDelete.cpp:345-346 at
/// 3.4.1, :346-347 at 3.5.0) is not the record bound's: it fails in every pass, the first included (apply.cpp
/// `applyTransaction` fails any tef), and applies nothing: no fee, no sequence, no record.
#[cfg(test)]
mod account_delete_pass_tests {
    use super::*;
    use xrpl_ledger::ledger::close::ApplyOutcome;
    use xrpl_ledger::ledger::header::LedgerHeader;

    const ALICE: [u8; 20] = [0x01; 20];
    const BOB: [u8; 20] = [0x02; 20];

    /// Ledger #1001 on #1000: alice holds `n` tickets, 32 to an owner-directory page.
    fn state(n: usize) -> LedgerState {
        let mut st = LedgerState::new_unverified(LedgerHeader {
            sequence: 1000,
            total_coins: 100_000_000_000_000_000,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 10,
            close_time: 10,
            close_time_resolution: 10,
            close_flags: 0,
        });
        let mut put = |k: Hash256, v: Value| st.state_map.insert(k, v.to_string().into_bytes()).expect("insert");
        put(keylet::account_root_key(&ALICE), json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode(ALICE),
            "Balance": "1000000000000", "Sequence": 1, "OwnerCount": n, "TicketCount": n, "Flags": 0}));
        put(keylet::account_root_key(&BOB), json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode(BOB),
            "Balance": "1000000000", "Sequence": 1, "OwnerCount": 0, "Flags": 0}));
        let root = keylet::owner_dir_key(&ALICE);
        let keys: Vec<Hash256> = (0..n).map(|i| keylet::ticket_key(&ALICE, 10 + i as u32)).collect();
        for (i, k) in keys.iter().enumerate() {
            put(*k, json!({"LedgerEntryType": "Ticket", "Account": hex::encode(ALICE), "TicketSequence": 10 + i,
                           "OwnerNode": format!("{:x}", i / 32), "Flags": 0}));
        }
        let pages = n.div_ceil(32);
        for p in 0..pages {
            let idx: Vec<String> = keys.iter().skip(p * 32).take(32).map(|k| hex::encode_upper(k.0)).collect();
            let at = if p == 0 { root } else { keylet::dir_page_key(&root, p as u64) };
            put(at, json!({"LedgerEntryType": "DirectoryNode", "Owner": hex::encode(ALICE), "RootIndex": hex::encode_upper(root.0),
                           "Indexes": idx, "IndexNext": format!("{:x}", (p + 1) % pages),
                           "IndexPrevious": format!("{:x}", (p + pages - 1) % pages), "Flags": 0}));
        }
        st
    }

    fn delete() -> TxFields {
        TxFields {
            account: ALICE,
            tx_type: "AccountDelete".to_string(),
            fee: 200_000,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: json!({"TransactionType": "AccountDelete", "Account": hex::encode_upper(ALICE), "Destination": hex::encode_upper(BOB),
                           "Fee": "200000", "Sequence": 1, "Flags": 0, "hash": "AD".repeat(32)}),
            inner_batch: false,
        }
    }

    #[test]
    fn a_preclaim_tef_too_big_fails_in_every_pass() {
        let s = state(1001);
        let (code, mods, flag) = native_apply_one_staged(&s, &delete());
        let (tc, flag_rec) = native_apply_one_changes_staged(&s, &delete(), &"AD".repeat(32), 1001);
        assert_eq!((code.as_str(), flag), (tc.result.as_str(), flag_rec), "with and without the record");
        assert_eq!(code, "tefTOO_BIG");
        assert!(mods.is_empty() && tc.changes.is_empty() && tc.delivered.is_none(), "no fee, no sequence, no record");
        assert!(flag, "a preclaim tef is reported as failing in every pass");
        for certain_retry in [true, false] {
            assert_eq!(crate::native_order::classify(&code, certain_retry, flag), ApplyOutcome::Fail, "certain_retry {certain_retry}");
        }
        // 1,000 entries: deleted in the first pass.
        let s = state(1000);
        let (code, mods, flag) = native_apply_one_staged(&s, &delete());
        assert_eq!(code, "tesSUCCESS");
        assert!(matches!(mods.get(&keylet::account_root_key(&ALICE)), Some(SandboxEntry::Deleted)));
        assert_eq!(crate::native_order::classify(&code, true, flag), ApplyOutcome::Success);
    }
}

#[cfg(test)]
mod canon_tests {
    use super::*;

    /// decode → hexify → canon → encode must reproduce the canonical bytes —
    /// the exact chain the shadow mirror lives on (hydrate, reconcile,
    /// compare). Vectors are real mainnet entries captured 2026-08-31.
    fn roundtrip_exact(hex_str: &str) {
        let bytes = hex::decode(hex_str.trim()).expect("vector hex");
        let mut jv = xrpl_core::codec::decode::decode_transaction_binary(&bytes).expect("decodes");
        hexify_addresses(&mut jv);
        canon_for_encode(&mut jv);
        let out = xrpl_core::codec::encode::encode_transaction_json(&jv).expect("encodes");
        assert_eq!(hex::encode_upper(&out), hex::encode_upper(&bytes), "roundtrip differs");
    }

    /// The 386-of-19.8M hydrate-audit class: Credential entries were
    /// unencodable because "Subject" was missing from canon's ACCTS table
    /// (40-hex fed to the base58 address parser).
    #[test]
    fn credential_entries_roundtrip() {
        roundtrip_exact(include_str!("../tests/vectors/credential_plain.hex"));
        roundtrip_exact(include_str!("../tests/vectors/credential_uri_expiration.hex"));
    }

    /// A one-offer BookDirectory root (the 2026-08-31 RECONCILE-LEAK key
    /// class) — always round-tripped offline; pinned here so it stays true.
    #[test]
    fn book_directory_root_roundtrips() {
        roundtrip_exact(include_str!("../tests/vectors/book_directory_root.hex"));
    }
}

/// keylet::skip(seq): the every-65536-block LedgerHashes entry —
/// SHA512Half(0x0073 ‖ u32be(seq >> 16)) (rippled Indexes.cpp).
pub fn skip_every_key(seq: u32) -> Hash256 {
    let mut buf = Vec::with_capacity(6);
    buf.extend_from_slice(&[0x00, 0x73]);
    buf.extend_from_slice(&(seq >> 16).to_be_bytes());
    sha512_half(&buf)
}

/// Ledger::updateSkipList, on the JSON state: at close of ledger `target`,
/// push hash(target-1) into the rolling 256-entry list (trim front at 256),
/// and — when (target-1) & 0xff == 0 — append it to the every-256th entry
/// for the 65536-block too (no trim; it holds exactly 256 when full).
pub fn update_skip_list(
    state: &mut LedgerState,
    dirty: &mut HashSet<Hash256>,
    target: u32,
    parent_hash_hex: &str,
) {
    let prev = target - 1;
    let mut write = |key: Hash256, trim: bool| {
        // read_json: the replay keeps raw leaves (lazy decode) — a direct
        // state_map lookup would fail to parse and silently restart the
        // skip list from empty on every ledger.
        let mut obj = state
            .read_json(&key)
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .unwrap_or_else(|| {
                json!({
                    "LedgerEntryType": "LedgerHashes",
                    "Flags": 0,
                    "Hashes": [],
                    "index": hex::encode_upper(key.0),
                })
            });
        let hashes = obj["Hashes"].as_array().cloned().unwrap_or_default();
        let mut hashes = hashes;
        if trim && hashes.len() == 256 {
            hashes.remove(0);
        }
        hashes.push(json!(parent_hash_hex.to_uppercase()));
        obj["Hashes"] = json!(hashes);
        obj["LastLedgerSequence"] = json!(prev);
        let _ = state.state_map.insert(key, serde_json::to_vec(&obj).unwrap_or_default());
        dirty.insert(key);
    };
    if prev & 0xff == 0 {
        write(skip_every_key(prev), false);
    }
    write(keylet::skip_list_key(), true);
}

/// The transaction ids of a Batch outer's inner transactions, in
/// `RawTransactions` order — the native counterpart of leg A's
/// `xrpl_ffi::batch_inner_ids`. rippled files every inner in the ledger as a
/// transaction in its own right, under the ordinary transaction id
/// `SHA512Half("TXN\0" ‖ its serialization)`, so a leg holding only the
/// OUTER can still name its inner entries: `differential_probe`'s fixtures
/// carry `tx_json` with the metadata stripped, so no inner entry there has a
/// `ParentBatchID` for `batch_attribution` to read.
pub fn batch_inner_ids(outer: &Value) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for raw in outer.get("RawTransactions").and_then(|v| v.as_array()).into_iter().flatten() {
        // Any STObject wrapper, not only RawTransaction: before fixBatchV1_2
        // rippled seated and filed an inner under whichever it came in, and
        // the id hashes the inner alone (`tx::batch::raw_entry`).
        let Some((_, inner)) = xrpl_ledger::tx::batch::raw_entry(raw) else { continue };
        let mut v = inner.clone();
        // Idempotent on API-form JSON (addresses already base58): the
        // re-spelling only bites when the caller holds the mirror dialect.
        canon_for_encode(&mut v);
        let Ok(blob) = xrpl_core::codec::encode::encode_transaction_json(&v) else {
            // A hole must keep its position: `continue` left-shifted every
            // later id onto its neighbour's verdict, and the caller's
            // "more results than ids" guard could not see a hole that sat
            // after an early stop. The sentinel pairs with nothing and
            // trips `inner_id_tripwire`.
            ids.push(inner_id_sentinel(ids.len()));
            continue;
        };
        ids.push(hex::encode_upper(sha512_half_prefixed(&HASH_PREFIX_TRANSACTION_ID, &blob).0));
    }
    ids
}

/// The id recorded for an inner whose serialization failed — never a real
/// transaction id (not hex), so it pairs with no filed entry.
pub fn inner_id_sentinel(index: usize) -> String {
    format!("UNENCODABLE#{index}")
}

/// Why a Batch outer's inner pairing cannot be trusted, if it cannot:
/// an inner id that could not be recomputed (`inner_id_sentinel`), or an
/// entry the ledger ATTRIBUTES to this outer (`ParentBatchID`,
/// `BatchAttribution::inners_of`) whose id we did not recompute — the
/// recomputed set must cover the attributed set. `None` when the pairing
/// stands. Callers withhold the inner verdicts and count the tripwire so a
/// withheld comparison never reads as agreement.
pub fn inner_id_tripwire(ids: &[String], attributed: Option<&[String]>) -> Option<String> {
    let holes: Vec<usize> = ids
        .iter()
        .enumerate()
        .filter(|(_, id)| id.starts_with("UNENCODABLE#"))
        .map(|(i, _)| i)
        .collect();
    if !holes.is_empty() {
        return Some(format!("inner ids not recomputable at {holes:?}"));
    }
    if let Some(att) = attributed {
        let missing: Vec<&str> = att
            .iter()
            .filter(|a| !ids.iter().any(|id| id.eq_ignore_ascii_case(a)))
            .map(|a| &a[..12.min(a.len())])
            .collect();
        if !missing.is_empty() {
            return Some(format!("ledger attributes inners we did not recompute: {missing:?}"));
        }
    }
    None
}

/// Whether a Batch outer runs in tfAllOrNothing mode.
pub fn batch_all_or_nothing(outer: &Value) -> bool {
    outer.get("Flags").and_then(|v| v.as_u64()).unwrap_or(0)
        & xrpl_ledger::tx::batch::TF_ALL_OR_NOTHING
        != 0
}

/// The expectation for every inner of a tfAllOrNothing batch the ledger
/// discarded: rippled applied the inners to a whole-batch view and threw it
/// away on the first failure, filing none (apply.cpp
/// `applyBatchTransactions`), so no inner has a ledger verdict at all.
pub const INNER_BATCH_DISCARDED: &str = "(batch discarded)";

/// The expectation for an inner the ledger did not file: rippled records an
/// inner entry only when it was APPLIED (tes, or a tec that claims a fee —
/// `apply.cpp applyBatchTransactions`), so an absent entry means the inner
/// either never ran (a mode stopped the loop first) or ran and failed
/// without claiming.
pub const INNER_NOT_APPLIED: &str = "(not applied)";

/// Our engine's stand-in when it never attempted an inner at all.
pub const INNER_NOT_ATTEMPTED: &str = "(not attempted)";

/// Pair a `Batch` outer's inners with their ledger verdicts BY ID.
///
/// The two lists do not line up positionally and never did: `ids` is every
/// inner in `RawTransactions` order (`batch_inner_ids`), `results` holds one
/// code per inner the engine ATTEMPTED (`tx::batch::take_inner_results`), and
/// the ledger files only the inners that were APPLIED. tfUntilFailure stopping
/// on inner 2 of 4, tfAllOrNothing discarding all of them and tfIndependent
/// with a failure in the middle each leave a different hole, so zipping our
/// results against the FILED entries shifts every later inner onto its
/// neighbour's verdict.
///
/// `filed` maps an inner id (upper-case hex) to the `TransactionResult` its
/// ledger entry recorded. For each id, in order, this returns
/// `(index, id, expectation, mismatch)`:
///
///   * filed, and we attempted it — the expectation is the filed code and a
///     mismatch is any difference;
///   * NOT filed, and we attempted it — the expectation is
///     `INNER_NOT_APPLIED`, and a mismatch is our producing a `tes` or `tec`
///     code, which rippled would have filed. Any `tem`/`tef`/`ter` agrees;
///   * NOT filed, and we never attempted it — no disagreement, no mismatch;
///   * filed, but we never attempted it — a mismatch: the ledger applied an
///     inner our mode stopped short of.
///
/// The caller supplies our own code for the receipt (`results.get(index)`) and
/// guards the one case this cannot express: `results` longer than `ids`, which
/// means an id could not be recomputed and every pairing is suspect.
pub fn pair_inner_verdicts(
    ids: &[String],
    results: &[String],
    filed: &HashMap<String, String>,
    all_or_nothing: bool,
) -> Vec<(usize, String, String, bool)> {
    let mut out = Vec::with_capacity(ids.len());
    // A tfAllOrNothing batch the ledger filed NO inner of is a batch rippled
    // discarded whole: its outer is tesSUCCESS (fee claimed) and every inner
    // we attempted is expected to have been thrown away. Pairing them one by
    // one flagged each tes of ours as "rippled would have filed it" — a
    // false positive whenever an inner AFTER the tes ones failed. The only
    // disagreement in this shape is our seeing NO failure at all: then we
    // would have committed the batch rippled discarded, and the first inner
    // carries the receipt.
    if all_or_nothing && filed.is_empty() && !results.is_empty() {
        let all_tes = results.iter().all(|r| r.starts_with("tes"));
        for (i, id) in ids.iter().enumerate() {
            out.push((i, id.clone(), INNER_BATCH_DISCARDED.to_string(), all_tes && i == 0));
        }
        return out;
    }
    for (i, id) in ids.iter().enumerate() {
        let want = filed.get(id).map(String::as_str);
        let got = results.get(i).map(String::as_str);
        let (expectation, mismatch) = match (want, got) {
            (Some(w), Some(g)) => (w.to_string(), w != g),
            (None, Some(g)) => (
                INNER_NOT_APPLIED.to_string(),
                g.starts_with("tes") || g.starts_with("tec"),
            ),
            (Some(w), None) => (w.to_string(), true),
            (None, None) => (INNER_NOT_APPLIED.to_string(), false),
        };
        out.push((i, id.clone(), expectation, mismatch));
    }
    out
}

/// The ledger's verdict for each of ONE outer's inners it filed, by id: the
/// ids among `ids` whose entry names this outer as its ParentBatchID
/// (`attributed`, from `BatchAttribution::inners_of`), with each entry's
/// TransactionResult — the `filed` side of `pair_inner_verdicts`.
///
/// The id alone is not enough. Several outers can carry the very same inner
/// and only one of them applies it: mainnet #107541023 (2026-10-09) has four
/// outers wrapping one ticketed pair of payments; the first is discarded
/// (tfAllOrNothing), the third files the pair. Matched by id, the discarded
/// outer was charged with the filed tesSUCCESS verdicts and the writer
/// refused a ledger the engine had right.
pub fn filed_inner_verdicts(
    ids: &[String],
    attributed: Option<&[String]>,
    by_hash: &HashMap<String, &Value>,
) -> HashMap<String, String> {
    let mine: HashSet<&String> = attributed.into_iter().flatten().collect();
    ids.iter()
        .filter(|id| mine.contains(id))
        .filter_map(|id| {
            let t = by_hash.get(id)?["metaData"]["TransactionResult"].as_str()?;
            Some((id.clone(), t.to_string()))
        })
        .collect()
}

/// Leg A's Batch attribution (`ffi_engine`'s `inner_of`): each inner ENTRY
/// the ledger filed, mapped to the outer that filed it.
///
/// `ledger` is every transaction in `TransactionIndex` order with the inner
/// ids it carries (none for a non-Batch); `parents` maps an inner entry's
/// hash to the `ParentBatchID` its metadata records (upper-case hex). An
/// entry is an inner when some outer carries its id, and it belongs to the
/// outer its ParentBatchID names — the rule `filed_inner_verdicts` applies
/// (F417). Without a recorded link (a caller with no metadata) it belongs to
/// the nearest outer before it that carries its id: rippled files an applied
/// outer's inners right after it (apply.cpp `applyBatchTransactions`), which
/// is what ParentBatchID records.
///
/// The id alone does not say which outer: mainnet #107541023 has four outers
/// carrying one ticketed pair of payments, the first discarded and the third
/// filing it, and a map filled in ledger order credited the pair to the LAST.
pub fn batch_inner_owners(
    ledger: &[(String, Vec<String>)],
    parents: Option<&HashMap<String, String>>,
) -> HashMap<String, String> {
    let carried: HashSet<&String> = ledger.iter().flat_map(|(_, ids)| ids.iter()).collect();
    let mut nearest: HashMap<&String, &String> = HashMap::new();
    let mut owners: HashMap<String, String> = HashMap::new();
    for (hash, ids) in ledger {
        if carried.contains(hash) {
            let filed_by = parents
                .and_then(|p| p.get(hash))
                .cloned()
                .or_else(|| nearest.get(hash).map(|o| (*o).clone()));
            if let Some(outer) = filed_by {
                owners.insert(hash.clone(), outer);
            }
        }
        for id in ids {
            nearest.insert(id, hash);
        }
    }
    owners
}

/// One key touched by several entries of the same Batch: the expected side
/// reports the NET effect over the whole batch, as the FFI leg's collector
/// sees it. `nodes` is the `(key, kind)` pairs of the outer's metadata
/// followed by its inners' in TransactionIndex order, kinds as the fixtures
/// spell them — 0 Created, 1 Modified, 2 Deleted.
/// - A key never deleted: Created wins over Modified.
/// - A key deleted somewhere: the ORDER decides. It existed before the batch
///   unless its first touch created it, and is there after unless its last
///   touch deleted it — before and after is a Modified, before only a
///   Deleted, after only a Created, neither no entry at all. So Created then
///   Deleted vanishes, and Deleted then Created is a Modified: mainnet
///   #107636230 (an order-book page an OfferCreate inner deleted and the next
///   re-created, 129 times) and #107654753 C99C39B9 (an NFT offer directory,
///   NFTokenCancelOffer then NFTokenCreateOffer) read as libxrpl's extra
///   Modified while the fold dropped the key whatever the order.
///
/// Inside ONE metadata a key appears exactly once, so for a non-Batch
/// transaction this is the identity over its nodes.
pub fn fold_batch_mutset(nodes: &[(String, u8)]) -> HashSet<(String, u8)> {
    // Per key: created anywhere, deleted anywhere, the first kind and the last kind.
    let mut kinds: HashMap<&str, (bool, bool, u8, u8)> = HashMap::new();
    for (key, kind) in nodes {
        let k = if *kind == 0 || *kind == 2 { *kind } else { 1 };
        kinds
            .entry(key.as_str())
            .and_modify(|e| {
                e.0 |= k == 0;
                e.1 |= k == 2;
                e.3 = k;
            })
            .or_insert((k == 0, k == 2, k, k));
    }
    let mut out: HashSet<(String, u8)> = HashSet::with_capacity(kinds.len());
    for (key, (created, deleted, first, last)) in kinds {
        let kind = if deleted {
            match (first != 0, last != 2) {
                (true, true) => 1,
                (true, false) => 2,
                (false, true) => 0,
                (false, false) => continue, // created and destroyed inside the batch — no entry
            }
        } else if created {
            0
        } else {
            1
        };
        out.insert((key.to_string(), kind));
    }
    out
}

#[cfg(test)]
mod batch_meta_tests {
    use super::*;
    use xrpl_ledger::ledger::header::LedgerHeader;
    use xrpl_ledger::tx::batch::{BatchViews, InnerView};

    const HOLDER: [u8; 20] = [0x22; 20];
    const ISSUER: [u8; 20] = [0x11; 20];

    fn root(account: [u8; 20], owners: u32, prev: u8) -> Value {
        json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode_upper(account), "Balance": "50000000", "Flags": 0,
               "OwnerCount": owners, "Sequence": 7, "PreviousTxnID": format!("{prev:02X}").repeat(32), "PreviousTxnLgrSeq": 100})
    }

    /// The issuer's root in the metadata of a Batch inner that redeems to the issuer and deletes the line (stored
    /// at `line_key`), as mainnet #107920533 67F550DD42ED does; `written_back`: the Payment wrote the destination
    /// back unchanged.
    fn issuer_node(line_key: Hash256, written_back: bool) -> Value {
        let (issuer_key, holder_key) = (keylet::account_root_key(&ISSUER), keylet::account_root_key(&HOLDER));
        let usd = |issuer: [u8; 20]| json!({"currency": "USD", "issuer": hex::encode_upper(issuer), "value": "0"});
        let line = json!({"LedgerEntryType": "RippleState", "Balance": usd([0; 20]), "Flags": 0x0022_0000,
                          "LowLimit": usd(ISSUER), "HighLimit": usd(HOLDER), "LowNode": "0", "HighNode": "0",
                          "PreviousTxnID": "33".repeat(32), "PreviousTxnLgrSeq": 99});
        let mut state = LedgerState::new_unverified(LedgerHeader {
            sequence: 199,
            total_coins: 0,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 0,
            close_time: 0,
            close_time_resolution: 10,
            close_flags: 0,
        });
        for (k, v) in [(issuer_key, root(ISSUER, 0, 0x44)), (holder_key, root(HOLDER, 1, 0x55)), (line_key, line.clone())] {
            state.state_map.insert(k, v.to_string().into_bytes()).expect("insert");
        }
        let mut after = HashMap::from([
            (line_key, SandboxEntry::Deleted),
            (holder_key, SandboxEntry::Modified(root(HOLDER, 0, 0x55).to_string().into_bytes())),
        ]);
        if written_back {
            after.insert(issuer_key, SandboxEntry::Modified(root(ISSUER, 0, 0x44).to_string().into_bytes()));
        }
        let inner = InnerView {
            after,
            deleted_final: HashMap::from([(line_key, line.to_string().into_bytes())]),
            ..InnerView::default()
        };
        let views = BatchViews { outer: HashMap::new(), inners: vec![inner] };
        let (_, inners) = batch_changes(&state, &"AA".repeat(32), 200, &views, &["BB".repeat(32)], &["tesSUCCESS".to_string()]);
        let nodes = xrpl_ledger::ledger::tx_meta::affected_nodes(&inners[0].changes);
        let at = hex::encode_upper(issuer_key.0);
        nodes.into_iter().find(|n| n["ModifiedNode"]["LedgerIndex"] == json!(at)).expect("the line's deletion threads the issuer")
            ["ModifiedNode"]
            .clone()
    }

    /// Step 2 receipts #107920533 67F550DD42ED and #107920565 60700BDAEF38: the inner's record left out the
    /// issuer's FinalFields. As for a lone Payment (de5fd94), the write-back gives them only when the deleted line
    /// sorts before the root.
    #[test]
    fn a_batch_inners_unchanged_destination_gets_final_fields_when_a_deleted_line_threads_it_first() {
        let first = issuer_node(Hash256([0x00; 32]), true);
        assert_eq!(first["FinalFields"]["Account"], json!(hex::encode_upper(ISSUER)), "{first}");
        assert_eq!(first["PreviousTxnID"], json!("44".repeat(32)), "{first}");
        assert!(first.get("PreviousFields").is_none(), "{first}");
        // 0xFF…FF is the sandbox's AUX_KEY, never a ledger object: the latest key a line can take here is 0xFE…FE.
        assert!(keylet::account_root_key(&ISSUER).0 < [0xFE; 32]);
        let line_after = issuer_node(Hash256([0xFE; 32]), true);
        assert!(line_after.get("FinalFields").is_none(), "the line sorts after the root: threading only: {line_after}");
        let not_written = issuer_node(Hash256([0x00; 32]), false);
        assert!(not_written.get("FinalFields").is_none(), "not written back: threading only: {not_written}");
    }

    /// Step 2 receipt #109310996 169DCBB75496 (Batch 17C8105FB582): the SECOND inner that redeems to one issuer
    /// and deletes its line. The first inner already wrote the issuer's root back unchanged, so the second writes
    /// the bytes the sandbox holds: only `InnerView::written` shows it. The network's record gives the root its
    /// FinalFields (no PreviousFields); ours left them out.
    fn issuer_node_of_a_second_inner(logged: bool) -> Value {
        let (issuer_key, holder_key, line_key) = (keylet::account_root_key(&ISSUER), keylet::account_root_key(&HOLDER), Hash256([0x00; 32]));
        let usd = |issuer: [u8; 20]| json!({"currency": "USD", "issuer": hex::encode_upper(issuer), "value": "0"});
        let line = json!({"LedgerEntryType": "RippleState", "Balance": usd([0; 20]), "Flags": 0x0022_0000,
                          "LowLimit": usd(ISSUER), "HighLimit": usd(HOLDER), "LowNode": "0", "HighNode": "0",
                          "PreviousTxnID": "33".repeat(32), "PreviousTxnLgrSeq": 99});
        let mut state = LedgerState::new_unverified(LedgerHeader {
            sequence: 199,
            total_coins: 0,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 0,
            close_time: 0,
            close_time_resolution: 10,
            close_flags: 0,
        });
        for (k, v) in [(issuer_key, root(ISSUER, 0, 0x44)), (holder_key, root(HOLDER, 1, 0x55)), (line_key, line.clone())] {
            state.state_map.insert(k, v.to_string().into_bytes()).expect("insert");
        }
        let issuer_as_found = SandboxEntry::Modified(root(ISSUER, 0, 0x44).to_string().into_bytes());
        let left_by_first = HashMap::from([(issuer_key, issuer_as_found.clone())]);
        let first = InnerView { after: left_by_first.clone(), ..InnerView::default() };
        let second = InnerView {
            before: left_by_first,
            after: HashMap::from([
                (issuer_key, issuer_as_found),
                (line_key, SandboxEntry::Deleted),
                (holder_key, SandboxEntry::Modified(root(HOLDER, 0, 0x55).to_string().into_bytes())),
            ]),
            deleted_final: HashMap::from([(line_key, line.to_string().into_bytes())]),
            written: if logged { HashSet::from([issuer_key]) } else { HashSet::new() },
            ..InnerView::default()
        };
        let views = BatchViews { outer: HashMap::new(), inners: vec![first, second] };
        let ids = ["B1".repeat(32), "B2".repeat(32)];
        let (_, inners) = batch_changes(&state, &"AA".repeat(32), 200, &views, &ids, &["tesSUCCESS".to_string(), "tesSUCCESS".to_string()]);
        let nodes = xrpl_ledger::ledger::tx_meta::affected_nodes(&inners[1].changes);
        let at = hex::encode_upper(issuer_key.0);
        nodes.into_iter().find(|n| n["ModifiedNode"]["LedgerIndex"] == json!(at)).expect("the line's deletion threads the issuer")
            ["ModifiedNode"]
            .clone()
    }

    #[test]
    fn a_second_inners_unchanged_destination_gets_final_fields_from_the_write_log() {
        let logged = issuer_node_of_a_second_inner(true);
        assert_eq!(logged["FinalFields"]["Account"], json!(hex::encode_upper(ISSUER)), "{logged}");
        assert_eq!(logged["PreviousTxnID"], json!("44".repeat(32)), "{logged}");
        assert!(logged.get("PreviousFields").is_none(), "{logged}");
        let not_written = issuer_node_of_a_second_inner(false);
        assert!(not_written.get("FinalFields").is_none(), "not written by this inner: threading only: {not_written}");
    }

    /// Step 2 receipt #108499447 A8B4782985AB (Batch 2D72AC556DE8): inner [1], an NFTokenCreateOffer, created its
    /// account's owner directory root; inner [2], an NFTokenAcceptOffer, removed that offer (the page emptied and
    /// was erased) and added a trust line (the page inserted again). rippled's erase-then-insert leaves a fresh
    /// SLE in the inner's table (ApplyStateTable::insert, Action::erase -> modify), `threadItem` finds no
    /// PreviousTxnID on it, and the ModifiedNode carries none. Ours named inner [1].
    fn page_node(recreated: bool) -> Value {
        let state = LedgerState::new_unverified(LedgerHeader {
            sequence: 199,
            total_coins: 0,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 0,
            close_time: 0,
            close_time_resolution: 10,
            close_flags: 0,
        });
        let page_key = Hash256([0x69; 32]);
        let page = |entry: u8| {
            json!({"LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": hex::encode_upper(HOLDER),
                   "RootIndex": hex::encode_upper(page_key.0), "Indexes": [format!("{entry:02X}").repeat(32)]})
                .to_string()
                .into_bytes()
        };
        let made = HashMap::from([(page_key, SandboxEntry::Created(page(0x01)))]);
        let again = HashMap::from([(page_key, SandboxEntry::Created(page(0x02)))]);
        let first = InnerView { after: made.clone(), ..InnerView::default() };
        let second = InnerView {
            before: made,
            after: again,
            recreated: if recreated { HashSet::from([page_key]) } else { HashSet::new() },
            ..InnerView::default()
        };
        let views = BatchViews { outer: HashMap::new(), inners: vec![first, second] };
        let ids = ["B1".repeat(32), "B2".repeat(32)];
        let (_, inners) = batch_changes(&state, &"AA".repeat(32), 200, &views, &ids, &["tesSUCCESS".to_string(), "tesSUCCESS".to_string()]);
        let nodes = xrpl_ledger::ledger::tx_meta::affected_nodes(&inners[1].changes);
        assert_eq!(nodes.len(), 1, "{nodes:?}");
        nodes[0]["ModifiedNode"].clone()
    }

    #[test]
    fn a_page_a_batch_inner_erased_and_made_again_carries_no_node_threading() {
        let fresh = page_node(true);
        assert_eq!(fresh["FinalFields"]["Owner"], json!(hex::encode_upper(HOLDER)), "{fresh}");
        assert!(fresh.get("PreviousTxnID").is_none() && fresh.get("PreviousTxnLgrSeq").is_none(), "a fresh page has no threading: {fresh}");
        let in_place = page_node(false);
        assert_eq!(in_place["PreviousTxnID"], json!("B1".repeat(32)), "modified in place: the earlier inner's stamp: {in_place}");
        assert_eq!(in_place["PreviousTxnLgrSeq"], json!(200), "{in_place}");
    }
}

#[cfg(test)]
mod batch_fold_tests {
    use super::*;
    use serde_json::json;

    fn k(key: &str, kind: u8) -> (String, u8) {
        (key.to_string(), kind)
    }

    #[test]
    fn fold_batch_mutset_created_wins_over_modified() {
        assert_eq!(fold_batch_mutset(&[k("AA", 1), k("AA", 0)]), HashSet::from([k("AA", 0)]));
        assert_eq!(fold_batch_mutset(&[k("AA", 0), k("AA", 1)]), HashSet::from([k("AA", 0)]));
    }

    #[test]
    fn fold_batch_mutset_created_then_deleted_vanishes() {
        assert!(fold_batch_mutset(&[k("AA", 0), k("AA", 2)]).is_empty());
        assert!(fold_batch_mutset(&[k("AA", 0), k("AA", 1), k("AA", 2)]).is_empty());
    }

    /// Mainnet #107654753 C99C39B9: an NFT offer directory one inner deleted and the next created again. It was
    /// there before the batch and is there after: libxrpl's net view, and rippled's, is a Modified.
    #[test]
    fn fold_batch_mutset_deleted_then_created_is_modified() {
        assert_eq!(fold_batch_mutset(&[k("AA", 2), k("AA", 0)]), HashSet::from([k("AA", 1)]));
        assert_eq!(fold_batch_mutset(&[k("AA", 1), k("AA", 2), k("AA", 0), k("AA", 1)]), HashSet::from([k("AA", 1)]));
        assert_eq!(fold_batch_mutset(&[k("AA", 2), k("AA", 0), k("AA", 2)]), HashSet::from([k("AA", 2)]));
        assert_eq!(fold_batch_mutset(&[k("AA", 0), k("AA", 2), k("AA", 0)]), HashSet::from([k("AA", 0)]));
    }

    #[test]
    fn fold_batch_mutset_modified_then_deleted_is_deleted() {
        assert_eq!(fold_batch_mutset(&[k("AA", 1), k("AA", 2)]), HashSet::from([k("AA", 2)]));
    }

    #[test]
    fn fold_batch_mutset_keys_touched_once_pass_through() {
        let nodes = [k("AA", 0), k("BB", 1), k("CC", 2)];
        assert_eq!(fold_batch_mutset(&nodes), nodes.iter().cloned().collect::<HashSet<_>>());
    }

    /// devnet #5309670, Batch 0DB84681FAAD…: rippled files each inner as a
    /// transaction in its own right, so its ledger entry hash is the ordinary
    /// transaction id of the RawTransaction's own serialization. Both hashes
    /// below are the ledger's, read off `l5309670_blobs.txt`.
    #[test]
    fn batch_inner_ids_reproduce_the_devnet_inner_entry_hashes() {
        let outer = json!({
            "TransactionType": "Batch",
            "Flags": 0x0004_0000u64,
            "RawTransactions": [
                {"RawTransaction": {
                    "Account": "rJB72TyLVYfTHS7iPC2MBMPRHN7PqJms7D",
                    "Amount": "1000000",
                    "Destination": "rsvXCjhcBetR4fdpJWXf6DhJdy3KEbRRmw",
                    "Fee": "0",
                    "Flags": 1073741824u64,
                    "Sequence": 5309666,
                    "SigningPubKey": "",
                    "TransactionType": "Payment"
                }},
                {"RawTransaction": {
                    "Account": "r4JxwgKZJjHYfiFWhujThxsVxxrXcQYM4C",
                    "Amount": "1000000",
                    "Destination": "rsvXCjhcBetR4fdpJWXf6DhJdy3KEbRRmw",
                    "Fee": "0",
                    "Flags": 1073741824u64,
                    "Sequence": 5309667,
                    "SigningPubKey": "",
                    "TransactionType": "Payment"
                }},
            ]
        });
        assert_eq!(
            batch_inner_ids(&outer),
            vec![
                "F835E19C2C403DD7B5BC54E69D995CC06D0CB9ED34B5CC419182BC1146EE4AB3".to_string(),
                "C7A3E4417CBCA87BC90D1237F23203E16E1251B97452F29F272DA11CE3F96FB1".to_string(),
            ]
        );
    }

    #[test]
    fn a_failed_all_or_nothing_batch_is_not_a_false_positive() {
        let ids = vec!["A".to_string(), "B".to_string(), "C".to_string()];
        let filed: HashMap<String, String> = HashMap::new();
        // inner C failed at preclaim: rippled discarded the batch, we recorded tes, tes, tec.
        let results = vec!["tesSUCCESS".to_string(), "tesSUCCESS".to_string(), "tecUNFUNDED".to_string()];
        let pairs = pair_inner_verdicts(&ids, &results, &filed, true);
        assert!(pairs.iter().all(|p| !p.3), "{pairs:?}");
        assert!(pairs.iter().all(|p| p.2 == INNER_BATCH_DISCARDED));
        // the same ledger shape without the mode: our tes inners would have been filed — mismatches.
        let pairs = pair_inner_verdicts(&ids, &results, &filed, false);
        assert_eq!(pairs.iter().filter(|p| p.3).count(), 3); // two tes and the tec, all "would have been filed"
    }

    #[test]
    fn an_all_or_nothing_batch_we_would_have_committed_is_the_mismatch() {
        let ids = vec!["A".to_string(), "B".to_string()];
        let filed: HashMap<String, String> = HashMap::new();
        let results = vec!["tesSUCCESS".to_string(), "tesSUCCESS".to_string()];
        let pairs = pair_inner_verdicts(&ids, &results, &filed, true);
        assert!(pairs[0].3 && !pairs[1].3, "{pairs:?}");
        // a filed set (the batch succeeded) pairs as before
        let filed: HashMap<String, String> =
            [("A".to_string(), "tesSUCCESS".to_string()), ("B".to_string(), "tesSUCCESS".to_string())].into();
        let pairs = pair_inner_verdicts(&ids, &results, &filed, true);
        assert!(pairs.iter().all(|p| !p.3));
    }

    #[test]
    fn an_unencodable_inner_keeps_its_position_and_trips_the_wire() {
        let outer = serde_json::json!({
            "TransactionType": "Batch",
            "RawTransactions": [
                {"RawTransaction": {"TransactionType": "Payment", "Account": "rrrrrrrrrrrrrrrrrrrrBZbvji", "Destination": "rrrrrrrrrrrrrrrrrrrrBZbvji", "Amount": "1", "Fee": "0", "Sequence": 1, "SigningPubKey": "", "Flags": 1073741824}},
                {"RawTransaction": {"TransactionType": "NoSuchType", "Account": "rrrrrrrrrrrrrrrrrrrrBZbvji"}},
                {"RawTransaction": {"TransactionType": "Payment", "Account": "rrrrrrrrrrrrrrrrrrrrBZbvji", "Destination": "rrrrrrrrrrrrrrrrrrrrBZbvji", "Amount": "2", "Fee": "0", "Sequence": 2, "SigningPubKey": "", "Flags": 1073741824}}
            ]
        });
        let ids = batch_inner_ids(&outer);
        assert_eq!(ids.len(), 3, "{ids:?}");
        assert_eq!(ids[1], inner_id_sentinel(1));
        assert_ne!(ids[0], ids[2]);
        assert!(inner_id_tripwire(&ids, None).unwrap().contains("[1]"));
        let good = vec![ids[0].clone(), ids[2].clone()];
        assert!(inner_id_tripwire(&good, None).is_none());
        let att = vec!["DEADBEEF".to_string()];
        assert!(inner_id_tripwire(&good, Some(&att)).unwrap().contains("DEADBEEF"));
        assert!(inner_id_tripwire(&good, Some(&[good[0].to_lowercase()])).is_none());
    }

    #[test]
    fn a_transaction_without_raw_transactions_has_no_inner_ids() {
        assert!(batch_inner_ids(&json!({"TransactionType": "Payment"})).is_empty());
    }

    /// Before fixBatchV1_2 rippled seated and filed an inner under any
    /// STObject wrapper (3.4.1 `testWrappedInnerSubmission`), and its id
    /// hashes the inner alone: the devnet inner above under Memo keeps its
    /// ledger id and its position.
    #[test]
    fn an_inner_under_another_wrapper_keeps_its_id_and_position() {
        let inner = json!({
            "Account": "rJB72TyLVYfTHS7iPC2MBMPRHN7PqJms7D", "Amount": "1000000",
            "Destination": "rsvXCjhcBetR4fdpJWXf6DhJdy3KEbRRmw", "Fee": "0", "Flags": 1073741824u64,
            "Sequence": 5309666, "SigningPubKey": "", "TransactionType": "Payment"
        });
        let other = json!({"TransactionType": "Payment", "Account": "rrrrrrrrrrrrrrrrrrrrBZbvji", "Destination": "rrrrrrrrrrrrrrrrrrrrBZbvji", "Amount": "2", "Fee": "0", "Sequence": 2, "SigningPubKey": "", "Flags": 1073741824});
        let outer = json!({"TransactionType": "Batch", "RawTransactions": [
            {"RawTransaction": other.clone()}, {"Memo": inner}, {"CreatedNode": other}
        ]});
        let ids = batch_inner_ids(&outer);
        assert_eq!(ids.len(), 3, "{ids:?}");
        assert_eq!(ids[1], "F835E19C2C403DD7B5BC54E69D995CC06D0CB9ED34B5CC419182BC1146EE4AB3");
        assert_eq!(ids[0], ids[2], "the same inner under two wrappers is one id");
    }
}

#[cfg(test)]
mod pair_inner_verdicts_tests {
    use super::*;

    fn ids(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("{i:064X}")).collect()
    }

    fn filed(pairs: &[(usize, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(i, t)| (format!("{i:064X}"), t.to_string())).collect()
    }

    fn verdict(v: &[(usize, String, String, bool)]) -> Vec<(usize, &str, bool)> {
        v.iter().map(|(i, _id, want, mm)| (*i, want.as_str(), *mm)).collect()
    }

    /// Every inner applied and filed: the ordinary case, index pairing and id
    /// pairing agree, and only a real code difference is a mismatch.
    #[test]
    fn every_inner_filed_pairs_straight_through() {
        let got = pair_inner_verdicts(
            &ids(3),
            &["tesSUCCESS".into(), "tecUNFUNDED_PAYMENT".into(), "tesSUCCESS".into()],
            &filed(&[(0, "tesSUCCESS"), (1, "tecUNFUNDED_PAYMENT"), (2, "tesSUCCESS")]),
            false,
        );
        assert_eq!(
            verdict(&got),
            vec![(0, "tesSUCCESS", false), (1, "tecUNFUNDED_PAYMENT", false), (2, "tesSUCCESS", false)]
        );

        let wrong = pair_inner_verdicts(
            &ids(2),
            &["tesSUCCESS".into(), "tesSUCCESS".into()],
            &filed(&[(0, "tesSUCCESS"), (1, "tecUNFUNDED_PAYMENT")]),
            false,
        );
        assert_eq!(verdict(&wrong), vec![(0, "tesSUCCESS", false), (1, "tecUNFUNDED_PAYMENT", true)]);
    }

    /// tfUntilFailure: inner 2 failed without claiming, so the ledger filed
    /// only inner 1 and inner 3 never ran. Our tem for inner 2 agrees with
    /// "not applied"; a tes there is the whole point of the check.
    #[test]
    fn until_failure_pairs_the_unfiled_inner_against_not_applied() {
        let ok = pair_inner_verdicts(
            &ids(3),
            &["tesSUCCESS".into(), "temBAD_SEQUENCE".into()],
            &filed(&[(0, "tesSUCCESS")]),
            false,
        );
        assert_eq!(
            verdict(&ok),
            vec![
                (0, "tesSUCCESS", false),
                (1, INNER_NOT_APPLIED, false),
                // inner 3 was never attempted and never filed — nothing to say
                (2, INNER_NOT_APPLIED, false),
            ]
        );

        let bad = pair_inner_verdicts(
            &ids(3),
            &["tesSUCCESS".into(), "tesSUCCESS".into()],
            &filed(&[(0, "tesSUCCESS")]),
            false,
        );
        assert_eq!(
            verdict(&bad),
            vec![(0, "tesSUCCESS", false), (1, INNER_NOT_APPLIED, true), (2, INNER_NOT_APPLIED, false)],
            "a tes we produced for an inner the ledger never filed is a mismatch"
        );
    }

    /// tfAllOrNothing that failed: the batch view was discarded, so NOTHING is
    /// filed. Both a tes and a tec of ours disagree — either would have been
    /// filed had the batch stood.
    #[test]
    fn all_or_nothing_with_nothing_filed_flags_every_applied_result() {
        let got = pair_inner_verdicts(
            &ids(2),
            &["tesSUCCESS".into(), "tecUNFUNDED_PAYMENT".into()],
            &HashMap::new(),
            false,
        );
        assert_eq!(verdict(&got), vec![(0, INNER_NOT_APPLIED, true), (1, INNER_NOT_APPLIED, true)]);
    }

    /// The other direction: the ledger filed an inner our mode stopped short
    /// of. Nothing to compare, and silence would be the wrong answer.
    #[test]
    fn an_inner_the_ledger_filed_but_we_never_attempted_is_a_mismatch() {
        let got = pair_inner_verdicts(
            &ids(2),
            &["temBAD_SEQUENCE".into()],
            &filed(&[(1, "tesSUCCESS")]),
            false,
        );
        assert_eq!(verdict(&got), vec![(0, INNER_NOT_APPLIED, false), (1, "tesSUCCESS", true)]);
    }

    /// Pairing is by id, so a filed entry the engine reached at a DIFFERENT
    /// index is still read against its own id, never its neighbour's.
    #[test]
    fn a_hole_in_the_middle_does_not_shift_later_inners() {
        // Independent: inner 2 failed (unfiled), inners 1 and 3 applied.
        let got = pair_inner_verdicts(
            &ids(3),
            &["tesSUCCESS".into(), "temBAD_SEQUENCE".into(), "tesSUCCESS".into()],
            &filed(&[(0, "tesSUCCESS"), (2, "tesSUCCESS")]),
            false,
        );
        assert_eq!(
            verdict(&got),
            vec![(0, "tesSUCCESS", false), (1, INNER_NOT_APPLIED, false), (2, "tesSUCCESS", false)],
            "positional pairing against the two FILED entries would read inner 3's tes against inner 2"
        );
    }
}

#[cfg(test)]
mod batch_attribution_tests {
    use super::*;
    use serde_json::json;

    fn entry(hash: &str, idx: u64, flags: u64, parent: Option<&str>) -> Value {
        let mut meta = json!({"TransactionIndex": idx, "TransactionResult": "tesSUCCESS", "AffectedNodes": []});
        if let Some(p) = parent { meta["ParentBatchID"] = json!(p); }
        json!({"hash": hash, "TransactionType": "Payment", "Flags": flags, "metaData": meta})
    }

    #[test]
    fn inner_entries_are_skipped_and_grouped_under_their_outer_in_index_order() {
        let o = json!({"hash": "AA", "TransactionType": "Batch", "Flags": 0x0004_0000u64,
                       "metaData": {"TransactionIndex": 1, "TransactionResult": "tesSUCCESS", "AffectedNodes": []}});
        let i2 = entry("CC", 3, 0x4000_0000, Some("AA"));
        let i1 = entry("BB", 2, 0x4000_0000, Some("AA"));
        let other = entry("DD", 4, 0, None);
        let ordered: Vec<&Value> = vec![&o, &i1, &i2, &other];
        let a = batch_attribution(&ordered);
        assert_eq!(a.skip.len(), 2);
        assert!(a.skip.contains("BB") && a.skip.contains("CC"));
        assert_eq!(a.inners_of.get("AA").cloned().unwrap_or_default(), vec!["BB".to_string(), "CC".to_string()]);
        assert!(!a.skip.contains("DD"));
    }

    /// Mainnet #107541023: outers A (discarded) and B (applied) carry the same
    /// inner pair. Only B is charged with the filed verdicts; A expects none,
    /// so A's discard pairs as "not applied" on both inners.
    #[test]
    fn a_shared_inner_is_filed_only_under_the_outer_its_parent_batch_id_names() {
        let a = json!({"hash": "AA", "TransactionType": "Batch", "Flags": 0x0001_0000u64,
                       "metaData": {"TransactionIndex": 7, "TransactionResult": "tesSUCCESS", "AffectedNodes": []}});
        let b = json!({"hash": "BB", "TransactionType": "Batch", "Flags": 0x0001_0000u64,
                       "metaData": {"TransactionIndex": 15, "TransactionResult": "tesSUCCESS", "AffectedNodes": []}});
        let i1 = entry("C1", 16, 0x4000_0000, Some("BB"));
        let i2 = entry("C2", 17, 0x4000_0000, Some("BB"));
        let ordered: Vec<&Value> = vec![&a, &b, &i1, &i2];
        let at = batch_attribution(&ordered);
        let by_hash: HashMap<String, &Value> =
            ordered.iter().map(|t| (t["hash"].as_str().unwrap().to_string(), *t)).collect();
        let ids = vec!["C1".to_string(), "C2".to_string()];

        let for_a = filed_inner_verdicts(&ids, at.inners_of.get("AA").map(Vec::as_slice), &by_hash);
        assert!(for_a.is_empty(), "A discarded its batch: nothing is filed under it");
        // Our engine discarded A too (results cleared): no disagreement.
        assert!(pair_inner_verdicts(&ids, &[], &for_a, true).iter().all(|(_, _, _, mm)| !mm));

        let for_b = filed_inner_verdicts(&ids, at.inners_of.get("BB").map(Vec::as_slice), &by_hash);
        assert_eq!(for_b.get("C1").map(String::as_str), Some("tesSUCCESS"));
        assert_eq!(for_b.get("C2").map(String::as_str), Some("tesSUCCESS"));
        let ours = vec!["tesSUCCESS".to_string(), "tesSUCCESS".to_string()];
        assert!(pair_inner_verdicts(&ids, &ours, &for_b, true).iter().all(|(_, _, _, mm)| !mm));
        // And had our engine discarded B, both inners would be the receipt.
        assert!(pair_inner_verdicts(&ids, &[], &for_b, true).iter().all(|(_, _, _, mm)| *mm));
    }

    #[test]
    fn an_inner_flag_without_a_parent_is_not_an_inner() {
        let lone = entry("EE", 1, 0x4000_0000, None);
        let ordered: Vec<&Value> = vec![&lone];
        let a = batch_attribution(&ordered);
        assert!(a.skip.is_empty());
    }

    /// F417's ledger shape, mainnet #107541023: four outers carry the same
    /// ticketed pair, the first is discarded, the third files the pair right
    /// after itself, the fourth comes after the entries (tefNO_TICKET). Leg
    /// A's `inner_of` filled a map in ledger order and credited the pair to
    /// the LAST carrier; the pair belongs to the outer its ParentBatchID names.
    #[test]
    fn leg_a_credits_a_shared_inner_to_the_outer_that_filed_it() {
        let pair = || vec!["C1".to_string(), "C2".to_string()];
        let s = |h: &str| h.to_string();
        let ledger: Vec<(String, Vec<String>)> = vec![
            (s("O1"), pair()), (s("PAY"), vec![]), (s("O2"), pair()), (s("O3"), pair()),
            (s("C1"), vec![]), (s("C2"), vec![]), (s("O4"), pair()),
        ];
        let parents = HashMap::from([(s("C1"), s("O3")), (s("C2"), s("O3"))]);
        let owners = batch_inner_owners(&ledger, Some(&parents));
        assert_eq!(owners, HashMap::from([(s("C1"), s("O3")), (s("C2"), s("O3"))]), "ParentBatchID, not the last carrier (O4)");
        // With no metadata to read, the order rippled files in says the same.
        assert_eq!(batch_inner_owners(&ledger, None), owners);
        // The recorded link is the authority where the two could part.
        let named_o1 = HashMap::from([(s("C1"), s("O1")), (s("C2"), s("O1"))]);
        assert_eq!(batch_inner_owners(&ledger, Some(&named_o1)).get("C1"), Some(&s("O1")));
        // Only filed entries are attributed: an inner no outer filed has no
        // entry in the ledger and so no owner.
        let unfiled: Vec<(String, Vec<String>)> = vec![(s("O1"), pair()), (s("PAY"), vec![])];
        assert!(batch_inner_owners(&unfiled, None).is_empty());
    }
}

/// What `Transactor::operator()` does after doApply, through the node's apply (`apply_core`): the 5,200-entry
/// cap, the invariant step under `XRPL_INVARIANTS=enforce` with its pass decisions, and rippled 3.5.0's bound on
/// each Batch inner's record (`tx::batch`, measured by [`inner_record_len`]).
#[cfg(test)]
mod postapply_tests {
    use super::*;
    use xrpl_ledger::ledger::close::ApplyOutcome;
    use xrpl_ledger::ledger::header::LedgerHeader;
    use xrpl_ledger::ledger::invariants::{take_enforced, with_mode, Mode};
    use xrpl_ledger::ledger::post_apply::with_cap;

    const ALICE: [u8; 20] = [0x0A; 20];
    const BOB: [u8; 20] = [0x0B; 20];
    const FEE: u64 = 12;
    const FUNDS: u64 = 100_000_000_000;
    const INITIAL_XRP: u64 = 100_000_000_000_000_000;

    fn root(account: [u8; 20], balance: u64, seq: u32, domain: usize) -> Value {
        let mut v = json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode_upper(account), "Balance": balance.to_string(),
                           "Flags": 0, "OwnerCount": 0, "Sequence": seq, "PreviousTxnID": "5A".repeat(32), "PreviousTxnLgrSeq": 150});
        if domain > 0 {
            v["Domain"] = json!("AB".repeat(domain));
        }
        v
    }

    /// Ledger #200 is being built on #199, which holds Alice's and Bob's roots (`domain`: blob bytes on each).
    fn state(alice: (u64, usize), bob: (u64, usize)) -> LedgerState {
        let mut state = LedgerState::new_unverified(LedgerHeader {
            sequence: 199,
            total_coins: INITIAL_XRP,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 0,
            close_time: 0,
            close_time_resolution: 10,
            close_flags: 0,
        });
        for (account, v) in [(ALICE, root(ALICE, alice.0, 7, alice.1)), (BOB, root(BOB, bob.0, 1, bob.1))] {
            state.state_map.insert(keylet::account_root_key(&account), v.to_string().into_bytes()).expect("insert");
        }
        state
    }

    fn payment(to: [u8; 20], drops: u64) -> TxFields {
        TxFields {
            account: ALICE,
            tx_type: "Payment".to_string(),
            fee: FEE,
            sequence: 7,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: json!({"TransactionType": "Payment", "Account": hex::encode_upper(ALICE), "Destination": hex::encode_upper(to),
                           "Amount": drops.to_string(), "Fee": FEE.to_string(), "Sequence": 7, "Flags": 0, "hash": "C1".repeat(32)}),
            inner_batch: false,
        }
    }

    fn at(mods: &HashMap<Hash256, SandboxEntry>, account: [u8; 20]) -> Option<Value> {
        match mods.get(&keylet::account_root_key(&account))? {
            SandboxEntry::Modified(b) | SandboxEntry::Created(b) => serde_json::from_slice(b).ok(),
            SandboxEntry::Deleted => None,
        }
    }

    /// Both staged applies (with and without the records) and the pass rule for every pass.
    fn applied(state: &LedgerState, tx: &TxFields) -> (TxChanges, bool, [ApplyOutcome; 2]) {
        let (code, mods, from_do_apply) = native_apply_one_staged(state, tx);
        let (tc, from_do_apply_rec) = native_apply_one_changes_staged(state, tx, &"C1".repeat(32), 200);
        assert_eq!((code.as_str(), from_do_apply), (tc.result.as_str(), from_do_apply_rec), "with and without the record");
        assert_eq!(mods.len(), tc.mods.len());
        let passes = [true, false].map(|certain_retry| crate::native_order::classify(&tc.result, certain_retry, from_do_apply));
        (tc, from_do_apply, passes)
    }

    /// The cap through the node's apply: an XRP Payment writes two entries; over a cap of 1 it is a tecOVERSIZE
    /// fee claim, claimed in every pass (processPersistentChanges makes canApply true, Transactor.cpp:1614-1621).
    #[test]
    fn a_transaction_over_the_cap_is_a_tecoversize_claim_in_every_pass() {
        let s = state((FUNDS, 0), (50_000_000, 0));
        let (tc, from_do_apply, passes) = with_cap(1, || applied(&s, &payment(BOB, 1_000_000)));
        assert_eq!(tc.result, "tecOVERSIZE");
        assert!(from_do_apply);
        assert_eq!(passes, [ApplyOutcome::Success, ApplyOutcome::Success]);
        assert_eq!(tc.mods.len(), 1);
        assert_eq!(at(&tc.mods, ALICE).expect("alice")["Sequence"], json!(8));
        assert!(at(&tc.mods, BOB).is_none(), "bob is not paid");
        let (tc, _, _) = with_cap(2, || applied(&s, &payment(BOB, 1_000_000)));
        assert_eq!(tc.result, "tesSUCCESS");
    }

    /// Enforce: Bob's balance would pass the whole XRP supply (XRPBalanceChecks). rippled: tecINVARIANT_FAILED,
    /// Alice's fee and sequence only, claimed in every pass (the tesSUCCESS was applied). Watch: tesSUCCESS.
    /// The receipts name the original result and the outcome.
    #[test]
    fn enforcing_makes_a_failing_payment_a_tecinvariant_failed_claim_in_every_pass() {
        let s = state((FUNDS, 0), (INITIAL_XRP - 10, 0));
        let tx = payment(BOB, 1_000_000);
        let (tc, _, _) = with_mode(Mode::Watch, || applied(&s, &tx));
        assert_eq!(tc.result, "tesSUCCESS");
        let (tc, from_do_apply, passes, receipts) = with_mode(Mode::Enforce, || {
            let (tc, f, p) = applied(&s, &tx);
            // What invariant_watch reports for the walk the writer keeps.
            let mut batch = crate::invariant_watch::Batch::default();
            let txv = json!({"hash": "C1".repeat(32), "TransactionType": "Payment"});
            crate::invariant_watch::note_enforced(&mut batch, 200, &txv, &tx);
            (tc, f, p, batch.receipts)
        });
        assert_eq!(tc.result, "tecINVARIANT_FAILED");
        assert!(from_do_apply, "the original tesSUCCESS was applied in every pass");
        assert_eq!(passes, [ApplyOutcome::Success, ApplyOutcome::Success]);
        assert_eq!(at(&tc.mods, ALICE).expect("alice")["Balance"], json!((FUNDS - FEE).to_string()));
        assert!(at(&tc.mods, BOB).is_none());
        assert_eq!(tc.delivered, None);
        let checks: Vec<&str> = receipts.iter().filter_map(|r| r["check"].as_str()).collect();
        assert!(checks.contains(&"XRPBalanceChecks"), "{receipts:?}");
        assert!(receipts.iter().all(|r| r.get("on_claim").is_none()), "the claim passed");
        assert_eq!((receipts[0]["result"].clone(), receipts[0]["enforced"].clone()), (json!("tesSUCCESS"), json!("tecINVARIANT_FAILED")));
    }

    /// The claim fails too (Alice's own balance is past the supply): tefINVARIANT_FAILED, nothing applied. After an
    /// applied tesSUCCESS it fails in every pass; after a tec that waits under tapRETRY it waits (rippled checks
    /// only what it applies), and fails in the last pass.
    #[test]
    fn a_tefinvariant_failed_follows_the_original_results_pass() {
        let s = state((INITIAL_XRP + 1_000_000_000, 0), (50_000_000, 0));
        let (tc, from_do_apply, passes) = with_mode(Mode::Enforce, || applied(&s, &payment(BOB, 1_000_000)));
        assert_eq!(tc.result, "tefINVARIANT_FAILED");
        assert!(tc.mods.is_empty() && tc.changes.is_empty());
        assert!(from_do_apply);
        assert_eq!(passes, [ApplyOutcome::Fail, ApplyOutcome::Fail]);
        // A Payment to an account that does not exist, below the reserve: a tec rippled retries under tapRETRY.
        let nobody = [0x0C; 20];
        let (watch, _, _) = with_mode(Mode::Watch, || applied(&s, &payment(nobody, 1)));
        assert!(watch.result.starts_with("tec") && !xrpl_ledger::ledger::close::ALWAYS_CLAIMED.contains(&watch.result.as_str()), "{}", watch.result);
        let (tc, from_do_apply, passes) = with_mode(Mode::Enforce, || applied(&s, &payment(nobody, 1)));
        assert_eq!(tc.result, "tefINVARIANT_FAILED");
        assert!(!from_do_apply);
        assert_eq!(passes, [ApplyOutcome::Retry, ApplyOutcome::Fail]);
        let _ = take_enforced();
    }

    /// A transactor's own tecINVARIANT_FAILED (BookStep's AMM product check) stays an ordinary doApply tec: it
    /// waits under tapRETRY. One the invariant step set after a tesSUCCESS does not.
    #[test]
    fn classify_tells_a_transactors_tecinvariant_failed_from_the_steps() {
        use crate::native_order::classify;
        assert_eq!(classify("tecINVARIANT_FAILED", true, false), ApplyOutcome::Retry);
        assert_eq!(classify("tecINVARIANT_FAILED", false, false), ApplyOutcome::Success);
        assert_eq!(classify("tecINVARIANT_FAILED", true, true), ApplyOutcome::Success);
        assert_eq!(classify("tefINVARIANT_FAILED", true, false), ApplyOutcome::Retry);
        assert_eq!(classify("tefINVARIANT_FAILED", true, true), ApplyOutcome::Fail);
        assert_eq!(classify("tefINVARIANT_FAILED", false, false), ApplyOutcome::Fail);
        assert_eq!(classify("tefPAST_SEQ", true, false), ApplyOutcome::Fail, "other tef unchanged");
        assert_eq!(classify("tecPATH_DRY", true, true), ApplyOutcome::Retry, "other tec unchanged");
    }

    fn batch(inners: Vec<Value>) -> TxFields {
        let raw: Vec<Value> = inners;
        let fields = json!({"TransactionType": "Batch", "Account": hex::encode_upper(ALICE), "Fee": "1000", "Sequence": 7,
                            "Flags": xrpl_ledger::tx::batch::TF_INDEPENDENT, "RawTransactions": raw, "hash": "B0".repeat(32)});
        let mut f = TxFields::from_json(&fields).expect("batch fields");
        f.fields["hash"] = json!("B0".repeat(32));
        f
    }

    fn inner_payment(to: [u8; 20], drops: u64, seq: u32) -> Value {
        json!({"RawTransaction": {"TransactionType": "Payment", "Account": hex::encode_upper(ALICE), "Destination": hex::encode_upper(to),
                                  "Amount": drops.to_string(), "Fee": "0", "Sequence": seq, "Flags": 0x4000_0000u64, "SigningPubKey": ""}})
    }

    /// Enforce on a Batch: the outer is checked on its own changes first, then each inner on its own; a failing
    /// inner is reset alone.
    #[test]
    fn a_batch_is_checked_outer_first_then_each_inner() {
        let s = state((FUNDS, 0), (INITIAL_XRP - 10, 0));
        let tx = batch(vec![inner_payment(BOB, 1_000_000, 8), inner_payment([0x0D; 20], 20_000_000, 9)]);
        let (tc, log) = with_mode(Mode::Enforce, || {
            let tc = native_apply_one_changes(&s, &tx, &"B0".repeat(32), 200);
            (tc, take_enforced())
        });
        assert_eq!(tc.result, "tesSUCCESS");
        let results: Vec<&str> = tc.inners.iter().map(|i| i.result.as_str()).collect();
        assert_eq!(results, vec!["tecINVARIANT_FAILED", "tesSUCCESS"]);
        let at: Vec<(Option<usize>, &str)> = log.iter().map(|e| (e.inner, e.outcome.as_str())).collect();
        assert_eq!(at, vec![(None, "tesSUCCESS"), (Some(0), "tecINVARIANT_FAILED"), (Some(1), "tesSUCCESS")]);
        assert_eq!(at_bob(&tc), None, "the failing inner's payment to bob is undone");
    }

    fn at_bob(tc: &TxChanges) -> Option<Value> {
        at(&tc.mods, BOB)
    }

    /// Watch mode with the sandbox shadow on: the apply runs the enforce-mode check log-only (the result stands),
    /// and invariant_watch::check compares it with the record check. Bob's balance past the supply fails
    /// XRPBalanceChecks in both: one record receipt, one sandbox receipt, no disagreement. With the shadow off, the
    /// record check alone.
    #[test]
    fn watch_mode_runs_the_sandbox_check_beside_the_record_check() {
        use xrpl_ledger::ledger::invariants::{take_shadow, with_sandbox_shadow};
        let s = state((FUNDS, 0), (INITIAL_XRP - 10, 0));
        let tx = payment(BOB, 1_000_000);
        let txv = json!({"hash": "C1".repeat(32), "TransactionType": "Payment"});
        let run = |shadow: bool| {
            with_mode(Mode::Watch, || {
                with_sandbox_shadow(shadow, || {
                    let (tc, _) = native_apply_one_changes_staged(&s, &tx, &"C1".repeat(32), 200);
                    let mut batch = crate::invariant_watch::Batch::default();
                    crate::invariant_watch::check(&mut batch, &s, 200, &txv, &tx, &tc, FEE);
                    let left = take_shadow();
                    (tc, batch, left)
                })
            })
        };
        let (tc, batch, left) = run(true);
        assert_eq!(tc.result, "tesSUCCESS", "watch mode changes no result");
        assert!(at_bob(&tc).is_some());
        assert!(left.is_empty(), "check took the shadow log");
        assert_eq!((batch.txs_checked, batch.sandbox_checked), (1, 1));
        let by = |src: Option<&str>| -> Vec<String> {
            batch.receipts.iter().filter(|r| r["source"].as_str() == src).map(|r| r["check"].as_str().unwrap_or("").to_string()).collect()
        };
        assert!(by(None).contains(&"XRPBalanceChecks".to_string()), "{:?}", batch.receipts);
        assert_eq!(by(Some("sandbox")), by(None), "the two checks find the same");
        assert!(by(Some("disagree")).is_empty(), "{:?}", batch.receipts);
        let (_, batch, _) = run(false);
        assert_eq!(batch.sandbox_checked, 0);
        assert!(batch.receipts.iter().all(|r| r.get("source").is_none()));
    }

    /// A transaction type the engine does not implement is filed as our tecUNSUPPORTED placeholder (its fee and
    /// sequence), on which `post_apply::enforce_invariants` runs no sandbox check. Watch mode's comparison skips it:
    /// no disagree receipt, no sandbox count (each one used to be a disagreement, filling the receipt file's
    /// 32-line cap ahead of the record check's own receipts).
    #[test]
    fn watch_mode_does_not_compare_an_unsupported_transaction() {
        use xrpl_ledger::ledger::invariants::{take_shadow, with_sandbox_shadow};
        let s = state((FUNDS, 0), (50_000_000, 0));
        let mut tx = payment(BOB, 1_000_000);
        tx.tx_type = "NotATransactionType".to_string();
        tx.fields["TransactionType"] = json!("NotATransactionType");
        let txv = json!({"hash": "C1".repeat(32), "TransactionType": "NotATransactionType"});
        let (tc, batch) = with_mode(Mode::Watch, || {
            with_sandbox_shadow(true, || {
                let (tc, _) = native_apply_one_changes_staged(&s, &tx, &"C1".repeat(32), 200);
                let mut batch = crate::invariant_watch::Batch::default();
                crate::invariant_watch::check(&mut batch, &s, 200, &txv, &tx, &tc, FEE);
                assert!(take_shadow().is_empty());
                (tc, batch)
            })
        });
        assert_eq!(tc.result, "tecUNSUPPORTED");
        assert_eq!(at(&tc.mods, ALICE).expect("alice charged")["Sequence"], json!(8));
        assert_eq!((batch.txs_checked, batch.sandbox_checked), (1, 0));
        assert!(batch.receipts.iter().all(|r| r["source"] != "disagree"), "{:?}", batch.receipts);
    }

    /// The same for a Batch: the outer on its own changes, then each inner, each compared with its record check.
    /// The first inner pays bob past the supply (both checks fail it, its result stands in watch mode); no
    /// disagreement.
    #[test]
    fn watch_mode_compares_a_batch_outer_and_each_inner() {
        use xrpl_ledger::ledger::invariants::with_sandbox_shadow;
        let s = state((FUNDS, 0), (INITIAL_XRP - 10, 0));
        let tx = batch(vec![inner_payment(BOB, 1_000_000, 8), inner_payment([0x0D; 20], 20_000_000, 9)]);
        let mut txv = tx.fields.clone();
        txv["hash"] = json!("B0".repeat(32));
        let (tc, batch) = with_mode(Mode::Watch, || {
            with_sandbox_shadow(true, || {
                let tc = native_apply_one_changes(&s, &tx, &"B0".repeat(32), 200);
                let mut b = crate::invariant_watch::Batch::default();
                crate::invariant_watch::check(&mut b, &s, 200, &txv, &tx, &tc, 1000);
                (tc, b)
            })
        });
        let results: Vec<&str> = tc.inners.iter().map(|i| i.result.as_str()).collect();
        assert_eq!(results, vec!["tesSUCCESS", "tesSUCCESS"]);
        assert_eq!((batch.txs_checked, batch.sandbox_checked), (3, 3));
        let disagree: Vec<&Value> = batch.receipts.iter().filter(|r| r["source"] == "disagree").collect();
        assert!(disagree.is_empty(), "{disagree:?}");
        let sandbox: Vec<&str> = batch.receipts.iter().filter(|r| r["source"] == "sandbox").filter_map(|r| r["check"].as_str()).collect();
        assert!(sandbox.contains(&"XRPBalanceChecks"), "{:?}", batch.receipts);
    }

    /// rippled 3.5.0 bounds each Batch inner's record on its own (the inner's own operator(),
    /// Transactor.cpp:1802-1828; apply.cpp:214-232). Alice's and Bob's roots carry long blobs, which every
    /// ModifiedNode's FinalFields repeat: the inner Payment's record is over 918,744 bytes, its tecOVERSIZE claim
    /// (Alice's sequence) fits.
    #[test]
    fn a_batch_inner_whose_record_is_too_long_is_a_tecoversize_claim() {
        let s = state((FUNDS, 300_000), (50_000_000, 700_000));
        // A Batch carries two inners at least (temARRAY_EMPTY otherwise); the second pays a new account: Alice's
        // root and a short new one, a record that fits.
        let carol = [0x0D; 20];
        let tx = batch(vec![inner_payment(BOB, 1_000_000, 8), inner_payment(carol, 20_000_000, 9)]);
        let tc = native_apply_one_changes(&s, &tx, &"B0".repeat(32), 200);
        assert_eq!(tc.result, "tesSUCCESS");
        let results: Vec<&str> = tc.inners.iter().map(|i| i.result.as_str()).collect();
        assert_eq!(results, vec!["tecOVERSIZE", "tesSUCCESS"], "tfIndependent goes on");
        let inner = &tc.inners[0];
        assert_eq!(inner.delivered, None);
        let len = crate::meta_check::encode(&crate::meta_check::inner_meta(inner, 1, &"B0".repeat(32))).expect("encodes").len();
        assert!(len > 300_000 && len <= MAX_VL_LENGTH, "{len}");
        let nodes = xrpl_ledger::ledger::tx_meta::affected_nodes(&inner.changes);
        assert_eq!(nodes.len(), 1, "Alice's root alone");
        let alice = at(&tc.mods, ALICE).expect("alice");
        assert_eq!(alice["Sequence"], json!(10), "the outer's and both inners' sequences");
        assert_eq!(alice["Balance"], json!((FUNDS - 1000 - 20_000_000).to_string()), "the outer's fee and carol's payment");
        assert!(at(&tc.mods, BOB).is_none(), "bob is not paid");
        assert!(at(&tc.mods, carol).is_some());

        // Short records are left alone.
        let small = state((FUNDS, 16), (50_000_000, 16));
        let tc = native_apply_one_changes(&small, &tx, &"B0".repeat(32), 200);
        assert_eq!(tc.inners[0].result, "tesSUCCESS");
    }

    /// Even the claim's record (Alice's root alone) is too long: tefTOO_BIG, the inner applies nothing
    /// (Transactor.cpp:1819-1825), its sequence not consumed.
    #[test]
    fn a_batch_inner_whose_claim_is_too_long_too_is_teftoo_big() {
        // Alice's root carries 950,000 blob bytes in two fields, Domain and MessageKey, 475,000 each. (Until
        // 2026-12-09 it was one 950,000-byte Domain: no ledger object can hold that, since rippled writes no VL
        // longer than 918,744 bytes (`Serializer::addEncoded` throws "length is too large to encode"), and the SDK's
        // 0.9 codec refuses to encode it, as rippled would; its 0.1 codec wrote it.)
        let mut s = state((FUNDS, 475_000), (50_000_000, 16));
        let key = keylet::account_root_key(&ALICE);
        let mut alice: Value = serde_json::from_slice(s.state_map.lookup(&key).expect("alice")).expect("json");
        alice["MessageKey"] = json!("CD".repeat(475_000));
        s.state_map.insert(key, alice.to_string().into_bytes()).expect("insert");
        // The second inner then waits on a sequence the first never consumed (terPRE_SEQ, not applied).
        let tx = batch(vec![inner_payment(BOB, 1_000_000, 8), inner_payment(BOB, 2_000_000, 9)]);
        let tc = native_apply_one_changes(&s, &tx, &"B0".repeat(32), 200);
        let inner_results: Vec<&str> = tc.inners.iter().map(|i| i.result.as_str()).collect();
        assert_eq!(inner_results[0], "tefTOO_BIG", "{inner_results:?}");
        assert!(tc.inners[0].changes.is_empty());
        let alice = at(&tc.mods, ALICE).expect("alice");
        assert_eq!(alice["Sequence"], json!(8), "the outer's sequence only: the first inner consumed nothing");
        assert!(at(&tc.mods, BOB).is_none());
    }
}
