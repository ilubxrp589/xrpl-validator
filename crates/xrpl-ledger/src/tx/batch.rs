//! rippled `Batch` (BatchV1_1 — `Batch.cpp`, `apply.cpp
//! applyBatchTransactions`): one outer transaction carrying 2..8 inner
//! transactions applied inside it under one of four modes. The outer's own
//! `doApply` is empty (fee and sequence are the common changes); the inners
//! run on a view over the batch view and fold in by result.
//!
//! Not modelled: BatchSigners signature verification. The engine verifies no
//! signatures today (validated ledgers carry only verified transactions);
//! the structural checks on the signer set are enforced.
use crate::ledger::sandbox::{Sandbox, SandboxEntry, AUX_KEY};
use crate::ledger::threading::InnerTouch;
use crate::ledger::transactor::{Transactor, TxFields, TxResult};
use crate::shamap::tx_tree::MAX_VL_LENGTH;
use crate::tx::dispatch::{apply_on_sandbox_at, is_pseudo};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use xrpl_core::types::Hash256;

// Result codes below track rippled 3.3.0
// (libxrpl/tx/transactors/system/Batch.cpp), not the older FFI-vendored copy.
pub const TF_ALL_OR_NOTHING: u64 = 0x0001_0000;
pub const TF_ONLY_ONE: u64 = 0x0002_0000;
pub const TF_UNTIL_FAILURE: u64 = 0x0004_0000;
pub const TF_INDEPENDENT: u64 = 0x0008_0000;
pub const TF_INNER_BATCH_TXN: u64 = 0x4000_0000;
pub const MAX_BATCH_TX_COUNT: usize = 8;
/// `kMaxBatchSigners = kMaxBatchTxCount * 3` (Protocol.h) — the BatchSigners
/// cap is independent of, and larger than, the inner-transaction cap.
pub const MAX_BATCH_SIGNERS: usize = MAX_BATCH_TX_COUNT * 3;
const MODE_MASK: u64 = TF_ALL_OR_NOTHING | TF_ONLY_ONE | TF_UNTIL_FAILURE | TF_INDEPENDENT;

/// `Batch::kDisabledTxTypes` (rippled 3.3.0 `Batch.h:60-76`) — the Vault and
/// Loan families, transcribed in the header's order and spelled as
/// `transactions.macro` names them. An inner of one of these types is
/// `temINVALID_INNER_BATCH`, checked before every other per-inner rule
/// (`Batch.cpp:290-295`, right after the duplicate-hash check).
///
/// Note what is NOT here: `Batch` itself (nesting is rejected at STTx
/// construction, `temINVALID`) and the pseudo-transaction types (an inner
/// pseudo fails its own `preflight0` — `isPseudoTx(tx) &&
/// tx.isFlag(tfInnerBatchTxn)` is `temINVALID_FLAG` there — which the outer
/// reports as `temINVALID_INNER_BATCH` from the inner-preflight call, far
/// later in the order).
pub const DISABLED_INNER_TYPES: &[&str] = &[
    "VaultCreate",
    "VaultSet",
    "VaultDelete",
    "VaultDeposit",
    "VaultWithdraw",
    "VaultClawback",
    "LoanBrokerSet",
    "LoanBrokerDelete",
    "LoanBrokerCoverDeposit",
    "LoanBrokerCoverWithdraw",
    "LoanBrokerCoverClawback",
    "LoanSet",
    "LoanDelete",
    "LoanManage",
    "LoanPay",
];

thread_local! {
    static INNER_RESULTS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static INNER_TOUCHED: RefCell<Vec<Vec<InnerTouch>>> = const { RefCell::new(Vec::new()) };
    static VIEWS: RefCell<Option<BatchViews>> = const { RefCell::new(None) };
}

/// Independence task 2.4 (Batch): what each applied inner's own metadata is built from. rippled applies the
/// outer first (its fee and sequence: the outer's metadata), then every inner as its own transaction over the
/// batch view, each with its own metadata (applyBatchTransactions). Index-aligned with `take_inner_results`.
#[derive(Debug, Default, Clone)]
pub struct BatchViews {
    /// The sandbox's modifications when the inners started: the outer's own changes.
    pub outer: HashMap<Hash256, SandboxEntry>,
    pub inners: Vec<InnerView>,
}

/// One inner's view: the sandbox's modifications before and after it, the content of each object it deleted
/// at the deletion, and what it delivered (`ctx_.deliver`).
#[derive(Debug, Default, Clone)]
pub struct InnerView {
    pub before: HashMap<Hash256, SandboxEntry>,
    pub after: HashMap<Hash256, SandboxEntry>,
    pub deleted_final: HashMap<Hash256, Vec<u8>>,
    pub delivered: Option<Value>,
    /// Keys this inner erased and then wrote again: rippled's erase-then-insert leaves a FRESH SLE in the
    /// inner's table (ApplyStateTable::insert over an erased item), one with no PreviousTxnID of its own. The
    /// snapshots cannot show it when the object had no threading in the sandbox either (an earlier inner
    /// created it).
    pub recreated: HashSet<Hash256>,
    /// Keys this inner wrote and that hold an object after it (`Sandbox::written`). rippled's table for the inner
    /// holds each as modified whatever its content; the snapshots cannot show a write of the very bytes an
    /// EARLIER inner left under the key (Step 2 receipt #109310996 169DCBB75496).
    pub written: HashSet<Hash256>,
}

/// The views of the last Batch `do_apply` on this thread, drained on read (cleared with the thread state).
pub fn take_views() -> Option<BatchViews> {
    VIEWS.with(|v| v.borrow_mut().take())
}

/// The outer's own changes in the last Batch `do_apply` on this thread (the sandbox when the inners started:
/// fee, sequence or ticket, AccountTxnID), left in place. What rippled's outer `ApplyContext` holds: its inners
/// apply afterwards, each in its own (apply.cpp `applyTransaction` → `applyBatchTransactions`).
pub fn outer_changes() -> Option<HashMap<Hash256, SandboxEntry>> {
    VIEWS.with(|v| v.borrow().as_ref().map(|v| v.outer.clone()))
}

/// Forget the last Batch's inners on this thread (results, touched sets, views, and their enforced-check log):
/// the outer was reset to a fee claim after them (the 5,200 cap, or an invariant failure on the outer's own
/// changes), so in rippled they never ran.
pub fn discard_inners() {
    thread_state_reset();
    let kept: Vec<_> = crate::ledger::invariants::take_enforced().into_iter().filter(|e| e.inner.is_none()).collect();
    for e in kept {
        crate::ledger::invariants::note_enforced(e);
    }
}

/// One applied inner whose record length the node is asked for: the last of `views.inners`.
pub struct InnerRecordQuery<'a> {
    pub base: &'a crate::ledger::state::LedgerState,
    /// The outer's id (its metadata's ParentBatchID), upper-case hex.
    pub outer_hash: &'a str,
    /// The ledger being built.
    pub ledger_seq: u32,
    pub views: &'a BatchViews,
    /// The inner ids and results, index-aligned with `views.inners`.
    pub ids: &'a [String],
    pub results: &'a [String],
}

/// The length of the last queried inner's record as the transaction tree would file it; None when it cannot be
/// built. Set by the node, which owns the record builder (xrpl-node `native_apply::inner_record_len`).
pub type InnerRecordLen = fn(&InnerRecordQuery<'_>) -> Option<usize>;

static INNER_RECORD_LEN: std::sync::OnceLock<InnerRecordLen> = std::sync::OnceLock::new();

/// Install the inner record measure (idempotent: the first one stays).
pub fn set_inner_record_len(f: InnerRecordLen) {
    let _ = INNER_RECORD_LEN.set(f);
}

/// An upper bound on the length of the record of the inner that moved the sandbox from `before` to `after`
/// (`post_apply::record_len_bound`, per inner, as xrpl-node's `native_apply::record_bound` for a lone
/// transaction): every key the inner wrote, with its length before and after. A key the inner wrote back as it
/// found it is among them when the snapshots tell it (an entry over the base's bytes), so its threading with
/// FinalFields is covered too; the snapshots hold no separate unchanged set.
fn inner_record_bound(base: &crate::ledger::state::LedgerState, before: &HashMap<Hash256, SandboxEntry>, after: &HashMap<Hash256, SandboxEntry>, deleted_final: &HashMap<Hash256, Vec<u8>>) -> usize {
    let len = |m: &HashMap<Hash256, SandboxEntry>, k: &Hash256| match m.get(k) {
        Some(SandboxEntry::Created(b)) | Some(SandboxEntry::Modified(b)) => b.len(),
        Some(SandboxEntry::Deleted) => 0,
        None => base.state_map.lookup(k).map_or(0, <[u8]>::len),
    };
    let written = crate::ledger::invariants::written_keys(before, after).into_iter().map(|k| {
        let b = len(before, &k);
        let a = if matches!(after.get(&k), Some(SandboxEntry::Deleted) | None) { deleted_final.get(&k).map_or(b, Vec::len) } else { len(after, &k) };
        (b, a)
    });
    crate::ledger::post_apply::record_len_bound(written, std::iter::empty())
}

/// The per-inner results of the last `do_apply` on this thread, in
/// RawTransactions order, drained on read. Meaningful only immediately after
/// a `Batch` `do_apply` on this thread — `do_apply` clears this at entry, so
/// a batch that fails preflight/preclaim (and so never reaches `do_apply`)
/// never exposes a previous batch's results, and a second call here (with no
/// intervening `do_apply`) drains an empty `Vec`.
/// Both inner-collection thread-locals, cleared (see `offer::thread_state_reset`).
/// Only the OUTER per-transaction entry may call this: inners run nested
/// inside the Batch's own `do_apply` and fill these for it.
pub(crate) fn thread_state_reset() {
    INNER_RESULTS.with(|r| r.borrow_mut().clear());
    INNER_TOUCHED.with(|t| t.borrow_mut().clear());
    VIEWS.with(|v| v.borrow_mut().take());
}

pub fn take_inner_results() -> Vec<String> {
    INNER_RESULTS.with(|r| std::mem::take(&mut *r.borrow_mut()))
}

/// The per-inner results, left in place for `take_inner_results` (the metadata builder reads them beside
/// the shadow, which drains them).
pub fn inner_results() -> Vec<String> {
    INNER_RESULTS.with(|r| r.borrow().clone())
}

/// The keys each inner of the last `do_apply` on this thread changed in the
/// sandbox, in RawTransactions order and as long as `take_inner_results` —
/// an inner that was not applied (or was applied and rolled back inside
/// `apply_on_sandbox`) reports an empty set. Drained on read, cleared at
/// `do_apply` entry, with the same staleness guarantee as the results.
///
/// rippled applies every inner as its own transaction, so the objects an
/// inner touched carry the INNER's id in `PreviousTxnID`. The engine does
/// not hash transactions; the caller knows the inner hashes from the ledger
/// and pairs them with these sets in
/// `ledger::threading::stamp_batch_threading`.
pub fn take_inner_touched() -> Vec<Vec<InnerTouch>> {
    INNER_TOUCHED.with(|r| std::mem::take(&mut *r.borrow_mut()))
}


/// The keys ONE inner changed, each with the action its own ApplyStateTable
/// records. Finding 392 (campaign 23 6-2): judged on each key's effective
/// value before and after the inner — the sandbox entry, else the base
/// ledger's — and content equality, as rippled elides `curNode == origNode`
/// per inner (ApplyStateTable.cpp:150-153). A write-back of the same bytes is
/// not a change; a change a LATER inner undoes still is (it gets threaded by
/// both). `AUX_KEY` is excluded — the sandbox's own transaction-scoped
/// bookkeeping (finding 165), never a ledger object.
fn touched_keys(
    before: &HashMap<Hash256, SandboxEntry>,
    after: &HashMap<Hash256, SandboxEntry>,
    base: &dyn Fn(&Hash256) -> Option<Vec<u8>>,
) -> Vec<InnerTouch> {
    let effective = |m: &HashMap<Hash256, SandboxEntry>, k: &Hash256| -> Option<Vec<u8>> {
        match m.get(k) {
            Some(SandboxEntry::Created(b)) | Some(SandboxEntry::Modified(b)) => Some(b.clone()),
            Some(SandboxEntry::Deleted) => None,
            None => base(k),
        }
    };
    let mut keys: Vec<Hash256> = before.keys().chain(after.keys()).filter(|k| **k != AUX_KEY).copied().collect();
    keys.sort_unstable_by_key(|h| h.0);
    keys.dedup();
    // The action in the inner's own table (finding 394): what it created or
    // erased — not what the batch as a whole did — is what threads owners.
    keys.into_iter()
        .filter_map(|k| match (effective(before, &k), effective(after, &k)) {
            (None, None) => None,
            (Some(b), Some(a)) => {
                (!crate::ledger::threading::semantically_equal(&b, &a)).then_some(InnerTouch::Modified(k))
            }
            (None, Some(a)) => Some(InnerTouch::Created(k, a)),
            (Some(b), None) => Some(InnerTouch::Deleted(k, b)),
        })
        .collect()
}

/// An inner's transaction id: sha512Half('TXN\0' ‖ its full serialization),
/// as rippled's STTx::getTransactionID. The inner is re-spelled by the same
/// `ledger::canon::canon_for_encode` that `native_apply::batch_inner_ids` uses
/// (finding 396): rippled's JSON prints the MPT amounts in DECIMAL and
/// AssetPrice as short hex, which the codec rejects — the id came back None
/// and the inner's AccountTxnID stamp was silently skipped. None when the
/// inner cannot be serialized.
fn inner_txn_id(inner: &Value) -> Option<String> {
    let mut v = inner.clone();
    crate::ledger::canon::canon_for_encode(&mut v);
    let blob = xrpl_core::codec::encode::encode_transaction_json(&v).ok()?;
    let mut buf = Vec::with_capacity(blob.len() + 4);
    buf.extend_from_slice(&[0x54, 0x58, 0x4E, 0x00]);
    buf.extend(blob);
    Some(hex::encode_upper(crate::shamap::hash::sha512_half(&buf).0))
}

fn flags_of(v: &Value) -> u64 {
    v.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0)
}

/// rippled's `STI_OBJECT` serialized type code.
const STI_OBJECT: u16 = 14;

