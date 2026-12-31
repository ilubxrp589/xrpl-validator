//! What rippled's `Transactor::operator()` does after `Transactor::apply()` (preCompute, sequence, fee, doApply)
//! and before the metadata is built, in its order (3.4.1 src/libxrpl/tx/Transactor.cpp:1597-1660; 3.5.0
//! :1726-1776, the same steps with the reset folded into `resetToFeeClaim`, :1485-1500):
//!
//! 1. The 5,200-entry cap ([`over_cap`], [`oversize_claim`]). `if (ctx_.size() > kOversizeMetaDataCap) result =
//!    tecOVERSIZE;` (3.4.1 :1604-1605, 3.5.0 :1732-1733; `kOversizeMetaDataCap = 5200`, Protocol.h:52 in 3.4.1,
//!    :56 in 3.5.0). Ungated: mainnet today. It replaces WHATEVER `apply()` returned (tes, a tec, even a
//!    tef/ter from doApply), then `processPersistentChanges(tecOVERSIZE)` (:1614-1621 → :1430-1538) resets to a
//!    fee claim and erases again the offers the discarded view had removed unfunded. The claim is applied in every
//!    pass: `canApply` comes back as `isTecClaim(tecOVERSIZE)`.
//! 2. The invariant checks ([`enforce_invariants`], [`Mode::Enforce`] only). `checkInvariants(result, fee,
//!    Full)` (3.4.1 :1640); a failure is tecINVARIANT_FAILED, `reset(fee)` (:1646-1650), and the fee claim is
//!    checked again (`ProtocolOnly`, :1657-1658): a second failure is tefINVARIANT_FAILED and nothing applies
//!    (`failInvariantCheck`, InvariantRunner.cpp:27-33). Only a result that is applied gets here: `canApply`
//!    (tesSUCCESS, or a tec claimed this pass) is decided first (:1601-1636), so a tem/tef/ter is never checked.
//!
//! The 3.5.0 metadata bound (`metaDataTooLarge`, :1802-1828) comes after both: a lone transaction's in `xrpl-node`
//! (`native_apply::bound_record`, which owns the record builder), each Batch inner's in `tx::batch`
//! (`bound_inner_record`). Both reset through [`claim_and_recheck`] and pre-screen with [`record_len_bound`].

use std::collections::HashMap;

use serde_json::Value;
use xrpl_core::types::Hash256;

use super::invariants::{self, Enforced, Mode};
use super::sandbox::{Sandbox, SandboxEntry};
use super::transactor::{claim_common, fee_charged, reset_updates_payer, TxFields, TxResult};

/// `kOversizeMetaDataCap` (rippled Protocol.h:52 at 3.4.1, :56 at 3.5.0): the most entries one transaction may
/// write; above it the transaction is a tecOVERSIZE fee claim.
pub const OVERSIZE_META_DATA_CAP: usize = 5200;

/// `kUnfundedOfferRemoveLimit` (Protocol.h:42 at 3.4.1): the most unfunded offers `removeUnfundedOffers`
/// erases again after the reset (Transactor.cpp:1212-1226).
pub const UNFUNDED_OFFER_REMOVE_LIMIT: usize = 1000;

/// A sandbox's modifications, as `Sandbox::snapshot` takes them.
pub type Snapshot = HashMap<Hash256, SandboxEntry>;

