//! Invariant checks: rippled's `InvariantChecks` (include/xrpl/tx/invariants/InvariantCheck.h, 3.4.1), the 32
//! rules rippled tests after every transaction it applies. Each one looks at every ledger object the transaction
//! created, changed or deleted (`visit`, rippled's `visitEntry`), then gives its verdict once (`finalize`).
//!
//! Three modes ([`mode`], `XRPL_INVARIANTS`):
//! - `watch` (the default): [`check_transaction`] returns the checks that failed and nothing else changes. A failure
//!   means our engine left a state rippled's own code would refuse: an engine bug to drill, the same weight as a
//!   receipt.
//! - `enforce`: rippled's own behaviour (`Transactor::operator()`, `ledger::post_apply`): a failure turns the
//!   result into tecINVARIANT_FAILED and resets the transaction to a fee claim; a fee claim that fails too is
//!   tefINVARIANT_FAILED, nothing applied.
//! - `0` / `off`: no checks.
//!
//! rippled's per-transactor hooks (`Transactor::visitInvariantEntry` / `finalizeInvariants`, the "Full" scope of
//! `Transactor::checkInvariants`) return true for every type in 3.4.1 (every `finalizeInvariants` under
//! src/libxrpl/tx/transactors/ is `return true`), so these 32 are the whole set, and the reset's "ProtocolOnly"
//! re-check runs the same 32.
//!
//! The checks are grouped by the rippled source file they port, one file per group:
//! - `core_a`, `core_b`: InvariantCheck.cpp
//! - `freeze_dex`: FreezeInvariant.cpp, DirectoryInvariant.cpp, PermissionedDEXInvariant.cpp,
//!   PermissionedDomainInvariant.cpp
//! - `amm_nft`: AMMInvariant.cpp, NFTInvariant.cpp
//! - `mpt_sponsor`: MPTInvariant.cpp, SponsorshipInvariant.cpp
//! - `vault_loan`: VaultInvariant.cpp, LoanBrokerInvariant.cpp, LoanInvariant.cpp

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::OnceLock;

use serde_json::Value;
use xrpl_core::types::Hash256;

use super::sandbox::{Sandbox, SandboxEntry, AUX_KEY};
use super::state::LedgerState;
use super::transactor::TxFields;
use super::tx_meta::{NodeChange, NodeKind};

pub mod amm_nft;
pub mod core_a;
pub mod core_b;
pub mod freeze_dex;
pub mod mpt_sponsor;
pub(crate) use mpt_sponsor::ledger_entry_owner_count as entry_owner_count;
use crate::tx::alphanet::firewall;
pub mod vault_loan;
#[cfg(test)]
pub mod testkit;

/// What the checks do with a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// No checks run.
    Off,
    /// The checks run and report; results and state are as if they had passed. Today's behaviour.
    Watch,
    /// rippled's behaviour: a failure is tecINVARIANT_FAILED and a fee claim (`ledger::post_apply`).
    Enforce,
}

impl Mode {
    /// `XRPL_INVARIANTS`: `0` or `off` is [`Mode::Off`], `enforce` is [`Mode::Enforce`], anything else (unset,
    /// `1`, `watch`) is [`Mode::Watch`]. Until `enforce` existed every value but `0` meant watch.
    pub fn parse(v: Option<&str>) -> Mode {
        match v.map(str::trim) {
            Some("0") | Some("off") => Mode::Off,
            Some("enforce") => Mode::Enforce,
            _ => Mode::Watch,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Watch => "watch",
            Mode::Enforce => "enforce",
        }
    }
}

