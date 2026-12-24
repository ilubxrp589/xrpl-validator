//! Invariant checks ported from rippled 3.4.1 `src/libxrpl/tx/invariants/MPTInvariant.cpp` (with
//! `include/xrpl/tx/invariants/MPTInvariant.h`) and `SponsorshipInvariant.cpp` (with `SponsorshipInvariant.h`).
//!
//! Engine JSON these read (confirmed against `tx/mpt.rs` and the rippled vectors under `xrpl-node/tests/vectors`):
//! - the MPT amount family (`MPTAmount`, `OutstandingAmount`, `MaximumAmount`, `LockedAmount`,
//!   `ConfidentialOutstandingAmount`) is decimal strings (rippled's `kSmdBaseTen` UInt64s), absent at zero
//!   except `OutstandingAmount` — read with `tx::mpt::dec_field`, absent = 0;
//! - `MPTokenIssuanceID` is 48 hex characters; an issuance's own ID is `Sequence` (be32) ‖ `Issuer`;
//! - accounts are 40-char hex (r-addresses also accepted, via `tx::offer::decode20`);
//! - UInt32 fields (`Flags`, `OwnerCount`, `SponsoredOwnerCount`, …) are numbers, absent at their default;
//! - VL fields (the encrypted balances) are hex strings, compared case-insensitively.
//!
//! rippled's freeze and authorization helpers (`isFrozen`, `requireAuth`) are reused from `tx::mpt`, which works
//! on a `Sandbox`. The framework's `View` (base + overlay) is not one, so [`PostView`] builds a sandbox over the
//! base and copies in, through `View::read`, every object this transaction wrote and every object those helpers
//! can consult (issuance, MPTokens, roots, the vault chain, domain credentials). See the report note on this.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::Value;
use xrpl_core::types::Hash256;

#[allow(unused_imports)]
use super::util::*;
use super::{Change, Ctx, Invariant, View};
use crate::ledger::keylet;
use crate::ledger::sandbox::Sandbox;
use crate::ledger::transactor::{TxFields, TxResult};
use crate::tx::mpt::{self as mptx, AuthType, HeldAsset};

type MptId = [u8; 24];
type AccountId = [u8; 20];

/// `kMaxMpTokenAmount` (Protocol.h:296).
const MAX_MPT: u64 = 0x7FFF_FFFF_FFFF_FFFF;

// LedgerFormats.h:184-195.
const LSF_MPT_LOCKED: u32 = 0x0000_0001;
const LSF_MPT_AUTHORIZED: u32 = 0x0000_0002;
const LSF_MPT_REQUIRE_AUTH: u32 = 0x0000_0004;
const LSF_MPT_CAN_TRADE: u32 = 0x0000_0010;
const LSF_MPT_CAN_TRANSFER: u32 = 0x0000_0020;
const LSF_MPT_CAN_HOLD_CONFIDENTIAL_BALANCE: u32 = 0x0000_0080;
/// `lsfOneOwnerCount` on a SignerList (LedgerFormats.h:174).
const LSF_ONE_OWNER_COUNT: u32 = 0x0001_0000;
/// `tfLoanDefault` (TxFlags.h:224).
const TF_LOAN_DEFAULT: u32 = 0x0001_0000;

// ---------------------------------------------------------------------------------------------------------------
// Small readers
// ---------------------------------------------------------------------------------------------------------------

fn is(v: &Value, t: &str) -> bool {
    entry_type(v) == Some(t)
}

/// An MPT-amount-family UInt64 (decimal string), 0 when absent.
fn dec(v: &Value, field: &str) -> u64 {
    mptx::dec_field(v, field)
}

/// The same, None when absent (`sle[~sfX]`).
fn dec_opt(v: &Value, field: &str) -> Option<u64> {
    v.get(field).map(|_| dec(v, field))
}

fn account(v: &Value, field: &str) -> Option<AccountId> {
    crate::tx::offer::decode20(v.get(field)?.as_str()?)
}

fn mpt_id_field(v: &Value, field: &str) -> Option<MptId> {
    hex::decode(v.get(field)?.as_str()?).ok()?.as_slice().try_into().ok()
}

/// `makeMptID(sle[sfSequence], sle[sfIssuer])` for an MPTokenIssuance.
fn issuance_id(v: &Value) -> Option<MptId> {
    let seq = u32_of(v, "Sequence")?;
    let issuer = account(v, "Issuer")?;
    let mut id = [0u8; 24];
    id[..4].copy_from_slice(&seq.to_be_bytes());
    id[4..].copy_from_slice(&issuer);
    Some(id)
}

/// The issuance ID an MPToken or MPTokenIssuance belongs to (ValidMPTBalanceChanges' `makeKey`).
fn mpt_key_of(v: &Value) -> Option<MptId> {
    if is(v, "MPTokenIssuance") {
        issuance_id(v)
    } else {
        mpt_id_field(v, "MPTokenIssuanceID")
    }
}

fn issuer_of(id: &MptId) -> AccountId {
    id[4..].try_into().expect("24-byte id")
}

/// A VL field's value, for equality (hex strings; case does not matter).
fn blob(v: &Value, field: &str) -> Option<String> {
    v.get(field).map(|b| b.as_str().map(str::to_ascii_uppercase).unwrap_or_else(|| b.to_string()))
}

fn h(id: &[u8]) -> String {
    hex::encode_upper(id)
}

/// rippled's `isPseudoAccount(sle)` (AccountRootHelpers.cpp:549-557): an AccountRoot with any
/// `kSmdPseudoAccount` field — sfAMMID, sfVaultID, sfLoanBrokerID (sfields.macro:185-209).
fn is_pseudo_root(v: &Value) -> bool {
    is(v, "AccountRoot") && crate::tx::misc::is_pseudo_root(v)
}