/// The STObject fields with an InnerObjectFormats template (rippled 3.4.1
/// InnerObjectFormats.cpp). Deserialization applies an array entry's
/// template (STArray.cpp `applyTemplateFromSField`, "May throw"), and a
/// transaction's own fields — TransactionType first — are in none of them
/// and are not discardable, so an inner under one of these never builds.
const TEMPLATED_OBJECTS: &[&str] = &[
    "SignerEntry", "Signer", "Majority", "DisabledValidator", "NFToken", "VoteEntry", "AuctionSlot",
    "XChainClaimAttestationCollectionElement", "XChainCreateAccountAttestationCollectionElement",
    "XChainClaimProofSig", "XChainCreateAccountProofSig", "AuthAccount", "PriceData", "Credential",
    "Permission", "BatchSigner", "Book", "CounterpartySignature", "SponsorSignature",
];

/// One `RawTransactions` entry as deserialization admits it: an object with
/// exactly one key, naming an STObject field without an inner template, that
/// holds an object (STArray.cpp "Non-object in array" and
/// `applyTemplateFromSField`; STParsedJSON.cpp:1179). Returns the wrapper's
/// field name and the inner transaction.
///
/// The wrapper is normally `RawTransaction`, but neither deserialization nor
/// `STTx::buildBatchTxns` requires it: before fixBatchV1_2 an inner under ANY
/// STObject field was seated and executed (rippled 3.4.1 Batch_test.cpp
/// `testWrappedInnerSubmission`: CreatedNode, Memo, TransactionMetaData, …).
/// None for an entry rippled could not deserialize.
pub fn raw_entry(entry: &Value) -> Option<(&str, &Value)> {
    let m = entry.as_object()?;
    if m.len() != 1 {
        return None;
    }
    let (name, inner) = m.iter().next()?;
    let def = xrpl_core::codec::lookup_field_def(name)?;
    let untemplated = !TEMPLATED_OBJECTS.contains(&name.as_str());
    (def.type_code == STI_OBJECT && untemplated && inner.is_object()).then_some((name.as_str(), inner))
}

/// Every inner of a Batch outer with its wrapper's name, in RawTransactions
/// order. `buildBatchTxns` seats every entry whatever its wrapper; an entry
/// `raw_entry` refuses is left out (preflight refuses its outer).
pub fn raw_inners(outer: &Value) -> Vec<(&str, &Value)> {
    outer
        .get("RawTransactions")
        .and_then(|a| a.as_array())
        .map(|a| a.iter().filter_map(raw_entry).collect())
        .unwrap_or_default()
}

fn inner_jsons(outer: &Value) -> Vec<&Value> {
    raw_inners(outer).into_iter().map(|(_, inner)| inner).collect()
}

fn signer_accounts(outer: &Value) -> Option<Vec<[u8; 20]>> {
    let arr = outer.get("BatchSigners")?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for e in arr {
        let acct = batch_signer_object(e).and_then(|s| s.get("Account")).and_then(|a| a.as_str())?;
        out.push(decode_account(acct)?);
    }
    Some(out)
}

/// One `BatchSigners` entry's object, whatever field wraps it: rippled reads
/// the array's entries by their fields (Batch.cpp:536-588, STTx.cpp
/// `checkBatchSign`, Batch::calculateBaseFeeImpl), never by the wrapper's
/// name. Only fixCleanup3_5_0's array check (`isArrayElementOkay`,
/// preflight1) refuses a wrapper other than `BatchSigner`.
fn batch_signer_object(entry: &Value) -> Option<&Value> {
    let m = entry.as_object()?;
    if m.len() != 1 {
        return None;
    }
    m.values().next()
}

/// Transaction JSON from the feed and from the vector bundles carries
/// base58 r-addresses inside `RawTransactions` and `BatchSigners`:
/// `native_apply::hexify_addresses` is applied to ledger-state images
/// (pre-images hydrated from the store), not to the transaction itself, and
/// `TxFields::from_json` only rewrites the outer's own top-level account
/// fields — nested `RawTransaction`/`BatchSigner` objects are untouched in
/// `tx.fields`. So a `Batch`'s inner and `BatchSigner` accounts arrive in
/// either dialect and must decode both, exactly as `TxFields::from_json`
/// does for the outer's own fields: hex first, checksummed base58 fallback,
/// via the same `tx::offer::decode20` helper.
fn decode_account(s: &str) -> Option<[u8; 20]> {
    crate::tx::offer::decode20(s)
}

/// A LOWER BOUND of rippled's `Batch::calculateBaseFeeImpl`, not an exact
/// port: `base + calculateBaseFee(outer) + Σ calculateBaseFee(inner) + base ×
/// signers`, evaluated with every ordinary transaction's base fee taken as ONE
/// unit — `base × (2 + n + s)`.
///
/// Three terms of rippled's formula are therefore missing, each of which can
/// only raise the real requirement:
///   * an inner whose own `calculateBaseFee` is not one unit (an
///     `EscrowFinish` with a fulfilment, an `AMMCreate`, a multi-signed
///     inner's signer count, …);
///   * the nested `Signers` count inside a `BatchSigner` (a multi-signed
///     batch signer adds one unit per nested signature);
///   * the outer's OWN multi-sign factor (`Transactor::calculateBaseFee`
///     charges `1 + sfSigners.size()`).
///
/// So a batch this function accepts may still be under-funded by rippled's
/// reckoning; a batch it REJECTS is under-funded for certain. Every specimen
/// the vectors cover is one unit per part, which is why the bound has been
/// exact in practice.
///
/// `base_fee_drops` is the caller's reference base. `preflight` passes 10 —
/// the protocol reference fee (`Config::FEE_DEFAULT`), NOT a value read from
/// this ledger's `FeeSettings`: the engine never loads it, and a validated
/// ledger's transactions have already cleared the real one.
pub fn batch_base_fee(outer: &Value, base_fee_drops: u64) -> u64 {
    let n = inner_jsons(outer).len() as u64;
    let s = signer_accounts(outer).map(|v| v.len() as u64).unwrap_or(0);
    base_fee_drops.saturating_mul(2 + n + s)
}

pub struct BatchTransactor;

impl BatchTransactor {
    /// Per-inner checks, in rippled 3.3.0's order (`Batch.cpp:278-398`),
    /// after the wrapper and uniqueness checks the caller makes:
    /// a `kDisabledTxTypes` inner (the Vault/Loan family) →
    /// `temINVALID_INNER_BATCH`, FIRST; missing `tfInnerBatchTxn` →
    /// `temINVALID_FLAG`; `checkSignatureFields` split three ways
    /// (`TxnSignature` → `temBAD_SIGNATURE`, `Signers` → `temBAD_SIGNER`,
    /// non-empty `SigningPubKey` → `temBAD_REGKEY`); a non-zero `Fee` →
    /// `temBAD_FEE`; then the inner's OWN preflight → `temINVALID_INNER_BATCH`
    /// on any failure, which is where both a pseudo-transaction inner
    /// (`preflight0`: `isPseudoTx(tx) && tx.isFlag(tfInnerBatchTxn)` is
    /// `temINVALID_FLAG` there) and an inner we cannot parse land; finally
    /// both or neither of `Sequence`/`TicketSequence` → `temSEQ_AND_TICKET`.
    ///
    /// The pseudo check sits with the parse deliberately: a pseudo inner that
    /// is ALSO malformed in a way rippled catches earlier (a non-zero `Fee`,
    /// say) must return the earlier code, which it would not if the pseudo
    /// test ran first.
    fn preflight_inner(inner: &Value) -> TxResult {
        let ty = inner.get("TransactionType").and_then(|t| t.as_str()).unwrap_or("");
        if DISABLED_INNER_TYPES.contains(&ty) {
            return TxResult::InvalidInnerBatch;
        }
        if flags_of(inner) & TF_INNER_BATCH_TXN == 0 {
            return TxResult::InvalidFlag;
        }
        if inner.get("TxnSignature").is_some() {
            return TxResult::BadSignature;
        }
        if inner.get("Signers").is_some() {
            return TxResult::BadSigner;
        }
        let spk_empty = inner.get("SigningPubKey").map(|k| k.as_str() == Some("")).unwrap_or(true);
        if !spk_empty {
            return TxResult::BadRegKey;
        }
        if inner.get("Fee").and_then(|f| f.as_str()) != Some("0") {
            return TxResult::BadFee;
        }
        // The inner's own preflight, as far as the engine models it: a pseudo
        // type fails `preflight0`, and a transaction we cannot parse is our
        // stand-in for "fails its own preflight". Both are the same code.
        if is_pseudo(ty) || TxFields::from_json(inner).is_none() {
            return TxResult::InvalidInnerBatch;
        }
        let has_seq = inner.get("Sequence").and_then(|s| s.as_u64()).map(|s| s != 0).unwrap_or(false);
        let has_ticket = inner.get("TicketSequence").is_some();
        if has_seq == has_ticket {
            return TxResult::SeqAndTicket;
        }
        TxResult::Success
    }

    /// `Batch::preflight` (rippled 3.4.1 Batch.cpp:219-406) with fixBatchV1_2
    /// and fixCleanup3_5_0 as the ledger's rules have them, behind the
    /// construction failures that stop rippled from building the transaction
    /// at all.
    fn preflight_rules(tx: &TxFields, fix_batch_v1_2: bool, fix_cleanup_3_5_0: bool) -> TxResult {
        if tx.tx_type != "Batch" {
            return TxResult::Malformed;
        }
        // Construction first: a transaction rippled cannot build is never
        // preflighted. The engine's stand-ins, in the order rippled meets
        // them (STParsedJSON / STArray, then `STTx::buildBatchTxns`):
        // `RawTransactions` present; every entry an STObject (`raw_entry`),
        // checked BEFORE counting, since silently dropping a malformed entry
        // could let a too-large array slip under the cap; at most
        // kMaxBatchTxCount entries; no nested Batch, under any wrapper.
        let Some(raw_arr) = tx.fields.get("RawTransactions").and_then(|v| v.as_array()) else {
            return TxResult::ArrayEmpty;
        };
        if !raw_arr.iter().all(|e| raw_entry(e).is_some()) {
            return TxResult::Malformed;
        }
        let inners = raw_inners(&tx.fields);
        if inners.len() > MAX_BATCH_TX_COUNT {
            return TxResult::TemArrayTooLarge;
        }
        if inners.iter().any(|(_, inner)| inner.get("TransactionType").and_then(|t| t.as_str()) == Some("Batch")) {
            return TxResult::InvalidTx;
        }
        // preflight1's flag mask (tfInnerBatchTxn is not a Batch flag), then
        // Batch::preflight's mode count.
        let flags = flags_of(&tx.fields);
        if (flags & MODE_MASK).count_ones() != 1 || flags & TF_INNER_BATCH_TXN != 0 {
            return TxResult::InvalidFlag;
        }
        // rippled: `if (rawTxns.size() <= 1) return temARRAY_EMPTY;` — a
        // single-inner batch is rejected, not just an empty one.
        if inners.len() <= 1 {
            return TxResult::ArrayEmpty;
        }
        // BatchSigners' size cap (kMaxBatchSigners = kMaxBatchTxCount * 3),
        // checked before the inner loop, same as rippled.
        if let Some(v) = tx.fields.get("BatchSigners") {
            match v.as_array() {
                Some(a) if a.len() > MAX_BATCH_SIGNERS => return TxResult::TemArrayTooLarge,
                Some(_) => {}
                None => return TxResult::BadSigner,
            }
        }
        let mut seen_json: Vec<&Value> = Vec::with_capacity(inners.len());
        let mut seen_seq: Vec<([u8; 20], u64)> = Vec::with_capacity(inners.len());
        let seq_unique = flags & (TF_ALL_OR_NOTHING | TF_UNTIL_FAILURE) != 0;
        let mut inner_accounts: Vec<[u8; 20]> = Vec::new();
        for (wrapper, inner) in &inners {
            // fixBatchV1_2 (3.4.1 Batch.cpp:293-298): every entry must be a
            // RawTransaction object, or temMALFORMED. FIRST in the per-inner
            // loop, ahead of the uniqueness check.
            if fix_batch_v1_2 && *wrapper != "RawTransaction" {
                return TxResult::Malformed;
            }
            // `uniqueHashes` (:300-307), ahead of every per-inner rule. The
            // id hashes the inner's fields, not its wrapper's name
            // (STObject::getHash), so one inner under two wrappers is a
            // duplicate.
            if seen_json.contains(inner) {
                return TxResult::Redundant;
            }
            seen_json.push(*inner);
            let r = Self::preflight_inner(inner);
            if !r.is_success() {
                return r;
            }
            let Some(acct) = inner.get("Account").and_then(|a| a.as_str()).and_then(decode_account) else {
                return TxResult::Malformed;
            };
            let seq_or_ticket = inner
                .get("Sequence").and_then(|s| s.as_u64()).filter(|s| *s != 0)
                .or_else(|| inner.get("TicketSequence").and_then(|s| s.as_u64()))
                .unwrap_or(0);
            if seq_unique && seen_seq.contains(&(acct, seq_or_ticket)) {
                return TxResult::Redundant;
            }
            seen_seq.push((acct, seq_or_ticket));
            // Finding 382: rippled builds the required signers from
            // `rb.getInitiator()` — the inner's DELEGATE when it carries one,
            // because the delegate signed it — plus an `sfCounterparty` and a
            // fee-sponsoring `sfSponsor` that co-signed (`sfSponsorSignature`),
            // each unless it is the outer account (Batch.cpp:423-445). We used
            // the inner's Account, so a validated batch with a delegated inner
            // (possible once PermissionDelegationV1_1 is live, ~2026-10-08) would
            // have been refused here as temBAD_SIGNER.
            let mut require = |who: [u8; 20]| {
                if who != tx.account && !inner_accounts.contains(&who) {
                    inner_accounts.push(who);
                }
            };
            let authorizer = inner.get("Delegate").and_then(|d| d.as_str()).and_then(decode_account).unwrap_or(acct);
            require(authorizer);
            if let Some(cp) = inner.get("Counterparty").and_then(|d| d.as_str()).and_then(decode_account) {
                require(cp);
            }
            if inner.get("SponsorSignature").is_some() {
                if let Some(sp) = inner.get("Sponsor").and_then(|d| d.as_str()).and_then(decode_account) {
                    require(sp);
                }
            }
        }
        // BatchSigners: sorted, unique, none the outer account, exactly the
        // inner accounts that differ from the outer account.
        let signers = match tx.fields.get("BatchSigners") {
            None => Vec::new(),
            Some(_) => match signer_accounts(&tx.fields) {
                Some(s) => s,
                None => return TxResult::BadSigner,
            },
        };
        // rippled's signer loop (Batch::preflightSigValidated, Batch.cpp:536-588
        // at tag 3.5.0), signer by signer: not the outer account, strictly
        // ascending, then — fixCleanup3_5_0 — the signer's own keys
        // (`preflightCheckSigningKeys(signer, rules, j, true)`, :569-571: a
        // weak Ed25519 key, B-N3, ae2c8c62c; an empty SigningPubKey beside
        // Signers, B-N5, c2b95e777), then the next required signer; after the
        // loop every required signer matched (:586-591). Without the
        // amendment the verdict is the one the whole-array tests gave: sorted,
        // unique, no outer account, exactly the required signers. (rippled
        // starts `lastBatchSigner` at the zero account, so a zero signer is a
        // duplicate there; here the first signer has no predecessor. Only an
        // inner delegated to the zero account could need such a signer.)
        let mut required = inner_accounts.clone();
        required.sort();
        let entries = tx.fields.get("BatchSigners").and_then(|v| v.as_array());
        let mut last: Option<[u8; 20]> = None;
        let mut matched = 0usize;
        for (i, signer) in signers.iter().enumerate() {
            if *signer == tx.account || last.is_some_and(|l| l >= *signer) {
                return TxResult::BadSigner;
            }
            last = Some(*signer);
            if fix_cleanup_3_5_0 {
                if let Some(obj) = entries.and_then(|e| e.get(i)).and_then(batch_signer_object) {
                    let keys = crate::ledger::preflight::check_signing_keys_350(obj, true);
                    if !keys.is_success() {
                        return keys;
                    }
                }
            }
            if required.get(matched) != Some(signer) {
                return TxResult::BadSigner;
            }
            matched += 1;
        }
        if matched != required.len() {
            return TxResult::BadSigner;
        }
        // Finding 331 (devnet 5419046 1455FD412810 / 5419049 6A4D25E0FD9B,
        // Fee 4 drops on a one-drop network): the OUTER fee's level is
        // Transactor::checkFee's business, judged only while the ledger is
        // open — Batch::preflight checks that every INNER fee is zero and
        // nothing about the outer (Batch.cpp:326-334). Finding 313's rule.
        let _ = batch_base_fee;
        TxResult::Success
    }
}