thread_local! {
    /// A test's mode for this thread ([`with_mode`]), ahead of the environment.
    static MODE_OVERRIDE: Cell<Option<Mode>> = const { Cell::new(None) };
    /// What enforcing did since [`enforced_begin`]: one entry per transaction checked (a Batch outer and each
    /// inner it applied), failures or not.
    static ENFORCED: RefCell<Vec<Enforced>> = const { RefCell::new(Vec::new()) };
    /// Watch mode's log-only sandbox checks since [`enforced_begin`] ([`sandbox_shadow_on`]): the enforce-mode check
    /// run beside the record check, one entry per transaction checked, its `outcome` always its `result`.
    static SHADOW: RefCell<Vec<Enforced>> = const { RefCell::new(Vec::new()) };
    /// A test's switch for the shadow on this thread, ahead of the environment.
    static SHADOW_OVERRIDE: Cell<Option<bool>> = const { Cell::new(None) };
}

/// Whether watch mode also runs the enforce-mode check ([`check_sandbox`], on the apply's own sandbox, inside
/// `post_apply::enforce_invariants`) log-only, beside the record check: [`Mode::Watch`] and `XRPL_INVARIANTS_SANDBOX`
/// not `0`/`off` (on by default). It never changes a result; xrpl-node's invariant_watch compares the two checks, so
/// a watch soak covers the code enforce mode would run (`check_sandbox`, `table_changes`) before enforce is switched
/// on.
pub fn sandbox_shadow_on() -> bool {
    if mode() != Mode::Watch {
        return false;
    }
    if let Some(on) = SHADOW_OVERRIDE.with(Cell::get) {
        return on;
    }
    static ENV: OnceLock<bool> = OnceLock::new();
    *ENV.get_or_init(|| !matches!(std::env::var("XRPL_INVARIANTS_SANDBOX").ok().as_deref().map(str::trim), Some("0") | Some("off")))
}

/// Run `f` with this thread's sandbox shadow switched `on` (tests).
pub fn with_sandbox_shadow<R>(on: bool, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SHADOW_OVERRIDE.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(SHADOW_OVERRIDE.with(|c| c.replace(Some(on))));
    f()
}

/// The shadow checks since [`enforced_begin`], taken.
pub fn take_shadow() -> Vec<Enforced> {
    SHADOW.with(|e| std::mem::take(&mut *e.borrow_mut()))
}

/// Add one shadow entry (the post-apply step in watch mode; a Batch outer puts its entries back in rippled's order).
pub fn note_shadow(e: Enforced) {
    SHADOW.with(|l| l.borrow_mut().push(e));
}

/// The process's mode, from `XRPL_INVARIANTS` (read once), unless a test set one for this thread.
pub fn mode() -> Mode {
    if let Some(m) = MODE_OVERRIDE.with(Cell::get) {
        return m;
    }
    static ENV: OnceLock<Mode> = OnceLock::new();
    *ENV.get_or_init(|| Mode::parse(std::env::var("XRPL_INVARIANTS").ok().as_deref()))
}

/// Run `f` with this thread's mode set to `m` (tests: the environment is process-wide and read once).
pub fn with_mode<R>(m: Mode, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<Mode>);
    impl Drop for Restore {
        fn drop(&mut self) {
            MODE_OVERRIDE.with(|c| c.set(self.0));
        }
    }
    let _restore = Restore(MODE_OVERRIDE.with(|c| c.replace(Some(m))));
    f()
}

/// One transaction the enforcing step checked ([`Mode::Enforce`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enforced {
    /// The Batch inner's position in RawTransactions; None for the transaction itself.
    pub inner: Option<usize>,
    /// The result the transaction came to before the checks.
    pub result: String,
    /// What failed on it (empty: it passed and kept its result).
    pub failures: Vec<Failure>,
    /// The result after enforcing: `result`, tecINVARIANT_FAILED, tefINVARIANT_FAILED, or the reset's own failure.
    pub outcome: String,
    /// What failed on the fee claim it was reset to (rippled's ProtocolOnly re-check).
    pub claim_failures: Vec<Failure>,
}

/// Start a new log of enforced checks, and of watch mode's shadow checks (the start of one top-level application).
pub fn enforced_begin() {
    ENFORCED.with(|e| e.borrow_mut().clear());
    SHADOW.with(|e| e.borrow_mut().clear());
}