/// What a failed check returns when it is only advisory (rippled logs fatal and returns true): Ok.
fn verdict(enforce: bool, why: String) -> Result<(), String> {
    if enforce {
        Err(why)
    } else {
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Transaction privileges (transactions.macro, TxSettings.h:19-38)
// ---------------------------------------------------------------------------------------------------------------

mod privilege {
    pub const OVERRIDE_FREEZE: u16 = 0x0010;
    pub const CREATE_MPT_ISSUANCE: u16 = 0x0040;
    pub const DESTROY_MPT_ISSUANCE: u16 = 0x0080;
    pub const MUST_AUTHORIZE_MPT: u16 = 0x0100;
    pub const MAY_AUTHORIZE_MPT: u16 = 0x0200;
    pub const MAY_DELETE_MPT: u16 = 0x0400;
    pub const MAY_CREATE_MPT: u16 = 0x2000;
}

/// The MPT and freeze privilege bits of rippled 3.4.1's transactions.macro (the other bits do not matter here).
fn privileges(tx_type: &str) -> u16 {
    use privilege::*;
    match tx_type {
        "Payment" | "OfferCreate" | "CheckCash" | "AMMCreate" => MAY_CREATE_MPT,
        "AMMClawback" => MAY_AUTHORIZE_MPT | OVERRIDE_FREEZE,
        "AMMWithdraw" => MAY_AUTHORIZE_MPT,
        "AMMDelete" => MAY_DELETE_MPT,
        "MPTokenIssuanceCreate" | "VaultCreate" => CREATE_MPT_ISSUANCE,
        "MPTokenIssuanceDestroy" | "VaultDelete" => DESTROY_MPT_ISSUANCE,
        "MPTokenAuthorize" => MUST_AUTHORIZE_MPT,
        "VaultDeposit" | "LoanBrokerSet" | "LoanBrokerDelete" | "LoanBrokerCoverWithdraw" | "LoanSet" | "LoanPay" => {
            MAY_AUTHORIZE_MPT
        }
        "VaultWithdraw" => MAY_AUTHORIZE_MPT | MAY_DELETE_MPT,
        "VaultClawback" => MAY_DELETE_MPT,
        // AlphaNet's (`transactions.macro` of its build).
        "AMMCollectFees" | "RepoClose" | "RepoDefault" | "SubscriptionClaim" => MAY_CREATE_MPT,
        "AMMBinCreate" => CREATE_MPT_ISSUANCE,
        "AMMBinDestroy" => DESTROY_MPT_ISSUANCE,
        "PerpExchangeSet" | "PerpExchangeDelete" | "MarginWithdraw" | "VaultManagerSet" | "VaultTrade" | "VaultManagerCover" | "VaultManagerClaim"
        | "VaultManagerDelete" => MAY_AUTHORIZE_MPT,
        _ => 0,
    }
}

/// rippled `hasPrivilege(tx, priv)` (InvariantCheck.cpp:56): any of the bits.
fn has_privilege(tx: &TxFields, p: u16) -> bool {
    // A deposit into one of AlphaNet's pools of bins is paid in a token of the bin.
    let bins = tx.tx_type == "AMMDeposit" && tx.fields.get("CurveType").is_some() && p & privilege::MAY_AUTHORIZE_MPT != 0;
    bins || privileges(&tx.tx_type) & p != 0
}

/// `kConfidentialMptTxTypes` (MPTInvariant.cpp:37-43; rippled 3.5.0 :37-45). 3.5.0 adds
/// ConfidentialMPTMirrorUpdate and ConfidentialMPTHolderKeyUpdate, types that exist only under
/// ConfidentialMPTKeyRotation (`Supported::No`; without it they never pass preflight, so never reach a check): gated
/// on it here, which decides the same. Shared by ValidMPTBalanceChanges and ValidConfidentialMPToken, as in rippled.
fn is_confidential_tx(tx_type: &str, view: &View<'_>) -> bool {
    match tx_type {
        "ConfidentialMPTSend"
        | "ConfidentialMPTConvert"
        | "ConfidentialMPTConvertBack"
        | "ConfidentialMPTMergeInbox"
        | "ConfidentialMPTClawback"
        // AlphaNet's.
        | "ConfidentialMPTMigrate" => true,
        "ConfidentialMPTMirrorUpdate" | "ConfidentialMPTHolderKeyUpdate" => view.enabled("ConfidentialMPTKeyRotation"),
        _ => false,
    }
}

// ---------------------------------------------------------------------------------------------------------------
// ValidMPTIssuance
// ---------------------------------------------------------------------------------------------------------------

/// rippled `ValidMPTIssuance` (MPTInvariant.cpp:68-427, MPTInvariant.h:23-81): MPT issuances and MPTokens are only
/// created or deleted by the transactions whose privileges allow it, in the allowed numbers; under
/// fixCleanup3_2_0 a share issuance's sfReferenceHolding is set only by VaultCreate and never changes, and a vault
/// pseudo-account's holding is deleted only by VaultDelete.
///
/// rippled reads fixCleanup3_2_0 in `visitEntry` too, to skip the bookkeeping; here `visit` always records it and
/// `finalize` applies the gate, which decides the same.
///
/// rippled 3.5.0 adds under fixCleanup3_5_0 (R14): no issuance flag but lsfMPTLocked may be cleared and no MPToken
/// may be deleted holding an MPTAmount, whatever the result (MPTInvariant.cpp:209-231); with LendingProtocol a
/// LoanBrokerDelete may create one MPToken and delete one (:353-358).
#[derive(Default)]
pub struct ValidMPTIssuance {
    issuances_created: u32,
    issuances_deleted: u32,
    mptokens_created: u32,
    mptokens_created_for: Vec<(AccountId, MptId)>,
    mptokens_deleted: u32,
    /// An MPToken was created for the issuance's own issuer.
    created_by_issuer: Option<Hash256>,
    reference_holding_set_on_create: Option<Hash256>,
    reference_holding_mutated: Option<Hash256>,
    /// Deleted MPTokens and RippleStates (key, content at deletion).
    deleted_holdings: Vec<(Hash256, Value)>,
    /// AlphaNet's issuances with a schema (`MPTStructuredData`) that are new, or whose schema or data changed.
    described: Vec<Value>,
    /// rippled 3.5.0 `issuanceFlagsCleared_` (MPTInvariant.cpp:94-96): the flags other than lsfMPTLocked some
    /// modified issuance lost. Collected whatever the rules; read under fixCleanup3_5_0.
    issuance_flags_cleared: u32,
}

impl Invariant for ValidMPTIssuance {
    const NAME: &'static str = "ValidMPTIssuance";
    const ABOUT: &'static str = "MPT issuances and holdings appear and go only as allowed";

    fn visit(&mut self, c: &Change<'_>) {
        let Some(after) = c.after else { return };
        if is(after, "MPTokenIssuance") {
            if c.is_delete {
                self.issuances_deleted += 1;
            } else if let Some(before) = c.before {
                // rippled 3.5.0 MPTInvariant.cpp:92-98: lsfMPTLocked is the only issuance flag with a legal clear
                // path (tfMPTUnlock); the rest are fixed at creation or set-once.
                self.issuance_flags_cleared |= flags(before) & !flags(after) & !LSF_MPT_LOCKED;
                let b = mptx::key_field(before, "ReferenceHolding");
                let a = mptx::key_field(after, "ReferenceHolding");
                let bp = before.get("ReferenceHolding").is_some();
                let ap = after.get("ReferenceHolding").is_some();
                if bp != ap || (ap && b != a) {
                    self.reference_holding_mutated = Some(*c.key);
                }
                let says = |f: &str| after.get("MPTokenSchema").is_some() && before.get(f) != after.get(f);
                if says("MPTokenSchema") || says("MPTokenMetadata") {
                    self.described.push(after.clone());
                }
            } else {
                self.issuances_created += 1;
                if after.get("MPTokenSchema").is_some() {
                    self.described.push(after.clone());
                }
                if after.get("ReferenceHolding").is_some() {
                    self.reference_holding_set_on_create = Some(*c.key);
                }
            }
        }
        if is(after, "MPToken") {
            if c.is_delete {
                self.mptokens_deleted += 1;
                self.deleted_holdings.push((*c.key, after.clone()));
            } else if c.before.is_none() {
                self.mptokens_created += 1;
                let id = mpt_id_field(after, "MPTokenIssuanceID");
                self.mptokens_created_for.extend(account(after, "Account").zip(id));
                if id.is_some_and(|id| Some(issuer_of(&id)) == account(after, "Account")) {
                    self.created_by_issuer = Some(*c.key);
                }
            }
        }
        if c.is_delete && is(after, "RippleState") {
            self.deleted_holdings.push((*c.key, after.clone()));
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        let tx = cx.tx;
        let txn = tx.tx_type.as_str();
        let mpt_v2 = cx.view.enabled("MPTokensV2");

        // MPTInvariant.cpp:145-195.
        if cx.view.enabled("fixCleanup3_2_0") {
            let mut errs: Vec<String> = Vec::new();
            if let Some(k) = self.reference_holding_mutated {
                errs.push(format!("sfReferenceHolding was modified on an existing MPTokenIssuance ({})", h(&k.0)));
            }
            if let (Some(k), false) = (self.reference_holding_set_on_create, txn == "VaultCreate") {
                errs.push(format!(
                    "sfReferenceHolding set on a new MPTokenIssuance ({}) by a non-VaultCreate transaction",
                    h(&k.0)
                ));
            }
            // AlphaNet: a vault's manager may sell all of what it bought, though not the last of the vault's own asset.
            let trade = txn == "VaultTrade" && cx.view.enabled("ManagedVault");
            if !self.deleted_holdings.is_empty() && txn != "VaultDelete" {
                let sold = |a: Option<AccountId>, of: Option<HeldAsset>| {
                    let vault = a.filter(|_| trade).and_then(|a| cx.view.read(&keylet::account_root_key(&a)));
                    let vault = vault.and_then(|r| mptx::key_field(&r, "VaultID")).and_then(|k| cx.view.read(&k));
                    vault.is_some_and(|v| mptx::parse_asset(&v["Asset"]) != of)
                };
                let is_vault_pseudo = |a: Option<AccountId>| {
                    a.and_then(|a| cx.view.read(&keylet::account_root_key(&a))).is_some_and(|r| r.get("VaultID").is_some())
                };
                for (k, holding) in &self.deleted_holdings {
                    let offending = if is(holding, "MPToken") {
                        let who = account(holding, "Account");
                        is_vault_pseudo(who) && !sold(who, mpt_id_field(holding, "MPTokenIssuanceID").map(HeldAsset::Mpt))
                    } else {
                        // Each limit's issuer is the other side's account.
                        let low = holding.get("LowLimit").and_then(crate::tx::offer::amount_issuer20);
                        let high = holding.get("HighLimit").and_then(crate::tx::offer::amount_issuer20);
                        let currency = holding.get("Balance").and_then(crate::tx::offer::amount_currency20);
                        let of = |issuer: Option<AccountId>| currency.zip(issuer).map(|(currency, issuer)| HeldAsset::Iou { currency, issuer });
                        is_vault_pseudo(low) && !sold(low, of(high)) || is_vault_pseudo(high) && !sold(high, of(low))
                    };
                    if offending {
                        errs.push(format!(
                            "vault pseudo-account holding {} deleted by a non-VaultDelete transaction",
                            h(&k.0)
                        ));
                    }
                }
            }
            if !errs.is_empty() {
                return Err(errs.join("; "));
            }
        }

        // rippled 3.5.0 MPTInvariant.cpp:209-231, fixCleanup3_5_0, whatever the result: no issuance flag but
        // lsfMPTLocked may be cleared, and no MPToken may be deleted holding an MPTAmount.
        let fix350 = cx.view.enabled("fixCleanup3_5_0");
        // AlphaNet: a schedule of coupons that goes takes its mark (lsfMPTCouponSchedule) off the token.
        let may = if cx.tx.tx_type == "CouponScheduleDelete" { 0x0100 } else { 0 };
        if fix350 && self.issuance_flags_cleared & !may != 0 {
            return Err(format!("immutable MPTokenIssuance flag cleared: {:#x}", self.issuance_flags_cleared));
        }
        if !self.described.is_empty() && cx.view.enabled("MPTStructuredData") && !self.described.iter().all(crate::tx::alphanet::confidential::describes_itself) {
            return Err("a MPTokenIssuance's data is not what its schema describes".to_string());
        }
        if fix350 {
            for (k, holding) in &self.deleted_holdings {
                if is(holding, "MPToken") && dec(holding, "MPTAmount") > 0 {
                    return Err(format!("MPToken {} deleted with non-zero balance {}", h(&k.0), dec(holding, "MPTAmount")));
                }
            }
        }

        let (ic, id, tc, td) = (self.issuances_created, self.issuances_deleted, self.mptokens_created, self.mptokens_deleted);

        // MPTInvariant.cpp:197-406.
        if cx.is_tes() || (mpt_v2 && cx.result == "tecINCOMPLETE") {
            let sav = cx.view.enabled("SingleAssetVault");
            let lending = cx.view.enabled("LendingProtocol");
            if let Some(k) = self.created_by_issuer {
                // Logged only (and an assert) unless one of these is on.
                if sav || lending {
                    return Err(format!("MPToken {} created for the MPT issuer", h(&k.0)));
                }
            }

            // One for each class of debt of a new AlphaNet vault beside its own share.
            let tranches = tx.fields.get("Tranches").and_then(Value::as_array).filter(|_| txn == "VaultCreate").map_or(0, Vec::len);
            if has_privilege(tx, privilege::CREATE_MPT_ISSUANCE) {
                return if ic == 0 {
                    Err(format!("{txn} succeeded without creating a MPT issuance"))
                } else if id != 0 {
                    Err(format!("{txn} succeeded while removing MPT issuances"))
                } else if ic as usize != 1 + tranches {
                    Err(format!("{txn} succeeded but created multiple issuances ({ic})"))
                } else {
                    Ok(())
                };
            }

            if has_privilege(tx, privilege::DESTROY_MPT_ISSUANCE) {
                // `kMaxVaultTranches`.
                let most = if txn == "VaultDelete" && cx.view.enabled("StructuredCredit") { 1 + 6 } else { 1 };
                return if id == 0 {
                    Err(format!("MPT issuance deletion ({txn}) succeeded without removing a MPT issuance"))
                } else if ic > 0 {
                    Err(format!("MPT issuance deletion ({txn}) succeeded while creating MPT issuances"))
                } else if id > most {
                    Err(format!("MPT issuance deletion ({txn}) succeeded but deleted multiple issuances ({id})"))
                } else {
                    Ok(())
                };
            }

            let enforce_escrow_finish = txn == "EscrowFinish" && (sav || lending);
            if has_privilege(tx, privilege::MUST_AUTHORIZE_MPT | privilege::MAY_AUTHORIZE_MPT) || enforce_escrow_finish {
                let by_issuer = tx.fields.get("Holder").is_some();
                if ic > 0 {
                    return Err(format!("MPT authorize ({txn}) succeeded but created MPT issuances"));
                }
                if id > 0 {
                    return Err(format!("MPT authorize ({txn}) succeeded but deleted issuances"));
                }
                if mpt_v2
                    && has_privilege(tx, privilege::MAY_AUTHORIZE_MPT)
                    && (txn == "AMMWithdraw" || txn == "AMMClawback")
                {
                    if by_issuer && txn == "AMMWithdraw" && tc > 0 {
                        return Err(format!(
                            "MPT authorize submitted by issuer succeeded but created bad number of mptokens ({tc})"
                        ));
                    }
                    if tc > 2 || td > 2 {
                        return Err(format!(
                            "MPT authorize ({txn}) succeeded but created/deleted bad number of mptokens ({tc}/{td})"
                        ));
                    }
                } else {
                    let exceeds_cap = if txn == "AMMDeposit" {
                        // AlphaNet: both of a pool's tokens can be new to it, and the depositor may get a bin's shares.
                        let most = match tx.fields.get("CurveType").and_then(Value::as_u64) {
                            None | Some(0) => 0,
                            Some(3) => 3,
                            _ => 2,
                        };
                        td != 0 || tc > most
                    } else if !lending {
                        false
                    } else if cx.view.enabled("fixCleanup3_4_0") && txn == "LoanSet" {
                        td != 0 || tc > 2
                    } else if cx.view.enabled("fixCleanup3_4_0") && txn == "VaultWithdraw" {
                        tc > 1 || td > 1
                    } else if fix350 && txn == "LoanBrokerDelete" {
                        // rippled 3.5.0 MPTInvariant.cpp:353-358: the cover payout may create the owner's MPToken
                        // while the pseudo-account's MPToken is deleted.
                        tc > 1 || td > 1
                    } else if txn == "PerpExchangeDelete" {
                        tc > 1 || td > 1
                    } else {
                        tc + td > 1
                    };
                    if exceeds_cap {
                        return Err(format!(
                            "MPT authorize ({txn}) succeeded but created/deleted bad number mptokens ({tc}/{td})"
                        ));
                    }
                    if by_issuer && (tc > 0 || td > 0) {
                        return Err(format!(
                            "MPT authorize ({txn}) submitted by issuer succeeded but created/deleted mptokens ({tc}/{td})"
                        ));
                    }
                    if !by_issuer && has_privilege(tx, privilege::MUST_AUTHORIZE_MPT) && tc + td != 1 {
                        return Err(format!(
                            "MPT authorize ({txn}) submitted by holder succeeded but created/deleted bad number of \
                             mptokens ({tc}/{td})"
                        ));
                    }
                }
                return Ok(());
            }

            if has_privilege(tx, privilege::MAY_CREATE_MPT) {
                let by_issuer = tx.fields.get("Holder").is_some();
                if ic > 0 {
                    return Err(format!("MPT authorize ({txn}) succeeded but created MPT issuances"));
                }
                if id > 0 {
                    return Err(format!("MPT authorize ({txn}) succeeded but deleted issuances"));
                }
                if td > 0 {
                    return Err(format!("MPT authorize ({txn}) succeeded but deleted MPTokens ({td})"));
                }
                if (txn == "AMMCreate" && tc > 2) || (txn == "CheckCash" && tc > 1) {
                    return Err(format!("MPT authorize ({txn}) succeeded but created bad number of mptokens ({tc})"));
                }
                if by_issuer {
                    return Err(format!("MPT authorize ({txn}) submitted by issuer succeeded but created mptokens"));
                }
                if txn == "AMMCollectFees" {
                    let of_pool = |id: &MptId| {
                        ["Asset", "Asset2"].iter().any(|f| tx.fields.get(*f).and_then(mptx::parse_asset) == Some(HeldAsset::Mpt(*id)))
                    };
                    if self.mptokens_created_for.iter().any(|(who, id)| *who != tx.account || !of_pool(id)) {
                        return Err("fees collected, and a MPToken created that is not the collector's for one of the pool's assets".to_string());
                    }
                }
                return Ok(());
            }

            if txn == "EscrowFinish" {
                return Ok(());
            }

            // AlphaNet: who claims a channel's tokens may need a place for them.
            if txn == "PaymentChannelClaim" && cx.view.enabled("TokenPaychan") && ic == 0 && id == 0 && td == 0 {
                let own = self.mptokens_created_for.last().is_some_and(|(who, _)| *who == tx.account);
                if tc == 0 || (tc == 1 && own) {
                    return Ok(());
                }
            }

            if has_privilege(tx, privilege::MAY_DELETE_MPT)
                && ((txn == "AMMDelete" && td <= 2) || td == 1)
                && tc == 0
                && ic == 0
                && id == 0
            {
                return Ok(());
            }
        }

        // MPTInvariant.cpp:408-426.
        if ic != 0 {
            Err(format!("a MPT issuance was created ({txn} {})", cx.result))
        } else if id != 0 {
            Err(format!("a MPT issuance was deleted ({txn} {})", cx.result))
        } else if tc != 0 {
            Err(format!("a MPToken was created ({txn} {})", cx.result))
        } else if td != 0 {
            Err(format!("a MPToken was deleted ({txn} {})", cx.result))
        } else {
            Ok(())
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// ValidMPTBalanceChanges
// ---------------------------------------------------------------------------------------------------------------

#[derive(Default, Clone, Copy)]
struct MptData {
    /// OutstandingAmount before [0] and after [1].
    outstanding: [i128; 2],
    /// Sum over holders of (MPTAmount + LockedAmount) after minus before.
    mpt_amount: i128,
}

/// rippled `ValidMPTBalanceChanges` (MPTInvariant.cpp:429-555, MPTInvariant.h:83-133): no issuance's
/// OutstandingAmount exceeds its MaximumAmount (or 2^63-1), and each issuance's OutstandingAmount moves by exactly
/// what its holders' MPTAmount + LockedAmount moved by; a failed transaction moves none.
///
/// Checked on tesSUCCESS, and on every result once fixCleanup3_4_0 is on; enforcing under MPTokensV2 or
/// fixCleanup3_4_0, else advisory (rippled logs and passes). Confidential MPT transactions are left to
/// ValidConfidentialMPToken.
#[derive(Default)]
pub struct ValidMPTBalanceChanges {
    overflow: Option<String>,
    data: HashMap<MptId, MptData>,
}

impl ValidMPTBalanceChanges {
    /// MPTInvariant.cpp:441-475: false on overflow.
    fn update(&mut self, sle: &Value, after: bool) -> bool {
        if is(sle, "MPTokenIssuance") {
            let outstanding = dec(sle, "OutstandingAmount");
            if outstanding > MAX_MPT {
                self.overflow = Some(format!("OutstandingAmount {outstanding} over the MPT maximum"));
                return false;
            }
            let Some(id) = mpt_key_of(sle) else { return true };
            self.data.entry(id).or_default().outstanding[usize::from(after)] = i128::from(outstanding);
        } else if is(sle, "MPToken") {
            let amt = dec(sle, "MPTAmount");
            let locked = dec(sle, "LockedAmount");
            if amt > MAX_MPT || locked > MAX_MPT || locked > MAX_MPT - amt {
                self.overflow = Some(format!("MPToken MPTAmount {amt} + LockedAmount {locked} over the MPT maximum"));
                return false;
            }
            let Some(id) = mpt_key_of(sle) else { return true };
            let res = i128::from(amt + locked);
            let d = self.data.entry(id).or_default();
            if after {
                d.mpt_amount += res;
            } else {
                d.mpt_amount -= res;
            }
        }
        true
    }
}

impl Invariant for ValidMPTBalanceChanges {
    const NAME: &'static str = "ValidMPTBalanceChanges";
    const ABOUT: &'static str = "MPT supply moves exactly as holders' balances move";

    fn visit(&mut self, c: &Change<'_>) {
        if self.overflow.is_some() {
            return;
        }
        if let Some(before) = c.before {
            if !self.update(before, false) {
                return;
            }
        }
        if let Some(after) = c.after {
            if is(after, "MPTokenIssuance") {
                // `OutstandingAmount > maxMPTAmount(*after)`: MaximumAmount, or kMaxMpTokenAmount without one.
                let outstanding = dec(after, "OutstandingAmount");
                let max = dec_opt(after, "MaximumAmount").unwrap_or(MAX_MPT);
                if outstanding > max {
                    self.overflow = Some(format!(
                        "OutstandingAmount {outstanding} over MaximumAmount {max} on issuance {}",
                        h(&c.key.0)
                    ));
                }
            }
            self.update(after, true);
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        let fix340 = cx.view.enabled("fixCleanup3_4_0");
        if !(cx.is_tes() || fix340) || is_confidential_tx(&cx.tx.tx_type, cx.view) {
            return Ok(());
        }
        let enforce = cx.view.enabled("MPTokensV2") || fix340;
        if let Some(why) = &self.overflow {
            return verdict(enforce, format!("OutstandingAmount overflow: {why}"));
        }
        let max = i128::from(MAX_MPT);
        for (id, d) in &self.data {
            let [before, after] = d.outstanding;
            let add_overflows = (d.mpt_amount > 0 && before > max - d.mpt_amount)
                || (d.mpt_amount < 0 && before < -max - d.mpt_amount);
            if add_overflows || after != before + d.mpt_amount {
                return verdict(
                    enforce,
                    format!(
                        "invalid OutstandingAmount balance for MPT {}: before {before}, after {after}, holders moved {}",
                        h(id),
                        d.mpt_amount
                    ),
                );
            }
            if !cx.is_tes() && d.mpt_amount != 0 {
                return verdict(
                    enforce,
                    format!(
                        "OutstandingAmount balance changed on failure: {} {} moved MPT {} by {}",
                        cx.tx.tx_type,
                        cx.result,
                        h(id),
                        d.mpt_amount
                    ),
                );
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------------------
// ValidConfidentialMPToken
// ---------------------------------------------------------------------------------------------------------------

#[derive(Default)]
struct ConfChanges {
    mpt_amount_delta: i128,
    coa_delta: i128,
    outstanding_delta: i128,
    issuance: Option<Value>,
    deleted_with_encrypted: bool,
    /// rippled 3.5.0 `deletedWithBalanceBefore` (MPTInvariant.cpp:625-635): an MPToken of this issuance was deleted
    /// holding a public MPTAmount. Before fixCleanup3_5_0 it feeds the COA gate with `deleted_with_encrypted`; the
    /// fix moved that check to ValidMPTIssuance. Recorded whatever the rules; the gate is read in `finalize`.
    deleted_with_balance_before: bool,
    bad_consistency: bool,
    bad_coa: bool,
    changes_confidential_fields: bool,
    bad_version: bool,
    bad_adds: bool,
}

/// `toSignedMPTAmount` (MPTInvariant.cpp:48-52): clamped to the cap.
fn signed_mpt(amount: u64) -> i128 {
    i128::from(amount.min(MAX_MPT))
}

const CONFIDENTIAL_FIELDS: [&str; 4] =
    ["ConfidentialBalanceInbox", "ConfidentialBalanceSpending", "IssuerEncryptedBalance", "AuditorEncryptedBalance"];

/// rippled `ValidConfidentialMPToken` (MPTInvariant.cpp:557-810, MPTInvariant.h:135-204), on tesSUCCESS only:
/// an MPToken is not deleted holding a public or encrypted balance while the issuance's confidential outstanding
/// amount (COA) is above zero; the encrypted balance fields exist together; COA never exceeds OutstandingAmount;
/// confidential fields are only created or changed under lsfMPTCanHoldConfidentialBalance; a COA change is matched
/// by the holders' and the outstanding amounts; a confidential transaction that leaves COA alone moves neither;
/// and the balance version changes whenever the spending balance does. Not amendment-gated in rippled (the fields
/// exist only under ConfidentialTransfer); with no confidential fields it passes every transaction. Under rippled
/// 3.5.0's fixCleanup3_5_0 a deleted MPToken's public balance no longer feeds the COA gate (moved to
/// ValidMPTIssuance, MPTInvariant.cpp:625-635, :763-776).
#[derive(Default)]
pub struct ValidConfidentialMPToken {
    changes: BTreeMap<MptId, ConfChanges>,
}

impl Invariant for ValidConfidentialMPToken {
    const NAME: &'static str = "ValidConfidentialMPToken";
    const ABOUT: &'static str = "confidential MPT balances and totals stay consistent";

    fn visit(&mut self, c: &Change<'_>) {
        let before = c.before;
        let after = c.after;

        if let Some(b) = before.filter(|b| is(b, "MPToken")) {
            if let Some(id) = mpt_key_of(b) {
                let ch = self.changes.entry(id).or_default();
                ch.mpt_amount_delta -= signed_mpt(dec(b, "MPTAmount"));
                if c.is_delete {
                    // 3.4.1 set one flag for either; rippled 3.5.0 (:625-645) keeps the two apart. Only ever set,
                    // never cleared: sibling holders of one issuance share this entry.
                    if dec(b, "MPTAmount") > 0 {
                        ch.deleted_with_balance_before = true;
                    }
                    if CONFIDENTIAL_FIELDS.iter().any(|f| b.get(*f).is_some()) {
                        ch.deleted_with_encrypted = true;
                    }
                }
            }
        }

        if let Some(a) = after.filter(|a| is(a, "MPToken")) {
            if let Some(id) = mpt_key_of(a) {
                let ch = self.changes.entry(id).or_default();
                ch.mpt_amount_delta += signed_mpt(dec(a, "MPTAmount"));
                let issuer_bal = a.get("IssuerEncryptedBalance").is_some();
                let inbox = a.get("ConfidentialBalanceInbox").is_some();
                let spending = a.get("ConfidentialBalanceSpending").is_some();
                let auditor = a.get("AuditorEncryptedBalance").is_some();
                // `kLatticeMaxAdds` (AlphaNet).
                ch.bad_adds |= u32_of(a, "ConfidentialAdds").unwrap_or(0) > 23;
                if inbox != spending || inbox != issuer_bal || (auditor && !issuer_bal) {
                    ch.bad_consistency = true;
                }
                let changed = |field: &str| {
                    let Some(av) = blob(a, field) else { return false };
                    match before.filter(|b| is(b, "MPToken")) {
                        None => true,
                        Some(b) => blob(b, field) != Some(av),
                    }
                };
                if CONFIDENTIAL_FIELDS.iter().any(|f| changed(f)) {
                    ch.changes_confidential_fields = true;
                }
            }
        }

        if let Some(b) = before.filter(|b| is(b, "MPTokenIssuance")) {
            if let Some(id) = mpt_key_of(b) {
                let ch = self.changes.entry(id).or_default();
                if b.get("ConfidentialOutstandingAmount").is_some() {
                    ch.coa_delta -= signed_mpt(dec(b, "ConfidentialOutstandingAmount"));
                }
                ch.outstanding_delta -= signed_mpt(dec(b, "OutstandingAmount"));
            }
        }

        if let Some(a) = after.filter(|a| is(a, "MPTokenIssuance")) {
            if let Some(id) = mpt_key_of(a) {
                let ch = self.changes.entry(id).or_default();
                let coa = dec(a, "ConfidentialOutstandingAmount");
                let oa = dec(a, "OutstandingAmount");
                if a.get("ConfidentialOutstandingAmount").is_some() {
                    ch.coa_delta += signed_mpt(coa);
                }
                ch.outstanding_delta += signed_mpt(oa);
                ch.issuance = Some(a.clone());
                if coa > oa {
                    ch.bad_coa = true;
                }
            }
        }

        if let (Some(b), Some(a)) = (before, after) {
            if is(b, "MPToken") && is(a, "MPToken") {
                if let Some(id) = mpt_key_of(a) {
                    let spending_before = blob(b, "ConfidentialBalanceSpending");
                    let spending_after = blob(a, "ConfidentialBalanceSpending");
                    if spending_before.is_some()
                        && spending_before != spending_after
                        && u32_of(b, "ConfidentialBalanceVersion") == u32_of(a, "ConfidentialBalanceVersion")
                    {
                        self.changes.entry(id).or_default().bad_version = true;
                    }
                }
            }
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        if !cx.is_tes() {
            return Ok(());
        }
        let confidential_tx = is_confidential_tx(&cx.tx.tx_type, cx.view);
        // rippled 3.5.0 MPTInvariant.cpp:747, :763-776.
        let fix350 = cx.view.enabled("fixCleanup3_5_0");
        for (id, ch) in &self.changes {
            let issuance = match &ch.issuance {
                Some(i) => Some(i.clone()),
                None => cx.view.read(&keylet::mpt_issuance_key(id)),
            };
            // A deleted issuance: nothing left to check.
            let Some(issuance) = issuance else { continue };
            let mpt = h(id);
            let deleted_with_encrypted =
                if fix350 { ch.deleted_with_encrypted } else { ch.deleted_with_encrypted || ch.deleted_with_balance_before };
            if deleted_with_encrypted && dec(&issuance, "ConfidentialOutstandingAmount") > 0 {
                return Err(format!("MPToken of MPT {mpt} deleted with encrypted fields while COA > 0"));
            }
            if ch.bad_consistency {
                return Err(format!("MPToken encrypted field existence inconsistency for MPT {mpt}"));
            }
            if ch.bad_coa {
                return Err(format!("Confidential outstanding amount exceeds total outstanding amount for MPT {mpt}"));
            }
            if ch.changes_confidential_fields && flags(&issuance) & LSF_MPT_CAN_HOLD_CONFIDENTIAL_BALANCE == 0 {
                return Err(format!(
                    "MPToken has encrypted fields but issuance {mpt} does not have lsfMPTCanHoldConfidentialBalance set"
                ));
            }
            if ch.coa_delta != 0 {
                if ch.mpt_amount_delta + ch.coa_delta != ch.outstanding_delta {
                    return Err(format!(
                        "Token conservation violation for MPT {mpt}: MPTAmount {} + COA {} != OutstandingAmount {}",
                        ch.mpt_amount_delta, ch.coa_delta, ch.outstanding_delta
                    ));
                }
            } else if confidential_tx {
                if ch.mpt_amount_delta != 0 {
                    return Err(format!(
                        "MPTAmount changed by {} confidential transaction that should not modify this field, MPT {mpt}",
                        ch.mpt_amount_delta
                    ));
                }
                if ch.outstanding_delta != 0 {
                    return Err(format!(
                        "OutstandingAmount changed by {} by confidential transaction that should not modify it, MPT {mpt}",
                        ch.outstanding_delta
                    ));
                }
            }
            if ch.bad_adds {
                return Err(format!("more was added to an encrypted balance of MPT {mpt} than its noise allows"));
            }
            if ch.bad_version {
                return Err(format!(
                    "MPToken sfConfidentialBalanceVersion not updated when sfConfidentialBalanceSpending changed, MPT {mpt}"
                ));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------------------
// ValidMPTTransfer
// ---------------------------------------------------------------------------------------------------------------

/// A sandbox showing the ledger after the transaction, for `tx::mpt`'s freeze and authorization helpers, which read
/// through a `Sandbox`. It starts as the base state; [`Self::pull`] copies one object in from the `View` (the base
/// plus everything written so far, Batch-earlier inners included). Every object this transaction wrote is pulled
/// up front, and [`Self::walk_mpt`] pulls every object the helpers can read for an MPT and a set of accounts, so a
/// helper never sees a stale base copy.
struct PostView<'v, 'w> {
    sb: Sandbox<'v>,
    view: &'v View<'w>,
    seen: HashSet<Hash256>,
}

impl<'v, 'w> PostView<'v, 'w> {
    fn new(view: &'v View<'w>, written: &[Hash256]) -> Self {
        let mut pv = PostView { sb: Sandbox::new(view.base()), view, seen: HashSet::new() };
        for k in written {
            pv.pull(*k);
        }
        pv
    }

    fn pull(&mut self, key: Hash256) -> Option<Value> {
        let v = self.view.read(&key);
        if self.seen.insert(key) {
            match &v {
                Some(obj) => self.sb.write(key, serde_json::to_vec(obj).unwrap_or_default()),
                None => {
                    if self.sb.exists(&key) {
                        self.sb.delete(key);
                    }
                }
            }
        }
        v
    }

    /// Pull what `isFrozen(view, account, issuance)` and `requireAuth(view, mpt, account)` can read for `accounts`:
    /// the issuance, each account's MPToken and root, the issuer's root and MPToken, the domain's credentials, and
    /// through a vault share (sfReferenceHolding, or the issuer's sfVaultID → Vault sfAsset) the same for the
    /// underlying asset, for the accounts and the share's issuer (View.cpp:84-171, MPTokenHelpers.cpp:374-477).
    fn walk_mpt(&mut self, id: &MptId, accounts: &[AccountId], depth: u8) {
        if depth > mptx::MAX_ASSET_CHECK_DEPTH {
            return;
        }
        let ik = keylet::mpt_issuance_key(id);
        let issuance = self.pull(ik);
        for a in accounts {
            self.pull(keylet::mptoken_key(&ik, a));
            self.pull(keylet::account_root_key(a));
        }
        let Some(iss) = issuance else { return };
        let Some(issuer) = account(&iss, "Issuer") else { return };
        let issuer_root = self.pull(keylet::account_root_key(&issuer));
        self.pull(keylet::mptoken_key(&ik, &issuer));
        if let Some(domain) = mptx::key_field(&iss, "DomainID") {
            if let Some(pd) = self.pull(domain) {
                for a in accounts {
                    for k in domain_credential_keys(&pd, a) {
                        self.pull(k);
                    }
                }
            }
        }
        let mut parties = accounts.to_vec();
        parties.push(issuer);
        let mut underlying = Vec::new();
        if let Some(hk) = mptx::key_field(&iss, "ReferenceHolding") {
            if let Some(holding) = self.pull(hk) {
                underlying.extend(asset_of_holding(&iss, &holding));
            }
        }
        if let Some(vk) = issuer_root.as_ref().and_then(|r| mptx::key_field(r, "VaultID")) {
            if let Some(vault) = self.pull(vk) {
                underlying.extend(vault.get("Asset").and_then(mptx::parse_asset));
            }
        }
        for asset in underlying {
            match asset {
                HeldAsset::Xrp => {}
                HeldAsset::Iou { currency, issuer: iou_issuer } => {
                    self.pull(keylet::account_root_key(&iou_issuer));
                    for p in &parties {
                        self.pull(keylet::ripple_state_key(p, &iou_issuer, &currency));
                        self.pull(keylet::account_root_key(p));
                    }
                }
                HeldAsset::Mpt(under) => self.walk_mpt(&under, &parties, depth + 1),
            }
        }
    }
}

/// The subject's credential key for each of a PermissionedDomain's AcceptedCredentials. A copy of the private
/// `domain_credential_keys` in `tx/misc.rs:1758` (this group may not edit that file to make it `pub(crate)`); it must
/// list the same keys `tx::misc::valid_domain` reads, or the walk would leave a credential at its base version.
fn domain_credential_keys(pd: &Value, subject: &AccountId) -> Vec<Hash256> {
    let Some(creds) = pd.get("AcceptedCredentials").and_then(|v| v.as_array()) else { return Vec::new() };
    creds
        .iter()
        .filter_map(|c| {
            let inner = c.get("Credential").unwrap_or(c);
            let issuer = account(inner, "Issuer")?;
            let ct = hex::decode(inner.get("CredentialType")?.as_str()?).ok()?;
            Some(crate::tx::credential::credential_key(subject, &issuer, &ct))
        })
        .collect()
}

/// `assetOfHolding(sleShareIssuance, sleHolding)` (MPTokenHelpers.cpp:580-601), as `tx::mpt` reads it.
fn asset_of_holding(share_issuance: &Value, holding: &Value) -> Option<HeldAsset> {
    if is(holding, "MPToken") {
        return mpt_id_field(holding, "MPTokenIssuanceID").map(HeldAsset::Mpt);
    }
    let pseudo = account(share_issuance, "Issuer")?;
    let low = holding.get("LowLimit")?;
    let low_issuer = crate::tx::offer::amount_issuer20(low)?;
    let issuer = if low_issuer != pseudo {
        low_issuer
    } else {
        crate::tx::offer::amount_issuer20(holding.get("HighLimit")?)?
    };
    Some(HeldAsset::Iou { currency: crate::tx::offer::amount_currency20(low)?, issuer })
}

/// `LoanDefaultFreezeExemptAccounts` (LendingHelpers.h:76-81).
struct LoanDefaultExempt {
    broker: Option<AccountId>,
    vault: Option<AccountId>,
    asset: Option<HeldAsset>,
}

/// `getLoanDefaultFreezeExemptAccounts(view, tx)` (LendingHelpers.cpp:84-114): a LoanManage with tfLoanDefault
/// under fixCleanup3_4_0 names the broker and vault pseudo-accounts and the vault's asset, when the loan, its broker
/// and its vault all exist.
fn loan_default_exempt(cx: &Ctx<'_>) -> Option<LoanDefaultExempt> {
    let tx = cx.tx;
    if tx.tx_type != "LoanManage"
        || u32_of(&tx.fields, "Flags").unwrap_or(0) & TF_LOAN_DEFAULT == 0
        || !cx.view.enabled("fixCleanup3_4_0")
    {
        return None;
    }
    let loan = cx.view.read(&mptx::key_field(&tx.fields, "LoanID")?)?;
    let broker = cx.view.read(&mptx::key_field(&loan, "LoanBrokerID")?)?;
    let vault = cx.view.read(&mptx::key_field(&broker, "VaultID")?)?;
    Some(LoanDefaultExempt {
        broker: account(&broker, "Account"),
        vault: account(&vault, "Account"),
        asset: vault.get("Asset").and_then(mptx::parse_asset),
    })
}

#[derive(Default, Clone, Copy)]
struct Amounts {
    before: Option<u64>,
    after: Option<u64>,
}

/// rippled `ValidMPTTransfer` (MPTInvariant.cpp:812-1034, MPTInvariant.h:206-280): when MPT moves between two
/// holders (someone's MPTAmount fell and someone else's rose), the issuance must allow transfers (lsfMPTCanTransfer,
/// waived for AMMWithdraw, with fixCleanup3_2_0 for VaultWithdraw, LoanBrokerCoverWithdraw, LoanPay, and with
/// rippled 3.5.0's fixCleanup3_5_0 for LoanBrokerDelete and a LoanManage default's own vault asset), and
/// trading too for a DEX transaction (cross-currency Payment, OfferCreate, AMMCreate, AMMDeposit); and no holder
/// whose balance moved may be frozen (except the broker and vault in a LoanManage default under fixCleanup3_4_0) or
/// unauthorized (pseudo-accounts always are). A token whose issuance is gone can only be deleted. With
/// fixCleanup3_4_0 a failed transaction may neither delete an MPToken nor move any MPToken balance. Transactions
/// with the OverrideFreeze privilege (AMMClawback) are exempt. Enforcing under MPTokensV2 or fixCleanup3_4_0, else
/// advisory (rippled logs and passes).
#[derive(Default)]
pub struct ValidMPTTransfer {
    amount: HashMap<MptId, HashMap<AccountId, Amounts>>,
    /// Deleted MPToken key → lsfMPTAuthorized as it was before the deletion.
    deleted_authorized: HashMap<Hash256, bool>,
    /// Every touched AccountRoot → whether it was a pseudo-account before the transaction.
    pseudo_before: HashMap<AccountId, bool>,
    /// Every object the transaction wrote, for [`PostView`].
    written: Vec<Hash256>,
}

impl ValidMPTTransfer {
    fn update(&mut self, key: &Hash256, sle: &Value, is_before: bool, is_delete: bool) {
        if !is(sle, "MPToken") {
            return;
        }
        let (Some(id), Some(holder)) = (mpt_id_field(sle, "MPTokenIssuanceID"), account(sle, "Account")) else {
            return;
        };
        let amount = dec(sle, "MPTAmount");
        let v = self.amount.entry(id).or_default().entry(holder).or_default();
        if is_before {
            v.before = Some(amount);
        } else {
            v.after = Some(amount);
        }
        if is_delete && is_before {
            self.deleted_authorized.insert(*key, flags(sle) & LSF_MPT_AUTHORIZED != 0);
        }
    }

    /// `ValidMPTTransfer::isAuthorized` (MPTInvariant.cpp:856-886).
    fn is_authorized(&self, pv: &mut PostView<'_, '_>, id: &MptId, holder: &AccountId, req_auth: bool) -> bool {
        let pseudo = match self.pseudo_before.get(holder) {
            Some(p) => *p,
            None => pv.view.read(&keylet::account_root_key(holder)).is_some_and(|r| is_pseudo_root(&r)),
        };
        if pseudo {
            return true;
        }
        let key = keylet::mptoken_key(&keylet::mpt_issuance_key(id), holder);
        if let Some(authorized) = self.deleted_authorized.get(&key) {
            return !req_auth || *authorized;
        }
        pv.walk_mpt(id, &[*holder], 0);
        mptx::require_auth_id(&pv.sb, id, holder, AuthType::Legacy, 0) == TxResult::Success
    }
}

impl Invariant for ValidMPTTransfer {
    const NAME: &'static str = "ValidMPTTransfer";
    const ABOUT: &'static str = "MPT moves between holders obey lock, auth and transfer rules";

    fn visit(&mut self, c: &Change<'_>) {
        self.written.push(*c.key);
        if let Some(b) = c.before {
            self.update(c.key, b, true, c.is_delete);
        }
        if let Some(a) = c.after {
            self.update(c.key, a, false, c.is_delete);
        }
        if let Some(b) = c.before.filter(|b| is(b, "AccountRoot")) {
            if let Some(acct) = account(b, "Account") {
                self.pseudo_before.insert(acct, is_pseudo_root(b));
            }
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        let tx = cx.tx;
        if has_privilege(tx, privilege::OVERRIDE_FREEZE) {
            return Ok(());
        }
        let loan_default = loan_default_exempt(cx);
        let txn = tx.tx_type.as_str();
        let is_dex = if txn == "Payment" {
            let amount = tx.fields.get("Amount").and_then(mptx::parse_asset);
            let send_max = tx.fields.get("SendMax").and_then(mptx::parse_asset).or(amount);
            send_max != amount
        } else {
            matches!(txn, "AMMCreate" | "AMMDeposit" | "OfferCreate")
        };
        let fix340 = cx.view.enabled("fixCleanup3_4_0");
        let enforce = cx.view.enabled("MPTokensV2") || fix340;

        if fix340 && !cx.is_tes() && !self.deleted_authorized.is_empty() {
            let keys: Vec<String> = self.deleted_authorized.keys().map(|k| h(&k.0)).collect();
            return verdict(enforce, format!("MPToken deleted on failure: {txn} {} deleted {}", cx.result, keys.join(", ")));
        }

        let mut pv: Option<PostView<'_, '_>> = None;
        for (id, values) in &self.amount {
            let Some(issuance) = cx.view.read(&keylet::mpt_issuance_key(id)) else {
                for (holder, v) in values {
                    if v.after.is_some_and(|a| v.before.unwrap_or(0) != a) {
                        return verdict(
                            enforce,
                            format!("orphaned MPToken balance changed: {txn} {}, MPT {} holder {}", cx.result, h(id), h(holder)),
                        );
                    }
                }
                continue;
            };

            let loan_default_asset = loan_default.as_ref().filter(|ld| ld.asset == Some(HeldAsset::Mpt(*id)));
            // rippled 3.5.0 MPTInvariant.cpp:1026-1040: under fixCleanup3_5_0 CanTransfer is also waived for the
            // LoanManage default's own vault asset and for LoanBrokerDelete.
            let waives_can_transfer = txn == "AMMWithdraw"
                || (cx.view.enabled("fixCleanup3_2_0")
                    && matches!(txn, "VaultWithdraw" | "LoanBrokerCoverWithdraw" | "LoanPay"))
                || (cx.view.enabled("fixCleanup3_5_0") && (loan_default_asset.is_some() || txn == "LoanBrokerDelete"));
            let iflags = flags(&issuance);
            let can_transfer = iflags & LSF_MPT_CAN_TRANSFER != 0 || waives_can_transfer;
            let can_trade = iflags & LSF_MPT_CAN_TRADE != 0;
            let req_auth = iflags & LSF_MPT_REQUIRE_AUTH != 0;

            let mut senders = 0u32;
            let mut receivers = 0u32;
            let mut invalid: Option<String> = None;
            for (holder, v) in values {
                let Some(after) = v.after else { continue };
                if v.before.unwrap_or(0) == after {
                    continue;
                }
                if v.before.is_none_or(|b| after > b) {
                    receivers += 1;
                } else {
                    senders += 1;
                }
                if invalid.is_some() {
                    continue;
                }
                let exempt_from_freeze =
                    loan_default_asset.is_some_and(|ld| ld.broker == Some(*holder) || ld.vault == Some(*holder));
                let pv = pv.get_or_insert_with(|| PostView::new(cx.view, &self.written));
                let frozen = !exempt_from_freeze && {
                    pv.walk_mpt(id, &[*holder], 0);
                    let ik = keylet::mpt_issuance_key(id);
                    mptx::any_frozen(&pv.sb, &ik, &issuance, &[holder])
                };
                if frozen {
                    invalid = Some(format!("holder {} is frozen", h(holder)));
                } else if !self.is_authorized(pv, id, holder, req_auth) {
                    invalid = Some(format!("holder {} is not authorized", h(holder)));
                }
            }

            if senders > 0 && receivers > 0 {
                let why = if let Some(why) = &invalid {
                    Some(why.clone())
                } else if !can_transfer {
                    Some("the issuance does not allow transfers".to_string())
                } else if is_dex && !can_trade {
                    Some("the issuance does not allow trading".to_string())
                } else {
                    None
                };
                if let Some(why) = why {
                    return verdict(enforce, format!("invalid MPToken transfer between holders of MPT {}: {why}", h(id)));
                }
            }

            if fix340 && !cx.is_tes() && (senders > 0 || receivers > 0) {
                return verdict(enforce, format!("MPToken balance changed on failure: {txn} {}, MPT {}", cx.result, h(id)));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Sponsorship
// ---------------------------------------------------------------------------------------------------------------

fn root_u32(sle: Option<&Value>, field: &str) -> i64 {
    sle.filter(|s| is(s, "AccountRoot")).map_or(0, |s| i64::from(u32_of(s, field).unwrap_or(0)))
}

/// `getLedgerEntryOwnerCount(sle)` (SponsorHelpers.cpp:287-313).
pub(crate) fn ledger_entry_owner_count(sle: &Value) -> i64 {
    match entry_type(sle) {
        // calculateOracleReserve (OracleHelpers.h:12-23): 2 over five price pairs, else 1.
        Some("Oracle") => {
            if sle.get("PriceDataSeries").and_then(|s| s.as_array()).map_or(0, |s| s.len()) > 5 {
                2
            } else {
                1
            }
        }
        Some("Vault") => 2,
        Some("SignerList") => {
            if flags(sle) & LSF_ONE_OWNER_COUNT != 0 {
                1
            } else {
                2 + sle.get("SignerEntries").and_then(|s| s.as_array()).map_or(0, |s| s.len() as i64)
            }
        }
        // rippled's UNREACHABLE: an AccountRoot is never object-sponsored.
        Some("AccountRoot") => 0,
        // calculateAdditionalReserve: an escrow with code (AlphaNet).
        Some("Escrow") => crate::tx::escrow::items(sle.get("Bytecode")) as i64,
        Some("TransactionProposal") => crate::tx::alphanet::proposals::counts(sle),
        _ => 1,
    }
}

/// The owner counts a sponsored object carries for its sponsors (SponsorshipInvariant.cpp:39-63).
fn sponsored_object_owner_count(sle: Option<&Value>) -> i64 {
    let Some(sle) = sle else { return 0 };
    match entry_type(sle) {
        Some("AccountRoot") => 0,
        Some("RippleState") => {
            i64::from(sle.get("HighSponsor").is_some()) + i64::from(sle.get("LowSponsor").is_some())
        }
        _ => {
            if sle.get("Sponsor").is_none() {
                0
            } else {
                ledger_entry_owner_count(sle)
            }
        }
    }
}

/// rippled `SponsorshipOwnerCountsMatch` (SponsorshipInvariant.cpp:18-111, SponsorshipInvariant.h:14-41), on every
/// transaction: the accounts' SponsoredOwnerCount and SponsoringOwnerCount move by the same net amount, which is
/// also the net owner count of sponsored objects (an sfSponsor, or a trust line's sfHighSponsor/sfLowSponsor); and
/// no account's OwnerCount is below its SponsoredOwnerCount. Not amendment-gated in rippled; before Sponsor no
/// object carries these fields and every count is zero.
#[derive(Default)]
pub struct SponsorshipOwnerCountsMatch {
    delta_sponsored: i64,
    delta_sponsoring: i64,
    delta_object: i64,
    below: Vec<Hash256>,
}

impl Invariant for SponsorshipOwnerCountsMatch {
    const NAME: &'static str = "SponsorshipOwnerCountsMatch";
    const ABOUT: &'static str = "sponsored and sponsoring owner counts stay in balance";

    fn visit(&mut self, c: &Change<'_>) {
        self.delta_sponsored += root_u32(c.after, "SponsoredOwnerCount") - root_u32(c.before, "SponsoredOwnerCount");
        self.delta_sponsoring += root_u32(c.after, "SponsoringOwnerCount") - root_u32(c.before, "SponsoringOwnerCount");
        let after_obj = if c.is_delete { 0 } else { sponsored_object_owner_count(c.after) };
        self.delta_object += after_obj - sponsored_object_owner_count(c.before);
        if root_u32(c.after, "OwnerCount") < root_u32(c.after, "SponsoredOwnerCount") {
            self.below.push(*c.key);
        }
    }

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        if self.delta_sponsored != self.delta_sponsoring {
            return Err(format!(
                "SponsoredOwnerCount delta {} does not equal SponsoringOwnerCount delta {}",
                self.delta_sponsored, self.delta_sponsoring
            ));
        }
        if let Some(k) = self.below.first() {
            return Err(format!("OwnerCount below SponsoredOwnerCount on account root {}", h(&k.0)));
        }
        if self.delta_object != self.delta_sponsored {
            return Err(format!(
                "sponsored object owner count delta {} does not equal SponsoredOwnerCount delta {}",
                self.delta_object, self.delta_sponsored
            ));
        }
        Ok(())
    }
}

/// rippled `SponsorshipAccountCountMatchesField` (SponsorshipInvariant.cpp:113-156, SponsorshipInvariant.h:43-59),
/// on every transaction: the net change of the accounts' SponsoringAccountCount equals the net change in how many
/// AccountRoots carry sfSponsor. Not amendment-gated in rippled; before Sponsor both are always zero.
#[derive(Default)]
pub struct SponsorshipAccountCountMatchesField {
    delta_count: i64,
    delta_presence: i64,
}

impl Invariant for SponsorshipAccountCountMatchesField {
    const NAME: &'static str = "SponsorshipAccountCountMatchesField";
    const ABOUT: &'static str = "sponsored-account counters match accounts with a sponsor";

    fn visit(&mut self, c: &Change<'_>) {
        self.delta_count += root_u32(c.after, "SponsoringAccountCount") - root_u32(c.before, "SponsoringAccountCount");
        let present = |s: Option<&Value>| i64::from(s.is_some_and(|s| is(s, "AccountRoot") && s.get("Sponsor").is_some()));
        self.delta_presence += present(c.after) - present(c.before);
    }

    fn finalize(&mut self, _cx: &Ctx<'_>) -> Result<(), String> {
        if self.delta_count != self.delta_presence {
            return Err(format!(
                "net SponsoringAccountCount delta {} does not match net sfSponsor presence delta {}",
                self.delta_count, self.delta_presence
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::testkit::{put, run, state_with, tx, Touch};
    use super::*;
    use crate::ledger::state::LedgerState;

    const GW: AccountId = [0xEE; 20];
    const A1: AccountId = [0x21; 20];
    const A2: AccountId = [0x22; 20];
    const A3: AccountId = [0x23; 20];
    const PSEUDO: AccountId = [0x50; 20];
    /// Mainnet's MPT-relevant amendments today: fixCleanup3_4_0 makes the balance and transfer checks enforcing.
    const MAINNET: &[&str] = &["MPTokensV1", "TokenEscrow", "fixCleanup3_2_0", "fixCleanup3_3_0", "fixCleanup3_4_0"];

    fn hx(a: &[u8]) -> String {
        hex::encode_upper(a)
    }

    fn mptid(seq: u32, issuer: AccountId) -> MptId {
        let mut id = [0u8; 24];
        id[..4].copy_from_slice(&seq.to_be_bytes());
        id[4..].copy_from_slice(&issuer);
        id
    }

    fn ik(id: &MptId) -> Hash256 {
        keylet::mpt_issuance_key(id)
    }

    fn tk(id: &MptId, holder: &AccountId) -> Hash256 {
        keylet::mptoken_key(&ik(id), holder)
    }

    fn rk(a: &AccountId) -> Hash256 {
        keylet::account_root_key(a)
    }

    fn merge(mut v: Value, extra: Value) -> Value {
        for (k, x) in extra.as_object().expect("object") {
            if x.is_null() {
                v.as_object_mut().expect("object").remove(k);
            } else {
                v[k] = x.clone();
            }
        }
        v
    }

    fn issuance(id: &MptId, flags: u32, outstanding: u64, extra: Value) -> Value {
        merge(
            json!({
                "LedgerEntryType": "MPTokenIssuance", "Issuer": hx(&id[4..]), "Flags": flags,
                "Sequence": u32::from_be_bytes(id[..4].try_into().unwrap()),
                "OutstandingAmount": outstanding.to_string(), "OwnerNode": "0",
            }),
            extra,
        )
    }

    fn token(id: &MptId, holder: &AccountId, amount: u64, flags: u32, extra: Value) -> Value {
        let mut t = json!({
            "LedgerEntryType": "MPToken", "Account": hx(holder), "MPTokenIssuanceID": hx(id), "Flags": flags,
            "OwnerNode": "0",
        });
        if amount != 0 {
            t["MPTAmount"] = json!(amount.to_string());
        }
        merge(t, extra)
    }

    fn root(a: &AccountId, extra: Value) -> Value {
        merge(
            json!({"LedgerEntryType": "AccountRoot", "Account": hx(a), "Balance": "100000000", "Sequence": 5,
                   "OwnerCount": 0, "Flags": 0}),
            extra,
        )
    }

    fn create(k: Hash256, v: Value) -> Touch {
        (k, None, Some(v), false)
    }

    fn modify(k: Hash256, b: Value, a: Value) -> Touch {
        (k, Some(b), Some(a), false)
    }

    fn delete(k: Hash256, b: Value) -> Touch {
        (k, Some(b.clone()), Some(b), true)
    }

    fn txn(ty: &str, extra: Value) -> TxFields {
        tx(merge(json!({"TransactionType": ty, "Account": hx(&A1), "Fee": "10", "Sequence": 5}), extra))
    }

    /// A ledger with `amendments`, every touched object's `before` seated in it, plus `extra` objects.
    fn ledger(amendments: &[&str], touches: &[Touch], extra: &[(Hash256, Value)]) -> LedgerState {
        let mut s = state_with(amendments);
        for (k, b, _, _) in touches {
            if let Some(b) = b {
                put(&mut s, *k, b);
            }
        }
        for (k, v) in extra {
            put(&mut s, *k, v);
        }
        s
    }

    fn check<I: Invariant>(amendments: &[&str], touches: &[Touch], extra: &[(Hash256, Value)], t: &TxFields, result: &str) -> Result<(), String> {
        run::<I>(&ledger(amendments, touches, extra), touches, t, result, 10)
    }

    fn fails_with(r: Result<(), String>, needle: &str) {
        match r {
            Err(why) => assert!(why.contains(needle), "expected {needle:?}, got {why:?}"),
            Ok(()) => panic!("expected a failure containing {needle:?}"),
        }
    }

    fn with<'a>(base: &[&'a str], more: &[&'a str]) -> Vec<&'a str> {
        let mut v = base.to_vec();
        v.extend_from_slice(more);
        v
    }

    // -----------------------------------------------------------------------------------------------------------
    // ValidMPTIssuance
    // -----------------------------------------------------------------------------------------------------------

    fn iss(seq: u32) -> (Hash256, Value) {
        let id = mptid(seq, GW);
        (ik(&id), issuance(&id, 0, 0, json!({})))
    }

    fn vi(amend: &[&str], touches: &[Touch], extra: &[(Hash256, Value)], t: &TxFields, result: &str) -> Result<(), String> {
        check::<ValidMPTIssuance>(amend, touches, extra, t, result)
    }

    #[test]
    fn issuance_create_makes_exactly_one() {
        let t = txn("MPTokenIssuanceCreate", json!({}));
        let (k1, v1) = iss(5);
        let (k2, v2) = iss(6);
        assert_eq!(vi(MAINNET, &[create(k1, v1.clone())], &[], &t, "tesSUCCESS"), Ok(()));
        fails_with(vi(MAINNET, &[], &[], &t, "tesSUCCESS"), "without creating a MPT issuance");
        fails_with(vi(MAINNET, &[create(k1, v1.clone()), create(k2, v2.clone())], &[], &t, "tesSUCCESS"), "multiple issuances");
        fails_with(vi(MAINNET, &[create(k1, v1), delete(k2, v2)], &[], &t, "tesSUCCESS"), "while removing MPT issuances");
    }

    #[test]
    fn issuance_destroy_removes_exactly_one() {
        let t = txn("MPTokenIssuanceDestroy", json!({}));
        let (k1, v1) = iss(5);
        let (k2, v2) = iss(6);
        assert_eq!(vi(MAINNET, &[delete(k1, v1.clone())], &[], &t, "tesSUCCESS"), Ok(()));
        fails_with(vi(MAINNET, &[], &[], &t, "tesSUCCESS"), "without removing a MPT issuance");
        fails_with(vi(MAINNET, &[delete(k1, v1.clone()), create(k2, v2.clone())], &[], &t, "tesSUCCESS"), "while creating");
        fails_with(vi(MAINNET, &[delete(k1, v1), delete(k2, v2)], &[], &t, "tesSUCCESS"), "deleted multiple issuances");
    }

    #[test]
    fn mptoken_authorize_by_holder_creates_or_deletes_one() {
        let id = mptid(5, GW);
        let t = txn("MPTokenAuthorize", json!({"MPTokenIssuanceID": hx(&id)}));
        let c = create(tk(&id, &A1), token(&id, &A1, 0, 0, json!({})));
        let d = delete(tk(&id, &A1), token(&id, &A1, 0, 0, json!({})));
        assert_eq!(vi(MAINNET, &[c.clone()], &[], &t, "tesSUCCESS"), Ok(()));
        assert_eq!(vi(MAINNET, &[d.clone()], &[], &t, "tesSUCCESS"), Ok(()));
        fails_with(vi(MAINNET, &[], &[], &t, "tesSUCCESS"), "submitted by holder");
        fails_with(vi(MAINNET, &[c.clone(), d], &[], &t, "tesSUCCESS"), "submitted by holder");
        let (k, v) = iss(9);
        fails_with(vi(MAINNET, &[c, create(k, v)], &[], &t, "tesSUCCESS"), "created MPT issuances");
    }

    #[test]
    fn mptoken_authorize_by_issuer_only_flips_flags() {
        let id = mptid(5, GW);
        let t = tx(json!({"TransactionType": "MPTokenAuthorize", "Account": hx(&GW), "Fee": "10", "Sequence": 5,
                          "MPTokenIssuanceID": hx(&id), "Holder": hx(&A1)}));
        let before = token(&id, &A1, 0, 0, json!({}));
        let after = token(&id, &A1, 0, LSF_MPT_AUTHORIZED, json!({}));
        assert_eq!(vi(MAINNET, &[modify(tk(&id, &A1), before, after)], &[], &t, "tesSUCCESS"), Ok(()));
        let c = create(tk(&id, &A1), token(&id, &A1, 0, 0, json!({})));
        fails_with(vi(MAINNET, &[c], &[], &t, "tesSUCCESS"), "submitted by issuer");
    }

    #[test]
    fn may_create_mpt_transactions_never_delete() {
        let id = mptid(5, GW);
        let pay = txn("Payment", json!({"Amount": {"mpt_issuance_id": hx(&id), "value": "1"}}));
        let c = |h: &AccountId| create(tk(&id, h), token(&id, h, 1, 0, json!({})));
        assert_eq!(vi(MAINNET, &[c(&A1)], &[], &pay, "tesSUCCESS"), Ok(()));
        let d = delete(tk(&id, &A1), token(&id, &A1, 0, 0, json!({})));
        fails_with(vi(MAINNET, &[d], &[], &pay, "tesSUCCESS"), "deleted MPTokens");
        let cash = txn("CheckCash", json!({}));
        assert_eq!(vi(MAINNET, &[c(&A1)], &[], &cash, "tesSUCCESS"), Ok(()));
        fails_with(vi(MAINNET, &[c(&A1), c(&A2)], &[], &cash, "tesSUCCESS"), "bad number of mptokens");
        let amm = txn("AMMCreate", json!({}));
        assert_eq!(vi(MAINNET, &[c(&A1), c(&A2)], &[], &amm, "tesSUCCESS"), Ok(()));
        fails_with(vi(MAINNET, &[c(&A1), c(&A2), c(&A3)], &[], &amm, "tesSUCCESS"), "bad number of mptokens");
        let by_issuer = txn("Payment", json!({"Holder": hx(&A2)}));
        fails_with(vi(MAINNET, &[c(&A1)], &[], &by_issuer, "tesSUCCESS"), "submitted by issuer");
    }

    #[test]
    fn other_transactions_and_failures_touch_no_mpt_objects() {
        let id = mptid(5, GW);
        let c = create(tk(&id, &A1), token(&id, &A1, 0, 0, json!({})));
        let set = txn("AccountSet", json!({}));
        assert_eq!(vi(MAINNET, &[], &[], &set, "tesSUCCESS"), Ok(()));
        // An MPToken balance change is not a creation or a deletion.
        let m = modify(tk(&id, &A1), token(&id, &A1, 5, 0, json!({})), token(&id, &A1, 3, 0, json!({})));
        assert_eq!(vi(MAINNET, &[m], &[], &txn("Clawback", json!({})), "tesSUCCESS"), Ok(()));
        fails_with(vi(MAINNET, &[c.clone()], &[], &set, "tesSUCCESS"), "a MPToken was created");
        let (k, v) = iss(5);
        fails_with(vi(MAINNET, &[create(k, v.clone())], &[], &set, "tesSUCCESS"), "a MPT issuance was created");
        fails_with(vi(MAINNET, &[delete(k, v)], &[], &set, "tesSUCCESS"), "a MPT issuance was deleted");
        // A failed MPTokenAuthorize keeps only the fee.
        let auth = txn("MPTokenAuthorize", json!({}));
        assert_eq!(vi(MAINNET, &[], &[], &auth, "tecDUPLICATE"), Ok(()));
        fails_with(vi(MAINNET, &[c.clone()], &[], &auth, "tecDUPLICATE"), "a MPToken was created");
        // tecINCOMPLETE counts as success only under MPTokensV2.
        fails_with(vi(MAINNET, &[c.clone()], &[], &auth, "tecINCOMPLETE"), "a MPToken was created");
        assert_eq!(vi(&with(MAINNET, &["MPTokensV2"]), &[c], &[], &auth, "tecINCOMPLETE"), Ok(()));
    }

    #[test]
    fn escrow_finish_is_free_until_vaults_or_lending() {
        let id = mptid(5, GW);
        let t = txn("EscrowFinish", json!({}));
        let c = create(tk(&id, &A2), token(&id, &A2, 10, 0, json!({})));
        let (k, v) = iss(9);
        assert_eq!(vi(MAINNET, &[c.clone()], &[], &t, "tesSUCCESS"), Ok(()));
        // Before SingleAssetVault/LendingProtocol rippled returns true for any EscrowFinish.
        assert_eq!(vi(MAINNET, &[create(k, v.clone())], &[], &t, "tesSUCCESS"), Ok(()));
        let sav = with(MAINNET, &["SingleAssetVault"]);
        assert_eq!(vi(&sav, &[c], &[], &t, "tesSUCCESS"), Ok(()));
        fails_with(vi(&sav, &[create(k, v)], &[], &t, "tesSUCCESS"), "created MPT issuances");
    }

    #[test]
    fn mptoken_for_its_own_issuer_fails_once_vaults_or_lending_exist() {
        let id = mptid(5, GW);
        let t = tx(json!({"TransactionType": "MPTokenAuthorize", "Account": hx(&GW), "Fee": "10", "Sequence": 5}));
        let c = create(tk(&id, &GW), token(&id, &GW, 0, 0, json!({})));
        // Advisory only without them; the holder branch then sees one creation.
        assert_eq!(vi(MAINNET, &[c.clone()], &[], &t, "tesSUCCESS"), Ok(()));
        fails_with(vi(&with(MAINNET, &["SingleAssetVault"]), &[c.clone()], &[], &t, "tesSUCCESS"), "created for the MPT issuer");
        fails_with(vi(&with(MAINNET, &["LendingProtocol"]), &[c], &[], &t, "tesSUCCESS"), "created for the MPT issuer");
    }

    #[test]
    fn may_delete_mpt_caps() {
        let id = mptid(5, GW);
        let d = |h: &AccountId| delete(tk(&id, h), token(&id, h, 0, 0, json!({})));
        let amm = txn("AMMDelete", json!({}));
        assert_eq!(vi(MAINNET, &[d(&A1), d(&A2)], &[], &amm, "tesSUCCESS"), Ok(()));
        fails_with(vi(MAINNET, &[d(&A1), d(&A2), d(&A3)], &[], &amm, "tesSUCCESS"), "a MPToken was deleted");
        let claw = txn("VaultClawback", json!({}));
        assert_eq!(vi(MAINNET, &[d(&A1)], &[], &claw, "tesSUCCESS"), Ok(()));
        fails_with(vi(MAINNET, &[d(&A1), d(&A2)], &[], &claw, "tesSUCCESS"), "a MPToken was deleted");
    }

    /// rippled 3.5.0 MPTInvariant.cpp:209-218 and InvariantsMPT_test.cpp:1115-1160: under fixCleanup3_5_0 no
    /// issuance flag but lsfMPTLocked may be cleared, whatever the transaction and its result.
    #[test]
    fn issuance_flags_never_cleared_under_fix_cleanup_3_5_0() {
        let id = mptid(5, GW);
        let all = LSF_MPT_LOCKED | LSF_MPT_REQUIRE_AUTH | LSF_MPT_CAN_TRADE | LSF_MPT_CAN_TRANSFER | 0x08 | 0x40;
        let fix = with(MAINNET, &["fixCleanup3_5_0"]);
        let t = txn("AccountSet", json!({}));
        for flag in [LSF_MPT_REQUIRE_AUTH, 0x08, LSF_MPT_CAN_TRADE, LSF_MPT_CAN_TRANSFER, 0x40, LSF_MPT_CAN_HOLD_CONFIDENTIAL_BALANCE] {
            let cleared = [modify(ik(&id), issuance(&id, all | flag, 100, json!({})), issuance(&id, (all | flag) & !flag, 100, json!({})))];
            assert_eq!(vi(MAINNET, &cleared, &[], &t, "tesSUCCESS"), Ok(()), "{flag:#x} before the fix");
            fails_with(vi(&fix, &cleared, &[], &t, "tesSUCCESS"), "immutable MPTokenIssuance flag cleared");
            fails_with(vi(&fix, &cleared, &[], &t, "tecNO_PERMISSION"), "immutable MPTokenIssuance flag cleared");
        }
        // tfMPTUnlock clears lsfMPTLocked legitimately; setting a flag is not clearing one.
        let unlock = [modify(ik(&id), issuance(&id, all, 100, json!({})), issuance(&id, all & !LSF_MPT_LOCKED, 100, json!({})))];
        assert_eq!(vi(&fix, &unlock, &[], &txn("MPTokenIssuanceSet", json!({})), "tesSUCCESS"), Ok(()));
        let lock = [modify(ik(&id), issuance(&id, 0, 100, json!({})), issuance(&id, LSF_MPT_LOCKED, 100, json!({})))];
        assert_eq!(vi(&fix, &lock, &[], &txn("MPTokenIssuanceSet", json!({})), "tesSUCCESS"), Ok(()));
    }

    /// rippled 3.5.0 MPTInvariant.cpp:220-231, InvariantsMPT_test.cpp:1726-1840 (testDeleteWithBalanceTwoHolders).
    #[test]
    fn an_mptoken_deleted_with_a_balance_fails_under_fix_cleanup_3_5_0() {
        let id = mptid(5, GW);
        let funded = |h: &AccountId| delete(tk(&id, h), token(&id, h, 100, 0, json!({})));
        let empty = |h: &AccountId| delete(tk(&id, h), token(&id, h, 0, 0, json!({})));
        let fix = with(MAINNET, &["fixCleanup3_5_0"]);
        let set = txn("AccountSet", json!({}));
        fails_with(vi(&fix, &[funded(&A1)], &[], &set, "tesSUCCESS"), "deleted with non-zero balance");
        // Two holders erased, the funded one visited first or last.
        fails_with(vi(&fix, &[funded(&A1), empty(&A2)], &[], &set, "tesSUCCESS"), "deleted with non-zero balance");
        fails_with(vi(&fix, &[empty(&A2), funded(&A1)], &[], &set, "tesSUCCESS"), "deleted with non-zero balance");
        // fixCleanup3_5_0 without fixCleanup3_2_0: the two are independent.
        fails_with(vi(&["MPTokensV1", "fixCleanup3_5_0"], &[funded(&A1)], &[], &set, "tesSUCCESS"), "deleted with non-zero balance");
        // Whatever the result.
        fails_with(vi(&fix, &[funded(&A1)], &[], &set, "tecKILLED"), "deleted with non-zero balance");
        // Without the fix: the holder's own MPTokenAuthorize deleting a funded token passes this check.
        let auth = txn("MPTokenAuthorize", json!({}));
        assert_eq!(vi(MAINNET, &[funded(&A1)], &[], &auth, "tesSUCCESS"), Ok(()));
        fails_with(vi(&fix, &[funded(&A1)], &[], &auth, "tesSUCCESS"), "deleted with non-zero balance");
        assert_eq!(vi(&fix, &[empty(&A1)], &[], &auth, "tesSUCCESS"), Ok(()));
    }

    /// rippled 3.5.0 MPTInvariant.cpp:353-358, InvariantsMPT_test.cpp:972-1010: with LendingProtocol, LoanBrokerDelete
    /// may create one MPToken and delete one under fixCleanup3_5_0; before it, created + deleted <= 1.
    #[test]
    fn loan_broker_delete_cap_under_fix_cleanup_3_5_0() {
        let id = mptid(5, GW);
        let c = |h: &AccountId| create(tk(&id, h), token(&id, h, 0, 0, json!({})));
        let d = |h: &AccountId| delete(tk(&id, h), token(&id, h, 0, 0, json!({})));
        let lend = with(MAINNET, &["SingleAssetVault", "LendingProtocol"]);
        let fix = with(&lend, &["fixCleanup3_5_0"]);
        let lbd = txn("LoanBrokerDelete", json!({}));
        assert_eq!(vi(&fix, &[c(&A1), d(&A2)], &[], &lbd, "tesSUCCESS"), Ok(()));
        assert_eq!(vi(&fix, &[c(&A1)], &[], &lbd, "tesSUCCESS"), Ok(()));
        fails_with(vi(&fix, &[c(&A1), c(&A2)], &[], &lbd, "tesSUCCESS"), "bad number mptokens");
        fails_with(vi(&fix, &[d(&A1), d(&A2)], &[], &lbd, "tesSUCCESS"), "bad number mptokens");
        fails_with(vi(&lend, &[c(&A1), d(&A2)], &[], &lbd, "tesSUCCESS"), "bad number mptokens");
        assert_eq!(vi(&lend, &[c(&A1)], &[], &lbd, "tesSUCCESS"), Ok(()));
    }

    #[test]
    fn amm_withdraw_and_clawback_caps_under_mptokens_v2() {
        let id = mptid(5, GW);
        let c = |h: &AccountId| create(tk(&id, h), token(&id, h, 1, 0, json!({})));
        let d = |h: &AccountId| delete(tk(&id, h), token(&id, h, 0, 0, json!({})));
        let v2 = with(MAINNET, &["MPTokensV2"]);
        let wd = txn("AMMWithdraw", json!({}));
        assert_eq!(vi(&v2, &[c(&A1), c(&A2)], &[], &wd, "tesSUCCESS"), Ok(()));
        fails_with(vi(&v2, &[c(&A1), c(&A2), c(&A3)], &[], &wd, "tesSUCCESS"), "created/deleted bad number of mptokens");
        fails_with(vi(&v2, &[d(&A1), d(&A2), d(&A3)], &[], &txn("AMMClawback", json!({})), "tesSUCCESS"), "bad number");
        let by_issuer = txn("AMMWithdraw", json!({"Holder": hx(&A2)}));
        fails_with(vi(&v2, &[c(&A1)], &[], &by_issuer, "tesSUCCESS"), "submitted by issuer");
        // Without MPTokensV2 (and without LendingProtocol) no cap applies to a MayAuthorizeMpt type.
        assert_eq!(vi(MAINNET, &[c(&A1), c(&A2), c(&A3)], &[], &wd, "tesSUCCESS"), Ok(()));
    }

    #[test]
    fn lending_caps_with_and_without_fix_cleanup_3_4_0() {
        let id = mptid(5, GW);
        let c = |h: &AccountId| create(tk(&id, h), token(&id, h, 0, 0, json!({})));
        let d = |h: &AccountId| delete(tk(&id, h), token(&id, h, 0, 0, json!({})));
        let lend = with(MAINNET, &["SingleAssetVault", "LendingProtocol"]);
        let loan = txn("LoanSet", json!({}));
        assert_eq!(vi(&lend, &[c(&A1), c(&A2)], &[], &loan, "tesSUCCESS"), Ok(()));
        fails_with(vi(&lend, &[c(&A1), c(&A2), c(&A3)], &[], &loan, "tesSUCCESS"), "bad number mptokens");
        fails_with(vi(&lend, &[d(&A1)], &[], &loan, "tesSUCCESS"), "bad number mptokens");
        let vw = txn("VaultWithdraw", json!({}));
        assert_eq!(vi(&lend, &[c(&A1), d(&A2)], &[], &vw, "tesSUCCESS"), Ok(()));
        fails_with(vi(&lend, &[c(&A1), c(&A2)], &[], &vw, "tesSUCCESS"), "bad number mptokens");
        // Before fixCleanup3_4_0 every MayAuthorizeMpt type is capped at one creation or deletion.
        let old: Vec<&str> = vec!["MPTokensV1", "fixCleanup3_2_0", "SingleAssetVault", "LendingProtocol"];
        assert_eq!(vi(&old, &[c(&A1)], &[], &loan, "tesSUCCESS"), Ok(()));
        fails_with(vi(&old, &[c(&A1), c(&A2)], &[], &loan, "tesSUCCESS"), "bad number mptokens");
    }

    #[test]
    fn reference_holding_is_set_only_by_vault_create() {
        let id = mptid(5, GW);
        let with_ref = issuance(&id, 0, 0, json!({"ReferenceHolding": "11".repeat(32)}));
        let t = txn("MPTokenIssuanceCreate", json!({}));
        fails_with(vi(MAINNET, &[create(ik(&id), with_ref.clone())], &[], &t, "tesSUCCESS"), "by a non-VaultCreate");
        assert_eq!(vi(&["MPTokensV1"], &[create(ik(&id), with_ref.clone())], &[], &t, "tesSUCCESS"), Ok(()));
        let vc = txn("VaultCreate", json!({}));
        assert_eq!(vi(MAINNET, &[create(ik(&id), with_ref)], &[], &vc, "tesSUCCESS"), Ok(()));
    }

    #[test]
    fn reference_holding_never_changes() {
        let id = mptid(5, GW);
        let a = issuance(&id, 0, 0, json!({"ReferenceHolding": "11".repeat(32)}));
        let b = issuance(&id, 0, 0, json!({"ReferenceHolding": "22".repeat(32)}));
        let none = issuance(&id, 0, 0, json!({}));
        let t = txn("MPTokenIssuanceSet", json!({}));
        fails_with(vi(MAINNET, &[modify(ik(&id), a.clone(), b.clone())], &[], &t, "tesSUCCESS"), "was modified");
        fails_with(vi(MAINNET, &[modify(ik(&id), a.clone(), none.clone())], &[], &t, "tesSUCCESS"), "was modified");
        fails_with(vi(MAINNET, &[modify(ik(&id), none, a.clone())], &[], &t, "tesSUCCESS"), "was modified");
        assert_eq!(vi(MAINNET, &[modify(ik(&id), a.clone(), merge(a.clone(), json!({"Flags": 1})))], &[], &t, "tesSUCCESS"), Ok(()));
        assert_eq!(vi(&["MPTokensV1"], &[modify(ik(&id), a, b)], &[], &t, "tesSUCCESS"), Ok(()));
    }

    #[test]
    fn vault_pseudo_holdings_are_deleted_only_by_vault_delete() {
        let id = mptid(5, GW);
        let pseudo_root = (rk(&PSEUDO), root(&PSEUDO, json!({"VaultID": "AB".repeat(32), "Sequence": 0})));
        let tok = delete(tk(&id, &PSEUDO), token(&id, &PSEUDO, 0, 0, json!({})));
        let auth = txn("MPTokenAuthorize", json!({}));
        fails_with(vi(MAINNET, &[tok.clone()], &[pseudo_root.clone()], &auth, "tesSUCCESS"), "vault pseudo-account holding");
        assert_eq!(vi(&["MPTokensV1"], &[tok.clone()], &[pseudo_root.clone()], &auth, "tesSUCCESS"), Ok(()));
        let share = mptid(1, PSEUDO);
        let vd = txn("VaultDelete", json!({}));
        let share_del = delete(ik(&share), issuance(&share, 0, 0, json!({})));
        assert_eq!(vi(MAINNET, &[tok, share_del], &[pseudo_root.clone()], &vd, "tesSUCCESS"), Ok(()));
        // A trust line whose high side is the vault pseudo-account.
        let line = json!({
            "LedgerEntryType": "RippleState", "Flags": 0,
            "Balance": {"currency": "USD", "issuer": hx(&[0; 20]), "value": "0"},
            "LowLimit": {"currency": "USD", "issuer": hx(&A1), "value": "0"},
            "HighLimit": {"currency": "USD", "issuer": hx(&PSEUDO), "value": "0"},
        });
        let ts = txn("TrustSet", json!({}));
        let lk = Hash256([0x77; 32]);
        fails_with(vi(MAINNET, &[delete(lk, line.clone())], &[pseudo_root], &ts, "tesSUCCESS"), "vault pseudo-account holding");
        assert_eq!(vi(MAINNET, &[delete(lk, line)], &[], &ts, "tesSUCCESS"), Ok(()));
    }

    /// AlphaNet: a vault's manager sells all of what it bought, but not the last of the vault's own asset.
    #[test]
    fn a_managers_trade_may_end_a_position() {
        let (own, bought) = (mptid(5, GW), mptid(6, GW));
        let vault = (Hash256([0xAB; 32]), json!({"LedgerEntryType": "Vault", "Asset": {"mpt_issuance_id": hx(&own)}}));
        let extra = [(rk(&PSEUDO), root(&PSEUDO, json!({"VaultID": "AB".repeat(32), "Sequence": 0}))), vault];
        let on: Vec<&str> = MAINNET.iter().copied().chain(["ManagedVault"]).collect();
        let sale = txn("VaultTrade", json!({}));
        let gone = |id: &MptId| [delete(tk(id, &PSEUDO), token(id, &PSEUDO, 0, 0, json!({})))];
        assert_eq!(vi(&on, &gone(&bought), &extra, &sale, "tesSUCCESS"), Ok(()));
        fails_with(vi(&on, &gone(&own), &extra, &sale, "tesSUCCESS"), "vault pseudo-account holding");
        fails_with(vi(MAINNET, &gone(&bought), &extra, &sale, "tesSUCCESS"), "vault pseudo-account holding");
        // The same on trust lines, from the line's low side and from its high side.
        let vault_usd = |currency: &str| (Hash256([0xAB; 32]), json!({"LedgerEntryType": "Vault", "Asset": {"currency": currency, "issuer": hx(&GW)}}));
        let line = |low: &AccountId, high: &AccountId| {
            let side = |a: &AccountId| json!({"currency": "USD", "issuer": hx(a), "value": "0"});
            [delete(Hash256([0x77; 32]), json!({"LedgerEntryType": "RippleState", "Flags": 0, "Balance": side(&[0; 20]), "LowLimit": side(low), "HighLimit": side(high)}))]
        };
        for touched in [line(&PSEUDO, &GW), line(&GW, &PSEUDO)] {
            let with_vault = |currency: &str| [extra[0].clone(), vault_usd(currency)];
            assert_eq!(vi(&on, &touched, &with_vault("EUR"), &sale, "tesSUCCESS"), Ok(()));
            fails_with(vi(&on, &touched, &with_vault("USD"), &sale, "tesSUCCESS"), "vault pseudo-account holding");
        }
    }

    // -----------------------------------------------------------------------------------------------------------
    // ValidMPTBalanceChanges
    // -----------------------------------------------------------------------------------------------------------

    fn vb(amend: &[&str], touches: &[Touch], t: &TxFields, result: &str) -> Result<(), String> {
        check::<ValidMPTBalanceChanges>(amend, touches, &[], t, result)
    }

    fn pay() -> TxFields {
        txn("Payment", json!({}))
    }

    #[test]
    fn balance_mint_burn_and_holder_transfer_add_up() {
        let id = mptid(5, GW);
        let i = |o: u64| issuance(&id, 0, o, json!({"MaximumAmount": "1000"}));
        let t = |h: &AccountId, a: u64| token(&id, h, a, 0, json!({}));
        // Issuer pays A1 10.
        let mint = [modify(ik(&id), i(100), i(110)), modify(tk(&id, &A1), t(&A1, 0), t(&A1, 10))];
        assert_eq!(vb(MAINNET, &mint, &pay(), "tesSUCCESS"), Ok(()));
        // A1 pays A2 10 with a transfer fee of 1, which the issuer burns.
        let xfer = [
            modify(ik(&id), i(110), i(109)),
            modify(tk(&id, &A1), t(&A1, 50), t(&A1, 39)),
            modify(tk(&id, &A2), t(&A2, 0), t(&A2, 10)),
        ];
        assert_eq!(vb(MAINNET, &xfer, &pay(), "tesSUCCESS"), Ok(()));
        // Clawback of 5 from A1.
        let claw = [modify(ik(&id), i(110), i(105)), modify(tk(&id, &A1), t(&A1, 10), t(&A1, 5))];
        assert_eq!(vb(MAINNET, &claw, &txn("Clawback", json!({})), "tesSUCCESS"), Ok(()));
        // A new issuance and a new empty token; an empty token deleted.
        let fresh = [create(ik(&mptid(6, GW)), issuance(&mptid(6, GW), 0, 0, json!({}))), create(tk(&id, &A3), t(&A3, 0))];
        assert_eq!(vb(MAINNET, &fresh, &txn("MPTokenIssuanceCreate", json!({})), "tesSUCCESS"), Ok(()));
        assert_eq!(vb(MAINNET, &[delete(tk(&id, &A3), t(&A3, 0))], &txn("MPTokenAuthorize", json!({})), "tesSUCCESS"), Ok(()));
    }

    #[test]
    fn balance_escrow_lock_and_release_add_up() {
        let id = mptid(5, GW);
        let i = |o: u64, l: u64| issuance(&id, 0, o, if l == 0 { json!({}) } else { json!({"LockedAmount": l.to_string()}) });
        let t = |h: &AccountId, a: u64, l: u64| {
            token(&id, h, a, 0, if l == 0 { json!({}) } else { json!({"LockedAmount": l.to_string()}) })
        };
        let lock = [modify(ik(&id), i(100, 0), i(100, 10)), modify(tk(&id, &A1), t(&A1, 50, 0), t(&A1, 40, 10))];
        assert_eq!(vb(MAINNET, &lock, &txn("EscrowCreate", json!({})), "tesSUCCESS"), Ok(()));
        let to_holder = [
            modify(ik(&id), i(100, 10), i(100, 0)),
            modify(tk(&id, &A1), t(&A1, 40, 10), t(&A1, 40, 0)),
            modify(tk(&id, &A2), t(&A2, 0, 0), t(&A2, 10, 0)),
        ];
        assert_eq!(vb(MAINNET, &to_holder, &txn("EscrowFinish", json!({})), "tesSUCCESS"), Ok(()));
        let to_issuer = [modify(ik(&id), i(100, 10), i(90, 0)), modify(tk(&id, &A1), t(&A1, 40, 10), t(&A1, 40, 0))];
        assert_eq!(vb(MAINNET, &to_issuer, &txn("EscrowFinish", json!({})), "tesSUCCESS"), Ok(()));
    }

    #[test]
    fn balance_mismatch_fails_when_enforced() {
        let id = mptid(5, GW);
        // rippled's case: an issuance of 100 outstanding whose only holder has 90.
        let bad = [
            create(ik(&id), issuance(&id, 0, 100, json!({"MaximumAmount": "100"}))),
            create(tk(&id, &A2), token(&id, &A2, 90, 0, json!({}))),
        ];
        fails_with(vb(MAINNET, &bad, &pay(), "tesSUCCESS"), "invalid OutstandingAmount balance");
        fails_with(vb(&["MPTokensV1", "MPTokensV2"], &bad, &pay(), "tesSUCCESS"), "invalid OutstandingAmount balance");
        // Advisory only while neither MPTokensV2 nor fixCleanup3_4_0 is on.
        assert_eq!(vb(&["MPTokensV1", "fixCleanup3_2_0"], &bad, &pay(), "tesSUCCESS"), Ok(()));
        // A holder balance bumped with no OutstandingAmount change.
        let bump = [modify(tk(&id, &A1), token(&id, &A1, 100, 0, json!({})), token(&id, &A1, 101, 0, json!({})))];
        fails_with(vb(MAINNET, &bump, &pay(), "tesSUCCESS"), "invalid OutstandingAmount balance");
    }

    #[test]
    fn balance_overflow_fails() {
        let id = mptid(5, GW);
        let over_max = [create(ik(&id), issuance(&id, 0, 110, json!({"MaximumAmount": "100"})))];
        fails_with(vb(MAINNET, &over_max, &pay(), "tesSUCCESS"), "OutstandingAmount overflow");
        let over_cap = [create(ik(&id), issuance(&id, 0, MAX_MPT + 1, json!({})))];
        fails_with(vb(MAINNET, &over_cap, &pay(), "tesSUCCESS"), "OutstandingAmount overflow");
        let tok_over = [modify(
            tk(&id, &A1),
            token(&id, &A1, 1, 0, json!({})),
            token(&id, &A1, MAX_MPT, 0, json!({"LockedAmount": "1"})),
        )];
        fails_with(vb(MAINNET, &tok_over, &pay(), "tesSUCCESS"), "OutstandingAmount overflow");
        assert_eq!(vb(&["MPTokensV1"], &over_max, &pay(), "tesSUCCESS"), Ok(()));
    }

    #[test]
    fn balance_unchanged_on_failure_under_fix_cleanup_3_4_0() {
        let id = mptid(5, GW);
        let i = |o: u64| issuance(&id, 0, o, json!({}));
        let t = |a: u64| token(&id, &A1, a, 0, json!({}));
        let mint = [modify(ik(&id), i(100), i(110)), modify(tk(&id, &A1), t(50), t(60))];
        for code in ["tecKILLED", "tecINCOMPLETE", "tecEXPIRED"] {
            fails_with(vb(MAINNET, &mint, &pay(), code), "changed on failure");
        }
        // Before fixCleanup3_4_0 a tec is not looked at.
        assert_eq!(vb(&["MPTokensV1", "fixCleanup3_2_0"], &mint, &pay(), "tecKILLED"), Ok(()));
        // A plain tec (fee and sequence only) passes.
        let fee_only = [modify(rk(&A1), root(&A1, json!({})), root(&A1, json!({"Balance": "99999990", "Sequence": 6})))];
        assert_eq!(vb(MAINNET, &fee_only, &pay(), "tecPATH_DRY"), Ok(()));
    }

    #[test]
    fn balance_leaves_confidential_transactions_alone() {
        let id = mptid(5, GW);
        let bump = [modify(tk(&id, &A1), token(&id, &A1, 100, 0, json!({})), token(&id, &A1, 90, 0, json!({})))];
        assert_eq!(vb(MAINNET, &bump, &txn("ConfidentialMPTConvert", json!({})), "tesSUCCESS"), Ok(()));
    }

    // -----------------------------------------------------------------------------------------------------------
    // ValidConfidentialMPToken
    // -----------------------------------------------------------------------------------------------------------

    fn vc(touches: &[Touch], extra: &[(Hash256, Value)], t: &TxFields, result: &str) -> Result<(), String> {
        check::<ValidConfidentialMPToken>(&["MPTokensV1", "ConfidentialTransfer"], touches, extra, t, result)
    }

    const PRIV: u32 = LSF_MPT_CAN_HOLD_CONFIDENTIAL_BALANCE;

    /// `kLatticeMaxAdds` (AlphaNet).
    #[test]
    fn an_encrypted_balance_takes_twenty_three_additions() {
        let id = mptid(5, GW);
        let held = |adds: u32| token(&id, &A1, 100, 0, json!({"ConfidentialAdds": adds}));
        let to = |adds: u32| vc(&[modify(tk(&id, &A1), held(0), held(adds))], &[(ik(&id), issuance(&id, 100, 0, json!({})))], &pay(), "tesSUCCESS");
        assert_eq!(to(23), Ok(()));
        fails_with(to(24), "than its noise allows");
    }

    fn enc(spending: &str, version: u32) -> Value {
        json!({"ConfidentialBalanceInbox": "AA", "ConfidentialBalanceSpending": spending,
               "IssuerEncryptedBalance": "CC", "ConfidentialBalanceVersion": version})
    }

    #[test]
    fn confidential_public_traffic_passes() {
        let id = mptid(5, GW);
        let mint = [
            modify(ik(&id), issuance(&id, 0, 100, json!({})), issuance(&id, 0, 110, json!({}))),
            modify(tk(&id, &A1), token(&id, &A1, 0, 0, json!({})), token(&id, &A1, 10, 0, json!({}))),
        ];
        assert_eq!(vc(&mint, &[], &pay(), "tesSUCCESS"), Ok(()));
        // Anything goes on a failure.
        let bad = [create(ik(&id), issuance(&id, 0, 10, json!({"ConfidentialOutstandingAmount": "20"})))];
        assert_eq!(vc(&bad, &[], &pay(), "tecKILLED"), Ok(()));
    }

    #[test]
    fn confidential_token_deleted_with_balance_while_coa_is_up() {
        let id = mptid(5, GW);
        let del = [delete(tk(&id, &A1), token(&id, &A1, 0, 0, enc("BB", 1)))];
        let iss_coa = (ik(&id), issuance(&id, PRIV, 100, json!({"ConfidentialOutstandingAmount": "100"})));
        fails_with(vc(&del, &[iss_coa], &txn("MPTokenAuthorize", json!({})), "tesSUCCESS"), "deleted with encrypted fields");
        let iss_zero = (ik(&id), issuance(&id, PRIV, 100, json!({})));
        assert_eq!(vc(&del, &[iss_zero], &txn("MPTokenAuthorize", json!({})), "tesSUCCESS"), Ok(()));
        // The issuance is gone: nothing to check (rippled's "Skipping Deleted MPTs").
        assert_eq!(vc(&del, &[], &txn("MPTokenAuthorize", json!({})), "tesSUCCESS"), Ok(()));
    }

    /// rippled 3.5.0 MPTInvariant.cpp:625-635, :763-776: before fixCleanup3_5_0 an MPToken deleted holding a PUBLIC
    /// balance trips the COA gate like an encrypted one; the fix moves that check to ValidMPTIssuance, so only
    /// encrypted state counts here.
    #[test]
    fn confidential_public_balance_leg_retired_by_fix_cleanup_3_5_0() {
        let id = mptid(5, GW);
        let iss_coa = (ik(&id), issuance(&id, PRIV, 100, json!({"ConfidentialOutstandingAmount": "100"})));
        let public = [delete(tk(&id, &A1), token(&id, &A1, 7, 0, json!({})))];
        let auth = txn("MPTokenAuthorize", json!({}));
        let off = ["MPTokensV1", "ConfidentialTransfer"];
        let on = ["MPTokensV1", "ConfidentialTransfer", "fixCleanup3_5_0"];
        fails_with(check::<ValidConfidentialMPToken>(&off, &public, &[iss_coa.clone()], &auth, "tesSUCCESS"), "deleted with encrypted fields");
        assert_eq!(check::<ValidConfidentialMPToken>(&on, &public, &[iss_coa.clone()], &auth, "tesSUCCESS"), Ok(()));
        // A public-balance sibling must not mask an encrypted one, in either order, with the fix.
        let enc_del = delete(tk(&id, &A2), token(&id, &A2, 0, 0, enc("BB", 1)));
        for touches in [[public[0].clone(), enc_del.clone()], [enc_del.clone(), public[0].clone()]] {
            fails_with(check::<ValidConfidentialMPToken>(&on, &touches, &[iss_coa.clone()], &auth, "tesSUCCESS"), "deleted with encrypted fields");
        }
    }

    /// rippled 3.5.0 MPTInvariant.cpp:37-45: ConfidentialMPTMirrorUpdate and ConfidentialMPTHolderKeyUpdate join the
    /// confidential types (they exist only under ConfidentialMPTKeyRotation), so neither may move a public balance.
    #[test]
    fn confidential_key_rotation_types_join_the_list() {
        let id = mptid(5, GW);
        let iss = (ik(&id), issuance(&id, PRIV, 100, json!({})));
        let moved = [modify(tk(&id, &A1), token(&id, &A1, 100, 0, json!({})), token(&id, &A1, 90, 0, json!({})))];
        for ty in ["ConfidentialMPTMirrorUpdate", "ConfidentialMPTHolderKeyUpdate"] {
            let t = txn(ty, json!({}));
            let rotation = ["MPTokensV1", "ConfidentialTransfer", "ConfidentialMPTKeyRotation"];
            fails_with(check::<ValidConfidentialMPToken>(&rotation, &moved, &[iss.clone()], &t, "tesSUCCESS"), "MPTAmount changed");
            assert_eq!(check::<ValidConfidentialMPToken>(&["MPTokensV1", "ConfidentialTransfer"], &moved, &[iss.clone()], &t, "tesSUCCESS"), Ok(()));
            // ValidMPTBalanceChanges skips the confidential types, the new ones included.
            let unbalanced = [modify(tk(&id, &A1), token(&id, &A1, 100, 0, json!({})), token(&id, &A1, 90, 0, json!({})))];
            assert_eq!(check::<ValidMPTBalanceChanges>(&with(MAINNET, &rotation), &unbalanced, &[], &t, "tesSUCCESS"), Ok(()));
        }
    }

    #[test]
    fn confidential_field_consistency_coa_and_privacy_flag() {
        let id = mptid(5, GW);
        let iss = (ik(&id), issuance(&id, PRIV, 100, json!({})));
        let before = token(&id, &A1, 100, 0, json!({}));
        let missing_spending = token(&id, &A1, 100, 0, json!({"ConfidentialBalanceInbox": "AA", "IssuerEncryptedBalance": "CC"}));
        fails_with(vc(&[modify(tk(&id, &A1), before.clone(), missing_spending)], &[iss.clone()], &pay(), "tesSUCCESS"), "existence inconsistency");
        let auditor_only = token(&id, &A1, 100, 0, json!({"AuditorEncryptedBalance": "DD"}));
        fails_with(vc(&[modify(tk(&id, &A1), before.clone(), auditor_only)], &[iss.clone()], &pay(), "tesSUCCESS"), "existence inconsistency");
        let coa = [modify(ik(&id), issuance(&id, PRIV, 100, json!({})), issuance(&id, PRIV, 100, json!({"ConfidentialOutstandingAmount": "101"})))];
        fails_with(vc(&coa, &[], &pay(), "tesSUCCESS"), "exceeds total outstanding");
        // Encrypted fields added on an issuance without the privacy flag.
        let no_priv = (ik(&id), issuance(&id, 0, 100, json!({})));
        let filled = token(&id, &A1, 100, 0, enc("BB", 1));
        let conv = txn("ConfidentialMPTMergeInbox", json!({}));
        fails_with(vc(&[modify(tk(&id, &A1), before.clone(), filled.clone())], &[no_priv], &conv, "tesSUCCESS"), "lsfMPTCanHoldConfidentialBalance");
        assert_eq!(vc(&[modify(tk(&id, &A1), before, filled)], &[iss], &conv, "tesSUCCESS"), Ok(()));
    }

    #[test]
    fn confidential_convert_and_clawback_conserve() {
        let id = mptid(5, GW);
        let i = |oa: u64, coa: u64| {
            issuance(&id, PRIV, oa, if coa == 0 { json!({}) } else { json!({"ConfidentialOutstandingAmount": coa.to_string()}) })
        };
        let t0 = token(&id, &A1, 100, 0, json!({}));
        let t90 = token(&id, &A1, 90, 0, enc("BB", 1));
        let conv = txn("ConfidentialMPTConvert", json!({}));
        // Convert 10: public -10, COA +10, OA unchanged.
        let ok = [modify(ik(&id), i(100, 0), i(100, 10)), modify(tk(&id, &A1), t0.clone(), t90.clone())];
        assert_eq!(vc(&ok, &[], &conv, "tesSUCCESS"), Ok(()));
        let no_debit = [modify(ik(&id), i(100, 0), i(100, 10)), modify(tk(&id, &A1), t0, token(&id, &A1, 100, 0, enc("BB", 1)))];
        fails_with(vc(&no_debit, &[], &conv, "tesSUCCESS"), "Token conservation violation");
        // Confidential clawback of 10: COA -10 and OA -10.
        let t_claw = token(&id, &A1, 90, 0, enc("B2", 2));
        let claw = [modify(ik(&id), i(100, 10), i(90, 0)), modify(tk(&id, &A1), t90, t_claw)];
        // COA absent after (zero is omitted): rippled sees only the before value, delta -10.
        assert_eq!(vc(&claw, &[], &txn("ConfidentialMPTClawback", json!({})), "tesSUCCESS"), Ok(()));
    }

    #[test]
    fn confidential_send_moves_no_public_balance() {
        let id = mptid(5, GW);
        let iss = (ik(&id), issuance(&id, PRIV, 100, json!({"ConfidentialOutstandingAmount": "50"})));
        let send = txn("ConfidentialMPTSend", json!({}));
        let a = token(&id, &A1, 50, 0, enc("B1", 1));
        let ok = [modify(tk(&id, &A1), a.clone(), token(&id, &A1, 50, 0, enc("B2", 2)))];
        assert_eq!(vc(&ok, &[iss.clone()], &send, "tesSUCCESS"), Ok(()));
        let public = [modify(tk(&id, &A1), a.clone(), token(&id, &A1, 40, 0, enc("B2", 2)))];
        fails_with(vc(&public, &[iss.clone()], &send, "tesSUCCESS"), "MPTAmount changed");
        let oa = [modify(ik(&id), iss.1.clone(), merge(iss.1.clone(), json!({"OutstandingAmount": "90"})))];
        fails_with(vc(&oa, &[], &send, "tesSUCCESS"), "OutstandingAmount changed");
        // The spending balance changed but its version did not.
        let stale = [modify(tk(&id, &A1), a, token(&id, &A1, 50, 0, enc("B2", 1)))];
        fails_with(vc(&stale, &[iss], &send, "tesSUCCESS"), "sfConfidentialBalanceVersion not updated");
    }

    // -----------------------------------------------------------------------------------------------------------
    // ValidMPTTransfer
    // -----------------------------------------------------------------------------------------------------------

    fn vt(amend: &[&str], touches: &[Touch], extra: &[(Hash256, Value)], t: &TxFields, result: &str) -> Result<(), String> {
        check::<ValidMPTTransfer>(amend, touches, extra, t, result)
    }

    /// A1 sends 10 to A2 of MPT (5, GW) issued with `iflags`; A2's token carries `a2flags`.
    fn holder_transfer(iflags: u32, a2flags: u32) -> (MptId, Vec<Touch>, Vec<(Hash256, Value)>) {
        let id = mptid(5, GW);
        let touches = vec![
            modify(tk(&id, &A1), token(&id, &A1, 100, LSF_MPT_AUTHORIZED, json!({})), token(&id, &A1, 90, LSF_MPT_AUTHORIZED, json!({}))),
            modify(tk(&id, &A2), token(&id, &A2, 0, a2flags, json!({})), token(&id, &A2, 10, a2flags, json!({}))),
        ];
        let extra = vec![(ik(&id), issuance(&id, iflags, 100, json!({}))), (rk(&A1), root(&A1, json!({}))), (rk(&A2), root(&A2, json!({}))), (rk(&GW), root(&GW, json!({})))];
        (id, touches, extra)
    }

    #[test]
    fn transfer_between_holders_needs_can_transfer() {
        let (_, t, x) = holder_transfer(LSF_MPT_CAN_TRANSFER, 0);
        assert_eq!(vt(MAINNET, &t, &x, &pay(), "tesSUCCESS"), Ok(()));
        let (_, t, x) = holder_transfer(0, 0);
        fails_with(vt(MAINNET, &t, &x, &pay(), "tesSUCCESS"), "does not allow transfers");
        fails_with(vt(&["MPTokensV1", "MPTokensV2"], &t, &x, &pay(), "tesSUCCESS"), "does not allow transfers");
        // Advisory with both gates off.
        assert_eq!(vt(&["MPTokensV1", "fixCleanup3_2_0"], &t, &x, &pay(), "tesSUCCESS"), Ok(()));
        // AMMWithdraw always waives CanTransfer; AMMClawback overrides everything.
        assert_eq!(vt(MAINNET, &t, &x, &txn("AMMWithdraw", json!({})), "tesSUCCESS"), Ok(()));
        assert_eq!(vt(MAINNET, &t, &x, &txn("AMMClawback", json!({})), "tesSUCCESS"), Ok(()));
        // VaultWithdraw waives it only with fixCleanup3_2_0.
        let vw = txn("VaultWithdraw", json!({}));
        assert_eq!(vt(MAINNET, &t, &x, &vw, "tesSUCCESS"), Ok(()));
        fails_with(vt(&["MPTokensV1", "fixCleanup3_4_0"], &t, &x, &vw, "tesSUCCESS"), "does not allow transfers");
    }

    #[test]
    fn transfer_one_sided_moves_need_nothing() {
        // Issuer pays A2, A1 pays the issuer: one side only, no transfer between holders.
        let id = mptid(5, GW);
        let extra = [(ik(&id), issuance(&id, LSF_MPT_LOCKED, 100, json!({})))];
        let mint = [modify(tk(&id, &A2), token(&id, &A2, 0, 0, json!({})), token(&id, &A2, 10, 0, json!({})))];
        assert_eq!(vt(MAINNET, &mint, &extra, &pay(), "tesSUCCESS"), Ok(()));
        let burn = [modify(tk(&id, &A1), token(&id, &A1, 10, 0, json!({})), token(&id, &A1, 0, 0, json!({})))];
        assert_eq!(vt(MAINNET, &burn, &extra, &pay(), "tesSUCCESS"), Ok(()));
    }

    #[test]
    fn transfer_dex_needs_can_trade() {
        let (id, t, x) = holder_transfer(LSF_MPT_CAN_TRANSFER, 0);
        let amt = json!({"mpt_issuance_id": hx(&id), "value": "10"});
        let direct = txn("Payment", json!({"Amount": amt.clone(), "SendMax": amt.clone()}));
        assert_eq!(vt(MAINNET, &t, &x, &direct, "tesSUCCESS"), Ok(()));
        let cross = txn("Payment", json!({"Amount": amt.clone(), "SendMax": "1000000"}));
        fails_with(vt(MAINNET, &t, &x, &cross, "tesSUCCESS"), "does not allow trading");
        fails_with(vt(MAINNET, &t, &x, &txn("OfferCreate", json!({})), "tesSUCCESS"), "does not allow trading");
        let (_, t, x) = holder_transfer(LSF_MPT_CAN_TRANSFER | LSF_MPT_CAN_TRADE, 0);
        assert_eq!(vt(MAINNET, &t, &x, &cross, "tesSUCCESS"), Ok(()));
    }

    #[test]
    fn transfer_refuses_locked_holders_and_issuances() {
        let (_, t, x) = holder_transfer(LSF_MPT_CAN_TRANSFER, LSF_MPT_LOCKED);
        fails_with(vt(MAINNET, &t, &x, &pay(), "tesSUCCESS"), "is frozen");
        let (_, t, x) = holder_transfer(LSF_MPT_CAN_TRANSFER | LSF_MPT_LOCKED, 0);
        fails_with(vt(MAINNET, &t, &x, &pay(), "tesSUCCESS"), "is frozen");
        // A2's token locked by this same transaction (only the after-state has the flag) is seen: the helpers read
        // the post-transaction sandbox, not the base.
        let (id, mut t, x) = holder_transfer(LSF_MPT_CAN_TRANSFER, 0);
        t[1] = modify(tk(&id, &A2), token(&id, &A2, 0, 0, json!({})), token(&id, &A2, 10, LSF_MPT_LOCKED, json!({})));
        fails_with(vt(MAINNET, &t, &x, &pay(), "tesSUCCESS"), "is frozen");
        // And unlocked by it: not frozen.
        t[1] = modify(tk(&id, &A2), token(&id, &A2, 0, LSF_MPT_LOCKED, json!({})), token(&id, &A2, 10, 0, json!({})));
        assert_eq!(vt(MAINNET, &t, &x, &pay(), "tesSUCCESS"), Ok(()));
    }

    #[test]
    fn transfer_refuses_unauthorized_holders() {
        let (_, t, x) = holder_transfer(LSF_MPT_CAN_TRANSFER | LSF_MPT_REQUIRE_AUTH, 0);
        fails_with(vt(MAINNET, &t, &x, &pay(), "tesSUCCESS"), "not authorized");
        let (_, t, x) = holder_transfer(LSF_MPT_CAN_TRANSFER | LSF_MPT_REQUIRE_AUTH, LSF_MPT_AUTHORIZED);
        assert_eq!(vt(MAINNET, &t, &x, &pay(), "tesSUCCESS"), Ok(()));
        // A pseudo-account (an AMM) needs no authorization.
        let (id, mut t, mut x) = holder_transfer(LSF_MPT_CAN_TRANSFER | LSF_MPT_REQUIRE_AUTH, 0);
        t[1] = modify(tk(&id, &PSEUDO), token(&id, &PSEUDO, 0, 0, json!({})), token(&id, &PSEUDO, 10, 0, json!({})));
        x.push((rk(&PSEUDO), root(&PSEUDO, json!({"AMMID": "CD".repeat(32)}))));
        assert_eq!(vt(MAINNET, &t, &x, &pay(), "tesSUCCESS"), Ok(()));
    }

    #[test]
    fn transfer_judges_a_deleted_token_by_its_flag_at_deletion() {
        let id = mptid(5, GW);
        let iflags = LSF_MPT_CAN_TRANSFER | LSF_MPT_REQUIRE_AUTH;
        let x = [(ik(&id), issuance(&id, iflags, 100, json!({})))];
        let a2 = modify(tk(&id, &A2), token(&id, &A2, 0, LSF_MPT_AUTHORIZED, json!({})), token(&id, &A2, 10, LSF_MPT_AUTHORIZED, json!({})));
        // A1 sends its last 10 and its token goes in the same transaction.
        let gone = |f: u32| (tk(&id, &A1), Some(token(&id, &A1, 10, f, json!({}))), Some(token(&id, &A1, 0, f, json!({}))), true);
        assert_eq!(vt(MAINNET, &[gone(LSF_MPT_AUTHORIZED), a2.clone()], &x, &pay(), "tesSUCCESS"), Ok(()));
        fails_with(vt(MAINNET, &[gone(0), a2], &x, &pay(), "tesSUCCESS"), "not authorized");
    }

    #[test]
    fn transfer_orphaned_tokens_can_only_go() {
        let id = mptid(5, GW);
        let z = token(&id, &A2, 0, 0, json!({}));
        let auth = txn("MPTokenAuthorize", json!({}));
        fails_with(vt(MAINNET, &[modify(tk(&id, &A2), z.clone(), token(&id, &A2, 10, 0, json!({})))], &[], &auth, "tesSUCCESS"), "orphaned MPToken balance changed");
        assert_eq!(vt(MAINNET, &[delete(tk(&id, &A2), z.clone())], &[], &auth, "tesSUCCESS"), Ok(()));
        // The same deletion on a failure is caught before the orphan branch.
        fails_with(vt(MAINNET, &[delete(tk(&id, &A2), z.clone())], &[], &auth, "tecEXPIRED"), "MPToken deleted on failure");
        assert_eq!(vt(&["MPTokensV1", "fixCleanup3_2_0"], &[delete(tk(&id, &A2), z)], &[], &auth, "tecEXPIRED"), Ok(()));
    }

    #[test]
    fn transfer_no_balance_moves_on_failure() {
        let (_, t, x) = holder_transfer(LSF_MPT_CAN_TRANSFER, 0);
        fails_with(vt(MAINNET, &t, &x, &pay(), "tecKILLED"), "balance changed on failure");
        // A lock within one holder is one-sided, still caught on a failure.
        let id = mptid(5, GW);
        let lock = [modify(tk(&id, &A1), token(&id, &A1, 100, 0, json!({})), token(&id, &A1, 90, 0, json!({"LockedAmount": "10"})))];
        let x = [(ik(&id), issuance(&id, LSF_MPT_CAN_TRANSFER, 100, json!({})))];
        assert_eq!(vt(MAINNET, &lock, &x, &pay(), "tesSUCCESS"), Ok(()));
        fails_with(vt(MAINNET, &lock, &x, &pay(), "tecEXPIRED"), "balance changed on failure");
        // Before fixCleanup3_4_0 failures are not looked at this way.
        assert_eq!(vt(&["MPTokensV1", "MPTokensV2"], &lock, &x, &pay(), "tecEXPIRED"), Ok(()));
    }

    #[test]
    fn transfer_loan_default_exempts_the_broker_and_vault_from_freeze() {
        let id = mptid(5, GW);
        let broker: AccountId = [0x61; 20];
        let vault: AccountId = [0x62; 20];
        let (lk, bk, vk) = (Hash256([0x31; 32]), Hash256([0x32; 32]), Hash256([0x33; 32]));
        let x = vec![
            (ik(&id), issuance(&id, LSF_MPT_CAN_TRANSFER, 100, json!({}))),
            (lk, json!({"LedgerEntryType": "Loan", "LoanBrokerID": hx(&bk.0)})),
            (bk, json!({"LedgerEntryType": "LoanBroker", "VaultID": hx(&vk.0), "Account": hx(&broker)})),
            (vk, json!({"LedgerEntryType": "Vault", "Account": hx(&vault), "Asset": {"mpt_issuance_id": hx(&id)}})),
            (rk(&broker), root(&broker, json!({"LoanBrokerID": hx(&bk.0)}))),
            (rk(&vault), root(&vault, json!({"VaultID": hx(&vk.0)}))),
        ];
        let t = [
            modify(tk(&id, &broker), token(&id, &broker, 50, LSF_MPT_LOCKED, json!({})), token(&id, &broker, 40, LSF_MPT_LOCKED, json!({}))),
            modify(tk(&id, &vault), token(&id, &vault, 0, 0, json!({})), token(&id, &vault, 10, 0, json!({}))),
        ];
        let default = txn("LoanManage", json!({"LoanID": hx(&lk.0), "Flags": TF_LOAN_DEFAULT}));
        assert_eq!(vt(MAINNET, &t, &x, &default, "tesSUCCESS"), Ok(()));
        let other = txn("LoanManage", json!({"LoanID": hx(&lk.0), "Flags": 0}));
        fails_with(vt(MAINNET, &t, &x, &other, "tesSUCCESS"), "is frozen");
        // The exemption itself is fixCleanup3_4_0's; MPTokensV2 alone still enforces.
        fails_with(vt(&["MPTokensV1", "MPTokensV2"], &t, &x, &default, "tesSUCCESS"), "is frozen");
    }

    /// rippled 3.5.0 MPTInvariant.cpp:1026-1040: fixCleanup3_5_0 waives CanTransfer for the LoanManage default's
    /// own vault asset and for LoanBrokerDelete. Off: today's verdict (the issuance forbids transfers).
    #[test]
    fn transfer_can_transfer_waivers_of_fix_cleanup_3_5_0() {
        let fix = with(MAINNET, &["fixCleanup3_5_0"]);
        let (_, t, x) = holder_transfer(0, 0);
        let lbd = txn("LoanBrokerDelete", json!({}));
        fails_with(vt(MAINNET, &t, &x, &lbd, "tesSUCCESS"), "does not allow transfers");
        assert_eq!(vt(&fix, &t, &x, &lbd, "tesSUCCESS"), Ok(()));

        let id = mptid(5, GW);
        let broker: AccountId = [0x61; 20];
        let vault: AccountId = [0x62; 20];
        let (lk, bk, vk) = (Hash256([0x31; 32]), Hash256([0x32; 32]), Hash256([0x33; 32]));
        let chain = |asset: Value| {
            vec![
                (ik(&id), issuance(&id, 0, 100, json!({}))),
                (lk, json!({"LedgerEntryType": "Loan", "LoanBrokerID": hx(&bk.0)})),
                (bk, json!({"LedgerEntryType": "LoanBroker", "VaultID": hx(&vk.0), "Account": hx(&broker)})),
                (vk, json!({"LedgerEntryType": "Vault", "Account": hx(&vault), "Asset": asset})),
                (rk(&broker), root(&broker, json!({"LoanBrokerID": hx(&bk.0)}))),
                (rk(&vault), root(&vault, json!({"VaultID": hx(&vk.0)}))),
            ]
        };
        let t = [
            modify(tk(&id, &broker), token(&id, &broker, 50, 0, json!({})), token(&id, &broker, 40, 0, json!({}))),
            modify(tk(&id, &vault), token(&id, &vault, 0, 0, json!({})), token(&id, &vault, 10, 0, json!({}))),
        ];
        let x = chain(json!({"mpt_issuance_id": hx(&id)}));
        let default = txn("LoanManage", json!({"LoanID": hx(&lk.0), "Flags": TF_LOAN_DEFAULT}));
        fails_with(vt(MAINNET, &t, &x, &default, "tesSUCCESS"), "does not allow transfers");
        assert_eq!(vt(&fix, &t, &x, &default, "tesSUCCESS"), Ok(()));
        // Not a default, or a vault on another asset: no waiver.
        let other = txn("LoanManage", json!({"LoanID": hx(&lk.0), "Flags": 0}));
        fails_with(vt(&fix, &t, &x, &other, "tesSUCCESS"), "does not allow transfers");
        let x = chain(json!({"mpt_issuance_id": hx(&mptid(6, GW))}));
        fails_with(vt(&fix, &t, &x, &default, "tesSUCCESS"), "does not allow transfers");
    }

    #[test]
    fn transfer_of_vault_shares_follows_the_underlying_freeze() {
        // A vault on GW's USD; its pseudo-account PSEUDO issues the shares A1 and A2 hold.
        let share = mptid(1, PSEUDO);
        let vk = Hash256([0x44; 32]);
        let usd = crate::tx::offer::amount_currency20(&json!({"currency": "USD"})).unwrap();
        let line_key = keylet::ripple_state_key(&PSEUDO, &GW, &usd);
        let line = |flags: u32| {
            json!({"LedgerEntryType": "RippleState", "Flags": flags,
                   "Balance": {"currency": "USD", "issuer": hx(&[0; 20]), "value": "200"},
                   "LowLimit": {"currency": "USD", "issuer": hx(&PSEUDO), "value": "0"},
                   "HighLimit": {"currency": "USD", "issuer": hx(&GW), "value": "0"}})
        };
        let x = |line_flags: u32| {
            vec![
                (ik(&share), issuance(&share, LSF_MPT_CAN_TRANSFER, 200, json!({}))),
                (rk(&PSEUDO), root(&PSEUDO, json!({"VaultID": hx(&vk.0), "Sequence": 0}))),
                (vk, json!({"LedgerEntryType": "Vault", "Account": hx(&PSEUDO), "Asset": {"currency": "USD", "issuer": hx(&GW)},
                            "ShareMPTID": hx(&share)})),
                (rk(&GW), root(&GW, json!({}))),
                (rk(&A1), root(&A1, json!({}))),
                (rk(&A2), root(&A2, json!({}))),
                (line_key, line(line_flags)),
            ]
        };
        let t = [
            modify(tk(&share, &A1), token(&share, &A1, 100, 0, json!({})), token(&share, &A1, 90, 0, json!({}))),
            modify(tk(&share, &A2), token(&share, &A2, 100, 0, json!({})), token(&share, &A2, 110, 0, json!({}))),
        ];
        let sav = with(MAINNET, &["SingleAssetVault"]);
        const LSF_HIGH_FREEZE: u32 = 0x0080_0000; // GW is the high side.
        assert_eq!(vt(&sav, &t, &x(0), &pay(), "tesSUCCESS"), Ok(()));
        fails_with(vt(&sav, &t, &x(LSF_HIGH_FREEZE), &pay(), "tesSUCCESS"), "is frozen");
        // Without SingleAssetVault a share's underlying is not consulted.
        assert_eq!(vt(MAINNET, &t, &x(LSF_HIGH_FREEZE), &pay(), "tesSUCCESS"), Ok(()));
    }

    /// Run check `I` the way a Batch inner is checked: `earlier` is what the outer and the inners before it already
    /// changed (in the View's overlay, but NOT among this transaction's visited changes), `touches` this one's own.
    fn run_after<I: Invariant>(
        state: &LedgerState,
        earlier: &[(Hash256, Option<Value>)],
        touches: &[Touch],
        t: &TxFields,
        result: &str,
    ) -> Result<(), String> {
        let mut overlay: HashMap<Hash256, Option<Value>> = earlier.iter().cloned().collect();
        for (k, _, after, del) in touches {
            overlay.insert(*k, if *del { None } else { after.clone() });
        }
        let view = View::new(state, &overlay);
        let cx = Ctx { tx: t, result, fee_drops: 0, ledger_seq: 101, parent_close_time: Some(super::super::testkit::NOW), view: &view };
        let mut check = I::default();
        for (k, before, after, del) in touches {
            check.visit(&Change { key: k, is_delete: *del, before: before.as_ref(), after: after.as_ref() });
        }
        check.finalize(&cx)
    }

    /// Exercises `PostView::walk_mpt`: the object the freeze helper decides on (the vault pseudo-account's trust
    /// line) was changed by an EARLIER Batch inner, so it is in the overlay but not in this inner's changes. The
    /// helper must see the overlay's version, not the base's.
    #[test]
    fn transfer_sees_what_an_earlier_batch_inner_changed() {
        let share = mptid(1, PSEUDO);
        let vk = Hash256([0x44; 32]);
        let usd = crate::tx::offer::amount_currency20(&json!({"currency": "USD"})).unwrap();
        let line_key = keylet::ripple_state_key(&PSEUDO, &GW, &usd);
        const LSF_HIGH_FREEZE: u32 = 0x0080_0000; // GW is the high side.
        let line = |flags: u32| {
            json!({"LedgerEntryType": "RippleState", "Flags": flags,
                   "Balance": {"currency": "USD", "issuer": hx(&[0; 20]), "value": "200"},
                   "LowLimit": {"currency": "USD", "issuer": hx(&PSEUDO), "value": "0"},
                   "HighLimit": {"currency": "USD", "issuer": hx(&GW), "value": "0"}})
        };
        let t = [
            modify(tk(&share, &A1), token(&share, &A1, 100, 0, json!({})), token(&share, &A1, 90, 0, json!({}))),
            modify(tk(&share, &A2), token(&share, &A2, 100, 0, json!({})), token(&share, &A2, 110, 0, json!({}))),
        ];
        let base = |line_flags: u32| {
            ledger(
                &with(MAINNET, &["SingleAssetVault"]),
                &t,
                &[
                    (ik(&share), issuance(&share, LSF_MPT_CAN_TRANSFER, 200, json!({}))),
                    (rk(&PSEUDO), root(&PSEUDO, json!({"VaultID": hx(&vk.0), "Sequence": 0}))),
                    (vk, json!({"LedgerEntryType": "Vault", "Account": hx(&PSEUDO),
                                "Asset": {"currency": "USD", "issuer": hx(&GW)}, "ShareMPTID": hx(&share)})),
                    (rk(&GW), root(&GW, json!({}))),
                    (rk(&A1), root(&A1, json!({}))),
                    (rk(&A2), root(&A2, json!({}))),
                    (line_key, line(line_flags)),
                ],
            )
        };
        // An earlier inner froze the vault's line: this inner's share transfer is refused.
        let froze = [(line_key, Some(line(LSF_HIGH_FREEZE)))];
        fails_with(run_after::<ValidMPTTransfer>(&base(0), &froze, &t, &pay(), "tesSUCCESS"), "is frozen");
        // An earlier inner unfroze it: the transfer is fine, though the base still shows the freeze.
        let thawed = [(line_key, Some(line(0)))];
        assert_eq!(run_after::<ValidMPTTransfer>(&base(LSF_HIGH_FREEZE), &thawed, &t, &pay(), "tesSUCCESS"), Ok(()));
        // Control: with nothing earlier, the base decides.
        fails_with(run_after::<ValidMPTTransfer>(&base(LSF_HIGH_FREEZE), &[], &t, &pay(), "tesSUCCESS"), "is frozen");
    }

    /// The DomainID path of `requireAuth`: an MPToken holder lacking lsfMPTAuthorized is still authorized by an
    /// accepted credential the issuance's PermissionedDomain lists.
    #[test]
    fn transfer_authorizes_by_domain_credential() {
        let domain = Hash256([0x5D; 32]);
        let cred_issuer: AccountId = [0x70; 20];
        let ctype = "4B5943"; // "KYC"
        let ckey = crate::tx::credential::credential_key(&A2, &cred_issuer, &hex::decode(ctype).unwrap());
        let cred = |accepted: bool| {
            json!({"LedgerEntryType": "Credential", "Subject": hx(&A2), "Issuer": hx(&cred_issuer),
                   "CredentialType": ctype, "Flags": if accepted { 0x0001_0000 } else { 0 }})
        };
        let (id, t, mut x) = holder_transfer(LSF_MPT_CAN_TRANSFER | LSF_MPT_REQUIRE_AUTH, 0);
        x[0] = (ik(&id), issuance(&id, LSF_MPT_CAN_TRANSFER | LSF_MPT_REQUIRE_AUTH, 100, json!({"DomainID": hx(&domain.0)})));
        x.push((domain, json!({"LedgerEntryType": "PermissionedDomain", "Owner": hx(&cred_issuer), "Sequence": 1,
                               "AcceptedCredentials": [{"Credential": {"Issuer": hx(&cred_issuer), "CredentialType": ctype}}]})));
        let without = x.clone();
        x.push((ckey, cred(true)));
        // A2 (no lsfMPTAuthorized) holds the accepted credential: authorized.
        assert_eq!(vt(MAINNET, &t, &x, &pay(), "tesSUCCESS"), Ok(()));
        // No credential: the domain refuses and the token is not authorized.
        fails_with(vt(MAINNET, &t, &without, &pay(), "tesSUCCESS"), "not authorized");
        // Through the walk: the base credential is unaccepted; an earlier Batch inner (CredentialAccept) accepted it.
        let mut pending = without.clone();
        pending.push((ckey, cred(false)));
        let state = ledger(MAINNET, &t, &pending);
        fails_with(run_after::<ValidMPTTransfer>(&state, &[], &t, &pay(), "tesSUCCESS"), "not authorized");
        assert_eq!(run_after::<ValidMPTTransfer>(&state, &[(ckey, Some(cred(true)))], &t, &pay(), "tesSUCCESS"), Ok(()));
    }

    /// `pseudoAccountsBefore_`: a pseudo-account this same transaction erases is still judged a pseudo-account
    /// (exempt from authorization) by what it was before; the post-transaction view no longer has its root.
    #[test]
    fn transfer_judges_an_erased_pseudo_account_by_its_root_before() {
        let id = mptid(5, GW);
        let iflags = LSF_MPT_CAN_TRANSFER | LSF_MPT_REQUIRE_AUTH;
        let x = [(ik(&id), issuance(&id, iflags, 100, json!({})))];
        // The AMM pseudo-account (never authorized) pays out its last 10 to A2.
        let moves = [
            modify(tk(&id, &PSEUDO), token(&id, &PSEUDO, 10, 0, json!({})), token(&id, &PSEUDO, 0, 0, json!({}))),
            modify(tk(&id, &A2), token(&id, &A2, 0, LSF_MPT_AUTHORIZED, json!({})), token(&id, &A2, 10, LSF_MPT_AUTHORIZED, json!({}))),
        ];
        let amm_root = root(&PSEUDO, json!({"AMMID": "CD".repeat(32), "Sequence": 0}));
        let mut erased = moves.to_vec();
        erased.push(delete(rk(&PSEUDO), amm_root.clone()));
        assert_eq!(vt(MAINNET, &erased, &x, &pay(), "tesSUCCESS"), Ok(()));
        // Control: no root before and none after: not a pseudo-account, so unauthorized.
        fails_with(vt(MAINNET, &moves, &x, &pay(), "tesSUCCESS"), "not authorized");
        // A root that BECAME a pseudo-account in this transaction is judged by its before: not exempt.
        let mut became = moves.to_vec();
        became.push(modify(rk(&PSEUDO), root(&PSEUDO, json!({})), amm_root));
        fails_with(vt(MAINNET, &became, &x, &pay(), "tesSUCCESS"), "not authorized");
    }

    // -----------------------------------------------------------------------------------------------------------
    // Sponsorship
    // -----------------------------------------------------------------------------------------------------------

    fn so(touches: &[Touch]) -> Result<(), String> {
        check::<SponsorshipOwnerCountsMatch>(&["Sponsor"], touches, &[], &pay(), "tesSUCCESS")
    }

    fn sa(touches: &[Touch]) -> Result<(), String> {
        check::<SponsorshipAccountCountMatchesField>(&["Sponsor"], touches, &[], &pay(), "tesSUCCESS")
    }

    fn obj(t: &str, extra: Value) -> Value {
        merge(json!({"LedgerEntryType": t, "Flags": 0}), extra)
    }

    /// A1 is the sponsee (its OwnerCount and SponsoredOwnerCount rise by `n`), A2 the sponsor.
    fn sponsor_roots(n: u32) -> Vec<Touch> {
        vec![
            modify(rk(&A1), root(&A1, json!({"OwnerCount": 1})), root(&A1, json!({"OwnerCount": 1 + n, "SponsoredOwnerCount": n}))),
            modify(rk(&A2), root(&A2, json!({})), root(&A2, json!({"SponsoringOwnerCount": n}))),
        ]
    }

    #[test]
    fn sponsorship_ordinary_traffic_passes() {
        let roots = [modify(rk(&A1), root(&A1, json!({})), root(&A1, json!({"OwnerCount": 1})))];
        let offer = create(Hash256([9; 32]), obj("Offer", json!({"Account": hx(&A1)})));
        assert_eq!(so(&[roots[0].clone(), offer.clone()]), Ok(()));
        assert_eq!(sa(&[roots[0].clone(), offer]), Ok(()));
    }

    #[test]
    fn sponsorship_owner_counts_follow_sponsored_objects() {
        let mut t = sponsor_roots(1);
        t.push(create(Hash256([9; 32]), obj("Check", json!({"Sponsor": hx(&A2)}))));
        assert_eq!(so(&t), Ok(()));
        // Two-sided trust line sponsorship counts twice; a modern SignerList once; a legacy one 2 + entries.
        let mut t = sponsor_roots(2);
        t.push(create(Hash256([9; 32]), obj("RippleState", json!({"HighSponsor": hx(&A2), "LowSponsor": hx(&A2)}))));
        assert_eq!(so(&t), Ok(()));
        let mut t = sponsor_roots(2);
        t.push(create(Hash256([9; 32]), obj("Vault", json!({"Sponsor": hx(&A2)}))));
        assert_eq!(so(&t), Ok(()));
        let mut t = sponsor_roots(4);
        t.push(create(Hash256([9; 32]), obj("SignerList", json!({"Sponsor": hx(&A2), "SignerEntries": [{}, {}]}))));
        assert_eq!(so(&t), Ok(()));
        let mut t = sponsor_roots(1);
        t.push(create(Hash256([9; 32]), obj("SignerList", json!({"Sponsor": hx(&A2), "Flags": LSF_ONE_OWNER_COUNT, "SignerEntries": [{}, {}]}))));
        assert_eq!(so(&t), Ok(()));
        let mut t = sponsor_roots(2);
        let six: Vec<Value> = (0..6).map(|_| json!({})).collect();
        t.push(create(Hash256([9; 32]), obj("Oracle", json!({"Sponsor": hx(&A2), "PriceDataSeries": six}))));
        assert_eq!(so(&t), Ok(()));
        // A sponsored object deleted gives its counts back.
        let back = vec![
            modify(rk(&A1), root(&A1, json!({"OwnerCount": 2, "SponsoredOwnerCount": 1})), root(&A1, json!({"OwnerCount": 1}))),
            modify(rk(&A2), root(&A2, json!({"SponsoringOwnerCount": 1})), root(&A2, json!({}))),
            delete(Hash256([9; 32]), obj("Escrow", json!({"Sponsor": hx(&A2)}))),
        ];
        assert_eq!(so(&back), Ok(()));
    }

    #[test]
    fn sponsorship_owner_count_failures() {
        // Sponsored count rose with no sponsor paying for it.
        let t = [modify(rk(&A1), root(&A1, json!({"OwnerCount": 1})), root(&A1, json!({"OwnerCount": 2, "SponsoredOwnerCount": 1})))];
        fails_with(so(&t), "does not equal SponsoringOwnerCount");
        // OwnerCount below SponsoredOwnerCount.
        let t = [
            modify(rk(&A1), root(&A1, json!({})), root(&A1, json!({"SponsoredOwnerCount": 1}))),
            modify(rk(&A2), root(&A2, json!({})), root(&A2, json!({"SponsoringOwnerCount": 1}))),
            create(Hash256([9; 32]), obj("Check", json!({"Sponsor": hx(&A2)}))),
        ];
        fails_with(so(&t), "below SponsoredOwnerCount");
        // Counts moved but no sponsored object appeared.
        let mut t = sponsor_roots(1);
        t.push(create(Hash256([9; 32]), obj("Check", json!({}))));
        fails_with(so(&t), "sponsored object owner count delta");
        // A sponsored object with no count behind it.
        fails_with(so(&[create(Hash256([9; 32]), obj("Check", json!({"Sponsor": hx(&A2)})))]), "sponsored object owner count delta");
    }

    #[test]
    fn sponsorship_account_count_matches_sponsor_fields() {
        let sponsored = [
            modify(rk(&A1), root(&A1, json!({})), root(&A1, json!({"Sponsor": hx(&A2)}))),
            modify(rk(&A2), root(&A2, json!({})), root(&A2, json!({"SponsoringAccountCount": 1}))),
        ];
        assert_eq!(sa(&sponsored), Ok(()));
        fails_with(sa(&sponsored[..1]), "does not match");
        fails_with(sa(&sponsored[1..]), "does not match");
        // A new account created already sponsored.
        let born = [
            create(rk(&A3), root(&A3, json!({"Sponsor": hx(&A2)}))),
            modify(rk(&A2), root(&A2, json!({"SponsoringAccountCount": 1})), root(&A2, json!({"SponsoringAccountCount": 2}))),
        ];
        assert_eq!(sa(&born), Ok(()));
        // sfSponsor on another object type does not count.
        fails_with(sa(&[sponsored[1].clone(), create(Hash256([9; 32]), obj("Check", json!({"Sponsor": hx(&A2)})))]), "does not match");
    }
}
