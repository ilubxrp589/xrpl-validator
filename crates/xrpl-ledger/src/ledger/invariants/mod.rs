//! Invariant checks: rippled's `InvariantChecks` (include/xrpl/tx/invariants/InvariantCheck.h, 3.4.1), the 32
//! rules rippled tests after every transaction it applies. Each one looks at every ledger object the transaction
//! created, changed or deleted (`visit`, rippled's `visitEntry`), then gives its verdict once (`finalize`).
//!
//! Here they WATCH: [`check_transaction`] returns the checks that failed and nothing else changes. rippled turns a
//! failure into tecINVARIANT_FAILED (a retry that keeps only the fee); that step comes later, after a long clean run.
//! A failure here means our engine left a state rippled's own code would refuse: an engine bug to drill, the same
//! weight as a receipt.
//!
//! rippled's per-transactor hooks (`Transactor::visitInvariantEntry` / `finalizeInvariants`) are empty for every
//! type but XChainBridge, which mainnet hasn't enabled, so these 32 are the whole set.
//!
//! The checks are grouped by the rippled source file they port, one file per group:
//! - `core_a`, `core_b`: InvariantCheck.cpp
//! - `freeze_dex`: FreezeInvariant.cpp, DirectoryInvariant.cpp, PermissionedDEXInvariant.cpp,
//!   PermissionedDomainInvariant.cpp
//! - `amm_nft`: AMMInvariant.cpp, NFTInvariant.cpp
//! - `mpt_sponsor`: MPTInvariant.cpp, SponsorshipInvariant.cpp
//! - `vault_loan`: VaultInvariant.cpp, LoanBrokerInvariant.cpp, LoanInvariant.cpp

use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};

use serde_json::Value;
use xrpl_core::types::Hash256;

use super::sandbox::Sandbox;
use super::state::LedgerState;
use super::transactor::TxFields;
use super::tx_meta::{NodeChange, NodeKind};

pub mod amm_nft;
pub mod core_a;
pub mod core_b;
pub mod freeze_dex;
pub mod mpt_sponsor;
pub mod vault_loan;
#[cfg(test)]
pub mod testkit;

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

fn run_one<I: Invariant>(changes: &[Change<'_>], cx: &Ctx<'_>, out: &mut Vec<Failure>) {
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