/// The enforced checks since [`enforced_begin`], taken.
pub fn take_enforced() -> Vec<Enforced> {
    ENFORCED.with(|e| std::mem::take(&mut *e.borrow_mut()))
}

/// Add one entry to the log (the post-apply step; a Batch outer puts its entries back in rippled's order).
pub fn note_enforced(e: Enforced) {
    ENFORCED.with(|l| l.borrow_mut().push(e));
}

/// One object the transaction touched, as rippled's `visitEntry(isDelete, before, after)` sees it.
#[derive(Debug, Clone, Copy)]
pub struct Change<'a> {
    pub key: &'a Hash256,
    /// The transaction deleted the object.
    pub is_delete: bool,
    /// The object before the transaction; None when the transaction created it.
    pub before: Option<&'a Value>,
    /// The object after it. For a deleted object, its content at the deletion (rippled passes that SLE too).
    pub after: Option<&'a Value>,
}

/// The ledger after the transaction, for the reads a `finalize` makes (rippled's `ReadView const& view`).
pub struct View<'a> {
    base: &'a LedgerState,
    /// Every object changed so far in this ledger's transaction (and, for a Batch inner, the outer and the inners
    /// before it): Some(content) or None for deleted.
    overlay: &'a HashMap<Hash256, Option<Value>>,
}

impl<'a> View<'a> {
    pub fn new(base: &'a LedgerState, overlay: &'a HashMap<Hash256, Option<Value>>) -> Self {
        Self { base, overlay }
    }

    /// The object at `key` after the transaction.
    pub fn read(&self, key: &Hash256) -> Option<Value> {
        match self.overlay.get(key) {
            Some(v) => v.clone(),
            None => self.read_before(key),
        }
    }

    /// The object at `key` as the transaction found it.
    pub fn read_before(&self, key: &Hash256) -> Option<Value> {
        self.base.read_json(key).and_then(|b| serde_json::from_slice(&b).ok())
    }

    /// Whether the amendment named `name` (rippled's name, e.g. "fixAMMv1_1", "MPTokensV1") is enabled for this
    /// ledger. Its ID is sha512Half of the name, as rippled's `registerFeature` makes it.
    pub fn enabled(&self, name: &str) -> bool {
        super::amendments::enabled(&Sandbox::new(self.base), &feature_id(name))
    }

    /// The state after the transaction, for what asks a [`Sandbox`].
    pub(crate) fn sandbox(&self) -> Sandbox<'a> {
        let mut sb = Sandbox::new(self.base);
        for (k, v) in self.overlay {
            match v {
                Some(v) => sb.write(*k, serde_json::to_vec(v).unwrap_or_default()),
                None => sb.delete(*k),
            }
        }
        sb
    }

    /// The state the transaction applied on.
    pub fn base(&self) -> &LedgerState {
        self.base
    }
}

/// An amendment's 256-bit ID from its name, upper-case hex.
pub fn feature_id(name: &str) -> String {
    hex::encode_upper(crate::shamap::hash::sha512_half(name.as_bytes()).0)
}

/// What a `finalize` gets: rippled's `(STTx const& tx, TER result, XRPAmount fee, ReadView const& view)`.
pub struct Ctx<'a> {
    pub tx: &'a TxFields,
    /// The result code, e.g. "tesSUCCESS", "tecPATH_DRY".
    pub result: &'a str,
    /// The fee the transaction burned, in drops (0 for a Batch inner).
    pub fee_drops: u64,
    /// The sequence of the ledger being built.
    pub ledger_seq: u32,
    /// The parent ledger's close time (seconds since the XRPL epoch), when the caller knows it.
    pub parent_close_time: Option<u32>,
    pub view: &'a View<'a>,
}

impl Ctx<'_> {
    /// rippled's `isTesSuccess(result)`.
    pub fn is_tes(&self) -> bool {
        self.result == "tesSUCCESS"
    }

    /// rippled's `isTecClaim(result)`.
    pub fn is_tec(&self) -> bool {
        self.result.starts_with("tec")
    }
}