thread_local! {
    /// A test's cap for this thread ([`with_cap`]).
    static CAP: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// The cap in force: [`OVERSIZE_META_DATA_CAP`], unless a test lowered it for this thread.
pub fn cap() -> usize {
    CAP.with(std::cell::Cell::get).unwrap_or(OVERSIZE_META_DATA_CAP)
}

/// Run `f` with this thread's cap at `n` (tests: a real transaction small enough to build crosses it).
pub fn with_cap<R>(n: usize, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CAP.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(CAP.with(|c| c.replace(Some(n))));
    f()
}

/// `ctx_.size() > kOversizeMetaDataCap`: the entries written since `entry` (the sandbox when the transaction
/// started: empty for a lone transaction) are more than the cap. Counted on the sandbox as `apply()` left it,
/// before the tec reset: rippled's `ctx_` still holds doApply's writes at :1604. See `invariants::table_size`
/// for what counts.
pub fn over_cap(sb: &Sandbox, entry: &Snapshot) -> bool {
    invariants::table_size(entry, sb.modifications()) > cap()
}

/// The offers `processPersistentChanges` keeps erased for a tecOVERSIZE or tecKILLED (Transactor.cpp:1438-1477 at
/// 3.4.1): every offer the transaction's table erases (`ctx_.visit`, isDelete) whose TakerPays at the erase equals
/// the ledger's before the transaction ("only collect unfunded removals"), in key order (`items_` is a map). An
/// offer the transaction created and erased is not in the table. `entry` as for [`over_cap`].
pub fn unfunded_offer_removals(sb: &Sandbox, entry: &Snapshot) -> Vec<Hash256> {
    let base = sb.base();
    let before_of = |k: &Hash256| -> Option<Vec<u8>> {
        match entry.get(k) {
            Some(SandboxEntry::Created(b)) | Some(SandboxEntry::Modified(b)) => Some(b.clone()),
            Some(SandboxEntry::Deleted) => None,
            None => base.read_json(k),
        }
    };
    let parse = |b: &[u8]| serde_json::from_slice::<Value>(b).ok();
    let mut out: Vec<Hash256> = sb
        .modifications()
        .iter()
        .filter(|(k, e)| matches!(e, SandboxEntry::Deleted) && !matches!(entry.get(*k), Some(SandboxEntry::Deleted)))
        .filter_map(|(k, _)| {
            let before = before_of(k).as_deref().and_then(parse)?;
            if before.get("LedgerEntryType").and_then(Value::as_str) != Some("Offer") {
                return None;
            }
            let at_erase = sb.deleted_content(k).and_then(parse).unwrap_or_else(|| before.clone());
            same_amount(before.get("TakerPays"), at_erase.get("TakerPays")).then_some(*k)
        })
        .collect();
    out.sort_unstable_by_key(|h| h.0);
    out
}

/// STAmount `==` on two engine-JSON amounts: the same asset and the same value, however the JSON spells it.
fn same_amount(a: Option<&Value>, b: Option<&Value>) -> bool {
    if a == b {
        return true;
    }
    let (Some(a), Some(b)) = (a, b) else { return false };
    match (crate::flow::payment_flow::amount_from_json(a), crate::flow::payment_flow::amount_from_json(b)) {
        (Some(x), Some(y)) => x.asset == y.asset && x.amount == y.amount,
        _ => false,
    }
}

/// The cap's claim: `processPersistentChanges(tecOVERSIZE, fee)` (Transactor.cpp:1430-1538 at 3.4.1).
/// - Harvest the unfunded offer removals from the view as `apply()` left it ([`unfunded_offer_removals`]).
/// - `reset(fee)` (:1295-1376): discard everything since `entry`, charge the fee (capped at what the payer
///   holds) and consume the sequence or ticket again ([`claim_common`]). No AccountTxnID: reset does not set it.
/// - `removeUnfundedOffers` (:1212-1226): each harvested offer still there is erased again with `offerDelete`,
///   at most [`UNFUNDED_OFFER_REMOVE_LIMIT`].
///
/// Returns tecOVERSIZE, or tefINTERNAL when the reset finds no account to charge (`reset` :1301-1302).
pub fn oversize_claim(tx: &TxFields, sb: &mut Sandbox, entry: &Snapshot) -> TxResult {
    let offers = unfunded_offer_removals(sb, entry);
    sb.restore_snapshot(entry.clone());
    if !claim_common(tx, sb).is_success() {
        sb.restore_snapshot(entry.clone());
        return TxResult::TefInternal;
    }
    erase_offers(sb, offers);
    TxResult::Oversize
}

/// `removeUnfundedOffers`: each of these offers that is still there is erased again, [`UNFUNDED_OFFER_REMOVE_LIMIT`] of them at most.
fn erase_offers(sb: &mut Sandbox, offers: Vec<Hash256>) {
    let mut removed = 0;
    for k in offers {
        let Some(offer) = sb.read(&k).and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { continue };
        if offer.get("LedgerEntryType").and_then(Value::as_str) != Some("Offer") {
            continue;
        }
        let Some(owner) = offer.get("Account").and_then(Value::as_str).and_then(crate::tx::offer::decode20) else {
            continue;
        };
        crate::tx::offer::delete_maker_offer(sb, &k, &offer, &owner);
        removed += 1;
        if removed == UNFUNDED_OFFER_REMOVE_LIMIT {
            break;
        }
    }
}

/// tecKILLED (`processPersistentChanges`): of the dead offers that the transaction met, and that its `do_apply` left erased over `snapshot`, the
/// thousand with the lowest keys go. [`over_cap`] has counted them all before (finding 488).
pub fn settle_killed(sb: &mut Sandbox, snapshot: Snapshot) {
    let offers = unfunded_offer_removals(sb, &snapshot);
    if offers.len() > UNFUNDED_OFFER_REMOVE_LIMIT {
        sb.restore_snapshot(snapshot);
        erase_offers(sb, offers);
    }
}

/// What stays of a transaction that only claims a fee: `snapshot`, which is what `apply_common` left, and what its result keeps besides.
/// `reset` also updates a payer that paid nothing ([`reset_updates_payer`]; the snapshot was taken after `payFee`, which does not).
pub fn settle_claimed(tx: &TxFields, result: TxResult, sb: &mut Sandbox, snapshot: Snapshot) {
    match result {
        TxResult::Expired => super::apply::settle_expired(sb, snapshot),
        TxResult::Killed => settle_killed(sb, snapshot),
        TxResult::Incomplete => {} // AMMDelete has kept only what goes
        _ => sb.restore_snapshot(snapshot),
    }
    reset_updates_payer(tx, sb);
}

/// What one transaction burned, for the checks' `fee`: the Fee capped at what its payer held when it started
/// (`reset` caps it the same way; a tesSUCCESS passed checkFee, so it is the Fee). 0 for a Batch inner.
pub fn fee_of(tx: &TxFields, sb: &Sandbox, entry: &Snapshot) -> u64 {
    if entry.is_empty() {
        return fee_charged(tx, &Sandbox::new(sb.base()));
    }
    let mut at_entry = Sandbox::new(sb.base());
    at_entry.restore_snapshot(entry.clone());
    fee_charged(tx, &at_entry)
}

/// The invariant step of `Transactor::operator()` ([`Mode::Enforce`] only; any other mode returns `result`
/// untouched and checks nothing here: watch mode checks beside the records, `invariant_watch` in xrpl-node).
/// - Only an applied result is checked: tesSUCCESS or a claimed tec ([`TxResult::is_claimed`]; not our
///   `Unsupported` placeholder).
/// - `sb` holds the transaction as it will be filed, over `entry`. A failure resets it to a fee claim
///   ([`claim_common`] after discarding everything since `entry`) and checks the claim with result
///   tecINVARIANT_FAILED; a second failure (or a crashed check, rippled's exception path) discards everything:
///   tefINVARIANT_FAILED. A reset with no account to charge is tefINTERNAL, nothing applied.
/// - `inner`: a Batch inner's position, for the log ([`invariants::take_enforced`]).
///
/// Returns the result and whether the checks failed (the transaction was reset, or nothing applies).
///
/// [`Mode::Watch`] with the sandbox shadow on (`invariants::sandbox_shadow_on`): the same check runs on the same
/// sandbox, log-only (`invariants::note_shadow`), and the result stands whatever it finds.
pub fn enforce_invariants(tx: &TxFields, sb: &mut Sandbox, entry: &Snapshot, result: TxResult, inner: Option<usize>) -> (TxResult, bool) {
    if !result.is_claimed() || result == TxResult::Unsupported {
        return (result, false);
    }
    if invariants::mode() != Mode::Enforce {
        if invariants::sandbox_shadow_on() {
            shadow_check(tx, sb, entry, result, inner);
        }
        return (result, false);
    }
    let fee = fee_of(tx, sb, entry);
    let failures = invariants::check_sandbox(sb, entry, tx, result.code_str(), fee);
    let mut log = Enforced {
        inner,
        result: result.code_str().to_string(),
        failures,
        outcome: result.code_str().to_string(),
        claim_failures: Vec::new(),
    };
    if log.failures.is_empty() {
        invariants::note_enforced(log);
        return (result, false);
    }
    let outcome = claim_and_recheck(tx, sb, entry, TxResult::InvariantFailed, fee, &mut log.claim_failures);
    log.outcome = outcome.code_str().to_string();
    invariants::note_enforced(log);
    (outcome, true)
}

/// Watch mode's log-only copy of the enforce-mode check (`check_sandbox` with the fee the payer could pay):
/// one shadow entry for `inner` (None: the transaction itself) whose outcome is its result. A Batch inner or a lone
/// transaction that a record bound then resets calls it again on the claim, replacing its entry
/// ([`replace_shadow`]).
pub fn shadow_check(tx: &TxFields, sb: &Sandbox, entry: &Snapshot, result: TxResult, inner: Option<usize>) {
    let fee = fee_of(tx, sb, entry);
    let failures = invariants::check_sandbox(sb, entry, tx, result.code_str(), fee);
    invariants::note_shadow(Enforced {
        inner,
        result: result.code_str().to_string(),
        failures,
        outcome: result.code_str().to_string(),
        claim_failures: Vec::new(),
    });
}

/// [`shadow_check`] for a transaction already in the shadow log that a post-apply step reset to a fee claim (a
/// record over 3.5.0's bound): its entry is checked again on the claim, which is what its record files.
pub fn replace_shadow(tx: &TxFields, sb: &Sandbox, entry: &Snapshot, result: TxResult, inner: Option<usize>) {
    if !invariants::sandbox_shadow_on() {
        return;
    }
    drop_shadow(inner);
    if result.is_claimed() {
        shadow_check(tx, sb, entry, result, inner);
    }
}

/// Forget `inner`'s shadow entry (None: the transaction itself): a post-apply step left it with nothing applied
/// (tefTOO_BIG, a reset with no account to charge), so rippled checks nothing and no record is filed.
pub fn drop_shadow(inner: Option<usize>) {
    let kept: Vec<Enforced> = invariants::take_shadow().into_iter().filter(|e| e.inner != inner).collect();
    for e in kept {
        invariants::note_shadow(e);
    }
}

/// 3.5.0's `resetToFeeClaim(result, fee)` (Transactor.cpp:1485-1500; 3.4.1 inline at :1646-1659): reset to a fee
/// claim over `entry`, then the ProtocolOnly re-check with `result` in [`Mode::Enforce`]; a failure there is
/// tefINVARIANT_FAILED and nothing applies. `claim_failures` gets what failed on the claim.
pub fn claim_and_recheck(
    tx: &TxFields,
    sb: &mut Sandbox,
    entry: &Snapshot,
    result: TxResult,
    fee: u64,
    claim_failures: &mut Vec<invariants::Failure>,
) -> TxResult {
    sb.restore_snapshot(entry.clone());
    if !claim_common(tx, sb).is_success() {
        sb.restore_snapshot(entry.clone());
        return TxResult::TefInternal;
    }
    if invariants::mode() != Mode::Enforce {
        return result;
    }
    // The claim burned what the payer could pay of the fee (reset caps it), the same `fee` as before.
    *claim_failures = invariants::check_sandbox(sb, entry, tx, result.code_str(), fee);
    if !claim_failures.is_empty() {
        sb.restore_snapshot(entry.clone());
        return TxResult::TefInvariantFailed;
    }
    result
}

/// What a record adds per object beyond the object's own fields: the node's wrapper and end marker,
/// LedgerEntryType, LedgerIndex, the node-level PreviousTxnID/PreviousTxnLgrSeq and the sections' markers (under
/// 100 bytes), and any required field the encoder fills in. Also the record's own fields (TransactionIndex,
/// TransactionResult, DeliveredAmount, ParentBatchID, the AffectedNodes array).
pub const RECORD_NODE_ALLOWANCE: usize = 512;

/// An upper bound on the length of a record, from the lengths of the objects it is built from, so the exact
/// record (rippled 3.5.0's bound, Transactor.cpp:1802-1828) is built and measured only when it could be over
/// `shamap::tx_tree::MAX_VL_LENGTH`:
/// - `written`: each object the transaction wrote, `(length before, length after)` in engine JSON (a deleted
///   object's after is its content at the erase). Its sections are fields of the object before (PreviousFields)
///   and after (FinalFields, NewFields); an object encodes to no more than twice its engine JSON (every field's
///   JSON spells its name and value at least half as long as its binary header and value: hex doubles a blob,
///   hash or account; the shortest numeric JSON, `"Fee":"0"`, is as long as its 9 bytes). A raw (binary) leaf is
///   its own length. Each one also allows for threadOwners threading up to two owner roots
///   (ApplyStateTable.cpp:707-737) the transaction did not write: a node with threading only.
/// - `unchanged`: each object the transaction wrote back unchanged, by its length: threading gives it a node with
///   FinalFields.
pub fn record_len_bound(written: impl IntoIterator<Item = (usize, usize)>, unchanged: impl IntoIterator<Item = usize>) -> usize {
    let mut bound = RECORD_NODE_ALLOWANCE;
    for (before, after) in written {
        bound += 2 * (before + after) + 3 * RECORD_NODE_ALLOWANCE;
    }
    for len in unchanged {
        bound += 4 * len + RECORD_NODE_ALLOWANCE;
    }
    bound
}

/// Whether rippled claims a result that the post-apply steps turned `from` into, under tapRETRY (a pass where a
/// retry is still certain): the steps run after `canApply`, which tapRETRY decides from the ORIGINAL result. A
/// tesSUCCESS is always applied; a tec is applied under tapRETRY only when doApply returned one of the four codes
/// `processPersistentChanges` takes whatever the flags (`close::ALWAYS_CLAIMED`). Otherwise the original waits for
/// a later pass and the checks never run in this one.
pub fn claimed_under_retry(from: &str, from_do_apply: bool) -> bool {
    from.starts_with("tes") || (from_do_apply && super::close::ALWAYS_CLAIMED.contains(&from))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::amendments as am;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::invariants::{feature_id, take_enforced, with_mode};
    use crate::ledger::keylet;
    use crate::ledger::sandbox::apply_modifications;
    use crate::ledger::state::LedgerState;
    use crate::ledger::transactor::{apply_common, Transactor};
    use crate::tx::dispatch::apply_on_sandbox;
    use serde_json::json;

    const ALICE: [u8; 20] = [0x11; 20];
    const BOB: [u8; 20] = [0x12; 20];
    const CAROL: [u8; 20] = [0x13; 20];
    const X: [u8; 20] = [0x14; 20];
    const GW: [u8; 20] = [0xA0; 20];
    const GW2: [u8; 20] = [0xA1; 20];
    /// 10,000 XRP.
    const FUNDS: u64 = 10_000_000_000;
    /// `INITIAL_XRP` in drops: XRPBalanceChecks' ceiling.
    const INITIAL_XRP: u64 = 100_000_000_000_000_000;
    const LSF_GLOBAL_FREEZE: u64 = 0x0040_0000;

    fn new_state(extra: &[&str]) -> LedgerState {
        let mut state = LedgerState::new_unverified(LedgerHeader {
            sequence: 100, total_coins: INITIAL_XRP, parent_hash: Hash256([0; 32]), transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]), parent_close_time: 0, close_time: 10, close_time_resolution: 10, close_flags: 0,
        });
        let mut rules: Vec<String> = [am::FIX_CLEANUP_3_2_0, am::FIX_CLEANUP_3_3_0, am::FIX_CLEANUP_3_4_0].iter().map(|s| s.to_string()).collect();
        rules.extend(extra.iter().map(|n| feature_id(n)));
        put(&mut state, keylet::amendments_key(), &json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": rules}));
        state
    }

    fn put(state: &mut LedgerState, key: Hash256, v: &Value) {
        state.state_map.insert(key, serde_json::to_vec(v).unwrap()).unwrap();
    }

    fn account(state: &mut LedgerState, id: &[u8; 20], balance: u64) {
        put(state, keylet::account_root_key(id), &json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(id), "Balance": balance.to_string(),
            "Sequence": 1, "OwnerCount": 0, "Flags": 0,
        }));
    }

    fn usd() -> [u8; 20] {
        let mut c = [0u8; 20];
        c[12..15].copy_from_slice(b"USD");
        c
    }

    fn usd_of(issuer: &[u8; 20], value: &str) -> Value {
        json!({"currency": "USD", "issuer": hex::encode(issuer), "value": value})
    }

    /// `holder`'s USD line to `issuer` (every holder here sorts below every issuer), holding `held`.
    fn line(state: &mut LedgerState, holder: &[u8; 20], issuer: &[u8; 20], held: &str) {
        let cur = hex::encode_upper(usd());
        put(state, keylet::ripple_state_key(holder, issuer, &usd()), &json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
            "Balance": {"currency": cur, "issuer": "0000000000000000000000000000000000000000", "value": held},
            "LowLimit": {"currency": cur, "issuer": hex::encode(holder), "value": "1000"},
            "HighLimit": {"currency": cur, "issuer": hex::encode(issuer), "value": "0"},
            "LowNode": "0", "HighNode": "0",
        }));
    }

    fn read(sb: &Sandbox, key: &Hash256) -> Option<Value> {
        sb.read(key).map(|b| serde_json::from_slice(&b).unwrap())
    }

    fn tx(account: [u8; 20], tx_type: &str, fields: Value) -> TxFields {
        TxFields {
            account, tx_type: tx_type.to_string(), fee: 10, sequence: 1, ticket_seq: None, last_ledger_seq: None,
            fields, inner_batch: false,
        }
    }

    fn xrp_payment(from: [u8; 20], to: [u8; 20], drops: u64) -> TxFields {
        tx(from, "Payment", json!({"TransactionType": "Payment", "Account": hex::encode(from), "Destination": hex::encode(to),
                                   "Amount": drops.to_string(), "Fee": "10", "Sequence": 1, "Flags": 0}))
    }

    fn balance_seq(sb: &Sandbox, id: &[u8; 20]) -> (u64, u64) {
        let r = read(sb, &keylet::account_root_key(id)).unwrap();
        (r["Balance"].as_str().unwrap().parse().unwrap(), r["Sequence"].as_u64().unwrap())
    }

    fn key(n: u32) -> Hash256 {
        let mut h = [0x5Cu8; 32];
        h[28..].copy_from_slice(&n.to_be_bytes());
        Hash256(h)
    }

    /// ApplyStateTable::size (ApplyStateTable.cpp:61-77): erase, insert and modify count, a read (a peek
    /// without update) does not, an insert erased again leaves nothing; over an `entry` (a Batch inner) only what
    /// the inner wrote since counts, an erase of an object an earlier inner created included.
    #[test]
    fn the_table_counts_inserts_modifies_and_erases_not_reads() {
        let mut state = new_state(&[]);
        for n in [1, 2, 3, 5] {
            put(&mut state, key(n), &json!({"LedgerEntryType": "Check", "v": n}));
        }
        let mut sb = Sandbox::new(&state);
        let _ = sb.read(&key(5));
        sb.write(key(1), serde_json::to_vec(&json!({"LedgerEntryType": "Check", "v": 10})).unwrap());
        sb.write(key(2), serde_json::to_vec(&json!({"LedgerEntryType": "Check", "v": 2})).unwrap()); // written back as it was
        sb.delete(key(3));
        sb.write(key(4), b"{}".to_vec());
        sb.write(key(6), b"{}".to_vec());
        sb.delete(key(6)); // inserted and erased: not in the table
        sb.aux_set(b"bookkeeping".to_vec());
        assert_eq!(invariants::table_size(&HashMap::new(), sb.modifications()), 4, "1 modify, 1 write-back, 1 erase, 1 insert");
        let entry = sb.snapshot();
        assert_eq!(invariants::table_size(&entry, sb.modifications()), 0);
        sb.write(key(1), serde_json::to_vec(&json!({"LedgerEntryType": "Check", "v": 11})).unwrap());
        sb.delete(key(4)); // created before the entry: an erase to this transaction
        sb.write(key(7), b"{}".to_vec());
        assert_eq!(invariants::table_size(&entry, sb.modifications()), 3);
    }

    fn filled(state: &LedgerState, entries: usize) -> Sandbox<'_> {
        let mut sb = Sandbox::new(state);
        assert!(apply_common(&xrp_payment(ALICE, BOB, 1), &mut sb).is_success(), "alice's root: one entry");
        for n in 0..entries - 1 {
            sb.write(key(n as u32), serde_json::to_vec(&json!({"LedgerEntryType": "Check", "n": n})).unwrap());
        }
        sb
    }

    /// `kOversizeMetaDataCap = 5200` (Protocol.h:52 at 3.4.1), compared with `>` (Transactor.cpp:1604): a table of
    /// 5,200 entries stands, one of 5,201 is a tecOVERSIZE.
    #[test]
    fn the_cap_is_5200_entries_and_5201_is_over_it() {
        assert_eq!(OVERSIZE_META_DATA_CAP, 5200);
        assert_eq!(cap(), 5200);
        let mut state = new_state(&[]);
        account(&mut state, &ALICE, FUNDS);
        account(&mut state, &BOB, FUNDS);
        let at = filled(&state, 5200);
        assert_eq!(invariants::table_size(&HashMap::new(), at.modifications()), 5200);
        assert!(!over_cap(&at, &HashMap::new()));
        let mut over = filled(&state, 5201);
        assert!(over_cap(&over, &HashMap::new()));
        let tx = xrp_payment(ALICE, BOB, 1);
        assert_eq!(oversize_claim(&tx, &mut over, &HashMap::new()), TxResult::Oversize);
        let c = over.into_changes();
        assert_eq!(c.mods.len(), 1, "the fee claim alone: alice's root");
        assert!(with_cap(5, || cap() == 5) && cap() == 5200, "a test's cap is restored");
    }

    /// Offers on the XRP → USD book: alice's (to be removed unfunded) and carol's (to be consumed).
    fn book() -> LedgerState {
        let mut state = new_state(&[]);
        for id in [ALICE, BOB, CAROL, GW] {
            account(&mut state, &id, FUNDS);
        }
        line(&mut state, &ALICE, &GW, "10");
        line(&mut state, &CAROL, &GW, "10");
        let mut sb = Sandbox::new(&state);
        let offer = crate::tx::offer::OfferCreateTransactor;
        for who in [ALICE, CAROL] {
            let t = tx(who, "OfferCreate", json!({"TakerPays": "10000000", "TakerGets": usd_of(&GW, "10")}));
            assert_eq!(offer.do_apply(&t, &mut sb), TxResult::Success);
        }
        let mods = sb.into_modifications();
        apply_modifications(&mut state, mods).unwrap();
        state
    }

    /// processPersistentChanges(tecOVERSIZE) (Transactor.cpp:1430-1538 at 3.4.1): the offers the discarded view
    /// erased with their TakerPays as the ledger had it (unfunded removals) are erased again after the reset; an
    /// offer consumed before its erase comes back, and so does everything else.
    #[test]
    fn an_oversize_claim_keeps_the_unfunded_offer_removals_and_nothing_else() {
        let state = book();
        let (alice_offer, carol_offer) = (keylet::offer_key(&ALICE, 1), keylet::offer_key(&CAROL, 1));
        let carol_before = state.read_json(&carol_offer).unwrap();
        let alice_root = |sb: &Sandbox| read(sb, &keylet::account_root_key(&ALICE)).unwrap();
        assert_eq!(alice_root(&Sandbox::new(&state))["OwnerCount"], json!(1));
        let t = xrp_payment(BOB, CAROL, 1);
        let mut sb = Sandbox::new(&state);
        assert!(apply_common(&t, &mut sb).is_success());
        let alice_json: Value = serde_json::from_slice(&state.read_json(&alice_offer).unwrap()).unwrap();
        crate::tx::offer::delete_maker_offer(&mut sb, &alice_offer, &alice_json, &ALICE);
        let mut carol_json: Value = serde_json::from_slice(&carol_before).unwrap();
        carol_json["TakerPays"] = json!("4000000");
        sb.write(carol_offer, serde_json::to_vec(&carol_json).unwrap());
        crate::tx::offer::delete_maker_offer(&mut sb, &carol_offer, &carol_json, &CAROL);
        sb.write(key(1), b"{}".to_vec());
        assert_eq!(unfunded_offer_removals(&sb, &HashMap::new()), vec![alice_offer]);

        assert_eq!(oversize_claim(&t, &mut sb, &HashMap::new()), TxResult::Oversize);
        assert!(!sb.exists(&alice_offer), "the unfunded offer stays erased");
        assert_eq!(alice_root(&sb)["OwnerCount"], json!(0));
        let alice_dir = read(&sb, &keylet::owner_dir_key(&ALICE));
        assert!(alice_dir.as_ref().is_none_or(|d| !d["Indexes"].to_string().contains(&hex::encode_upper(alice_offer.0))));
        assert_eq!(sb.read(&carol_offer), Some(carol_before), "the consumed offer is back as it was");
        assert!(!sb.exists(&key(1)));
        assert_eq!(balance_seq(&sb, &BOB), (FUNDS - 10, 2), "bob's fee and sequence");
        assert_eq!(balance_seq(&sb, &CAROL), (FUNDS, 1), "carol is not paid");
    }

    /// removeUnfundedOffers stops at kUnfundedOfferRemoveLimit = 1000 (Transactor.cpp:1212-1226, Protocol.h:42),
    /// taking the offers in the table's key order.
    #[test]
    fn an_oversize_claim_erases_at_most_1000_unfunded_offers_in_key_order() {
        let mut state = new_state(&[]);
        account(&mut state, &BOB, FUNDS);
        let mut alice: Value = json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode(ALICE), "Balance": FUNDS.to_string(),
                                      "Sequence": 1, "OwnerCount": 1001, "Flags": 0});
        put(&mut state, keylet::account_root_key(&ALICE), &alice);
        let offers: Vec<Hash256> = (0..1001).map(|n| key(10_000 + n)).collect();
        for k in &offers {
            put(&mut state, *k, &json!({"LedgerEntryType": "Offer", "Account": hex::encode(ALICE), "TakerPays": "1000000",
                                       "TakerGets": usd_of(&GW, "1"), "BookDirectory": "77".repeat(32), "BookNode": "0", "OwnerNode": "0",
                                       "Sequence": 1, "Flags": 0}));
        }
        let t = xrp_payment(BOB, ALICE, 1);
        let mut sb = Sandbox::new(&state);
        for k in offers.iter().rev() {
            sb.delete(*k);
        }
        assert_eq!(unfunded_offer_removals(&sb, &HashMap::new()), offers, "key order");
        assert_eq!(oversize_claim(&t, &mut sb, &HashMap::new()), TxResult::Oversize);
        let gone = offers.iter().filter(|k| !sb.exists(k)).count();
        assert_eq!(gone, 1000);
        assert!(sb.exists(offers.last().unwrap()), "the 1,001st by key is left");
        alice = read(&sb, &keylet::account_root_key(&ALICE)).unwrap();
        assert_eq!(alice["OwnerCount"], json!(1));
    }

    /// The whole pipeline (dispatch::apply_on_sandbox): a Payment writing two entries is a tecOVERSIZE fee claim
    /// under a cap of 1 and applies under a cap of 2.
    #[test]
    fn a_transaction_over_the_cap_is_a_tecoversize_fee_claim_in_the_pipeline() {
        let mut state = new_state(&[]);
        account(&mut state, &ALICE, FUNDS);
        account(&mut state, &BOB, FUNDS);
        let t = xrp_payment(ALICE, BOB, 1_000_000);
        let (r, applied, sb) = with_cap(1, || {
            let mut sb = Sandbox::new(&state);
            let (r, applied) = apply_on_sandbox(&t, &mut sb);
            (r, applied, sb)
        });
        assert_eq!((r, applied), (TxResult::Oversize, true));
        assert_eq!(balance_seq(&sb, &ALICE), (FUNDS - 10, 2));
        assert_eq!(balance_seq(&sb, &BOB), (FUNDS, 1), "bob is not paid");
        let (r, sb) = with_cap(2, || {
            let mut sb = Sandbox::new(&state);
            let (r, _) = apply_on_sandbox(&t, &mut sb);
            (r, sb)
        });
        assert_eq!(r, TxResult::Success);
        assert_eq!(balance_seq(&sb, &BOB), (FUNDS + 1_000_000, 1));
    }

    /// A Payment that takes bob's balance over the whole XRP supply fails XRPBalanceChecks
    /// (InvariantCheck.cpp:237-280). Watch: applied as it is. Enforce: tecINVARIANT_FAILED, alice's fee and
    /// sequence only (Transactor.cpp:1640-1659 at 3.4.1).
    #[test]
    fn enforcing_resets_a_failing_transaction_to_a_tecinvariant_failed_fee_claim() {
        let mut state = new_state(&[]);
        account(&mut state, &ALICE, FUNDS);
        account(&mut state, &BOB, INITIAL_XRP - 10);
        let t = xrp_payment(ALICE, BOB, 1_000_000);
        let watch = with_mode(Mode::Watch, || {
            let mut sb = Sandbox::new(&state);
            let r = apply_on_sandbox(&t, &mut sb);
            let fails = invariants::check_sandbox(&sb, &HashMap::new(), &t, "tesSUCCESS", 10);
            (r, fails, balance_seq(&sb, &BOB), take_enforced())
        });
        assert_eq!(watch.0, (TxResult::Success, true));
        // ValidAmounts (fixCleanup3_2_0, InvariantCheck.cpp ValidAmounts) refuses the out-of-range XRP too.
        assert_eq!(watch.1.iter().map(|f| f.check).collect::<Vec<_>>(), vec!["XRPBalanceChecks", "ValidAmounts"]);
        assert_eq!(watch.2, (INITIAL_XRP - 10 + 1_000_000, 1));
        assert!(watch.3.is_empty(), "watch mode logs nothing here");

        let (r, sb_bal, log) = with_mode(Mode::Enforce, || {
            let mut sb = Sandbox::new(&state);
            let r = apply_on_sandbox(&t, &mut sb);
            (r, (balance_seq(&sb, &ALICE), balance_seq(&sb, &BOB)), take_enforced())
        });
        assert_eq!(r, (TxResult::InvariantFailed, true));
        assert_eq!(sb_bal, ((FUNDS - 10, 2), (INITIAL_XRP - 10, 1)));
        assert_eq!(log.len(), 1);
        assert_eq!((log[0].result.as_str(), log[0].outcome.as_str()), ("tesSUCCESS", "tecINVARIANT_FAILED"));
        assert_eq!(log[0].failures[0].check, "XRPBalanceChecks");
        assert!(log[0].claim_failures.is_empty());
    }

    /// The fee claim fails too (alice's own balance is over the supply, before and after): tefINVARIANT_FAILED and
    /// nothing applied (InvariantRunner.cpp:27-33, Transactor.cpp:1657-1665).
    #[test]
    fn a_fee_claim_that_fails_too_is_tefinvariant_failed_and_nothing_applies() {
        let mut state = new_state(&[]);
        account(&mut state, &ALICE, INITIAL_XRP + 1_000_000_000);
        account(&mut state, &BOB, FUNDS);
        let t = xrp_payment(ALICE, BOB, 1_000_000);
        let (r, sb_len, log) = with_mode(Mode::Enforce, || {
            let mut sb = Sandbox::new(&state);
            let r = apply_on_sandbox(&t, &mut sb);
            (r, sb.modifications().len(), take_enforced())
        });
        assert_eq!(r, (TxResult::TefInvariantFailed, false));
        assert_eq!(sb_len, 0, "nothing applied");
        assert_eq!(log[0].outcome, "tefINVARIANT_FAILED");
        assert_eq!(log[0].claim_failures[0].check, "XRPBalanceChecks");
    }

    /// Only an applied result is checked: a tem/tef/ter never reaches the runner (canApply, Transactor.cpp:1631).
    #[test]
    fn a_result_that_applies_nothing_is_not_checked() {
        let mut state = new_state(&[]);
        account(&mut state, &ALICE, INITIAL_XRP + 1_000_000_000);
        let mut sb = Sandbox::new(&state);
        let t = xrp_payment(ALICE, BOB, 1_000_000);
        for r in [TxResult::PastSeq, TxResult::Malformed, TxResult::PreSeq] {
            let out = with_mode(Mode::Enforce, || enforce_invariants(&t, &mut sb, &HashMap::new(), r, None));
            assert_eq!(out, (r, false));
        }
        assert!(take_enforced().is_empty());
    }

    /// G3 (map A-iv; ours applied it, rippled 3.4.1 does not): X, a holder on every changed USD line, has
    /// lsfGlobalFreeze set on its own account. Alice's OfferCreate crosses X's offer of GW2's USD for GW's USD, so X
    /// both receives (GW's USD) and sends (GW2's USD). TransfersNotFrozen groups the two lines under X as "issuer"
    /// (FreezeInvariant.cpp recordBalanceChanges) and, with DeepFreeze enabled, enforces X's global freeze on them:
    /// rippled's result is tecINVARIANT_FAILED, alice's fee and sequence only, X's offer standing.
    #[test]
    fn g3_a_holder_only_account_under_global_freeze_fails_the_crossing_when_enforcing() {
        let state = g3_state(&["DeepFreeze"]);
        let (r, x_offer_left, _, fails, _) = g3_cross(&state, Mode::Watch);
        assert_eq!(r, (TxResult::Success, true), "the crossing itself is allowed: X issues nothing");
        assert!(!x_offer_left, "X's offer was taken");
        assert_eq!(fails.iter().map(|f| f.check).collect::<Vec<_>>(), vec!["TransfersNotFrozen"], "{fails:?}");

        let (r, x_offer_left, alice, _, log) = g3_cross(&state, Mode::Enforce);
        assert_eq!(r, (TxResult::InvariantFailed, true), "{log:?}");
        assert!(x_offer_left, "reset: X's offer stands");
        assert_eq!(alice, (FUNDS - 10, 2), "alice's fee and sequence only");
        assert_eq!(log[0].failures.iter().map(|f| f.check).collect::<Vec<_>>(), vec!["TransfersNotFrozen"]);
    }

    /// G3 under fixCleanup3_5_0 (rippled 3.5.0 FreezeInvariant.cpp:221-226, :267-273): X is a holder on every line
    /// of its group, so its own freeze flags are not judged and the crossing applies, enforced or not.
    #[test]
    fn g3_with_fix_cleanup_3_5_0_the_crossing_applies_when_enforcing() {
        assert_eq!(feature_id("fixCleanup3_5_0"), am::FIX_CLEANUP_3_5_0);
        let state = g3_state(&["DeepFreeze", "fixCleanup3_5_0"]);
        let (r, x_offer_left, alice, fails, log) = g3_cross(&state, Mode::Enforce);
        assert_eq!(r, (TxResult::Success, true), "{log:?}");
        assert!(!x_offer_left);
        assert_eq!(alice.1, 2);
        assert!(fails.is_empty(), "{fails:?}");
        assert_eq!(log.len(), 1);
        assert!(log[0].failures.is_empty());
    }

    type G3Run = ((TxResult, bool), bool, (u64, u64), Vec<invariants::Failure>, Vec<Enforced>);

    /// Alice's OfferCreate crossing X's offer, in `mode`; what it returned, whether X's offer is left, Alice's
    /// balance and sequence, the checks that fail on the result, and the enforced log.
    fn g3_cross(state: &LedgerState, mode: Mode) -> G3Run {
        let cross = tx(ALICE, "OfferCreate", json!({"TakerPays": usd_of(&GW2, "10"), "TakerGets": usd_of(&GW, "10")}));
        let x_offer_key = keylet::offer_key(&X, 1);
        with_mode(mode, || {
            let mut sb = Sandbox::new(state);
            let r = apply_on_sandbox(&cross, &mut sb);
            let watch = invariants::check_sandbox(&sb, &HashMap::new(), &cross, r.0.code_str(), 10);
            (r, sb.exists(&x_offer_key), balance_seq(&sb, &ALICE), watch, take_enforced())
        })
    }

    /// X holds GW's USD (none yet) and GW2's USD (100), offers 10 of GW2's for 10 of GW's, and has lsfGlobalFreeze
    /// on its own root; alice holds 100 of GW's USD and a line to GW2.
    fn g3_state(amendments: &[&str]) -> LedgerState {
        let mut state = new_state(amendments);
        for id in [ALICE, X, GW, GW2] {
            account(&mut state, &id, FUNDS);
        }
        line(&mut state, &ALICE, &GW, "100");
        line(&mut state, &ALICE, &GW2, "0");
        line(&mut state, &X, &GW, "0");
        line(&mut state, &X, &GW2, "100");
        let mut sb = Sandbox::new(&state);
        let x_offer = tx(X, "OfferCreate", json!({"TakerPays": usd_of(&GW, "10"), "TakerGets": usd_of(&GW2, "10")}));
        assert_eq!(crate::tx::offer::OfferCreateTransactor.do_apply(&x_offer, &mut sb), TxResult::Success);
        let mods = sb.into_modifications();
        apply_modifications(&mut state, mods).unwrap();
        let x_root = keylet::account_root_key(&X);
        let mut x: Value = serde_json::from_slice(&state.read_json(&x_root).unwrap()).unwrap();
        x["Flags"] = json!(LSF_GLOBAL_FREEZE);
        put(&mut state, x_root, &x);
        state
    }

    /// The pass rule for the invariant step's codes: they follow the original result's `canApply`.
    #[test]
    fn the_invariant_step_codes_follow_the_original_results_pass() {
        assert!(claimed_under_retry("tesSUCCESS", false));
        assert!(claimed_under_retry("tesSUCCESS", true));
        for c in super::super::close::ALWAYS_CLAIMED {
            assert!(claimed_under_retry(c, true), "{c} from doApply");
            assert!(!claimed_under_retry(c, false), "{c} from preclaim waits");
        }
        assert!(!claimed_under_retry("tecPATH_DRY", true));
        assert!(!claimed_under_retry("tecINVARIANT_FAILED", true), "a transactor's own tecINVARIANT_FAILED waits");
    }
}