impl Transactor for BatchTransactor {
    /// The rules-free form: no amendment enabled, the engine's default for
    /// a ledger without an Amendments object (amendments.rs). The apply
    /// pipelines call `preflight_in`.
    fn preflight(&self, tx: &TxFields) -> TxResult {
        Self::preflight_rules(tx, false, false)
    }

    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        use crate::ledger::amendments as am;
        Self::preflight_rules(tx, am::fix_batch_v1_2(rules), am::fix_cleanup_3_5_0(rules))
    }

    fn preclaim(&self, _tx: &TxFields, _sandbox: &Sandbox) -> TxResult {
        TxResult::Success
    }

    /// `applyBatchTransactions` (apply.cpp), quoted:
    ///
    /// ```text
    /// for (STObject rb : batchTxn.getFieldArray(sfRawTransactions)) {
    ///     auto const result = applyOneTransaction(STTx{std::move(rb)});
    ///     //   perTxBatchView over batchView; apply(…, tapBATCH);
    ///     //   if (ret.applied && (tes || tecClaim)) perTxBatchView.apply(batchView);
    ///     if (result.applied) ++applied;
    ///     if (!isTesSuccess(result.ter)) {
    ///         if (mode & tfAllOrNothing) return false;   // caller discards batchView
    ///         if (mode & tfUntilFailure) break;
    ///     } else if (mode & tfOnlyOne) break;
    /// }
    /// return applied != 0;                               // caller folds batchView
    /// ```
    ///
    /// `sandbox` here is the batch view (the common changes are already in
    /// it); `apply_on_sandbox` is the per-transaction view with its own
    /// rollback; AllOrNothing's `return false` is a restore to the entry
    /// snapshot. The outer's own result is always tesSUCCESS.
    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        // Clear any previous batch's results up front: `take_inner_results`
        // must never expose a stale read from an earlier `Batch` on this
        // thread if this one turns out not to reach the loop below (it
        // always does today — `do_apply` only runs after preflight and
        // preclaim both succeed — but this keeps the invariant local rather
        // than relying on that).
        INNER_RESULTS.with(|r| r.borrow_mut().clear());
        INNER_TOUCHED.with(|r| r.borrow_mut().clear());
        let flags = flags_of(&tx.fields);
        let batch_snap = sandbox.snapshot();
        let mut views = BatchViews { outer: batch_snap.clone(), inners: Vec::new() };
        let mut results: Vec<String> = Vec::new();
        // Per inner, the keys it changed — rippled threads each of those
        // objects with the INNER's transaction id, so the caller needs to
        // know which inner touched what (`take_inner_touched`).
        let mut touched: Vec<Vec<InnerTouch>> = Vec::new();
        // The inner ids, index-aligned with `results` and `views.inners`, for the record bound below.
        let mut ids: Vec<String> = Vec::new();
        let outer_hash = tx.fields.get("hash").and_then(Value::as_str).map_or_else(|| "0".repeat(64), str::to_uppercase);
        let ledger_seq = sandbox.base().header.sequence.saturating_add(1);
        for (position, inner) in inner_jsons(&tx.fields).into_iter().enumerate() {
            // rippled gives every inner its own `perTxBatchView` over the
            // batch view, and the deferred-credits table lives IN that view —
            // so each inner starts with an empty one. Our inners share this
            // sandbox, so the table must be cleared by hand; leaving it in
            // place makes the second inner read the first's "original
            // holding" for a party and cap it there (`offer::deferred_cap`
            // = min(live, orig − debits)), so an account paid by inner 1
            // could not spend that credit in inner 2. Ledger keys are
            // untouched — only the reserved AUX slot is dropped.
            sandbox.aux_clear();
            // Finding 445: nor what the offer code keeps beside it, such as the owner counts of before.
            crate::tx::offer::thread_state_reset();
            crate::tx::amm_swap::thread_state_reset();
            let Some(mut f) = TxFields::from_json(inner) else {
                results.push(TxResult::Malformed.code_str().to_string());
                touched.push(Vec::new()); // never applied
                views.inners.push(InnerView::default());
                ids.push(format!("UNENCODABLE#{position}"));
                if flags & TF_ALL_OR_NOTHING != 0 {
                    // An AllOrNothing revert files NO inner: rippled discards
                    // the batch view and records no inner metadata at all
                    // (campaign 8, devnet #5489428 7B08C19A — the outer alone).
                    sandbox.restore_snapshot(batch_snap.clone());
                    results.clear();
                    touched.clear();
                    views.inners.clear();
                    break;
                }
                if flags & TF_UNTIL_FAILURE != 0 {
                    break;
                }
                continue;
            };
            f.inner_batch = true;
            // Finding 390 (campaign 23 6-8 / 6-9): an applied inner stamps its
            // OWN id into an armed AccountTxnID (Transactor::apply), which
            // `stamp_account_txn_id` reads from the fields' "hash".
            let id = inner_txn_id(inner);
            if let Some(id) = &id {
                f.fields["hash"] = Value::String(id.clone());
            }
            ids.push(id.map_or_else(|| format!("UNENCODABLE#{position}"), |i| i.to_uppercase()));
            let before = sandbox.snapshot();
            sandbox.erased_begin();
            let _ = crate::tx::take_delivered();
            // Each inner is its own transaction to rippled: the 5,200 cap and the invariant step run on its own
            // table (dispatch::apply_on_sandbox_at, ledger::post_apply).
            let (mut r, applied) = apply_on_sandbox_at(&f, sandbox, Some(position));
            let delivered = crate::tx::take_delivered().filter(|_| r.is_success());
            let (t, view) = inner_view(sandbox, before, delivered);
            touched.push(t);
            views.inners.push(view);
            // rippled 3.5.0: the inner's record is bounded on its own (apply.cpp:214-232: each inner runs its own
            // Transactor::operator(), whose ctx_.apply refuses metadata over 918,744 bytes, Transactor.cpp:1802-1828).
            if applied {
                results.push(r.code_str().to_string());
                if let Some(bounded) = bound_inner_record(sandbox, &f, &outer_hash, ledger_seq, &views, &ids, &results, position) {
                    r = bounded;
                    let before = views.inners.pop().map(|v| v.before).unwrap_or_default();
                    touched.pop();
                    if r.is_claimed() {
                        let (t, view) = inner_view(sandbox, before, None);
                        touched.push(t);
                        views.inners.push(view);
                    } else {
                        // Nothing applied: the inner has no view, as one that failed its preclaim.
                        touched.push(Vec::new());
                        views.inners.push(InnerView { before: before.clone(), after: before, ..InnerView::default() });
                    }
                }
                results.pop();
            }
            // An AllOrNothing revert clears `results`, so the inner that sank
            // the batch is otherwise invisible to every caller.
            if std::env::var("DX_BATCH").is_ok() {
                eprintln!("DX_BATCH inner[{}] {} {}", results.len(), f.tx_type, r.code_str());
            }
            results.push(r.code_str().to_string());
            if !r.is_success() {
                if flags & TF_ALL_OR_NOTHING != 0 {
                    sandbox.restore_snapshot(batch_snap.clone());
                    results.clear();
                    touched.clear();
                    views.inners.clear();
                    break;
                }
                if flags & TF_UNTIL_FAILURE != 0 {
                    break;
                }
            } else if flags & TF_ONLY_ONE != 0 {
                break;
            }
        }
        INNER_RESULTS.with(|r| *r.borrow_mut() = results);
        INNER_TOUCHED.with(|r| *r.borrow_mut() = touched);
        VIEWS.with(|v| *v.borrow_mut() = Some(views));
        TxResult::Success
    }
}

/// One inner's touched keys and view, from the sandbox as it now is over `before` (what it held when the inner
/// started).
fn inner_view(sandbox: &Sandbox, before: HashMap<Hash256, SandboxEntry>, delivered: Option<Value>) -> (Vec<InnerTouch>, InnerView) {
    // Decoded, as every other reader (finding 395): state_replay keeps
    // its leaves binary behind a `leaf_decoder`.
    let base = |k: &Hash256| sandbox.base().read_json(k);
    let after = sandbox.snapshot();
    let recreated = sandbox.recreated();
    let mut t = touched_keys(&before, &after, &base);
    // A key this inner erased and made again with no threading of its own is a fresh SLE in its table
    // (ApplyStateTable::insert over an erased item): it differs from the view's threaded copy whatever its
    // content (ApplyStateTable.cpp:152), so the inner threads it. Where the content came out as the inner found
    // it, the comparison above saw nothing: Step 2 receipt #109310618, the NMC line 517C8E57 that each of eight
    // inner payments emptied and made again kept the FIRST inner's PreviousTxnID in our state.
    let unthreaded = |k: &Hash256| match after.get(k) {
        Some(SandboxEntry::Created(b)) | Some(SandboxEntry::Modified(b)) => {
            serde_json::from_slice::<Value>(b).is_ok_and(|v| v.get("PreviousTxnID").is_none())
        }
        _ => false,
    };
    let mut again: Vec<Hash256> = recreated.iter().filter(|k| unthreaded(k) && !t.iter().any(|x| x.key() == **k)).copied().collect();
    if !again.is_empty() {
        again.sort_unstable_by_key(|h| h.0);
        t.extend(again.into_iter().map(InnerTouch::Modified));
        t.sort_by_key(|x| x.key().0);
    }
    let deleted_final = t
        .iter()
        .filter_map(|x| match x {
            InnerTouch::Deleted(k, _) => sandbox.deleted_content(k).map(|b| (*k, b.to_vec())),
            _ => None,
        })
        .collect();
    let written = sandbox.written();
    (t, InnerView { before, after, deleted_final, delivered, recreated, written })
}