/// One of rippled's invariant checks.
pub trait Invariant: Default {
    /// rippled's class name, e.g. "XRPNotCreated". The TUI and the receipts name a check by it.
    const NAME: &'static str;
    /// What it guards, in plain English, at most 60 characters (one TUI row).
    const ABOUT: &'static str;
    /// False while the check is a placeholder that passes everything.
    const PORTED: bool = true;

    /// rippled's `visitEntry`: called once per object the transaction touched.
    fn visit(&mut self, change: &Change<'_>);

    /// rippled's `finalize`: Ok when the invariant holds, Err(why) when it doesn't.
    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String>;
}

/// A check that did not pass.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub check: &'static str,
    pub why: String,
    /// The check panicked instead of answering: a bug in the check, not necessarily in the engine.
    pub crashed: bool,
}

/// One check, for the TUI's list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub name: &'static str,
    pub about: &'static str,
    pub ported: bool,
}

pub(crate) fn run_one<I: Invariant>(changes: &[Change<'_>], cx: &Ctx<'_>, out: &mut Vec<Failure>) {
    let verdict = catch_unwind(AssertUnwindSafe(|| {
        let mut check = I::default();
        for c in changes {
            check.visit(c);
        }
        check.finalize(cx)
    }));
    match verdict {
        Ok(Ok(())) => {}
        Ok(Err(why)) => out.push(Failure { check: I::NAME, why, crashed: false }),
        Err(p) => {
            let why = p
                .downcast_ref::<&str>()
                .map(|s| s.to_string())
                .or_else(|| p.downcast_ref::<String>().cloned())
                .unwrap_or_else(|| "panic".to_string());
            out.push(Failure { check: I::NAME, why, crashed: true });
        }
    }
}

macro_rules! all_checks {
    ($($m:ident :: $t:ident),* $(,)?) => {
        /// Every check, in rippled's `InvariantChecks` order.
        pub const CATALOGUE: &[Entry] = &[
            $(Entry { name: <$m::$t as Invariant>::NAME, about: <$m::$t as Invariant>::ABOUT, ported: <$m::$t as Invariant>::PORTED }),*
        ];

        /// Run every check over one transaction's changes.
        pub fn run_all(changes: &[Change<'_>], cx: &Ctx<'_>) -> Vec<Failure> {
            let mut out = Vec::new();
            $(run_one::<$m::$t>(changes, cx, &mut out);)*
            // AlphaNet's own, which no other network's server runs.
            if cx.view.enabled("Firewall") {
                run_one::<firewall::ValidFirewall>(changes, cx, &mut out);
                run_one::<firewall::ValidFirewallOutflow>(changes, cx, &mut out);
            }
            #[cfg(feature = "code")]
            crate::tx::alphanet::checks::run(changes, cx, &mut out);
            out
        }
    };
}

all_checks!(
    core_a::TransactionFeeCheck,
    core_a::AccountRootsNotDeleted,
    core_a::AccountRootsDeletedClean,
    core_a::LedgerEntryTypesMatch,
    core_a::XRPBalanceChecks,
    core_a::XRPNotCreated,
    core_b::NoXRPTrustLines,
    core_b::NoDeepFreezeTrustLinesWithoutFreeze,
    freeze_dex::TransfersNotFrozen,
    core_a::NoBadOffers,
    core_a::NoZeroEscrow,
    core_b::ValidNewAccountRoot,
    amm_nft::ValidNFTokenPage,
    amm_nft::NFTokenCountTracking,
    core_b::ValidClawback,
    mpt_sponsor::ValidMPTIssuance,
    freeze_dex::ValidPermissionedDomain,
    freeze_dex::ValidPermissionedDEX,
    freeze_dex::ValidBookDirectory,
    amm_nft::ValidAMM,
    core_b::NoModifiedUnmodifiableFields,
    core_b::ValidPseudoAccounts,
    vault_loan::ValidLoanBroker,
    vault_loan::ValidLoan,
    vault_loan::ValidVault,
    mpt_sponsor::ValidConfidentialMPToken,
    mpt_sponsor::ValidMPTBalanceChanges,
    core_b::ValidAmounts,
    mpt_sponsor::ValidMPTTransfer,
    core_b::ObjectHasPseudoAccount,
    mpt_sponsor::SponsorshipOwnerCountsMatch,
    mpt_sponsor::SponsorshipAccountCountMatchesField,
);

/// The objects one transaction changed, as the runner visits them: the ones the transactor wrote (an owner root
/// that only threading touched is not one rippled's table visits before its invariants run).
pub fn changes_of(nodes: &[NodeChange]) -> Vec<Change<'_>> {
    nodes
        .iter()
        .filter(|n| n.written)
        // Created and deleted inside the transaction: rippled's table erases the entry outright, so no check visits it.
        .filter(|n| !(n.kind == NodeKind::Deleted && n.before.is_none()))
        .map(|n| Change {
            key: &n.key,
            is_delete: n.kind == NodeKind::Deleted,
            before: n.before.as_ref(),
            after: Some(&n.after),
        })
        .collect()
}

/// Fold one transaction's changes into the running overlay (what the next transaction, or the next Batch inner,
/// sees as the ledger).
pub fn fold_into(overlay: &mut HashMap<Hash256, Option<Value>>, nodes: &[NodeChange]) {
    for n in nodes {
        let v = if n.kind == NodeKind::Deleted { None } else { Some(n.after.clone()) };
        overlay.insert(n.key, v);
    }
}

/// Check one transaction: its changes (`nodes`, from the metadata builder) and the keys it wrote back unchanged
/// (`unchanged`, which the metadata leaves out but rippled's checks still visit), the state it applied on (`base`) and
/// what earlier parts of the same application already changed (`overlay`, empty for a plain transaction; for a
/// Batch inner, the outer's and the earlier inners' changes). The view a `finalize` reads is `base` + `overlay` +
/// this transaction's own changes.
#[allow(clippy::too_many_arguments)]
pub fn check_transaction(
    base: &LedgerState,
    overlay: &HashMap<Hash256, Option<Value>>,
    nodes: &[NodeChange],
    unchanged: &[Hash256],
    tx: &TxFields,
    result: &str,
    fee_drops: u64,
    ledger_seq: u32,
    parent_close_time: Option<u32>,
) -> Vec<Failure> {
    let mut after = overlay.clone();
    fold_into(&mut after, nodes);
    let view = View::new(base, &after);
    let cx = Ctx { tx, result, fee_drops, ledger_seq, parent_close_time, view: &view };
    // Objects written back unchanged: rippled's table holds them as modified, so every check visits them, with
    // before and after the same (VaultSet that only sets DomainID, VaultClawback burning shares of an empty vault).
    let listed: std::collections::HashSet<&Hash256> = nodes.iter().map(|n| &n.key).collect();
    let same: Vec<(Hash256, Value)> = unchanged
        .iter()
        .filter(|k| !listed.contains(k))
        .filter_map(|k| view.read(k).map(|v| (*k, v)))
        .collect();
    let mut changes = changes_of(nodes);
    changes.extend(same.iter().map(|(k, v)| Change { key: k, is_delete: false, before: Some(v), after: Some(v) }));
    // rippled's table visits in key order.
    changes.sort_by_key(|c| c.key.0);
    run_all(&changes, &cx)
}

/// Check one transaction straight from the sandbox it was applied in, as rippled's runner sees it: before the
/// metadata is built, so unthreaded, over the keys its apply table holds as inserted, modified (written back
/// unchanged included) or erased ([`table_changes`]). `entry` is what the sandbox held when the transaction
/// started: empty for a lone transaction; for a Batch inner, the outer's and the earlier inners' changes (rippled's
/// inner runs on its own view over the batch view). `fee_drops` is what the transaction burned. The ledger being
/// built is the base's next.
pub fn check_sandbox(sb: &Sandbox, entry: &HashMap<Hash256, SandboxEntry>, tx: &TxFields, result: &str, fee_drops: u64) -> Vec<Failure> {
    let base = sb.base();
    let (nodes, unchanged) = table_changes(sb, entry);
    let overlay: HashMap<Hash256, Option<Value>> = entry
        .iter()
        .filter(|(k, _)| **k != AUX_KEY)
        .map(|(k, e)| {
            let v = match e {
                SandboxEntry::Created(b) | SandboxEntry::Modified(b) => serde_json::from_slice(b).ok(),
                SandboxEntry::Deleted => None,
            };
            (*k, v)
        })
        .collect();
    check_transaction(
        base,
        &overlay,
        &nodes,
        &unchanged,
        tx,
        result,
        fee_drops,
        base.header.sequence.saturating_add(1),
        Some(base.header.close_time),
    )
}

/// The keys written since `entry`: rippled's `ApplyStateTable` items whose action is insert, modify or erase
/// (ApplyStateTable.cpp `visit`), as unthreaded changes, and the ones among them written back unchanged (a
/// modify the metadata leaves out). A key created and erased again since `entry` is not there (`erase` of an
/// inserted item drops it, ApplyStateTable.cpp:410-412). Known gap, shared with the Batch inner records: a key an
/// earlier inner already wrote, written back with the same bytes, leaves no trace in the snapshots.
pub fn table_changes(sb: &Sandbox, entry: &HashMap<Hash256, SandboxEntry>) -> (Vec<NodeChange>, Vec<Hash256>) {
    let base = sb.base();
    let now = sb.modifications();
    let bytes = |m: &HashMap<Hash256, SandboxEntry>, k: &Hash256| -> Option<Vec<u8>> {
        match m.get(k) {
            Some(SandboxEntry::Created(b)) | Some(SandboxEntry::Modified(b)) => Some(b.clone()),
            Some(SandboxEntry::Deleted) => None,
            None => base.read_json(k),
        }
    };
    let parse = |b: &[u8]| serde_json::from_slice::<Value>(b).ok();
    let mut keys: Vec<Hash256> = written_keys(entry, now);
    keys.sort_unstable_by_key(|h| h.0);
    let mut nodes = Vec::with_capacity(keys.len());
    let mut unchanged = Vec::new();
    for k in keys {
        let before = bytes(entry, &k);
        let after = match now.get(&k) {
            Some(SandboxEntry::Created(b)) | Some(SandboxEntry::Modified(b)) => Some(b.clone()),
            Some(SandboxEntry::Deleted) | None => None,
        };
        let (kind, after) = match (&before, after) {
            (None, None) => continue,
            (None, Some(a)) => (NodeKind::Created, a),
            (Some(b), None) => (NodeKind::Deleted, sb.deleted_content(&k).map_or_else(|| b.clone(), <[u8]>::to_vec)),
            (Some(b), Some(a)) => {
                if super::threading::semantically_equal(b, &a) {
                    unchanged.push(k);
                    continue;
                }
                (NodeKind::Modified, a)
            }
        };
        let Some(after) = parse(&after) else { continue };
        let before = before.as_deref().and_then(parse);
        nodes.push(NodeChange { key: k, kind, before, after, written: true, thread_from: None });
    }
    (nodes, unchanged)
}

/// rippled's `ApplyStateTable::size()` (ApplyStateTable.cpp:61-77, 3.4.1): the items whose action is erase, insert
/// or modify, not the ones only read (`peek` caches, `read` adds nothing). Ours: the keys whose sandbox entry
/// changed since `entry` (a write of any bytes over a key `entry` does not hold counts, as `update` of a peeked
/// item makes it a modify). `AUX_KEY` is the sandbox's own bookkeeping, never a ledger object.
pub fn table_size(entry: &HashMap<Hash256, SandboxEntry>, now: &HashMap<Hash256, SandboxEntry>) -> usize {
    if entry.is_empty() {
        return now.len() - usize::from(now.contains_key(&AUX_KEY));
    }
    written_keys(entry, now).len()
}

/// The keys whose sandbox entry differs between `entry` and `now` (`AUX_KEY` aside), in key order: what a
/// transaction that moved the sandbox from one to the other wrote ([`table_size`]).
pub fn written_keys(entry: &HashMap<Hash256, SandboxEntry>, now: &HashMap<Hash256, SandboxEntry>) -> Vec<Hash256> {
    let same = |a: Option<&SandboxEntry>, b: Option<&SandboxEntry>| match (a, b) {
        (None, None) | (Some(SandboxEntry::Deleted), Some(SandboxEntry::Deleted)) => true,
        (Some(SandboxEntry::Created(x)), Some(SandboxEntry::Created(y)))
        | (Some(SandboxEntry::Modified(x)), Some(SandboxEntry::Modified(y))) => x == y,
        _ => false,
    };
    let mut keys: Vec<Hash256> = now
        .keys()
        .chain(entry.keys().filter(|k| !now.contains_key(k)))
        .filter(|k| **k != AUX_KEY && !same(entry.get(k), now.get(k)))
        .copied()
        .collect();
    keys.sort_unstable_by_key(|h| h.0);
    keys
}

/// Small readers of engine JSON the checks share. An object's fields are named as rippled names them; amounts of
/// XRP are drop strings, issued amounts are {currency, issuer, value}, account fields are 40-char hex.
pub mod util {
    use serde_json::Value;

    /// The object's `LedgerEntryType`.
    pub fn entry_type(v: &Value) -> Option<&str> {
        v.get("LedgerEntryType")?.as_str()
    }

    /// An XRP amount field (a drops string or number) in drops; None when absent or not XRP.
    pub fn drops(v: &Value, field: &str) -> Option<i128> {
        match v.get(field)? {
            Value::String(s) => s.parse().ok(),
            Value::Number(n) => n.as_i64().map(i128::from),
            _ => None,
        }
    }

    /// A UInt32 field.
    pub fn u32_of(v: &Value, field: &str) -> Option<u32> {
        v.get(field)?.as_u64().and_then(|n| u32::try_from(n).ok())
    }

    /// The `Flags` field (0 when absent).
    pub fn flags(v: &Value) -> u32 {
        u32_of(v, "Flags").unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalogue_has_rippleds_32_checks_once_each() {
        assert_eq!(CATALOGUE.len(), 32);
        let mut names: Vec<&str> = CATALOGUE.iter().map(|e| e.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 32, "a check is listed twice");
        for e in CATALOGUE {
            assert!(!e.about.is_empty() && e.about.chars().count() <= 60, "{}: about must be 1-60 chars", e.name);
        }
    }

    #[test]
    fn feature_ids_are_sha512_half_of_the_name() {
        // fixCleanup3_2_0's ID, as amendments.rs carries it.
        assert_eq!(feature_id("fixCleanup3_2_0"), super::super::amendments::FIX_CLEANUP_3_2_0);
    }

    #[derive(Default)]
    struct Boom;
    impl Invariant for Boom {
        const NAME: &'static str = "Boom";
        const ABOUT: &'static str = "test";
        fn visit(&mut self, _: &Change<'_>) {}
        fn finalize(&mut self, _: &Ctx<'_>) -> Result<(), String> {
            panic!("kaboom")
        }
    }

    #[test]
    fn a_panicking_check_is_reported_not_propagated() {
        let base = testkit::state_with(&[]);
        let overlay = HashMap::new();
        let view = View::new(&base, &overlay);
        let tx = TxFields::from_json(&serde_json::json!({
            "TransactionType": "AccountSet", "Account": "00".repeat(20), "Fee": "10", "Sequence": 1
        }))
        .expect("tx");
        let cx = Ctx { tx: &tx, result: "tesSUCCESS", fee_drops: 10, ledger_seq: 1, parent_close_time: None, view: &view };
        let mut out = Vec::new();
        run_one::<Boom>(&[], &cx, &mut out);
        assert_eq!(out.len(), 1);
        assert!(out[0].crashed);
        assert_eq!(out[0].why, "kaboom");
    }
}