/// rippled 3.5.0's bound on an applied inner's record (Transactor.cpp:1802-1828, inside the inner's own
/// `operator()`; ungated): when the record `views.inners.last()` gives is longer than [`MAX_VL_LENGTH`], the
/// inner is reset to a tecOVERSIZE fee claim (`resetToFeeClaim`: sequence or ticket only, its fee being 0, then
/// the ProtocolOnly checks when enforcing), and when even that claim's record does not fit, nothing applies:
/// tefTOO_BIG. Returns the new result, or None when the record fits (or no measure is installed, or it cannot be
/// built: then native_meta refuses to file it). Measured only when [`inner_record_bound`] says it could be long.
#[allow(clippy::too_many_arguments)]
fn bound_inner_record(
    sandbox: &mut Sandbox,
    f: &TxFields,
    outer_hash: &str,
    ledger_seq: u32,
    views: &BatchViews,
    ids: &[String],
    results: &[String],
    position: usize,
) -> Option<TxResult> {
    let measure = *INNER_RECORD_LEN.get()?;
    let last = views.inners.last()?;
    let over = |views: &BatchViews, results: &[String], sandbox: &Sandbox| -> bool {
        let Some(v) = views.inners.last() else { return false };
        if inner_record_bound(sandbox.base(), &v.before, &v.after, &v.deleted_final) <= MAX_VL_LENGTH {
            return false;
        }
        let q = InnerRecordQuery { base: sandbox.base(), outer_hash, ledger_seq, views, ids, results };
        measure(&q).is_some_and(|n| n > MAX_VL_LENGTH)
    };
    if !over(views, results, sandbox) {
        return None;
    }
    let before = last.before.clone();
    // resetToFeeClaim(tecOVERSIZE, fee): the inner's fee is 0 (Batch inners carry Fee 0).
    let mut claim_failures = Vec::new();
    let r = crate::ledger::post_apply::claim_and_recheck(f, sandbox, &before, TxResult::Oversize, 0, &mut claim_failures);
    if crate::ledger::invariants::mode() == crate::ledger::invariants::Mode::Enforce {
        crate::ledger::invariants::note_enforced(crate::ledger::invariants::Enforced {
            inner: Some(position),
            result: "tecOVERSIZE".to_string(),
            failures: Vec::new(),
            outcome: r.code_str().to_string(),
            claim_failures,
        });
    }
    if r != TxResult::Oversize {
        crate::ledger::post_apply::drop_shadow(Some(position));
        return Some(r);
    }
    // Watch mode's log-only check (post_apply::shadow_check) follows the reset: the inner's record is the claim's.
    crate::ledger::post_apply::replace_shadow(f, sandbox, &before, r, Some(position));
    // ctx_.apply(result) again: the claim's own record.
    let mut claim_views = BatchViews { outer: views.outer.clone(), inners: views.inners[..views.inners.len() - 1].to_vec() };
    claim_views.inners.push(inner_view(sandbox, before.clone(), None).1);
    let mut claim_results = results.to_vec();
    if let Some(l) = claim_results.last_mut() {
        *l = r.code_str().to_string();
    }
    if over(&claim_views, &claim_results, sandbox) {
        sandbox.restore_snapshot(before);
        crate::ledger::post_apply::drop_shadow(Some(position));
        return Some(TxResult::TefTooBig);
    }
    Some(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::keylet;
    use crate::ledger::sandbox::Sandbox;
    use crate::ledger::state::LedgerState;
    use crate::ledger::transactor::{apply_common, Transactor, TxFields};
    use serde_json::{json, Value};
    use xrpl_core::types::Hash256;

    fn acct(n: u8) -> [u8; 20] { let mut a = [0u8; 20]; a[19] = n; a }
    fn hexa(n: u8) -> String { hex::encode(acct(n)) }

    fn inner_payment(from: u8, to: u8, drops: u64, seq: u32) -> Value {
        json!({ "RawTransaction": {
            "TransactionType": "Payment", "Account": hexa(from), "Destination": hexa(to),
            "Amount": drops.to_string(), "Fee": "0", "Sequence": seq, "Flags": 0x4000_0000u64,
            "SigningPubKey": "" } })
    }

    fn outer(mode: u64, inners: Vec<Value>, signers: Option<Vec<u8>>) -> Value {
        let mut o = json!({
            "TransactionType": "Batch", "Account": hexa(1), "Fee": "1000", "Sequence": 5,
            "Flags": mode, "RawTransactions": inners,
        });
        if let Some(s) = signers {
            o["BatchSigners"] = Value::Array(s.into_iter().map(|n| json!({"BatchSigner": {"Account": hexa(n)}})).collect());
        }
        o
    }

    fn pf(o: &Value) -> String {
        BatchTransactor.preflight(&TxFields::from_json(o).expect("fields")).code_str().to_string()
    }

    /// Finding 382: a delegated inner is signed by its DELEGATE, so the
    /// delegate — not the inner's Account — is the required batch signer
    /// (`rb.getInitiator()`, Batch.cpp:430). Reachable once
    /// PermissionDelegationV1_1 (~2026-10-08) and BatchV1_1 (~2026-10-09) are both live.
    #[test]
    fn a_delegated_inner_requires_its_delegate_as_batch_signer() {
        let mut d = inner_payment(3, 2, 1, 6);
        d["RawTransaction"]["Delegate"] = json!(hexa(4));
        let o = |s: u8| outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), d.clone()], Some(vec![s]));
        assert_eq!(pf(&o(4)), "tesSUCCESS", "the delegate signs");
        assert_eq!(pf(&o(3)), "temBAD_SIGNER", "the account holder did not sign it");
    }

    #[test]
    fn preflight_accepts_a_well_formed_until_failure_batch() {
        let o = outer(TF_UNTIL_FAILURE, vec![inner_payment(1, 2, 1, 6), inner_payment(1, 2, 1, 7)], None);
        assert_eq!(pf(&o), "tesSUCCESS");
    }

    #[test]
    fn preflight_rejects_zero_or_two_mode_flags_and_the_inner_flag_on_the_outer() {
        assert_eq!(pf(&outer(0, vec![inner_payment(1, 2, 1, 6), inner_payment(1, 2, 1, 7)], None)), "temINVALID_FLAG");
        assert_eq!(pf(&outer(TF_ONLY_ONE | TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), inner_payment(1, 2, 1, 7)], None)), "temINVALID_FLAG");
        assert_eq!(pf(&outer(TF_INDEPENDENT | TF_INNER_BATCH_TXN, vec![inner_payment(1, 2, 1, 6), inner_payment(1, 2, 1, 7)], None)), "temINVALID_FLAG");
    }

    #[test]
    fn preflight_rejects_empty_and_oversized_inner_arrays() {
        assert_eq!(pf(&outer(TF_INDEPENDENT, vec![], None)), "temARRAY_EMPTY");
        assert_eq!(
            pf(&outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6)], None)),
            "temARRAY_EMPTY",
            "rippled 3.3.0: rawTxns.size() <= 1 is temARRAY_EMPTY, not just 0"
        );
        let nine: Vec<Value> = (0..9).map(|i| inner_payment(1, 2, 1, 10 + i)).collect();
        assert_eq!(pf(&outer(TF_INDEPENDENT, nine, None)), "temARRAY_TOO_LARGE");
        let mut no_raw_txns = outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), inner_payment(1, 2, 1, 7)], None);
        no_raw_txns.as_object_mut().expect("object").remove("RawTransactions");
        assert_eq!(pf(&no_raw_txns), "temARRAY_EMPTY", "RawTransactions absent entirely");
    }

    #[test]
    fn preflight_rejects_a_malformed_raw_transactions_element_even_under_the_inner_count_cap() {
        // A 9-element array where one entry lacks "RawTransaction" must not
        // silently filter down to 8 well-formed inners and pass the ≤8 gate.
        let mut nine: Vec<Value> = (0..9).map(|i| inner_payment(1, 2, 1, 10 + i)).collect();
        nine[3] = json!({"NotARawTransaction": {}});
        assert_eq!(pf(&outer(TF_INDEPENDENT, nine, None)), "temMALFORMED");
    }

    #[test]
    fn preflight_checks_each_inner_s_field_rules() {
        // rippled 3.3.0: a missing tfInnerBatchTxn is temINVALID_FLAG (the
        // inner's own preflight0 check), not temINVALID_INNER_BATCH.
        let mut bad_flag = inner_payment(1, 2, 1, 6); bad_flag["RawTransaction"]["Flags"] = json!(0);
        assert_eq!(pf(&outer(TF_INDEPENDENT, vec![bad_flag, inner_payment(1, 2, 1, 7)], None)), "temINVALID_FLAG");
        let mut bad_fee = inner_payment(1, 2, 1, 6); bad_fee["RawTransaction"]["Fee"] = json!("10");
        assert_eq!(pf(&outer(TF_INDEPENDENT, vec![bad_fee, inner_payment(1, 2, 1, 7)], None)), "temBAD_FEE");
        let mut both = inner_payment(1, 2, 1, 6); both["RawTransaction"]["TicketSequence"] = json!(9);
        assert_eq!(pf(&outer(TF_INDEPENDENT, vec![both, inner_payment(1, 2, 1, 7)], None)), "temSEQ_AND_TICKET");
        let mut nested = inner_payment(1, 2, 1, 6); nested["RawTransaction"]["TransactionType"] = json!("Batch");
        assert_eq!(pf(&outer(TF_INDEPENDENT, vec![nested, inner_payment(1, 2, 1, 7)], None)), "temINVALID");
        // A pseudo-transaction type as an inner fails the inner's own
        // preflight0 (isPseudoTx && tfInnerBatchTxn -> temINVALID_FLAG
        // there), which Batch::preflight reports as temINVALID_INNER_BATCH.
        let mut pseudo = inner_payment(1, 2, 1, 6); pseudo["RawTransaction"]["TransactionType"] = json!("EnableAmendment");
        assert_eq!(pf(&outer(TF_INDEPENDENT, vec![pseudo, inner_payment(1, 2, 1, 7)], None)), "temINVALID_INNER_BATCH");
        // kDisabledTxTypes (Batch.h:60-76): the Vault/Loan family is refused
        // outright, ahead of every other per-inner rule.
        let mut vault = inner_payment(1, 2, 1, 6); vault["RawTransaction"]["TransactionType"] = json!("VaultDeposit");
        assert_eq!(pf(&outer(TF_INDEPENDENT, vec![vault, inner_payment(1, 2, 1, 7)], None)), "temINVALID_INNER_BATCH");
    }

    #[test]
    fn preflight_rejects_every_disabled_inner_type_before_any_other_inner_rule() {
        assert_eq!(DISABLED_INNER_TYPES.len(), 15, "Batch.h:60-76 lists fifteen types");
        assert!(!DISABLED_INNER_TYPES.contains(&"Batch"), "nesting is temINVALID, not temINVALID_INNER_BATCH");
        for ty in DISABLED_INNER_TYPES {
            let mut bad = inner_payment(1, 2, 1, 6);
            bad["RawTransaction"]["TransactionType"] = json!(ty);
            // Also malformed in three ways rippled reports differently for an
            // ENABLED type — the disabled check runs first, so the code is
            // still temINVALID_INNER_BATCH.
            bad["RawTransaction"]["Flags"] = json!(0);
            bad["RawTransaction"]["Fee"] = json!("10");
            bad["RawTransaction"]["TxnSignature"] = json!("3045");
            assert_eq!(
                pf(&outer(TF_INDEPENDENT, vec![bad, inner_payment(1, 2, 1, 7)], None)),
                "temINVALID_INNER_BATCH",
                "{ty} is a disabled inner type"
            );
        }
        // The same three malformations on an ENABLED type still report their
        // own codes, so the assertion above is about the type, not the fields.
        let mut bad_flag = inner_payment(1, 2, 1, 6); bad_flag["RawTransaction"]["Flags"] = json!(0);
        assert_eq!(pf(&outer(TF_INDEPENDENT, vec![bad_flag, inner_payment(1, 2, 1, 7)], None)), "temINVALID_FLAG");
    }

    /// The pseudo check moved down beside the parse, so a pseudo inner that is
    /// ALSO malformed earlier in rippled's order reports the EARLIER code.
    #[test]
    fn a_pseudo_inner_that_is_malformed_earlier_reports_the_earlier_code() {
        let mut pseudo_bad_fee = inner_payment(1, 2, 1, 6);
        pseudo_bad_fee["RawTransaction"]["TransactionType"] = json!("EnableAmendment");
        pseudo_bad_fee["RawTransaction"]["Fee"] = json!("10");
        assert_eq!(
            pf(&outer(TF_INDEPENDENT, vec![pseudo_bad_fee, inner_payment(1, 2, 1, 7)], None)),
            "temBAD_FEE",
            "Batch.cpp checks the inner Fee (line 329) before calling the inner's preflight (line 342)"
        );
    }

    // ---- fixBatchV1_2 (rippled 3.4.1) ----

    /// The wrappers rippled 3.4.1's `testWrappedInnerSubmission` poisons a
    /// batch with: STObject fields with no InnerObjectFormats template.
    const POISONED_WRAPPERS: [&str; 10] = [
        "CreatedNode", "ModifiedNode", "DeletedNode", "TemplateEntry", "EmitDetails",
        "Memo", "FinalFields", "NewFields", "PreviousFields", "TransactionMetaData",
    ];

    fn with_fix_batch_v1_2(mut state: LedgerState) -> LedgerState {
        let obj = json!({"LedgerEntryType": "Amendments", "Flags": 0,
                         "Amendments": [crate::ledger::amendments::FIX_BATCH_V1_2]});
        state.state_map.insert(keylet::amendments_key(), serde_json::to_vec(&obj).unwrap()).unwrap();
        state
    }

    /// One `inner_payment` entry moved under another wrapper.
    fn wrapped(entry: Value, wrapper: &str) -> Value {
        let mut m = serde_json::Map::new();
        m.insert(wrapper.to_string(), entry["RawTransaction"].clone());
        Value::Object(m)
    }

    /// Preflight under the rules of `state`'s ledger, as every pipeline runs it.
    fn pf_in(o: &Value, state: &LedgerState) -> String {
        BatchTransactor.preflight_in(&TxFields::from_json(o).expect("fields"), &Sandbox::new(state)).code_str().to_string()
    }

    /// rippled 3.4.1 Batch.cpp:293: with fixBatchV1_2 every entry must be a
    /// RawTransaction object or the batch is temMALFORMED; without it each
    /// of the poisoned wrappers passes, as it did in 3.4.0.
    #[test]
    fn fix_batch_v1_2_admits_only_raw_transaction_wrappers() {
        let on = with_fix_batch_v1_2(state_with_accounts(&[]));
        let off = state_with_accounts(&[]);
        let pair = |w: &str| {
            outer(TF_ALL_OR_NOTHING, vec![wrapped(inner_payment(1, 2, 1_000_000, 6), w), wrapped(inner_payment(1, 2, 1_000_000, 7), w)], None)
        };
        assert_eq!(pf_in(&pair("RawTransaction"), &on), "tesSUCCESS", "a well-formed batch passes with the fix");
        assert_eq!(pf_in(&pair("RawTransaction"), &off), "tesSUCCESS");
        for w in POISONED_WRAPPERS {
            assert_eq!(pf_in(&pair(w), &on), "temMALFORMED", "{w} with fixBatchV1_2");
            assert_eq!(pf_in(&pair(w), &off), "tesSUCCESS", "{w} without fixBatchV1_2: the old behaviour stands");
        }
        // One poisoned entry among good ones is enough.
        let one = outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), wrapped(inner_payment(1, 2, 1, 7), "Memo")], None);
        assert_eq!(pf_in(&one, &on), "temMALFORMED");
        // The rules-free form is the engine's no-amendment default.
        assert_eq!(pf(&one), "tesSUCCESS");
    }

    /// The test vector itself (rippled 3.4.1 `testWrappedInnerSubmission`):
    /// alice pays bob 1 XRP twice in a tfAllOrNothing batch, each inner under
    /// the wrapper. Without fixBatchV1_2 every wrapper EXECUTES and bob gets
    /// 2 XRP; with it only RawTransaction does, and a poisoned batch is
    /// temMALFORMED, not applied at all.
    #[test]
    fn without_fix_batch_v1_2_every_wrapper_executes() {
        let accounts = [(1, 50_000_000, 5), (2, 20_000_000, 1)];
        for w in std::iter::once("RawTransaction").chain(POISONED_WRAPPERS) {
            let o = outer(
                TF_ALL_OR_NOTHING,
                vec![wrapped(inner_payment(1, 2, 1_000_000, 6), w), wrapped(inner_payment(1, 2, 1_000_000, 7), w)],
                None,
            );
            let off = state_with_accounts(&accounts);
            let (sb, r, inners) = apply_outer(&o, &off);
            assert_eq!((r.as_str(), inners), ("tesSUCCESS", vec!["tesSUCCESS".to_string(); 2]), "{w} without the fix");
            assert_eq!(balance_seq(&sb, 2), (22_000_000, 1), "{w} without the fix: bob got 2 XRP");
            assert_eq!(balance_seq(&sb, 1), (50_000_000 - 1000 - 2_000_000, 8), "{w}: the outer and both inners");

            let on = with_fix_batch_v1_2(state_with_accounts(&accounts));
            let (sb, r, _) = apply_outer(&o, &on);
            if w == "RawTransaction" {
                assert_eq!(r, "tesSUCCESS");
                assert_eq!(balance_seq(&sb, 2), (22_000_000, 1), "the well-formed batch delivers with the fix");
            } else {
                assert_eq!(r, "temMALFORMED", "{w} with the fix");
                assert_eq!(balance_seq(&sb, 2), (20_000_000, 1), "{w} with the fix: nothing delivered");
                assert_eq!(balance_seq(&sb, 1), (50_000_000, 5), "{w} with the fix: a tem charges no fee");
            }
        }
    }

    /// The order (rippled 3.4.1 Batch.cpp:289-307): the wrapper check is the
    /// FIRST per-inner rule, ahead of the uniqueness check and the inner's
    /// own checks; the outer's own checks, and the inners before it, come
    /// first.
    #[test]
    fn the_wrapper_check_is_first_in_the_per_inner_loop() {
        let on = with_fix_batch_v1_2(state_with_accounts(&[]));
        let off = state_with_accounts(&[]);
        // The same inner twice, the second under Memo: one id (the wrapper's
        // name is not hashed), but the wrapper check runs first.
        let dup = outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), wrapped(inner_payment(1, 2, 1, 6), "Memo")], None);
        assert_eq!(pf_in(&dup, &on), "temMALFORMED", "ahead of the uniqueness check");
        assert_eq!(pf_in(&dup, &off), "temREDUNDANT", "without the fix: a duplicate by id");
        // A poisoned inner that also breaks one of its own rules.
        let mut fee = inner_payment(1, 2, 1, 7);
        fee["RawTransaction"]["Fee"] = json!("10");
        let both = outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), wrapped(fee, "CreatedNode")], None);
        assert_eq!(pf_in(&both, &on), "temMALFORMED", "ahead of the inner's own checks");
        assert_eq!(pf_in(&both, &off), "temBAD_FEE");
        let mut vault = inner_payment(1, 2, 1, 7);
        vault["RawTransaction"]["TransactionType"] = json!("VaultDeposit");
        let disabled = outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), wrapped(vault, "Memo")], None);
        assert_eq!(pf_in(&disabled, &on), "temMALFORMED", "ahead of kDisabledTxTypes");
        assert_eq!(pf_in(&disabled, &off), "temINVALID_INNER_BATCH");
        // An EARLIER inner's own failure is met before a later inner's wrapper.
        let mut bad = inner_payment(1, 2, 1, 6);
        bad["RawTransaction"]["Fee"] = json!("10");
        let earlier = outer(TF_INDEPENDENT, vec![bad, wrapped(inner_payment(1, 2, 1, 7), "Memo")], None);
        assert_eq!(pf_in(&earlier, &on), "temBAD_FEE");
        // The outer's own checks come before the loop.
        let lone = outer(TF_INDEPENDENT, vec![wrapped(inner_payment(1, 2, 1, 6), "Memo")], None);
        assert_eq!(pf_in(&lone, &on), "temARRAY_EMPTY");
        let two_modes = outer(
            TF_INDEPENDENT | TF_ONLY_ONE,
            vec![wrapped(inner_payment(1, 2, 1, 6), "Memo"), wrapped(inner_payment(1, 2, 1, 7), "Memo")],
            None,
        );
        assert_eq!(pf_in(&two_modes, &on), "temINVALID_FLAG");
    }

    /// What rippled cannot even build is refused with or without the fix,
    /// before preflight: an entry that is not an STObject field holding an
    /// object (STArray "Non-object in array"), and a nested Batch under any
    /// wrapper (`STTx::buildBatchTxns`), which the wrapper check never sees.
    #[test]
    fn an_entry_rippled_cannot_build_is_refused_with_or_without_the_fix() {
        let on = with_fix_batch_v1_2(state_with_accounts(&[]));
        let off = state_with_accounts(&[]);
        let body = inner_payment(1, 2, 1, 7)["RawTransaction"].clone();
        for (what, entry) in [
            ("an Amount field", json!({"Fee": body.clone()})),
            ("an unknown field", json!({"NotAField": body.clone()})),
            ("two wrappers", json!({"RawTransaction": body.clone(), "Memo": body.clone()})),
            ("a wrapper holding no object", json!({"RawTransaction": "1200"})),
            ("a templated wrapper (Signer)", json!({"Signer": body.clone()})),
            ("a templated wrapper (BatchSigner)", json!({"BatchSigner": body.clone()})),
        ] {
            let o = outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), entry], None);
            assert_eq!(pf_in(&o, &on), "temMALFORMED", "{what}, with the fix");
            assert_eq!(pf_in(&o, &off), "temMALFORMED", "{what}, without the fix");
        }
        let mut nested = inner_payment(1, 2, 1, 7);
        nested["RawTransaction"]["TransactionType"] = json!("Batch");
        let o = outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), wrapped(nested, "Memo")], None);
        assert_eq!(pf_in(&o, &on), "temINVALID", "a nested Batch fails construction, ahead of the wrapper check");
        assert_eq!(pf_in(&o, &off), "temINVALID");
    }

    #[test]
    fn preflight_splits_the_three_signature_field_rejections() {
        let mut txn_sig = inner_payment(1, 2, 1, 6); txn_sig["RawTransaction"]["TxnSignature"] = json!("3045");
        assert_eq!(pf(&outer(TF_INDEPENDENT, vec![txn_sig, inner_payment(1, 2, 1, 7)], None)), "temBAD_SIGNATURE");
        let mut signers = inner_payment(1, 2, 1, 6); signers["RawTransaction"]["Signers"] = json!([]);
        assert_eq!(pf(&outer(TF_INDEPENDENT, vec![signers, inner_payment(1, 2, 1, 7)], None)), "temBAD_SIGNER");
        let mut reg_key = inner_payment(1, 2, 1, 6); reg_key["RawTransaction"]["SigningPubKey"] = json!("EDABCD");
        assert_eq!(pf(&outer(TF_INDEPENDENT, vec![reg_key, inner_payment(1, 2, 1, 7)], None)), "temBAD_REGKEY");
    }

    #[test]
    fn preflight_rejects_duplicates_by_mode() {
        let dup = outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), inner_payment(1, 2, 1, 6)], None);
        assert_eq!(pf(&dup), "temREDUNDANT", "identical inners are redundant in every mode");
        let same_seq = outer(TF_UNTIL_FAILURE, vec![inner_payment(1, 2, 1, 6), inner_payment(1, 2, 2, 6)], None);
        assert_eq!(pf(&same_seq), "temREDUNDANT", "same (account, sequence) under UntilFailure");
        let same_seq_ok = outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), inner_payment(1, 2, 2, 6)], None);
        assert_eq!(pf(&same_seq_ok), "tesSUCCESS", "Independent tolerates a shared sequence (the second fails at apply)");
        let same_seq_only_one = outer(TF_ONLY_ONE, vec![inner_payment(1, 2, 1, 6), inner_payment(1, 2, 2, 6)], None);
        assert_eq!(pf(&same_seq_only_one), "tesSUCCESS", "OnlyOne is not in the AllOrNothing/UntilFailure dedup set either");
    }

    #[test]
    fn preflight_accepts_a_ticket_sequence_only_inner() {
        let mut ticket_only = inner_payment(1, 2, 1, 0);
        ticket_only["RawTransaction"].as_object_mut().expect("object").remove("Sequence");
        ticket_only["RawTransaction"]["TicketSequence"] = json!(9);
        let o = outer(TF_INDEPENDENT, vec![ticket_only, inner_payment(1, 2, 1, 7)], None);
        assert_eq!(pf(&o), "tesSUCCESS");
    }

    #[test]
    fn preflight_checks_the_signer_set_against_the_inner_accounts() {
        // inner from account 3 ≠ outer account 1 → a signer for 3 is required
        assert_eq!(pf(&outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), inner_payment(3, 2, 1, 1)], None)), "temBAD_SIGNER");
        assert_eq!(pf(&outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), inner_payment(3, 2, 1, 1)], Some(vec![3]))), "tesSUCCESS");
        // a signer that is the outer account, a spurious signer, an unsorted pair
        assert_eq!(pf(&outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), inner_payment(3, 2, 1, 1)], Some(vec![1, 3]))), "temBAD_SIGNER");
        assert_eq!(pf(&outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), inner_payment(3, 2, 1, 1)], Some(vec![3, 4]))), "temBAD_SIGNER");
        assert_eq!(pf(&outer(TF_INDEPENDENT, vec![inner_payment(3, 2, 1, 1), inner_payment(4, 2, 1, 1)], Some(vec![4, 3]))), "temBAD_SIGNER");
    }

    /// Track A, N8 with the amendment off: rippled reads every BatchSigners
    /// entry by its fields, whatever field wraps it (Batch.cpp:536-588 and
    /// STTx.cpp checkBatchSign iterate `getFieldArray(sfBatchSigners)` and read
    /// `signer[sfAccount]`), so an entry under `Signer` — whose template fits a
    /// single-signed batch signer — is an ordinary signer: tesSUCCESS (libxrpl
    /// 3.5.0, bundle a_n8_batchsigners_wrapped_signer, fix off). Only
    /// fixCleanup3_5_0's array check refuses it (temMALFORMED, preflight1).
    #[test]
    fn a_batch_signer_under_another_wrapper_is_read_by_its_fields() {
        let inners = vec![inner_payment(1, 2, 1, 6), inner_payment(3, 2, 1, 1)];
        let mut o = outer(TF_INDEPENDENT, inners, None);
        o["BatchSigners"] = json!([{"Signer": {"Account": hexa(3), "SigningPubKey": "ED".to_string() + &"11".repeat(32),
                                               "TxnSignature": "00"}}]);
        assert_eq!(pf(&o), "tesSUCCESS", "fix off: the wrapper does not matter");
        assert_eq!(batch_base_fee(&o, 10), 10 * (2 + 2 + 1), "the wrapped signer is counted");
        assert!(!crate::ledger::preflight::array_elements_ok(&o), "fix on: preflight1's array check refuses it");
        // A wrapped signer still has to be the right one.
        o["BatchSigners"][0]["Signer"]["Account"] = json!(hexa(4));
        assert_eq!(pf(&o), "temBAD_SIGNER");
    }

    #[test]
    fn preflight_rejects_more_than_max_batch_signers() {
        assert_eq!(MAX_BATCH_SIGNERS, 24, "kMaxBatchSigners = kMaxBatchTxCount * 3");
        // The cap is checked before the signer set is matched against the
        // inners, so a batch that would fail for other reasons still trips
        // temARRAY_TOO_LARGE first once the count exceeds 24.
        let signers: Vec<u8> = (10..(10 + MAX_BATCH_SIGNERS as u8 + 1)).collect();
        let o = outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), inner_payment(1, 2, 1, 7)], Some(signers));
        assert_eq!(pf(&o), "temARRAY_TOO_LARGE");
    }

    #[test]
    fn batch_base_fee_counts_two_units_plus_one_per_inner_and_per_signer() {
        let o = outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), inner_payment(3, 2, 1, 1)], Some(vec![3]));
        assert_eq!(batch_base_fee(&o, 10), 10 * (2 + 2 + 1));
        // Finding 331: the outer fee's LEVEL is an open-ledger matter; preflight
        // accepts any non-negative outer fee.
        let mut cheap = o.clone(); cheap["Fee"] = json!("40");
        assert_ne!(pf(&cheap), "temBAD_FEE");
    }

    // ---- do_apply ----

    fn state_with_accounts(accts: &[(u8, u64, u32)]) -> LedgerState {
        let header = LedgerHeader {
            sequence: 1, total_coins: 100_000_000_000_000_000, parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]), account_hash: Hash256([0; 32]),
            parent_close_time: 0, close_time: 10, close_time_resolution: 10, close_flags: 0,
        };
        let mut state = LedgerState::new_unverified(header);
        for (n, balance, seq) in accts {
            let id = acct(*n);
            let j = json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                            "Balance": balance.to_string(), "Sequence": seq, "OwnerCount": 0, "Flags": 0});
            state.state_map.insert(keylet::account_root_key(&id), serde_json::to_vec(&j).unwrap()).unwrap();
        }
        state
    }

    /// Finding 395 (review of F392): an inner's touched set reads the
    /// pre-batch value of a key its snapshot does not hold DECODED
    /// (`LedgerState::read_json`), as every other reader does. state_replay
    /// keeps its leaves binary behind a `leaf_decoder`; a raw
    /// `state_map.lookup` compared that binary with the sandbox's JSON, so an
    /// unchanged write-back looked like a change — here a delegated inner's
    /// Fee-0 write-back of the delegate's root, which rippled's payFee never
    /// makes (Transactor.cpp:635) — and the inner's id was stamped on it.
    #[test]
    fn a_write_back_on_binary_leaves_is_not_a_touch() {
        fn decode(_: &Hash256, d: &[u8]) -> Option<Vec<u8>> {
            d.get(1..).map(<[u8]>::to_vec)
        }
        let json_state = {
            let mut st = state_with_accounts(&[(1, 50_000_000, 5), (2, 20_000_000, 1), (3, 20_000_000, 7)]);
            let d = json!({"LedgerEntryType": "Delegate", "Account": hexa(3), "Authorize": hexa(2), "Flags": 0,
                           "OwnerNode": "0", "Permissions": [{"Permission": {"PermissionValue": 1}}]});
            st.state_map.insert(keylet::delegate_key(&acct(3), &acct(2)), serde_json::to_vec(&d).unwrap()).unwrap();
            st
        };
        // The same entries, stored as 0x00 ‖ JSON — "binary" to everything but the decoder.
        let mut bin_state = state_with_accounts(&[]);
        for k in [acct(1), acct(2), acct(3)].map(|a| keylet::account_root_key(&a)).into_iter()
            .chain([keylet::delegate_key(&acct(3), &acct(2))])
        {
            let mut leaf = vec![0u8];
            leaf.extend(json_state.state_map.lookup(&k).unwrap());
            bin_state.state_map.insert(k, leaf).unwrap();
        }
        bin_state.leaf_decoder = Some(decode);
        let mut inner = inner_payment(3, 1, 1, 7);
        inner["RawTransaction"]["Delegate"] = json!(hexa(2));
        // A Batch carries at least two inners; the second is the outer's own.
        let o = outer(TF_INDEPENDENT, vec![inner, inner_payment(1, 3, 1, 6)], Some(vec![2]));
        let delegate_root = keylet::account_root_key(&acct(2));
        for (name, state) in [("json", &json_state), ("binary", &bin_state)] {
            let (_sb, r, inners) = run(&o, state);
            assert_eq!((r.as_str(), inners), ("tesSUCCESS", vec!["tesSUCCESS".to_string(); 2]), "{name}");
            let touched = take_inner_touched();
            assert!(
                !touched[0].iter().any(|t| t.key() == delegate_root),
                "{name} leaves: the delegate's unchanged root is not a touch: {:?}",
                touched[0]
            );
            assert!(touched[0].contains(&InnerTouch::Modified(keylet::account_root_key(&acct(3)))), "{name}");
        }
    }

    /// Step 2 receipt #109364826 4B729435C2DF (Batch EFFF83258325, an NFTokenMint sent by a delegate, with an
    /// offer whose Destination is that delegate): the inner pays no fee, so rippled never updates the delegate's
    /// root (Transactor.cpp:635) and the inner's record names it only for the threading of the new offer. Our
    /// apply wrote the root back as found; the inner's write log (`InnerView::written`) then named it and the
    /// record gave it FinalFields.
    #[test]
    fn a_delegated_inner_does_not_write_the_delegates_root() {
        let mut st = state_with_accounts(&[(1, 50_000_000, 5), (2, 20_000_000, 1), (3, 20_000_000, 7)]);
        let d = json!({"LedgerEntryType": "Delegate", "Account": hexa(3), "Authorize": hexa(2), "Flags": 0,
                       "OwnerNode": "0", "Permissions": [{"Permission": {"PermissionValue": 1}}]});
        st.state_map.insert(keylet::delegate_key(&acct(3), &acct(2)), serde_json::to_vec(&d).unwrap()).unwrap();
        let mut inner = inner_payment(3, 1, 1, 7);
        inner["RawTransaction"]["Delegate"] = json!(hexa(2));
        let o = outer(TF_INDEPENDENT, vec![inner, inner_payment(1, 3, 1, 6)], Some(vec![2]));
        let (_sb, r, inners) = run(&o, &st);
        assert_eq!((r.as_str(), inners), ("tesSUCCESS", vec!["tesSUCCESS".to_string(); 2]));
        let views = take_views().expect("views");
        let delegate_root = keylet::account_root_key(&acct(2));
        assert!(!views.inners[0].written.contains(&delegate_root), "the delegate pays nothing: its root is not written");
        assert!(views.inners[0].written.contains(&keylet::account_root_key(&acct(3))), "the sender's root is");
        assert!(!views.inners[0].after.contains_key(&delegate_root), "nor is it in the sandbox at all");
    }

    /// The other half of rippled's rule: a delegated inner that ends in a tec is reset to a fee claim, and
    /// `reset` updates the payer whatever the fee (Transactor.cpp:1405-1407). The delegate's root is in the
    /// inner's table, unchanged: written (so a record that threads it gives it FinalFields), not touched (so
    /// nothing threads it on this account alone, ApplyStateTable.cpp:152).
    #[test]
    fn a_delegated_inner_that_only_claims_writes_the_delegates_root_back() {
        let mut st = state_with_accounts(&[(1, 50_000_000, 5), (2, 20_000_000, 1), (3, 20_000_000, 7)]);
        let d = json!({"LedgerEntryType": "Delegate", "Account": hexa(3), "Authorize": hexa(2), "Flags": 0,
                       "OwnerNode": "0", "Permissions": [{"Permission": {"PermissionValue": 1}}]});
        st.state_map.insert(keylet::delegate_key(&acct(3), &acct(2)), serde_json::to_vec(&d).unwrap()).unwrap();
        // One drop to an account that does not exist: tecNO_DST_INSUF_XRP.
        let mut inner = inner_payment(3, 9, 1, 7);
        inner["RawTransaction"]["Delegate"] = json!(hexa(2));
        let o = outer(TF_INDEPENDENT, vec![inner, inner_payment(1, 3, 1, 6)], Some(vec![2]));
        let (sb, r, inners) = run(&o, &st);
        assert_eq!((r.as_str(), inners), ("tesSUCCESS", vec!["tecNO_DST_INSUF_XRP".to_string(), "tesSUCCESS".to_string()]));
        let views = take_views().expect("views");
        let touched = take_inner_touched();
        let delegate_root = keylet::account_root_key(&acct(2));
        assert!(views.inners[0].written.contains(&delegate_root), "reset updates the payer at Fee 0 too");
        assert!(!touched[0].iter().any(|t| t.key() == delegate_root), "unchanged: not a touch: {:?}", touched[0]);
        assert!(touched[0].contains(&InnerTouch::Modified(keylet::account_root_key(&acct(3)))), "the sequence is consumed");
        let v: Value = serde_json::from_slice(&sb.read(&delegate_root).unwrap()).unwrap();
        assert_eq!(v["Balance"], "20000000");
    }

    /// The neighbours of receipt #109364826's case: what a delegated Fee-0 inner must still write.
    #[test]
    fn a_delegated_inners_own_effects_on_the_delegate_are_still_written() {
        let grant = |st: &mut LedgerState, from: u8, to: u8| {
            let d = json!({"LedgerEntryType": "Delegate", "Account": hexa(from), "Authorize": hexa(to), "Flags": 0,
                           "OwnerNode": "0", "Permissions": [{"Permission": {"PermissionValue": 1}}]});
            st.state_map.insert(keylet::delegate_key(&acct(from), &acct(to)), serde_json::to_vec(&d).unwrap()).unwrap();
        };
        let root = |n: u8| keylet::account_root_key(&acct(n));
        // The inner pays its own delegate: the Payment writes the delegate's root, as a destination.
        let mut st = state_with_accounts(&[(1, 50_000_000, 5), (2, 20_000_000, 1), (3, 20_000_000, 7)]);
        grant(&mut st, 3, 2);
        let mut inner = inner_payment(3, 2, 1, 7);
        inner["RawTransaction"]["Delegate"] = json!(hexa(2));
        let o = outer(TF_INDEPENDENT, vec![inner, inner_payment(1, 3, 1, 6)], Some(vec![2]));
        let (sb, r, inners) = run(&o, &st);
        assert_eq!((r.as_str(), inners), ("tesSUCCESS", vec!["tesSUCCESS".to_string(); 2]));
        let views = take_views().expect("views");
        assert!(views.inners[0].written.contains(&root(2)), "paid by the inner: written");
        let v: Value = serde_json::from_slice(&sb.read(&root(2)).unwrap()).unwrap();
        assert_eq!(v["Balance"], "20000001");
        // The delegate is the outer's account: the outer wrote its root (fee, sequence), the inner does not.
        let mut st = state_with_accounts(&[(1, 50_000_000, 5), (3, 20_000_000, 7)]);
        grant(&mut st, 3, 1);
        let mut inner = inner_payment(3, 3, 1, 7);
        inner["RawTransaction"]["TransactionType"] = json!("AccountSet");
        inner["RawTransaction"].as_object_mut().unwrap().remove("Destination");
        inner["RawTransaction"].as_object_mut().unwrap().remove("Amount");
        inner["RawTransaction"]["Delegate"] = json!(hexa(1));
        let o = outer(TF_INDEPENDENT, vec![inner, inner_payment(1, 3, 1, 6)], None);
        let (sb, r, inners) = run(&o, &st);
        assert_eq!((r.as_str(), inners.clone()), ("tesSUCCESS", vec!["tesSUCCESS".to_string(); 2]), "{inners:?}");
        let views = take_views().expect("views");
        assert!(!views.inners[0].written.contains(&root(1)), "the delegate pays nothing in the inner");
        assert!(views.inners[0].written.contains(&root(3)));
        assert!(views.inners[1].written.contains(&root(1)), "an inner with no delegate writes its own root at Fee 0");
        let v: Value = serde_json::from_slice(&sb.read(&root(1)).unwrap()).unwrap();
        assert_eq!((v["Balance"].clone(), v["Sequence"].clone()), (json!("49998999"), json!(7)), "the outer's fee and both sequences stand");
    }

    /// Finding 396 (review of F390): an inner's own id — stamped into its
    /// account's AccountTxnID — is hashed from the inner re-spelled exactly as
    /// `native_apply::batch_inner_ids` re-spells it: rippled's JSON prints the
    /// MPT amounts in DECIMAL and AssetPrice as short hex, and the codec wants
    /// 16 hex digits. Both inners are devnet originals with their ledger ids.
    #[test]
    fn inner_txn_id_matches_the_ledger_for_u64_fields() {
        let mpt = json!({"Account": "rnCSiC5DEnggZ5Ai2wrjkGgVCnyUhERGPd", "AssetScale": 2, "Fee": "0",
            "Flags": 1073741922u64, "MaximumAmount": "100000000", "Sequence": 5533528, "SigningPubKey": "",
            "TransactionType": "MPTokenIssuanceCreate"});
        assert_eq!(
            inner_txn_id(&mpt).as_deref(),
            Some("B5A203D28D9B2F03DCB1FB2A241F0DAF75F016175B4A94BAC673C10A958A9201"),
            "campaign 23 4-1 inner 0 (MaximumAmount in decimal)"
        );
        let oracle = json!({"Account": "rHdsKxYsYQ9rGDu7fhWgC7KT7xh4cDJeFz", "AssetClass": "63757272656E6379",
            "Fee": "0", "Flags": 1073741824u64, "LastUpdateTime": 1790149201u64, "OracleDocumentID": 1,
            "PriceDataSeries": [{"PriceData": {"AssetPrice": "2e4", "BaseAsset": "XRP", "QuoteAsset": "USD", "Scale": 3}}],
            "Provider": "633234", "Sequence": 5536987, "SigningPubKey": "", "TransactionType": "OracleSet"});
        assert_eq!(
            inner_txn_id(&oracle).as_deref(),
            Some("0A4C2DBD4658B71284E9ABA31FC6B037FD0207B28C55F993129C87998C4866A0"),
            "campaign 24 6-1 inner 0 (AssetPrice as short hex)"
        );
    }

    fn balance_seq(sb: &Sandbox, n: u8) -> (u64, u32) {
        let v: Value = serde_json::from_slice(&sb.read(&keylet::account_root_key(&acct(n))).unwrap()).unwrap();
        (v["Balance"].as_str().unwrap().parse().unwrap(), v["Sequence"].as_u64().unwrap() as u32)
    }

    fn run<'a>(o: &Value, state: &'a LedgerState) -> (Sandbox<'a>, String, Vec<String>) {
        let f = TxFields::from_json(o).expect("fields");
        let mut sb = Sandbox::new(state);
        assert!(BatchTransactor.preflight(&f).is_success());
        assert!(apply_common(&f, &mut sb).is_success());
        let r = BatchTransactor.do_apply(&f, &mut sb).code_str().to_string();
        (sb, r, take_inner_results())
    }

    fn inner_account_set(from: u8, seq: u32, extra: Value) -> Value {
        let mut t = json!({ "TransactionType": "AccountSet", "Account": hexa(from), "Fee": "0",
            "Sequence": seq, "Flags": 0x4000_0000u64, "SigningPubKey": "" });
        for (k, v) in extra.as_object().unwrap() {
            t[k] = v.clone();
        }
        json!({ "RawTransaction": t })
    }

    fn apply_outer<'a>(o: &Value, state: &'a LedgerState) -> (Sandbox<'a>, String, Vec<String>) {
        let f = TxFields::from_json(o).expect("fields");
        let mut sb = Sandbox::new(state);
        let (r, _) = crate::tx::dispatch::apply_on_sandbox(&f, &mut sb);
        (sb, r.code_str().to_string(), take_inner_results())
    }

    /// Finding 389 (campaign 23, devnet 6-5 / 6-6 / 6-7): every inner runs
    /// rippled's common preclaim — checkSeqProxy and
    /// checkPriorTxAndLastLedger (applySteps.cpp:179-183) — so an inner with
    /// a future / past sequence, a missing ticket or a passed
    /// LastLedgerSequence is NOT applied (a ter / tef, never filed), and the
    /// account's sequence does not move for it.
    #[test]
    fn an_inner_failing_the_common_preclaim_is_not_applied() {
        let state = state_with_accounts(&[(1, 50_000_000, 5), (2, 20_000_000, 1)]);
        let cases = [
            (inner_account_set(1, 99, json!({"Domain": "AB"})), "terPRE_SEQ"),
            (inner_account_set(1, 3, json!({"Domain": "AB"})), "tefPAST_SEQ"),
            (inner_account_set(1, 0, json!({"TicketSequence": 4_000_000_000u64, "Domain": "AB"})), "terPRE_TICKET"),
            (inner_account_set(1, 6, json!({"LastLedgerSequence": 1, "Domain": "AB"})), "tefMAX_LEDGER"),
        ];
        for (bad, code) in cases {
            let o = outer(TF_INDEPENDENT, vec![bad, inner_payment(1, 2, 1_000_000, 6)], None);
            let (sb, r, inners) = apply_outer(&o, &state);
            assert_eq!(r, "tesSUCCESS");
            assert_eq!(inners, vec![code.to_string(), "tesSUCCESS".to_string()], "{code}");
            assert_eq!(balance_seq(&sb, 1), (50_000_000 - 1000 - 1_000_000, 7), "{code}: only the outer and the payment moved it");
            let root: Value = serde_json::from_slice(&sb.read(&keylet::account_root_key(&acct(1))).unwrap()).unwrap();
            assert!(root.get("Domain").is_none(), "{code}: the refused AccountSet wrote nothing");
        }
    }

    /// Finding 390 (campaign 23 6-8 / 6-9): each applied inner stamps its OWN
    /// id into an armed AccountTxnID, and the outer's stamp comes FIRST —
    /// rippled stamps in Transactor::apply, ahead of doApply, where the
    /// inners run. The last applied inner's id is what the ledger keeps.
    #[test]
    fn inners_stamp_their_own_ids_into_account_txn_id_after_the_outer() {
        let mut state = state_with_accounts(&[(1, 50_000_000, 5), (2, 20_000_000, 1)]);
        let k = keylet::account_root_key(&acct(1));
        let mut root: Value = serde_json::from_slice(state.state_map.lookup(&k).unwrap()).unwrap();
        root["AccountTxnID"] = json!("0".repeat(64));
        state.state_map.insert(k, serde_json::to_vec(&root).unwrap()).unwrap();
        // RawTransactions arrive in rippled's API spelling: base58 accounts.
        let b58 = |n: u8| xrpl_core::address::encode_account_id(&acct(n));
        let pay = |drops: u64, seq: u32| json!({ "RawTransaction": {
            "TransactionType": "Payment", "Account": b58(1), "Destination": b58(2),
            "Amount": drops.to_string(), "Fee": "0", "Sequence": seq, "Flags": 0x4000_0000u64,
            "SigningPubKey": "" } });
        let (i1, i2) = (pay(1_000_000, 6), pay(2_000_000, 7));
        let mut o = outer(TF_INDEPENDENT, vec![i1, i2.clone()], None);
        o["hash"] = json!("AB".repeat(32));
        let (sb, r, _) = apply_outer(&o, &state);
        assert_eq!(r, "tesSUCCESS");
        let blob = xrpl_core::codec::encode::encode_transaction_json(&i2["RawTransaction"]).unwrap();
        let mut buf = vec![0x54, 0x58, 0x4E, 0x00];
        buf.extend(blob);
        let want = hex::encode_upper(crate::shamap::hash::sha512_half(&buf).0);
        let got: Value = serde_json::from_slice(&sb.read(&k).unwrap()).unwrap();
        assert_eq!(got["AccountTxnID"].as_str().unwrap().to_uppercase(), want, "the last inner's id, not the outer's");
    }

    /// Finding 391 (campaign 23 9-1 / 9-2 / 9-3): an AccountDelete inner
    /// carries Fee "0" like every inner; its owner-reserve fee only raises the
    /// OUTER's required fee, judged while the ledger is open. It applies.
    #[test]
    fn an_account_delete_inner_with_its_zero_fee_applies() {
        let mut state = state_with_accounts(&[(1, 50_000_000, 5), (3, 30_000_000, 1)]);
        state.header.sequence = 1_000; // AccountDelete wants Sequence + 255 behind the ledger
        let del = json!({ "RawTransaction": { "TransactionType": "AccountDelete", "Account": hexa(3),
            "Destination": hexa(1), "Fee": "0", "Sequence": 1, "Flags": 0x4000_0000u64, "SigningPubKey": "" } });
        let o = outer(TF_INDEPENDENT, vec![del, inner_payment(1, 1, 1, 6)], Some(vec![3]));
        let (sb, r, inners) = apply_outer(&o, &state);
        assert_eq!(r, "tesSUCCESS");
        assert_eq!(inners[0], "tesSUCCESS", "{inners:?}");
        assert!(sb.read(&keylet::account_root_key(&acct(3))).is_none(), "account 3 deleted");
    }

    #[test]
    fn until_failure_applies_both_inners_and_the_outer_fee_and_sequence() {
        let state = state_with_accounts(&[(1, 50_000_000, 5), (2, 20_000_000, 1)]);
        let o = outer(TF_UNTIL_FAILURE, vec![inner_payment(1, 2, 1_000_000, 6), inner_payment(1, 2, 2_000_000, 7)], None);
        let (sb, r, inners) = run(&o, &state);
        assert_eq!(r, "tesSUCCESS");
        assert_eq!(inners, vec!["tesSUCCESS", "tesSUCCESS"]);
        assert_eq!(balance_seq(&sb, 1), (50_000_000 - 1000 - 3_000_000, 8), "outer fee + seq, both inners' seqs");
        assert_eq!(balance_seq(&sb, 2), (23_000_000, 1));
        // Per-inner touched keys, in RawTransactions order and as long as the
        // results: each Payment moved the sender's and the destination's
        // AccountRoot, so each inner's set names both.
        let touched = take_inner_touched();
        assert_eq!(touched.len(), 2, "one touched set per attempted inner");
        for (i, t) in touched.iter().enumerate() {
            assert!(t.contains(&InnerTouch::Modified(keylet::account_root_key(&acct(1)))), "inner {i} modified the sender's root");
            assert!(
                t.contains(&InnerTouch::Modified(keylet::account_root_key(&acct(2)))),
                "inner {i} modified the destination's root"
            );
        }
        assert!(take_inner_touched().is_empty(), "drained on read, like the results");
    }

    #[test]
    fn until_failure_stops_at_the_first_failure_and_keeps_the_earlier_inner() {
        let state = state_with_accounts(&[(1, 50_000_000, 5), (2, 20_000_000, 1)]);
        // second inner has a stale sequence (6 again) → not applied; third never runs
        let o = outer(TF_UNTIL_FAILURE, vec![inner_payment(1, 2, 1_000_000, 6), inner_payment(1, 2, 1, 6), inner_payment(1, 2, 1, 8)], None);
        // (account,seq) duplicates are temREDUNDANT under UntilFailure, so use Independent-legal shape: bump to seq 99
        let mut o = o; o["RawTransactions"][1]["RawTransaction"]["Sequence"] = json!(99);
        let (sb, r, inners) = run(&o, &state);
        assert_eq!(r, "tesSUCCESS");
        assert_eq!(inners.len(), 2, "the loop broke after the failing second inner");
        assert_eq!(inners[0], "tesSUCCESS");
        assert!(!inners[1].starts_with("tes"), "{}", inners[1]);
        assert_eq!(balance_seq(&sb, 1), (50_000_000 - 1000 - 1_000_000, 7));
        assert_eq!(balance_seq(&sb, 2), (21_000_000, 1));
    }

    #[test]
    fn all_or_nothing_discards_every_inner_on_a_failure_but_keeps_the_outer_charge() {
        let state = state_with_accounts(&[(1, 50_000_000, 5), (2, 20_000_000, 1)]);
        let mut o = outer(TF_ALL_OR_NOTHING, vec![inner_payment(1, 2, 1_000_000, 6), inner_payment(1, 2, 1, 7)], None);
        o["RawTransactions"][1]["RawTransaction"]["Sequence"] = json!(99);
        let (sb, r, inners) = run(&o, &state);
        assert_eq!(r, "tesSUCCESS", "the outer itself succeeds");
        // An AllOrNothing revert files no inner at all (campaign 8, devnet #5489428).
        assert!(inners.is_empty(), "no inner is filed after an AllOrNothing revert: {inners:?}");
        assert_eq!(balance_seq(&sb, 1), (50_000_000 - 1000, 6), "only the outer's fee and sequence remain");
        assert_eq!(balance_seq(&sb, 2), (20_000_000, 1));
        // The touched sets describe what each inner touched BEFORE the
        // AllOrNothing discard: the first moved both roots, the second was
        // rolled back inside apply_on_sandbox (its sequence never matched)
        // and so touched nothing. Both inners are reported either way.
        let touched = take_inner_touched();
        assert!(touched.is_empty(), "nothing is attributed to inners the ledger never filed");
    }

    #[test]
    fn only_one_stops_after_the_first_success() {
        let state = state_with_accounts(&[(1, 50_000_000, 5), (2, 20_000_000, 1)]);
        let mut o = outer(TF_ONLY_ONE, vec![inner_payment(1, 2, 1, 7), inner_payment(1, 2, 1_000_000, 6), inner_payment(1, 2, 5, 7)], None);
        o["RawTransactions"][0]["RawTransaction"]["Sequence"] = json!(99); // first fails (bad seq), second succeeds, third never runs
        let (sb, r, inners) = run(&o, &state);
        assert_eq!(r, "tesSUCCESS");
        assert_eq!(inners.len(), 2);
        assert_eq!(balance_seq(&sb, 1), (50_000_000 - 1000 - 1_000_000, 7));
    }

    #[test]
    fn independent_runs_every_inner_and_folds_each_applied_one() {
        let state = state_with_accounts(&[(1, 50_000_000, 5), (2, 20_000_000, 1)]);
        let mut o = outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1_000_000, 6), inner_payment(1, 2, 1, 7), inner_payment(1, 2, 2_000_000, 7)], None);
        o["RawTransactions"][1]["RawTransaction"]["Sequence"] = json!(99); // fails, the others succeed
        let (sb, r, inners) = run(&o, &state);
        assert_eq!(r, "tesSUCCESS");
        assert_eq!(inners.len(), 3);
        assert_eq!(balance_seq(&sb, 1), (50_000_000 - 1000 - 3_000_000, 8));
        assert_eq!(balance_seq(&sb, 2), (23_000_000, 1));
    }

    // ---- the deferred-credits table is per INNER (finding 165 / item 1) ----

    /// A, B and C all hold a line to issuer I; only A is funded.
    fn iou_state() -> (LedgerState, [u8; 20]) {
        const A: u8 = 1;
        const B: u8 = 2;
        const I: u8 = 3;
        const C: u8 = 4;
        let issuer = acct(I);
        let cur = crate::tx::offer::amount_currency20(
            &json!({"currency": "USD", "issuer": hexa(I), "value": "1"}),
        )
        .expect("currency");
        // Account 5 is the batch's outer (its own sequence 5); A and B are
        // inner accounts only, so their sequences are untouched by the outer's
        // apply_common and the standalone oracle uses the same two.
        let mut state = state_with_accounts(&[
            (A, 500_000_000, 6), (B, 500_000_000, 1), (I, 500_000_000, 1), (C, 500_000_000, 1),
            (5, 500_000_000, 5),
        ]);
        for (who, bal) in [(A, "100"), (B, "0"), (C, "0")] {
            let id = acct(who);
            let (lo, hi) = if id < issuer { (id, issuer) } else { (issuer, id) };
            let (lo_lim, hi_lim) = if id < issuer { ("1000000", "0") } else { ("0", "1000000") };
            let value = if id < issuer { bal.to_string() } else { format!("-{bal}") };
            let line = json!({
                "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
                "Balance": {"currency": hex::encode_upper(cur),
                            "issuer": "0000000000000000000000000000000000000000", "value": value},
                "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": lo_lim},
                "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": hi_lim},
            });
            state
                .state_map
                .insert(keylet::ripple_state_key(&id, &issuer, &cur), serde_json::to_vec(&line).expect("json"))
                .expect("insert");
        }
        (state, cur)
    }

    fn inner_iou_payment(from: u8, to: u8, issuer: u8, value: &str, seq: u32) -> Value {
        json!({ "RawTransaction": {
            "TransactionType": "Payment", "Account": hexa(from), "Destination": hexa(to),
            "Amount": {"currency": "USD", "issuer": hexa(issuer), "value": value},
            "Fee": "0", "Sequence": seq, "Flags": 0x4000_0000u64, "SigningPubKey": "" } })
    }

    /// The holder's own signed balance on its line to the issuer, as a string
    /// ("" when the line is gone).
    fn line_value(read: &dyn Fn(&Hash256) -> Option<Vec<u8>>, who: u8, issuer: u8, cur: &[u8; 20]) -> String {
        let id = acct(who);
        let iss = acct(issuer);
        let Some(b) = read(&keylet::ripple_state_key(&id, &iss, cur)) else { return String::new() };
        let Ok(v) = serde_json::from_slice::<Value>(&b) else { return String::new() };
        let raw = v["Balance"]["value"].as_str().unwrap_or("").to_string();
        // Balance is written from the LOW account's perspective; report the
        // holder's own sign.
        if id < iss {
            raw
        } else {
            match raw.strip_prefix('-') {
                Some(rest) => rest.to_string(),
                None if raw == "0" => raw,
                None => format!("-{raw}"),
            }
        }
    }

    /// Finding 165's deferred-credits table is TRANSACTION scoped: rippled
    /// runs every inner on its own `perTxBatchView`, so each inner starts with
    /// an empty table. Inner 1 pays B, inner 2 has B spend what it just
    /// received — only possible when the table did not carry B's "original
    /// holding of 0" over from inner 1 (`deferred_cap` = min(live, orig −
    /// debits) would pin B at 0 and the payment would find no liquidity).
    ///
    /// The oracle is the same two transactions applied STANDALONE, each on its
    /// own fresh sandbox over the previous one's committed state — which is
    /// what a ledger containing them as two ordinary transactions would show.
    #[test]
    fn each_inner_starts_with_an_empty_deferred_credits_table() {
        const A: u8 = 1;
        const B: u8 = 2;
        const I: u8 = 3;
        const C: u8 = 4;
        let i1 = inner_iou_payment(A, B, I, "10", 6);
        let i2 = inner_iou_payment(B, C, I, "5", 1);

        // --- standalone: two ordinary transactions, one after the other ---
        let (mut state, cur) = iou_state();
        let mut standalone_results: Vec<String> = Vec::new();
        for raw in [&i1, &i2] {
            let inner = raw.get("RawTransaction").expect("inner");
            let mut f = TxFields::from_json(inner).expect("fields");
            f.inner_batch = true;
            let mut sb = Sandbox::new(&state);
            let (r, _applied) = crate::tx::dispatch::apply_on_sandbox(&f, &mut sb);
            standalone_results.push(r.code_str().to_string());
            let mods = sb.into_modifications();
            crate::ledger::sandbox::apply_modifications(&mut state, mods).expect("commit");
        }
        let want: Vec<String> = [A, B, C]
            .iter()
            .map(|w| line_value(&|k| state.read_json(k), *w, I, &cur))
            .collect();
        assert_eq!(standalone_results, vec!["tesSUCCESS", "tesSUCCESS"], "the oracle itself must land");
        assert_eq!(want, vec!["90".to_string(), "5".to_string(), "5".to_string()], "A pays 10, B forwards 5");

        // --- the same two as one batch's inners ---
        let (state, cur) = iou_state();
        // The outer is account 5: both inner accounts differ from it, so both
        // are required BatchSigners (ascending by account id).
        let mut o = outer(TF_INDEPENDENT, vec![i1, i2], Some(vec![A, B]));
        o["Account"] = json!(hexa(5));
        let (sb, r, inners) = run(&o, &state);
        assert_eq!(r, "tesSUCCESS");
        assert_eq!(inners, standalone_results, "inner 2 must not inherit inner 1's deferred credits");
        let got: Vec<String> = [A, B, C]
            .iter()
            .map(|w| line_value(&|k| sb.read(k), *w, I, &cur))
            .collect();
        assert_eq!(got, want, "batch balances equal two standalone applications");
    }

    #[test]
    fn take_inner_results_drains_and_a_second_call_is_empty() {
        let state = state_with_accounts(&[(1, 50_000_000, 5), (2, 20_000_000, 1)]);
        let o = outer(TF_UNTIL_FAILURE, vec![inner_payment(1, 2, 1, 6), inner_payment(1, 2, 1, 7)], None);
        let (_sb, _r, inners) = run(&o, &state);
        assert_eq!(inners, vec!["tesSUCCESS", "tesSUCCESS"]);
        assert_eq!(take_inner_results(), Vec::<String>::new(), "already drained by run()'s call");
    }

    // ---- fixCleanup3_5_0 (rippled 3.5.0 final) ----

    fn with_cleanup_3_5_0(mut state: LedgerState) -> LedgerState {
        let obj = json!({"LedgerEntryType": "Amendments", "Flags": 0,
                         "Amendments": [crate::ledger::amendments::FIX_CLEANUP_3_5_0]});
        state.state_map.insert(keylet::amendments_key(), serde_json::to_vec(&obj).unwrap()).unwrap();
        state
    }

    const GOOD_ED: &str = "ED9434799226374926EDA3B54B1B461B4ABF7237962EAE18528FEA67595397FA32";

    fn weak_key(i: usize) -> String {
        hex::encode_upper(crate::ledger::preflight::ED25519_SMALL_ORDER_POINTS[i])
    }

    /// alice (1) batches her payment and one by `other`, with `signers` as BatchSigners.
    fn cosigned(other: u8, signers: Vec<Value>) -> Value {
        let mut o = outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), inner_payment(other, 2, 1, 6)], None);
        o["BatchSigners"] = Value::Array(signers.into_iter().map(|s| json!({"BatchSigner": s})).collect());
        o
    }

    fn nested(key: &str) -> Value {
        json!([{"Signer": {"Account": hexa(9), "SigningPubKey": key, "TxnSignature": "00"}}])
    }

    /// B-N3 / B-N5 on BatchSigners (Batch.cpp:569-571, `preflightCheckSigningKeys(signer, rules,
    /// j, true)`): a weak Ed25519 key on the signer or on one of its nested Signers, and an empty
    /// SigningPubKey beside Signers (the shape jtx's batch::msig stopped writing in c2b95e777), are
    /// temBAD_SIGNATURE; without the amendment all three pass.
    #[test]
    fn a_batch_signer_with_a_weak_or_empty_inner_key_is_bad_signature_under_fix_cleanup_3_5_0() {
        let on = with_cleanup_3_5_0(state_with_accounts(&[]));
        let off = state_with_accounts(&[]);
        for (why, signer) in [
            ("a weak key", json!({"Account": hexa(3), "SigningPubKey": weak_key(1), "TxnSignature": "00"})),
            ("a weak nested signer", json!({"Account": hexa(3), "Signers": nested(&weak_key(6))})),
            ("an empty key beside Signers", json!({"Account": hexa(3), "SigningPubKey": "", "Signers": nested(GOOD_ED)})),
        ] {
            let o = cosigned(3, vec![signer]);
            assert_eq!(pf_in(&o, &off), "tesSUCCESS", "{why}: before");
            assert_eq!(pf_in(&o, &on), "temBAD_SIGNATURE", "{why}");
        }
        for (why, signer) in [
            ("single-signed", json!({"Account": hexa(3), "SigningPubKey": GOOD_ED, "TxnSignature": "00"})),
            ("multi-signed without the key", json!({"Account": hexa(3), "Signers": nested(GOOD_ED)})),
        ] {
            assert_eq!(pf_in(&cosigned(3, vec![signer]), &on), "tesSUCCESS", "{why}");
        }
    }

    /// The keys sit inside rippled's signer loop: after the outer-account,
    /// duplicate and order tests (temBAD_SIGNER), before the required-signer match.
    #[test]
    fn a_batch_signers_keys_are_judged_in_the_loops_order() {
        let on = with_cleanup_3_5_0(state_with_accounts(&[]));
        let weak = |n: u8| json!({"Account": hexa(n), "SigningPubKey": weak_key(0), "TxnSignature": "00"});
        let sound = |n: u8| json!({"Account": hexa(n), "SigningPubKey": GOOD_ED, "TxnSignature": "00"});
        // The outer account as signer: temBAD_SIGNER before its key is read.
        assert_eq!(pf_in(&cosigned(3, vec![weak(1), sound(3)]), &on), "temBAD_SIGNER");
        // Out of order: the second signer (2 after 3) fails its order before its key.
        assert_eq!(pf_in(&cosigned(3, vec![sound(3), weak(2)]), &on), "temBAD_SIGNER");
        // A duplicate likewise.
        assert_eq!(pf_in(&cosigned(3, vec![sound(3), weak(3)]), &on), "temBAD_SIGNER");
        // A signer nobody needs, with a weak key: the key first.
        assert_eq!(pf_in(&cosigned(3, vec![weak(4)]), &on), "temBAD_SIGNATURE");
        assert_eq!(pf_in(&cosigned(3, vec![sound(4)]), &on), "temBAD_SIGNER");
        // The first signer sound and required, the second weak and extra: the key.
        assert_eq!(pf_in(&cosigned(3, vec![sound(3), weak(4)]), &on), "temBAD_SIGNATURE");
        // A missing required signer after a sound one: the count after the loop.
        let three = {
            let mut o = outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1, 6), inner_payment(3, 2, 1, 6), inner_payment(4, 2, 1, 6)], None);
            o["BatchSigners"] = json!([{"BatchSigner": sound(3)}]);
            o
        };
        assert_eq!(pf_in(&three, &on), "temBAD_SIGNER");
    }

    /// B-N8 through the pipeline: the common preflight1 check (ledger::preflight) walks
    /// RawTransactions into each inner — an inner's Memo in a foreign wrapper fails the whole
    /// batch temMALFORMED — and refuses a RawTransactions entry under any wrapper but
    /// RawTransaction even where fixBatchV1_2 is off.
    #[test]
    fn a_foreign_array_wrapper_anywhere_in_a_batch_is_malformed_under_fix_cleanup_3_5_0() {
        let accounts = [(1, 50_000_000, 5), (2, 20_000_000, 1)];
        let mut memo = inner_payment(1, 2, 1_000_000, 6);
        memo["RawTransaction"]["Memos"] = json!([{"Signer": {"MemoData": "AB"}}]);
        let inner_memo = outer(TF_ALL_OR_NOTHING, vec![memo, inner_payment(1, 2, 1_000_000, 7)], None);
        let poisoned = outer(
            TF_ALL_OR_NOTHING,
            vec![wrapped(inner_payment(1, 2, 1_000_000, 6), "Memo"), wrapped(inner_payment(1, 2, 1_000_000, 7), "Memo")],
            None,
        );
        for o in [&inner_memo, &poisoned] {
            let (_, r, _) = apply_outer(o, &state_with_accounts(&accounts));
            assert_eq!(r, "tesSUCCESS", "before");
            let on = with_cleanup_3_5_0(state_with_accounts(&accounts));
            let (sb, r, _) = apply_outer(o, &on);
            assert_eq!(r, "temMALFORMED");
            assert_eq!(balance_seq(&sb, 1), (50_000_000, 5), "nothing applied, no fee");
        }
    }

    /// Each inner is its own transaction to rippled (apply.cpp:214-232: "each inner tx is individually capped at
    /// kOversizeMetaDataCap"): an inner whose own table is over the cap is a tecOVERSIZE claim (its sequence,
    /// its fee being 0); tfIndependent goes on, tfAllOrNothing discards the batch.
    #[test]
    fn each_inner_is_capped_on_its_own_table() {
        let state = state_with_accounts(&[(1, 50_000_000, 5), (2, 20_000_000, 1)]);
        let o = outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1_000_000, 6), inner_payment(1, 2, 2_000_000, 7)], None);
        // An inner Payment writes two entries (both roots).
        let (sb, r, inners) = crate::ledger::post_apply::with_cap(1, || run(&o, &state));
        assert_eq!(r, "tesSUCCESS");
        assert_eq!(inners, vec!["tecOVERSIZE", "tecOVERSIZE"]);
        assert_eq!(balance_seq(&sb, 1), (50_000_000 - 1000, 8), "the outer's fee, every sequence consumed");
        assert_eq!(balance_seq(&sb, 2), (20_000_000, 1), "nobody paid");
        let (_, _, inners) = crate::ledger::post_apply::with_cap(2, || run(&o, &state));
        assert_eq!(inners, vec!["tesSUCCESS", "tesSUCCESS"], "two entries are not over a cap of two");
        let all = outer(TF_ALL_OR_NOTHING, vec![inner_payment(1, 2, 1_000_000, 6), inner_payment(1, 2, 2_000_000, 7)], None);
        let (sb, _, inners) = crate::ledger::post_apply::with_cap(1, || run(&all, &state));
        assert!(inners.is_empty(), "discarded");
        assert_eq!(balance_seq(&sb, 1), (50_000_000 - 1000, 6), "the outer alone");
    }

    /// Each inner's invariant checks (XRPL_INVARIANTS=enforce) run on its own changes, inside its own
    /// operator(): a failing inner is a tecINVARIANT_FAILED claim (its sequence only), logged at its position.
    #[test]
    fn an_inner_failing_an_invariant_is_reset_on_its_own_when_enforcing() {
        use crate::ledger::invariants::{take_enforced, with_mode, Mode};
        const INITIAL_XRP: u64 = 100_000_000_000_000_000;
        let state = state_with_accounts(&[(1, 50_000_000, 5), (2, INITIAL_XRP - 10, 1), (3, 20_000_000, 1)]);
        let o = outer(TF_INDEPENDENT, vec![inner_payment(1, 2, 1_000_000, 6), inner_payment(1, 3, 2_000_000, 7)], None);
        let (sb, _, inners) = with_mode(Mode::Watch, || run(&o, &state));
        assert_eq!(inners, vec!["tesSUCCESS", "tesSUCCESS"]);
        assert_eq!(balance_seq(&sb, 2).0, INITIAL_XRP - 10 + 1_000_000, "watch: applied as it is");
        let (sb, log) = with_mode(Mode::Enforce, || {
            let (sb, _, inners) = run(&o, &state);
            assert_eq!(inners, vec!["tecINVARIANT_FAILED", "tesSUCCESS"]);
            (sb, take_enforced())
        });
        assert_eq!(balance_seq(&sb, 1), (50_000_000 - 1000 - 2_000_000, 8));
        assert_eq!(balance_seq(&sb, 2), (INITIAL_XRP - 10, 1), "the failing inner's payment is undone");
        assert_eq!(balance_seq(&sb, 3), (22_000_000, 1));
        let at: Vec<(Option<usize>, &str)> = log.iter().map(|e| (e.inner, e.outcome.as_str())).collect();
        assert_eq!(at, vec![(Some(0), "tecINVARIANT_FAILED"), (Some(1), "tesSUCCESS")]);
        assert_eq!(log[0].failures[0].check, "XRPBalanceChecks");
    }

    /// Step 2 receipt #109310618 (Batch 464BFBDF4FBB): from the second inner on, the payment empties the line
    /// 517C8E57 (deleted) and makes it again with the content the first inner left. To rippled that inner's table
    /// holds a fresh SLE (ApplyStateTable::insert over an erased item) that differs from the view's threaded copy
    /// (ApplyStateTable.cpp:152), so the inner threads the line: its PreviousTxnID is the LAST inner's. We read the
    /// same bytes before and after as "not touched", and the line kept the first inner's id in our state.
    #[test]
    fn a_line_an_inner_erased_and_made_again_unchanged_is_touched_by_it() {
        let mut state = state_with_accounts(&[(1, 1_000_000, 1)]);
        let (line, in_place) = (Hash256([0x51; 32]), Hash256([0x52; 32]));
        let threaded = json!({"LedgerEntryType": "RippleState", "Flags": 0, "PreviousTxnID": "AA", "PreviousTxnLgrSeq": 1});
        state.state_map.insert(line, serde_json::to_vec(&threaded).unwrap()).unwrap();
        state.state_map.insert(in_place, serde_json::to_vec(&threaded).unwrap()).unwrap();
        let fresh = serde_json::to_vec(&json!({"LedgerEntryType": "RippleState", "Flags": 0})).unwrap();
        let mut sb = Sandbox::new(&state);
        // An earlier inner made the line again: the sandbox holds it with no threading.
        sb.delete(line);
        sb.write(line, fresh.clone());
        // This inner does the same, and writes another object back as it found it.
        let before = sb.snapshot();
        sb.erased_begin();
        sb.delete(line);
        sb.write(line, fresh.clone());
        sb.write(in_place, serde_json::to_vec(&threaded).unwrap());
        let (touched, view) = inner_view(&sb, before, None);
        assert!(view.recreated.contains(&line));
        let keys: Vec<Hash256> = touched.iter().map(InnerTouch::key).collect();
        assert_eq!(keys, vec![line], "the line made again is this inner's; the object written back unchanged is not");
        assert!(matches!(touched[0], InnerTouch::Modified(_)));
    }


    /// Step 2 receipt #109310996 169DCBB75496 (Batch 17C8105FB582): inners [1] and [2] both pay RIPPLE back to its
    /// issuer rU9ft7FW. Each Payment writes the destination root back as it found it (rippled Payment.cpp
    /// `view().update(sleDst)`), so inner [2] writes the very bytes inner [1] left in the shared sandbox: the
    /// snapshots before and after it are the same, and only the sandbox's own log can say that it wrote the root.
    #[test]
    fn an_inner_that_writes_back_what_an_earlier_inner_left_reports_the_write() {
        let state = state_with_accounts(&[(1, 1_000_000, 1), (2, 1_000_000, 1)]);
        let (issuer, other) = (keylet::account_root_key(&acct(1)), keylet::account_root_key(&acct(2)));
        let as_found = |k: &Hash256| state.state_map.lookup(k).unwrap().to_vec();
        let mut sb = Sandbox::new(&state);
        // An earlier inner wrote both roots back unchanged.
        sb.write(issuer, as_found(&issuer));
        sb.write(other, as_found(&other));
        // This inner writes the issuer's root back again, and leaves the other alone.
        let before = sb.snapshot();
        sb.erased_begin();
        sb.write(issuer, as_found(&issuer));
        let (touched, view) = inner_view(&sb, before, None);
        assert!(touched.is_empty(), "nothing changed, so nothing is threaded");
        assert_eq!(view.written, HashSet::from([issuer]));
    }
}
