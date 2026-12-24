//! Invariant checks ported from rippled 3.4.1 InvariantCheck.cpp (second half, :656-1348):
//! NoXRPTrustLines, NoDeepFreezeTrustLinesWithoutFreeze, ValidNewAccountRoot, ValidClawback, ValidPseudoAccounts,
//! NoModifiedUnmodifiableFields, ValidAmounts, ObjectHasPseudoAccount.
//!
//! Engine JSON, as these checks read it:
//! - a field at its default is often absent: a SoeDefault (and, for a decoded object, a required) field that is
//!   absent reads as the type's default, as rippled's `sle[sfX]` does; a SoeDefault field holding its default
//!   counts as absent, as rippled's proxies make it (STObject.h:766-772);
//! - account fields are 40-char hex (a transaction's `Holder` / an amount's `issuer` may also be an r-address);
//! - an XRP amount is a drops string, an IOU `{currency, issuer, value}`, an MPT `{mpt_issuance_id, value}`.
//!
//! rippled's `visitEntry` has no view, so where a check's VISIT reads an amendment (NoXRPTrustLines and
//! NoDeepFreezeTrustLinesWithoutFreeze read fixCleanup3_1_3 through `isFeatureEnabled`) the visit records what it
//! saw and `finalize` applies the gate.

use serde_json::Value;
use xrpl_core::types::Hash256;

use super::util::*;
use super::{Change, Ctx, Invariant};
use crate::ledger::field_meta;
use crate::ledger::keylet;
use crate::tx::mpt::HeldAsset;
use crate::tx::number::Rounding;
use crate::tx::protocol::{ledger_format, Soe};
use crate::tx::st_number::{number_from_json, Amount};

// LedgerFormats.h flag bits.
const LSF_DISABLE_MASTER: u32 = 0x0010_0000;
const LSF_DEFAULT_RIPPLE: u32 = 0x0080_0000;
const LSF_DEPOSIT_AUTH: u32 = 0x0100_0000;
const LSF_LOW_FREEZE: u32 = 0x0040_0000;
const LSF_HIGH_FREEZE: u32 = 0x0080_0000;
const LSF_LOW_DEEP_FREEZE: u32 = 0x0200_0000;
const LSF_HIGH_DEEP_FREEZE: u32 = 0x0400_0000;
const LSF_LOAN_DEFAULT: u32 = 0x0001_0000;
const LSF_LOAN_OVERPAYMENT: u32 = 0x0004_0000;

/// `STAmount::kMaxNativeN` (STAmount.h:72): 1e17 drops.
const MAX_NATIVE_N: u128 = 100_000_000_000_000_000;
/// `kMaxMpTokenAmount` (Protocol.h:296).
const MAX_MPT_AMOUNT: u128 = 0x7FFF_FFFF_FFFF_FFFF;

/// `getPseudoAccountFields()` (AccountRootHelpers.cpp:523-546): the AccountRoot template's fields flagged
/// `kSmdPseudoAccount` (sfields.macro:185, 205, 208), in template order.
const PSEUDO_ACCOUNT_FIELDS: [&str; 3] = crate::tx::misc::PSEUDO_FIELDS;

/// Those, and the ones only AlphaNet's accounts carry.
fn pseudo_fields_of(root: &Value) -> usize {
    let there = |f: &&&str| !matches!(root.get(**f), None | Some(Value::Null));
    PSEUDO_ACCOUNT_FIELDS.iter().chain(&crate::tx::misc::ALPHANET_PSEUDO_FIELDS).filter(there).count()
}

fn key_hex(key: &Hash256) -> String {
    hex::encode_upper(key.0)
}

fn acct_hex(a: &[u8; 20]) -> String {
    hex::encode_upper(a)
}

/// An account field (hex or r-address).
fn account_of(v: &Value, field: &str) -> Option<[u8; 20]> {
    crate::tx::offer::decode20(v.get(field)?.as_str()?)
}

/// rippled's `isFieldPresent` over engine JSON: the key is there (not null), and, for a field whose template
/// style is SoeDefault, it does not hold its type's default (a proxy assignment of the default removes it).
fn present_default_style(v: &Value, field: &str) -> bool {
    match v.get(field) {
        None | Some(Value::Null) => false,
        Some(x) => match field_meta::by_name(field) {
            Some(meta) => !crate::ledger::tx_meta::is_default(meta.type_code, x),
            None => true,
        },
    }
}

/// rippled's `isPseudoAccount(sle)` (AccountRootHelpers.cpp:549-557): an AccountRoot with any pseudo-account
/// designator field present.
fn is_pseudo_account(v: &Value) -> bool {
    entry_type(v) == Some("AccountRoot")
        && pseudo_fields_of(v) != 0
}

/// `amount.asset() == xrpIssue()` for an STAmount field: an absent field reads as the default STAmount, which
/// is XRP (as rippled's `getFieldAmount` gives it); a drops value is XRP; an issued amount is XRP only with the
/// all-zero currency and the all-zero issuer.
fn is_xrp_issue(amount: Option<&Value>) -> bool {
    match amount {
        None | Some(Value::Null) => true,
        Some(Value::String(_)) | Some(Value::Number(_)) => true,
        Some(v @ Value::Object(o)) => {
            if o.contains_key("mpt_issuance_id") {
                return false;
            }
            let currency = crate::tx::offer::amount_currency20(v);
            let issuer = if o.contains_key("issuer") { crate::tx::offer::amount_issuer20(v) } else { Some([0u8; 20]) };
            currency == Some([0u8; 20]) && issuer == Some([0u8; 20])
        }
        Some(_) => false,
    }
}

// ---------------------------------------------------------------------------------------------------------------
// NoXRPTrustLines
// ---------------------------------------------------------------------------------------------------------------

/// rippled `NoXRPTrustLines` (InvariantCheck.cpp:658-694): no trust line (RippleState) left by the transaction
/// has an XRP limit on either side.
///
/// fixCleanup3_1_3 (read through `isFeatureEnabled` in the visit) makes the verdict "any line visited was bad";
/// before it, each RippleState visited OVERWROTE the verdict, so only the last one visited counted. Deleted lines
/// are visited too (rippled passes the deleted SLE as `after`).
#[derive(Default)]
pub struct NoXRPTrustLines {
    /// Per RippleState visited, in visit order: its key and whether it was an XRP line.
    lines: Vec<(Hash256, bool)>,
}

impl Invariant for NoXRPTrustLines {
    const NAME: &'static str = "NoXRPTrustLines";
    const ABOUT: &'static str = "no trust line is ever for XRP";

    fn visit(&mut self, change: &Change<'_>) {
        let Some(after) = change.after else { return };
        if entry_type(after) != Some("RippleState") {
            return;
        }
        let is_xrp = is_xrp_issue(after.get("LowLimit")) || is_xrp_issue(after.get("HighLimit"));
        self.lines.push((*change.key, is_xrp));
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        let bad = if cx.view.enabled("fixCleanup3_1_3") {
            self.lines.iter().find(|(_, x)| *x)
        } else {
            self.lines.last().filter(|(_, x)| *x)
        };
        match bad {
            None => Ok(()),
            Some((key, _)) => Err(format!("an XRP trust line was created: {}", key_hex(key))),
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// NoDeepFreezeTrustLinesWithoutFreeze
// ---------------------------------------------------------------------------------------------------------------

/// rippled `NoDeepFreezeTrustLinesWithoutFreeze` (InvariantCheck.cpp:698-737): a trust line side that is deep
/// frozen (lsfLowDeepFreeze / lsfHighDeepFreeze) is also frozen (lsfLowFreeze / lsfHighFreeze).
///
/// The same fixCleanup3_1_3 overwrite rule as NoXRPTrustLines: with the fix any bad line visited fails, without
/// it only the last RippleState visited counts.
#[derive(Default)]
pub struct NoDeepFreezeTrustLinesWithoutFreeze {
    lines: Vec<(Hash256, bool)>,
}

impl Invariant for NoDeepFreezeTrustLinesWithoutFreeze {
    const NAME: &'static str = "NoDeepFreezeTrustLinesWithoutFreeze";
    const ABOUT: &'static str = "a deep-frozen trust line is also frozen";

    fn visit(&mut self, change: &Change<'_>) {
        let Some(after) = change.after else { return };
        if entry_type(after) != Some("RippleState") {
            return;
        }
        let f = flags(after);
        let low_freeze = f & LSF_LOW_FREEZE != 0;
        let low_deep = f & LSF_LOW_DEEP_FREEZE != 0;
        let high_freeze = f & LSF_HIGH_FREEZE != 0;
        let high_deep = f & LSF_HIGH_DEEP_FREEZE != 0;
        let bad = (low_deep && !low_freeze) || (high_deep && !high_freeze);
        self.lines.push((*change.key, bad));
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        let bad = if cx.view.enabled("fixCleanup3_1_3") {
            self.lines.iter().find(|(_, x)| *x)
        } else {
            self.lines.last().filter(|(_, x)| *x)
        };
        match bad {
            None => Ok(()),
            Some((key, _)) => Err(format!(
                "a trust line with deep freeze flag without normal freeze was created: {}",
                key_hex(key)
            )),
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------
// ValidNewAccountRoot
// ---------------------------------------------------------------------------------------------------------------

/// `hasPrivilege(tx, CreateAcct | CreatePseudoAcct)` (transactions.macro): the types that may create an account.
fn may_create_account(tx_type: &str) -> bool {
    may_create_pseudo_account(tx_type)
        || matches!(tx_type, "Payment" | "XChainAddClaimAttestation" | "XChainAddAccountCreateAttestation")
}

/// `hasPrivilege(tx, CreatePseudoAcct)`: AMMCreate (:373), VaultCreate (:774), LoanBrokerSet (:890).
fn may_create_pseudo_account(tx_type: &str) -> bool {
    matches!(tx_type, "AMMCreate" | "VaultCreate" | "LoanBrokerSet")
        // AlphaNet's (`transactions.macro` of its build).
        || matches!(tx_type, "ContractCreate" | "PerpExchangeSet" | "VaultManagerSet" | "OptionPairCreate")
}

/// rippled `ValidNewAccountRoot` (InvariantCheck.cpp:741-812): at most one AccountRoot is created per
/// transaction, only by a successful transaction of a type allowed to (Payment and the two XChain attestations;
/// AMMCreate, VaultCreate, LoanBrokerSet for pseudo-accounts), with the starting sequence (the ledger's sequence;
/// 0 for a pseudo-account once SingleAssetVault or LendingProtocol is on) and, for a pseudo-account, exactly the
/// flags lsfDisableMaster | lsfDefaultRipple | lsfDepositAuth.
#[derive(Default)]
pub struct ValidNewAccountRoot {
    created: u32,
    key: Option<Hash256>,
    seq: u32,
    pseudo: bool,
    flags: u32,
}

impl Invariant for ValidNewAccountRoot {
    const NAME: &'static str = "ValidNewAccountRoot";
    const ABOUT: &'static str = "new accounts: one per tx, allowed types, set up right";

    fn visit(&mut self, change: &Change<'_>) {
        if change.before.is_some() {
            return;
        }
        let Some(after) = change.after else { return };
        if entry_type(after) == Some("AccountRoot") {
            self.created += 1;
            self.key = Some(*change.key);
            self.seq = u32_of(after, "Sequence").unwrap_or(0);
            self.pseudo = is_pseudo_account(after);
            self.flags = flags(after);
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        if self.created == 0 {
            return Ok(());
        }
        if self.created > 1 {
            return Err(format!("multiple accounts created in a single transaction ({})", self.created));
        }
        let at = self.key.as_ref().map(key_hex).unwrap_or_default();
        let tx_type = cx.tx.tx_type.as_str();
        // AlphaNet: the money of a lease has an account of its own.
        let lease = tx_type == "LoanSet" && cx.view.enabled("AccountLeasing");
        if (lease || may_create_account(tx_type)) && cx.is_tes() {
            let pseudo =
                self.pseudo && (cx.view.enabled("SingleAssetVault") || cx.view.enabled("LendingProtocol"));
            if pseudo && !lease && !may_create_pseudo_account(tx_type) {
                return Err(format!("pseudo-account created by a wrong transaction type ({tx_type}): {at}"));
            }
            let starting = if pseudo { 0 } else { cx.ledger_seq };
            if self.seq != starting {
                return Err(format!(
                    "account created with wrong starting sequence number {} (expected {starting}): {at}",
                    self.seq
                ));
            }
            if pseudo {
                let expected = LSF_DISABLE_MASTER | LSF_DEFAULT_RIPPLE | LSF_DEPOSIT_AUTH;
                // From fixTokenEscrowV1_1 on (AlphaNet) a pool's shares may be locked.
                let lockable = cx.view.enabled("fixTokenEscrowV1_1") && self.flags == expected | 0x4000_0000;
                if self.flags != expected && !lockable {
                    return Err(format!(
                        "pseudo-account created with wrong flags {:#010x} (expected {expected:#010x}): {at}",
                        self.flags
                    ));
                }
            }
            return Ok(());
        }
        Err(format!("account root created illegally by {tx_type} ({}): {at}", cx.result))
    }
}

// ---------------------------------------------------------------------------------------------------------------
// ValidClawback
// ---------------------------------------------------------------------------------------------------------------

/// A trust line's `Balance` as a signed (negative, mantissa, exponent), canonical as the engine's `Amount` is.
fn iou_parts(v: &Value) -> Option<(bool, u64, i32)> {
    let a = Amount::from_json(v)?;
    matches!(a.asset, HeldAsset::Iou { .. }).then_some((a.negative, a.mantissa, a.exponent))
}

fn iou(asset: HeldAsset, p: (bool, u64, i32)) -> Amount {
    Amount { asset, negative: p.0, mantissa: p.1, exponent: p.2 }
}

/// rippled's `STAmount operator<` for two IOU amounts of one issue.
fn iou_lt(a: &Amount, b: &Amount) -> bool {
    a.number() < b.number()
}

/// rippled's `STAmount operator==`: same sign, exponent and mantissa.
fn iou_eq(a: &Amount, b: &Amount) -> bool {
    (a.negative, a.mantissa, a.exponent) == (b.negative, b.mantissa, b.exponent)
}

/// `clawbackTrustLineBalanceInHolderTerms` (InvariantCheck.cpp:816-837): the holder's balance on `line` (zero
/// when there is no line), or None when `line` is not the holder/issuer/currency trust line.
fn balance_in_holder_terms(
    line: Option<&(Hash256, Value)>,
    holder: &[u8; 20],
    issuer: &[u8; 20],
    currency: &[u8; 20],
) -> Option<Option<Amount>> {
    let asset = HeldAsset::Iou { currency: *currency, issuer: *issuer };
    let Some((key, sle)) = line else { return Some(Some(Amount::zero(asset))) };
    if entry_type(sle) != Some("RippleState") || *key != keylet::ripple_state_key(holder, issuer, currency) {
        return None;
    }
    // Some(None): the balance could not be read (not a judgement rippled makes; the caller passes).
    let Some(p) = sle.get("Balance").and_then(iou_parts) else { return Some(None) };
    let b = iou(asset, p);
    Some(Some(if holder > issuer { b.negated() } else { b }))
}

/// rippled `ValidClawback` (InvariantCheck.cpp:839-1010), for a Clawback transaction only (not AMMClawback):
/// - success: at most one trust line and at most one MPToken changed, never both (both: fails only with
///   MPTokensV2, logged before it); the holder's balance on the clawed line is not negative; with MPTokensV2,
///   the one changed line/token is the holder's for the clawed asset and dropped by exactly
///   min(balance, Amount) (before MPTokensV2 those findings are logged, not failed);
/// - any other result: no trust line and no MPToken changed.
///
/// "Changed" counts an object that existed before (modified or deleted).
#[derive(Default)]
pub struct ValidClawback {
    trustlines_changed: u32,
    mptokens_changed: u32,
    iou_before: Option<(Hash256, Value)>,
    iou_after: Option<(Hash256, Value)>,
    mpt_before: Option<Value>,
    mpt_after: Option<Value>,
}

impl ValidClawback {
    fn iou_branch(&self, cx: &Ctx<'_>, amount: &Value, v2: bool) -> Result<(), String> {
        let soft = |why: String| if v2 { Err(why) } else { Ok(()) };
        let issuer = cx.tx.account;
        let (Some(holder), Some(currency)) =
            (crate::tx::offer::amount_issuer20(amount), crate::tx::offer::amount_currency20(amount))
        else {
            return Ok(()); // an unreadable Amount: preflight would have refused it
        };
        let asset = HeldAsset::Iou { currency, issuer };

        // accountHolds(view, holder, currency, issuer, IgnoreFreeze): the line as the view now has it, in the
        // holder's terms; zero without a line.
        let line_key = keylet::ripple_state_key(&holder, &issuer, &currency);
        if let Some(line) = cx.view.read(&line_key) {
            if let Some(p) = line.get("Balance").and_then(iou_parts) {
                let held = iou(asset, p);
                let held = if holder > issuer { held.negated() } else { held };
                if held.negative && !held.is_zero() {
                    return Err(format!(
                        "trustline or MPT balance is negative: holder {} on {}",
                        acct_hex(&holder),
                        key_hex(&line_key)
                    ));
                }
            }
        }

        let Some(before_line) = self.iou_before.as_ref() else {
            return soft(format!("trustline clawback changed the wrong line (no line changed; holder {})", acct_hex(&holder)));
        };
        let before = balance_in_holder_terms(Some(before_line), &holder, &issuer, &currency);
        let after = balance_in_holder_terms(self.iou_after.as_ref(), &holder, &issuer, &currency);
        let (Some(before), Some(after)) = (before, after) else {
            return soft(format!("trustline clawback changed the wrong line: {}", key_hex(&before_line.0)));
        };

        let Some(claw) = iou_parts(amount).map(|p| iou(asset, p)) else { return Ok(()) };
        if claw.is_zero() || claw.negative {
            return soft(format!("trustline clawback amount is invalid: {}", amount));
        }

        let (Some(before), Some(after)) = (before, after) else { return Ok(()) };
        let Ok(delta) = before.iou_add(after.negated(), Rounding::ToNearest) else { return Ok(()) };
        let expected = if iou_lt(&claw, &before) { claw } else { before };
        if iou_lt(&before, &after) || !iou_eq(&delta, &expected) {
            return soft(format!(
                "trustline clawback balance change is invalid on {}: {:?} -> {:?}, clawed {:?}",
                key_hex(&before_line.0),
                before.number(),
                after.number(),
                claw.number()
            ));
        }
        Ok(())
    }

    fn mpt_branch(&self, cx: &Ctx<'_>, amount: &Value, v2: bool) -> Result<(), String> {
        let soft = |why: String| if v2 { Err(why) } else { Ok(()) };
        let Some(holder) = account_of(&cx.tx.fields, "Holder") else {
            return soft("MPT clawback missing holder".to_string());
        };
        let (Some(before), Some(after)) = (self.mpt_before.as_ref(), self.mpt_after.as_ref()) else {
            return soft(format!("MPT clawback token is missing (holder {})", acct_hex(&holder)));
        };
        let id = amount.get("mpt_issuance_id").and_then(Value::as_str).unwrap_or("");
        let same_id = |t: &Value| t.get("MPTokenIssuanceID").and_then(Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case(id));
        if account_of(before, "Account") != Some(holder)
            || account_of(after, "Account") != Some(holder)
            || !same_id(before)
            || !same_id(after)
        {
            return soft(format!("MPT clawback changed the wrong token (holder {}, issuance {id})", acct_hex(&holder)));
        }
        let mpt_amount = |t: &Value| crate::tx::mpt::dec_field(t, "MPTAmount");
        let (b, a) = (mpt_amount(before), mpt_amount(after));
        let (negative, mantissa) = match amount.get("value") {
            Some(Value::String(s)) => match s.strip_prefix('-') {
                Some(m) => (true, m.parse::<u64>().ok()),
                None => (false, s.parse::<u64>().ok()),
            },
            Some(Value::Number(n)) => (n.as_i64().is_some_and(|i| i < 0), n.as_u64()),
            _ => (false, None),
        };
        let Some(claw) = mantissa else { return Ok(()) };
        if negative || claw == 0 {
            return soft(format!("MPT clawback amount is invalid: {}", amount));
        }
        if a > b || b - a != b.min(claw) {
            return soft(format!("MPT clawback balance change is invalid: {b} -> {a}, clawed {claw}"));
        }
        Ok(())
    }
}

impl Invariant for ValidClawback {
    const NAME: &'static str = "ValidClawback";
    const ABOUT: &'static str = "clawback takes the right amount from one holder";

    fn visit(&mut self, change: &Change<'_>) {
        if let Some(before) = change.before {
            match entry_type(before) {
                Some("RippleState") => {
                    self.trustlines_changed += 1;
                    self.iou_before = Some((*change.key, before.clone()));
                }
                Some("MPToken") => {
                    self.mptokens_changed += 1;
                    self.mpt_before = Some(before.clone());
                }
                _ => {}
            }
        }
        if !change.is_delete {
            if let Some(after) = change.after {
                match entry_type(after) {
                    Some("RippleState") => self.iou_after = Some((*change.key, after.clone())),
                    Some("MPToken") => self.mpt_after = Some(after.clone()),
                    _ => {}
                }
            }
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        if cx.tx.tx_type != "Clawback" {
            return Ok(());
        }
        if !cx.is_tes() {
            if self.trustlines_changed != 0 {
                return Err(format!(
                    "some trustlines were changed despite failure of the transaction ({})",
                    cx.result
                ));
            }
            if self.mptokens_changed != 0 {
                return Err(format!("some mptokens were changed despite failure of the transaction ({})", cx.result));
            }
            return Ok(());
        }
        if self.trustlines_changed > 1 {
            return Err(format!("more than one trustline changed ({})", self.trustlines_changed));
        }
        if self.mptokens_changed > 1 {
            return Err(format!("more than one mptokens changed ({})", self.mptokens_changed));
        }
        let v2 = cx.view.enabled("MPTokensV2");
        if self.trustlines_changed != 0 && self.mptokens_changed != 0 && v2 {
            return Err("trustline and MPToken both changed".to_string());
        }
        if self.trustlines_changed == 1 || (v2 && self.mptokens_changed == 1) {
            let Some(amount) = cx.tx.fields.get("Amount") else { return Ok(()) };
            return match amount {
                Value::Object(o) if o.contains_key("mpt_issuance_id") => self.mpt_branch(cx, amount, v2),
                // An XRP Amount never passes Clawback's preflight (temBAD_AMOUNT).
                Value::Object(_) => self.iou_branch(cx, amount, v2),
                _ => Ok(()),
            };
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------------------
// ValidPseudoAccounts
// ---------------------------------------------------------------------------------------------------------------

/// rippled `ValidPseudoAccounts` (InvariantCheck.cpp:1014-1105): every AccountRoot left by the transaction that
/// is a pseudo-account (a designator field set, or Sequence 0) has exactly one designator field
/// (AMMID / VaultID / LoanBrokerID), an unchanged Sequence, lsfDisableMaster + lsfDefaultRipple + lsfDepositAuth,
/// no RegularKey and no sponsorship field. Deleted accounts are skipped. It fails only with SingleAssetVault;
/// before that rippled logs and passes.
///
/// rippled 3.5.0 adds, under fixCleanup3_5_0 (R13, InvariantCheck.cpp:1208-1240): every object newly linked into a
/// pseudo-account's owner directory must exist and belong to its AMM, Vault or LoanBroker (`isOwnedByPseudoAccount`,
/// :1019-1090). The additions are collected whatever the rules (:1099-1123); this part fails whatever
/// SingleAssetVault is.
#[derive(Default)]
pub struct ValidPseudoAccounts {
    errors: Vec<String>,
    /// rippled 3.5.0 `ownerDirAdditions_`: owner -> indexes this transaction added to one of its owner directory
    /// pages (a new page's every index).
    owner_dir_additions: std::collections::BTreeMap<[u8; 20], Vec<Hash256>>,
}

/// A 256-bit hex string as a key.
fn hash_of(v: &Value) -> Option<Hash256> {
    let b = hex::decode(v.as_str()?).ok()?;
    Some(Hash256(b.as_slice().try_into().ok()?))
}

/// A directory page's `Indexes` (absent = empty, rippled's STVector256 default).
fn dir_indexes(page: &Value) -> Vec<Hash256> {
    page.get("Indexes").and_then(Value::as_array).map(|a| a.iter().filter_map(hash_of).collect()).unwrap_or_default()
}

/// An object of `ty` at `key` in the view after the transaction (rippled's `view.read(keylet::<ty>(key))`, whose
/// type check gives null for an object of another type).
fn read_typed(cx: &Ctx<'_>, key: &Hash256, ty: &str) -> Option<Value> {
    cx.view.read(key).filter(|v| entry_type(v) == Some(ty))
}

/// rippled 3.5.0 `isHolding(entry, asset, account)` (InvariantCheck.cpp:1019-1031): `entry` (at `key`) is the trust
/// line or MPToken through which `account` holds `asset`; XRP has none. `Keylet::check` compares type and key.
fn is_holding(entry: &Value, key: &Hash256, asset: Option<&Value>, account: &[u8; 20]) -> bool {
    match asset.and_then(crate::tx::mpt::parse_asset) {
        Some(HeldAsset::Iou { currency, issuer }) => {
            entry_type(entry) == Some("RippleState") && *key == keylet::ripple_state_key(account, &issuer, &currency)
        }
        Some(HeldAsset::Mpt(id)) => {
            entry_type(entry) == Some("MPToken") && *key == keylet::mptoken_key(&keylet::mpt_issuance_key(&id), account)
        }
        Some(HeldAsset::Xrp) | None => false,
    }
}

/// rippled 3.5.0 `isOwnedByPseudoAccount(view, pseudo, entry)` (InvariantCheck.cpp:1033-1090): `entry`, linked into
/// `pseudo`'s owner directory, belongs to the AMM, Vault or LoanBroker the pseudo-account was made for. The
/// designator fields are tried in rippled's order (AMMID, VaultID, LoanBrokerID).
fn is_owned_by_pseudo_account(cx: &Ctx<'_>, pseudo: &Value, entry: &Value, key: &Hash256) -> bool {
    let Some(pseudo_acct) = account_of(pseudo, "Account") else { return false };
    let id = |v: &Value, f: &str| crate::tx::mpt::key_field(v, f);
    if present(pseudo, "AMMID") {
        let amm_id = id(pseudo, "AMMID");
        if entry_type(entry) == Some("AMM") {
            return Some(*key) == amm_id;
        }
        let Some(amm) = amm_id.and_then(|k| read_typed(cx, &k, "AMM")) else { return false };
        if is_holding(entry, key, amm.get("Asset"), &pseudo_acct) || is_holding(entry, key, amm.get("Asset2"), &pseudo_acct) {
            return true;
        }
        // AlphaNet: a pool of bins owns them, and the token each one's shares are.
        if entry_type(entry) == Some("AMMBin") {
            return id(entry, "AMMID") == amm_id;
        }
        if entry_type(entry) == Some("MPTokenIssuance") {
            let bin = amm_id.zip(entry["Sequence"].as_i64()).and_then(|(amm, n)| {
                read_typed(cx, &crate::tx::alphanet::curves::bin_of_token(&amm, n)?, "AMMBin")
            });
            let token = bin.and_then(|b| hex::decode(b["MPTokenIssuanceID"].as_str()?).ok()).and_then(|b| <[u8; 24]>::try_from(b).ok());
            return token.is_some_and(|t| *key == keylet::mpt_issuance_key(&t));
        }
        // The AMM issues LP tokens, so each liquidity provider's trust line links into its directory.
        if entry_type(entry) != Some("RippleState") {
            return false;
        }
        let low = entry.get("LowLimit").and_then(crate::tx::offer::amount_issuer20);
        let high = entry.get("HighLimit").and_then(crate::tx::offer::amount_issuer20);
        let lp_currency = amm.get("LPTokenBalance").and_then(crate::tx::offer::amount_currency20);
        let (Some(low), Some(high), Some(cur)) = (low, high, lp_currency) else { return false };
        return (low == pseudo_acct || high == pseudo_acct) && *key == keylet::ripple_state_key(&low, &high, &cur);
    }
    if present(pseudo, "VaultID") {
        let vault_id = id(pseudo, "VaultID");
        if entry_type(entry) == Some("LoanBroker") {
            return id(entry, "VaultID") == vault_id;
        }
        let Some(vault) = vault_id.and_then(|k| read_typed(cx, &k, "Vault")) else { return false };
        let share = vault
            .get("ShareMPTID")
            .and_then(Value::as_str)
            .and_then(|s| hex::decode(s).ok())
            .and_then(|b| <[u8; 24]>::try_from(b.as_slice()).ok());
        let is_share_issuance =
            entry_type(entry) == Some("MPTokenIssuance") && share.is_some_and(|sh| *key == keylet::mpt_issuance_key(&sh));
        // AlphaNet's vaults may have classes of debt, each with a share, and what their manager bought.
        let of_class = |t: &Value| crate::tx::alphanet::vaults::share_of_class(t).is_some_and(|sh| *key == keylet::mpt_issuance_key(&sh));
        let is_class = entry_type(entry) == Some("MPTokenIssuance") && vault["Tranches"].as_array().is_some_and(|t| t.iter().any(of_class));
        let bought = || {
            let manager = vault_id.and_then(|k| read_typed(cx, &crate::tx::alphanet::managers::manager_key(&k), "VaultManager"));
            let mandate = manager.and_then(|m| m["Mandate"].as_array().cloned()).unwrap_or_default();
            mandate.iter().any(|m| is_holding(entry, key, m["MandateEntry"].get("Asset"), &pseudo_acct))
        };
        return is_share_issuance || is_holding(entry, key, vault.get("Asset"), &pseudo_acct) || is_class || bought();
    }
    if present(pseudo, "LoanBrokerID") {
        let broker_id = id(pseudo, "LoanBrokerID");
        if entry_type(entry) == Some("Loan") {
            return id(entry, "LoanBrokerID") == broker_id;
        }
        let Some(broker) = broker_id.and_then(|k| read_typed(cx, &k, "LoanBroker")) else { return false };
        // AlphaNet's brokers may lend on collateral, which lies with them.
        if is_holding(entry, key, broker.get("CollateralAsset"), &pseudo_acct) {
            return true;
        }
        let vault = id(&broker, "VaultID").and_then(|k| read_typed(cx, &k, "Vault"));
        return vault.is_some_and(|v| is_holding(entry, key, v.get("Asset"), &pseudo_acct));
    }
    // AlphaNet's. A contract may hold whatever an account can.
    if present(pseudo, "ContractID") {
        return true;
    }
    let holds = |of: &Value, fields: &[&str]| fields.iter().any(|f| is_holding(entry, key, of.get(*f), &pseudo_acct));
    if present(pseudo, "PerpExchangeID") {
        return id(pseudo, "PerpExchangeID").and_then(|k| read_typed(cx, &k, "PerpExchange")).is_some_and(|e| holds(&e, &["Asset"]));
    }
    if present(pseudo, "VaultManagerID") {
        let manager = id(pseudo, "VaultManagerID").and_then(|k| read_typed(cx, &k, "VaultManager"));
        let vault = manager.and_then(|m| id(&m, "VaultID")).and_then(|k| read_typed(cx, &k, "Vault"));
        return vault.is_some_and(|v| holds(&v, &["Asset"]));
    }
    if present(pseudo, "OptionPairID") {
        let pair_id = id(pseudo, "OptionPairID");
        if entry_type(entry) == Some("OptionPair") {
            return Some(*key) == pair_id;
        }
        return pair_id.and_then(|k| read_typed(cx, &k, "OptionPair")).is_some_and(|p| holds(&p, &["Asset", "Asset2"]));
    }
    // A new pseudo-account kind must say what it owns.
    false
}

/// `isFieldPresent` for a designator field (an absent or null key is absent).
fn present(v: &Value, field: &str) -> bool {
    !matches!(v.get(field), None | Some(Value::Null))
}

impl Invariant for ValidPseudoAccounts {
    const NAME: &'static str = "ValidPseudoAccounts";
    const ABOUT: &'static str = "pseudo-accounts (AMM, vault...) stay locked down";

    fn visit(&mut self, change: &Change<'_>) {
        if change.is_delete {
            return;
        }
        let Some(after) = change.after else { return };
        // rippled 3.5.0 (InvariantCheck.cpp:1099-1123): only owner directory pages carry sfOwner; book directories
        // don't. Record the indexes this transaction added to one. Data only, whatever the rules.
        if entry_type(after) == Some("DirectoryNode") && present(after, "Owner") {
            let after_indexes = dir_indexes(after);
            let added: Vec<Hash256> = match change.before {
                None => after_indexes,
                Some(before) => {
                    let before_indexes = dir_indexes(before);
                    after_indexes.into_iter().filter(|i| !before_indexes.contains(i)).collect()
                }
            };
            if !added.is_empty() {
                if let Some(owner) = account_of(after, "Owner") {
                    self.owner_dir_additions.entry(owner).or_default().extend(added);
                }
            }
            return;
        }
        if entry_type(after) != Some("AccountRoot") {
            return;
        }
        // `at(sfSequence)`: a required field; an absent one reads as 0.
        let seq_after = u32_of(after, "Sequence").unwrap_or(0);
        if !(is_pseudo_account(after) || seq_after == 0) {
            return;
        }
        let at = key_hex(change.key);
        let n = pseudo_fields_of(after);
        if n != 1 {
            self.errors.push(format!("pseudo-account has {n} pseudo-account fields set: {at}"));
        }
        if let Some(before) = change.before {
            // A contract's account counts what the contract sends (AlphaNet).
            if u32_of(before, "Sequence").unwrap_or(0) != seq_after && after.get("ContractID").is_none() {
                self.errors.push(format!("pseudo-account sequence changed: {at}"));
            }
        }
        let need = LSF_DISABLE_MASTER | LSF_DEFAULT_RIPPLE | LSF_DEPOSIT_AUTH;
        if flags(after) & need != need {
            self.errors.push(format!("pseudo-account flags are not set: {at}"));
        }
        if !matches!(after.get("RegularKey"), None | Some(Value::Null)) {
            self.errors.push(format!("pseudo-account has a regular key: {at}"));
        }
        // AlphaNet: the account of a loan (`AccountLeasing`) pays for the accounts it lets live, and for nothing else.
        let lease = after.get("LoanID").is_some();
        if ["SponsoredOwnerCount", "SponsoringOwnerCount", "Sponsor", "SponsoringAccountCount"]
            .iter()
            .any(|f| present_default_style(after, f) && !(lease && *f == "SponsoringAccountCount"))
        {
            self.errors.push(format!("pseudo-account has a sponsorship field: {at}"));
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        if !self.errors.is_empty() && cx.view.enabled("SingleAssetVault") {
            return Err(self.errors.join("; "));
        }
        // rippled 3.5.0 InvariantCheck.cpp:1208-1240: before fixCleanup3_5_0 what a pseudo-account owns is not
        // checked; after it, only what belongs to its AMM, Vault or LoanBroker. Not gated on SingleAssetVault.
        if !cx.view.enabled("fixCleanup3_5_0") {
            return Ok(());
        }
        for (owner, indexes) in &self.owner_dir_additions {
            let Some(root) = cx.view.read(&keylet::account_root_key(owner)) else { continue };
            if !is_pseudo_account(&root) {
                continue;
            }
            for index in indexes {
                let Some(sle) = cx.view.read(index) else {
                    return Err(format!(
                        "pseudo-account {} owner directory links a missing object {}",
                        acct_hex(owner),
                        key_hex(index)
                    ));
                };
                if !is_owned_by_pseudo_account(cx, &root, &sle, index) {
                    return Err(format!(
                        "pseudo-account {} may not own {} {}",
                        acct_hex(owner),
                        entry_type(&sle).unwrap_or("?"),
                        key_hex(index)
                    ));
                }
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------------------
// NoModifiedUnmodifiableFields
// ---------------------------------------------------------------------------------------------------------------

/// One field's value as rippled's `isFieldPresent` + `at()` would compare it: None when absent. For a field the
/// template holds as required or SoeDefault, a value at the type's default is the same as absent (a decoded
/// object or the engine omits it; rippled's object holds the default either way); an SoeOptional field is
/// present exactly when the key is there.
fn field_value<'v>(obj: &'v Value, field: &str, style: Option<Soe>) -> Option<&'v Value> {
    let v = obj.get(field).filter(|v| !v.is_null())?;
    if style == Some(Soe::Optional) {
        return Some(v);
    }
    match field_meta::by_name(field) {
        Some(meta) if crate::ledger::tx_meta::is_default(meta.type_code, v) => None,
        _ => Some(v),
    }
}

/// A UInt64 field's value: a JSON number as itself, a string as hex (decimal for a `kSmdBaseTen` field such as
/// `MPTAmount`), as rippled's JSON spells them.
fn uint64_of(v: &Value, base_ten: bool) -> Option<u64> {
    match v {
        Value::Number(n) => n.as_u64(),
        Value::String(s) if base_ten => s.parse().ok(),
        Value::String(s) => u64::from_str_radix(s, 16).ok(),
        _ => None,
    }
}

/// Whether two present values of `field` are the same value, by type, as rippled's `operator==` on the field
/// compares them: an AccountID by its 20 bytes (decoded state spells it as an r-address, the engine as hex), a
/// UInt64 as an integer (a JSON number or a hex string), an STNumber by value (two spellings of one number are
/// one number), an Issue by asset, other hex fields without regard to case.
fn same_value(field: &str, a: &Value, b: &Value) -> bool {
    if a == b {
        return true;
    }
    let meta = field_meta::by_name(field);
    let type_code = meta.map(|m| m.type_code);
    match type_code {
        Some(8) => {
            let id = |v: &Value| v.as_str().and_then(crate::tx::offer::decode20);
            if let (Some(x), Some(y)) = (id(a), id(b)) {
                return x == y;
            }
        }
        Some(3) => {
            let base_ten = meta.is_some_and(|m| m.meta & field_meta::SMD_BASE_TEN != 0);
            if let (Some(x), Some(y)) = (uint64_of(a, base_ten), uint64_of(b, base_ten)) {
                return x == y;
            }
        }
        Some(9) => {
            if let (Some(x), Some(y)) = (number_from_json(a), number_from_json(b)) {
                return x == y;
            }
        }
        Some(24) => {
            if let (Some(x), Some(y)) = (crate::tx::mpt::parse_asset(a), crate::tx::mpt::parse_asset(b)) {
                return x == y;
            }
        }
        _ => {}
    }
    match (a, b) {
        (Value::String(x), Value::String(y)) => x.eq_ignore_ascii_case(y),
        (Value::Number(x), Value::String(y)) | (Value::String(y), Value::Number(x)) => x.to_string() == *y,
        _ => false,
    }
}

/// `kFieldChanged` (InvariantCheck.cpp:1129-1140): presence differs, or both present with different values.
fn field_changed(before: &Value, after: &Value, field: &str, style: Option<Soe>) -> bool {
    match (field_value(before, field, style), field_value(after, field, style)) {
        (None, None) => false,
        (Some(x), Some(y)) => !same_value(field, x, y),
        _ => true,
    }
}

const LOAN_BROKER_FIXED: [&str; 9] = [
    "Sequence",
    "OwnerNode",
    "VaultNode",
    "VaultID",
    "Account",
    "Owner",
    "ManagementFeeRate",
    "CoverRateMinimum",
    "CoverRateLiquidation",
];

const LOAN_FIXED: [&str; 18] = [
    "Sequence",
    "OwnerNode",
    "LoanBrokerNode",
    "LoanBrokerID",
    "Borrower",
    "LoanOriginationFee",
    "LoanServiceFee",
    "LatePaymentFee",
    "ClosePaymentFee",
    "OverpaymentFee",
    "InterestRate",
    "LateInterestRate",
    "CloseInterestRate",
    "OverpaymentInterestRate",
    "StartDate",
    "PaymentInterval",
    "GracePeriod",
    "LoanScale",
];

const VAULT_FIXED: [&str; 12] = [
    "VaultKind",
    "SubscriptionDate",
    "RedemptionDate",
    "Sequence",
    "OwnerNode",
    "Owner",
    "WithdrawalPolicy",
    "Scale",
    "LEVersion",
    "Asset",
    "Account",
    "ShareMPTID",
];

/// rippled `NoModifiedUnmodifiableFields` (InvariantCheck.cpp:1109-1252): an object the transaction modified
/// (not created, not deleted) keeps its LedgerEntryType and LedgerIndex, and, by type, the fields rippled lists:
/// LoanBroker (Sequence, OwnerNode, VaultNode, VaultID, Account, Owner, ManagementFeeRate, CoverRateMinimum,
/// CoverRateLiquidation); Loan (its 18 terms; with LendingProtocolV1_1 also lsfLoanOverpayment never toggles
/// and lsfLoanDefault is never cleared); Vault (12 fields, only with LendingProtocolV1_1). Threading fields are
/// not listed and may change. It fails only with LendingProtocol; before that rippled logs and passes.
///
/// LedgerIndex is compared only when both sides carry it: in engine JSON it is a client-side key a decoded
/// object may carry and an engine-built one may not, never a value a transactor writes.
#[derive(Default)]
pub struct NoModifiedUnmodifiableFields {
    changed: Vec<(Hash256, Value, Value)>,
}

impl Invariant for NoModifiedUnmodifiableFields {
    const NAME: &'static str = "NoModifiedUnmodifiableFields";
    const ABOUT: &'static str = "fields that must never change stay unchanged";

    fn visit(&mut self, change: &Change<'_>) {
        if change.is_delete {
            return;
        }
        if let (Some(before), Some(after)) = (change.before, change.after) {
            self.changed.push((*change.key, before.clone(), after.clone()));
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        let enforce = cx.view.enabled("LendingProtocol");
        let v1_1 = cx.view.enabled("LendingProtocolV1_1");
        for (key, before, after) in &self.changed {
            let mut bad: Vec<String> = Vec::new();
            if entry_type(before) != entry_type(after) {
                bad.push("LedgerEntryType".into());
            }
            if let (Some(x), Some(y)) = (before.get("LedgerIndex"), after.get("LedgerIndex")) {
                if !same_value("LedgerIndex", x, y) {
                    bad.push("LedgerIndex".into());
                }
            }
            let ty = entry_type(after).unwrap_or("");
            let format = ledger_format(ty);
            let fixed: &[&str] = match ty {
                "LoanBroker" => &LOAN_BROKER_FIXED,
                "Loan" => &LOAN_FIXED,
                "Vault" if v1_1 => &VAULT_FIXED,
                _ => &[],
            };
            // AlphaNet: a loan that is sold moves to another broker.
            let sold = ty == "Loan" && cx.tx.tx_type == "LoanTransfer";
            for f in fixed.iter().filter(|f| !(sold && f.starts_with("LoanBroker"))) {
                if field_changed(before, after, f, format.and_then(|fm| fm.style(f))) {
                    bad.push((*f).to_string());
                }
            }
            if let Some((feature, fields)) = fixed_there(ty) {
                if cx.view.enabled(feature) {
                    let changed = fields.iter().filter(|f| match **f {
                        "Flags" => flags(before) != flags(after),
                        f => field_changed(before, after, f, format.and_then(|fm| fm.style(f))),
                    });
                    bad.extend(changed.map(|f| (*f).to_string()));
                }
            }
            // 3.5.0 :1303-1305.
            if ty == "LoanBroker" && flags(before) != flags(after) && cx.view.enabled("LendingProtocolV1_2") {
                bad.push("Flags".into());
            }
            if ty == "Loan" && v1_1 {
                let (bf, af) = (flags(before), flags(after));
                if bf & LSF_LOAN_OVERPAYMENT != af & LSF_LOAN_OVERPAYMENT {
                    bad.push("lsfLoanOverpayment flag toggled".into());
                }
                if bf & LSF_LOAN_DEFAULT != 0 && af & LSF_LOAN_DEFAULT == 0 {
                    bad.push("lsfLoanDefault flag cleared".into());
                }
            }
            // Of the futures their own amendment asks it.
            let enforce = if ty.starts_with("Perp") || ty.starts_with("Margin") { true } else { enforce };
            if !bad.is_empty() && enforce {
                return Err(format!(
                    "changed an unchangeable field on {} {}: {}",
                    ty,
                    key_hex(key),
                    bad.join(", ")
                ));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------------------
// ValidAmounts
// ---------------------------------------------------------------------------------------------------------------

/// What never changes in the entries of AlphaNet's managed vaults and futures, and the amendment that says so.
fn fixed_there(ty: &str) -> Option<(&'static str, &'static [&'static str])> {
    const PERPS: &str = "PerpetualFutures";
    Some(match ty {
        "VaultManager" => ("ManagedVault", &["VaultID", "Account", "OwnerNode"]),
        "VaultPosition" => ("ManagedVault", &["VaultID", "Asset", "OwnerNode"]),
        "PerpExchange" => (
            PERPS,
            &["Flags", "Owner", "Sequence", "Account", "Asset", "Scale", "DomainID", "LiquidationRewardMin", "LiquidationChunkMin", "OwnerNode"],
        ),
        "PerpMarket" => (
            PERPS,
            &["Flags", "ExchangeID", "BaseAsset", "QuoteAsset", "IndexOracles", "IndexMaxLedgers", "PriceTick", "LotSize", "OwnerNode"],
        ),
        "MarginAccount" => (PERPS, &["Flags", "Account", "ExchangeID", "OwnerNode"]),
        "MarginPosition" => (PERPS, &["Flags", "MarginAccountID", "MarketID", "OwnerNode"]),
        "PerpOrder" => (
            PERPS,
            &[
                "Flags", "Account", "Sequence", "MarginAccountID", "MarketID", "LimitPrice", "Expiration", "Builder", "BuilderFee", "BookDirectory",
                "BookNode", "OwnerNode",
            ],
        ),
        _ => return None,
    })
}

/// `isLegalNet(a) && isLegalMPT(a)` (STAmount.h:615-626) for one STAmount field: an XRP amount's magnitude is at
/// most 1e17 drops; an MPT amount is not negative and at most 0x7FFF_FFFF_FFFF_FFFF; an IOU is always legal here.
/// A value the engine cannot read as an integer is not one rippled could hold.
fn amount_is_legal(v: &Value) -> bool {
    match v {
        Value::String(s) => {
            let digits = s.strip_prefix('-').unwrap_or(s);
            !digits.is_empty()
                && digits.bytes().all(|b| b.is_ascii_digit())
                && digits.parse::<u128>().is_ok_and(|m| m <= MAX_NATIVE_N)
        }
        Value::Number(n) => match (n.as_i64(), n.as_u64()) {
            (Some(i), _) => u128::from(i.unsigned_abs()) <= MAX_NATIVE_N,
            (None, Some(u)) => u128::from(u) <= MAX_NATIVE_N,
            _ => false,
        },
        Value::Object(o) if o.contains_key("mpt_issuance_id") => match o.get("value") {
            None => true,
            Some(Value::String(s)) => {
                let (negative, digits) = match s.strip_prefix('-') {
                    Some(d) => (true, d),
                    None => (false, s.as_str()),
                };
                if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                    return false;
                }
                match digits.parse::<u128>() {
                    Ok(m) => !(negative && m != 0) && m <= MAX_MPT_AMOUNT,
                    Err(_) => false,
                }
            }
            Some(Value::Number(n)) => n.as_u64().is_some_and(|u| u128::from(u) <= MAX_MPT_AMOUNT),
            Some(_) => false,
        },
        _ => true,
    }
}

/// `hasInvalidAmount` (STAmount.cpp:1116-1171) over an object's fields at `depth` (an SLE's own fields are at
/// depth 1). Returns the first offending field's name.
fn invalid_amount_in(obj: &Value, depth: u32) -> Option<String> {
    let map = obj.as_object()?;
    for (name, v) in map {
        if let Some(bad) = invalid_amount_field(name, v, depth) {
            return Some(bad);
        }
    }
    None
}

fn invalid_amount_field(name: &str, v: &Value, depth: u32) -> Option<String> {
    let meta = field_meta::by_name(name)?;
    if depth > 10 {
        return Some(format!("{name} (nesting deeper than 10)"));
    }
    match meta.type_code {
        6 => (!amount_is_legal(v)).then(|| format!("{name} = {v}")),
        14 => invalid_amount_in(v, depth + 1).map(|b| format!("{name}.{b}")),
        15 => {
            for elem in v.as_array()? {
                // An array element is `{"WrapperName": {fields}}`; its fields sit at depth + 1.
                let inner = match elem.as_object() {
                    Some(o) if o.len() == 1 && o.values().next().is_some_and(Value::is_object) => {
                        o.values().next().unwrap_or(elem)
                    }
                    _ => elem,
                };
                if let Some(b) = invalid_amount_in(inner, depth + 1) {
                    return Some(format!("{name}[].{b}"));
                }
            }
            None
        }
        _ => None,
    }
}

/// rippled `ValidAmounts` (InvariantCheck.cpp:1254-1283): every amount field (STAmount, nested objects and
/// arrays included) of every object the transaction created or modified is legal: XRP within 1e17 drops, MPT
/// not negative and within 2^63-1. It fails only with fixCleanup3_2_0; before that rippled logs and passes.
#[derive(Default)]
pub struct ValidAmounts {
    after: Vec<(Hash256, Value)>,
}

impl Invariant for ValidAmounts {
    const NAME: &'static str = "ValidAmounts";
    const ABOUT: &'static str = "every XRP and MPT amount is within its legal range";

    fn visit(&mut self, change: &Change<'_>) {
        if change.is_delete {
            return;
        }
        if let Some(after) = change.after {
            self.after.push((*change.key, after.clone()));
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        for (key, sle) in &self.after {
            if let Some(bad) = invalid_amount_in(sle, 1) {
                if !cx.view.enabled("fixCleanup3_2_0") {
                    return Ok(());
                }
                return Err(format!(
                    "ledger entry contains non-canonical MPT or XRP amount: {} {}: {bad}",
                    entry_type(sle).unwrap_or("?"),
                    key_hex(key)
                ));
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------------------
// ObjectHasPseudoAccount
// ---------------------------------------------------------------------------------------------------------------

/// rippled `ObjectHasPseudoAccount` (InvariantCheck.cpp:1285-1348): a deleted AMM, Vault or LoanBroker names its
/// pseudo-account (sfAccount) and that account is gone from the ledger after the transaction. Only with
/// fixCleanup3_3_0.
#[derive(Default)]
pub struct ObjectHasPseudoAccount {
    deleted: Vec<(Hash256, Value)>,
}

impl Invariant for ObjectHasPseudoAccount {
    const NAME: &'static str = "ObjectHasPseudoAccount";
    const ABOUT: &'static str = "deleting an AMM/vault/broker deletes its account";

    fn visit(&mut self, change: &Change<'_>) {
        if !change.is_delete {
            return;
        }
        let Some(before) = change.before.or(change.after) else { return };
        if matches!(entry_type(before), Some("AMM" | "Vault" | "LoanBroker" | "PerpExchange" | "VaultManager")) {
            self.deleted.push((*change.key, before.clone()));
        }
    }

    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        if !cx.view.enabled("fixCleanup3_3_0") || self.deleted.is_empty() {
            return Ok(());
        }
        let mut errors = Vec::new();
        for (key, sle) in &self.deleted {
            let ty = entry_type(sle).unwrap_or("?");
            let Some(account) = account_of(sle, "Account") else {
                errors.push(format!("deleted {ty} {} is missing pseudo-account field", key_hex(key)));
                continue;
            };
            if cx.view.read(&keylet::account_root_key(&account)).is_some() {
                errors.push(format!(
                    "deleted {ty} {} without deleting its pseudo-account {}",
                    key_hex(key),
                    acct_hex(&account)
                ));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::testkit::{run, state_with, tx, Touch};
    use super::*;
    use serde_json::json;

    const ISSUER: [u8; 20] = [0x11; 20];
    const HOLDER: [u8; 20] = [0x22; 20];
    const OTHER: [u8; 20] = [0x33; 20];
    const MPT_ID: &str = "000000011111111111111111111111111111111111111111";

    fn h(b: u8) -> Hash256 {
        Hash256([b; 32])
    }

    fn a(x: &[u8; 20]) -> String {
        hex::encode(x)
    }

    fn account_set() -> crate::ledger::transactor::TxFields {
        tx(json!({"TransactionType": "AccountSet", "Account": a(&ISSUER), "Fee": "10", "Sequence": 1}))
    }

    fn typed(t: &str) -> crate::ledger::transactor::TxFields {
        tx(json!({"TransactionType": t, "Account": a(&ISSUER), "Fee": "10", "Sequence": 1}))
    }

    fn modified(key: Hash256, before: Value, after: Value) -> Touch {
        (key, Some(before), Some(after), false)
    }

    fn created(key: Hash256, after: Value) -> Touch {
        (key, None, Some(after), false)
    }

    fn deleted(key: Hash256, before: Value) -> Touch {
        (key, Some(before.clone()), Some(before), true)
    }

    fn line(low_limit: Value, high_limit: Value, flags: u32) -> Value {
        json!({"LedgerEntryType": "RippleState", "Flags": flags,
               "Balance": {"currency": "USD", "issuer": "0000000000000000000000000000000000000001", "value": "0"},
               "LowLimit": low_limit, "HighLimit": high_limit})
    }

    fn usd(issuer: &[u8; 20], value: &str) -> Value {
        json!({"currency": "USD", "issuer": a(issuer), "value": value})
    }

    fn expect_err(r: Result<(), String>, needle: &str) {
        match r {
            Err(why) => assert!(why.contains(needle), "expected {needle:?}, got {why:?}"),
            Ok(()) => panic!("expected failure {needle:?}, got Ok"),
        }
    }

    // ---- NoXRPTrustLines -------------------------------------------------------------------------------------

    #[test]
    fn no_xrp_trust_lines() {
        let s = state_with(&["fixCleanup3_1_3"]);
        let good = line(usd(&ISSUER, "0"), usd(&HOLDER, "100"), 0);
        assert!(run::<NoXRPTrustLines>(&s, &[created(h(1), good.clone())], &account_set(), "tesSUCCESS", 10).is_ok());
        // rippled's own case: a line built with no limits (default STAmount is XRP).
        let bare = json!({"LedgerEntryType": "RippleState", "Flags": 0});
        expect_err(run::<NoXRPTrustLines>(&s, &[created(h(1), bare)], &account_set(), "tesSUCCESS", 10), "XRP trust line");
        let xrp_low = line(json!("0"), usd(&HOLDER, "0"), 0);
        expect_err(
            run::<NoXRPTrustLines>(&s, &[created(h(1), xrp_low.clone())], &account_set(), "tesSUCCESS", 10),
            "XRP trust line",
        );
        let xrp_high = line(usd(&ISSUER, "0"), json!({"currency": "XRP", "value": "0"}), 0);
        expect_err(run::<NoXRPTrustLines>(&s, &[created(h(1), xrp_high)], &account_set(), "tesSUCCESS", 10), "XRP");
        // Deleted lines are visited too.
        expect_err(run::<NoXRPTrustLines>(&s, &[deleted(h(1), xrp_low)], &account_set(), "tesSUCCESS", 10), "XRP");
    }

    #[test]
    fn no_xrp_trust_lines_overwrite_rule_follows_fix_cleanup_3_1_3() {
        let bad = line(json!("0"), usd(&HOLDER, "0"), 0);
        let good = line(usd(&ISSUER, "0"), usd(&HOLDER, "0"), 0);
        let bad_then_good = [created(h(1), bad.clone()), created(h(2), good.clone())];
        let good_then_bad = [created(h(1), good), created(h(2), bad)];
        let on = state_with(&["fixCleanup3_1_3"]);
        let off = state_with(&[]);
        expect_err(run::<NoXRPTrustLines>(&on, &bad_then_good, &account_set(), "tesSUCCESS", 10), "XRP");
        assert!(run::<NoXRPTrustLines>(&off, &bad_then_good, &account_set(), "tesSUCCESS", 10).is_ok());
        expect_err(run::<NoXRPTrustLines>(&off, &good_then_bad, &account_set(), "tesSUCCESS", 10), "XRP");
    }

    // ---- NoDeepFreezeTrustLinesWithoutFreeze -----------------------------------------------------------------

    #[test]
    fn deep_freeze_needs_freeze() {
        let s = state_with(&["fixCleanup3_1_3"]);
        let run_flags = |f: u32| {
            let l = line(usd(&ISSUER, "0"), usd(&HOLDER, "0"), f);
            run::<NoDeepFreezeTrustLinesWithoutFreeze>(&s, &[created(h(1), l)], &account_set(), "tesSUCCESS", 10)
        };
        // rippled's five failing cases.
        for f in [
            LSF_LOW_DEEP_FREEZE,
            LSF_HIGH_DEEP_FREEZE,
            LSF_LOW_DEEP_FREEZE | LSF_HIGH_DEEP_FREEZE,
            LSF_LOW_DEEP_FREEZE | LSF_HIGH_FREEZE,
            LSF_LOW_FREEZE | LSF_HIGH_DEEP_FREEZE,
        ] {
            expect_err(run_flags(f), "deep freeze flag without normal freeze");
        }
        for f in [
            0,
            LSF_LOW_FREEZE,
            LSF_LOW_FREEZE | LSF_LOW_DEEP_FREEZE,
            LSF_LOW_FREEZE | LSF_LOW_DEEP_FREEZE | LSF_HIGH_FREEZE | LSF_HIGH_DEEP_FREEZE,
        ] {
            assert!(run_flags(f).is_ok(), "flags {f:#x}");
        }
    }

    #[test]
    fn deep_freeze_overwrite_rule_follows_fix_cleanup_3_1_3() {
        let bad = line(usd(&ISSUER, "0"), usd(&HOLDER, "0"), LSF_LOW_DEEP_FREEZE);
        let good = line(usd(&ISSUER, "0"), usd(&HOLDER, "0"), 0);
        let touches = [created(h(1), bad), created(h(2), good)];
        expect_err(
            run::<NoDeepFreezeTrustLinesWithoutFreeze>(&state_with(&["fixCleanup3_1_3"]), &touches, &account_set(), "tesSUCCESS", 10),
            "deep freeze",
        );
        assert!(run::<NoDeepFreezeTrustLinesWithoutFreeze>(&state_with(&[]), &touches, &account_set(), "tesSUCCESS", 10).is_ok());
    }

    // ---- ValidNewAccountRoot ---------------------------------------------------------------------------------

    fn root(seq: u32, extra: Value) -> Value {
        let mut r = json!({"LedgerEntryType": "AccountRoot", "Account": a(&OTHER), "Balance": "20000000",
                           "Flags": 0, "OwnerCount": 0, "Sequence": seq});
        for (k, v) in extra.as_object().expect("obj") {
            r[k] = v.clone();
        }
        r
    }

    const PSEUDO_FLAGS: u32 = LSF_DISABLE_MASTER | LSF_DEFAULT_RIPPLE | LSF_DEPOSIT_AUTH;

    #[test]
    fn new_account_root_from_a_payment_passes() {
        let s = state_with(&[]);
        // testkit's ledger_seq is 101.
        let r = run::<ValidNewAccountRoot>(&s, &[created(h(1), root(101, json!({})))], &typed("Payment"), "tesSUCCESS", 10);
        assert!(r.is_ok(), "{r:?}");
        // No account created: nothing to check.
        assert!(run::<ValidNewAccountRoot>(&s, &[], &account_set(), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn new_account_root_failures() {
        let s = state_with(&["SingleAssetVault"]);
        expect_err(
            run::<ValidNewAccountRoot>(&s, &[created(h(1), root(101, json!({})))], &account_set(), "tesSUCCESS", 10),
            "created illegally",
        );
        expect_err(
            run::<ValidNewAccountRoot>(&s, &[created(h(1), root(101, json!({})))], &typed("Payment"), "tecPATH_DRY", 10),
            "created illegally",
        );
        expect_err(
            run::<ValidNewAccountRoot>(
                &s,
                &[created(h(1), root(101, json!({}))), created(h(2), root(101, json!({})))],
                &typed("Payment"),
                "tesSUCCESS",
                10,
            ),
            "multiple accounts",
        );
        expect_err(
            run::<ValidNewAccountRoot>(&s, &[created(h(1), root(102, json!({})))], &typed("Payment"), "tesSUCCESS", 10),
            "wrong starting sequence",
        );
        let amm = |seq: u32, f: u32| root(seq, json!({"AMMID": "01".repeat(32), "Flags": f}));
        expect_err(
            run::<ValidNewAccountRoot>(&s, &[created(h(1), amm(0, LSF_DISABLE_MASTER | LSF_DEFAULT_RIPPLE))], &typed("Payment"), "tesSUCCESS", 10),
            "wrong transaction type",
        );
        expect_err(
            run::<ValidNewAccountRoot>(&s, &[created(h(1), amm(101, PSEUDO_FLAGS))], &typed("AMMCreate"), "tesSUCCESS", 10),
            "wrong starting sequence",
        );
        expect_err(
            run::<ValidNewAccountRoot>(&s, &[created(h(1), amm(0, LSF_DISABLE_MASTER | LSF_DEFAULT_RIPPLE))], &typed("VaultCreate"), "tesSUCCESS", 10),
            "wrong flags",
        );
        expect_err(
            run::<ValidNewAccountRoot>(&s, &[created(h(1), amm(0, PSEUDO_FLAGS | 0x0002_0000))], &typed("AMMCreate"), "tesSUCCESS", 10),
            "wrong flags",
        );
        let ok = run::<ValidNewAccountRoot>(&s, &[created(h(1), amm(0, PSEUDO_FLAGS))], &typed("AMMCreate"), "tesSUCCESS", 10);
        assert!(ok.is_ok(), "{ok:?}");
        let ok = run::<ValidNewAccountRoot>(
            &s,
            &[created(h(1), root(0, json!({"LoanBrokerID": "02".repeat(32), "Flags": PSEUDO_FLAGS})))],
            &typed("LoanBrokerSet"),
            "tesSUCCESS",
            10,
        );
        assert!(ok.is_ok(), "{ok:?}");
    }

    #[test]
    fn new_pseudo_account_rules_need_single_asset_vault_or_lending() {
        // Before SingleAssetVault/LendingProtocol an AMM account starts at the ledger sequence (mainnet AMMs).
        let off = state_with(&[]);
        let amm = root(101, json!({"AMMID": "01".repeat(32), "Flags": PSEUDO_FLAGS}));
        assert!(run::<ValidNewAccountRoot>(&off, &[created(h(1), amm.clone())], &typed("AMMCreate"), "tesSUCCESS", 10).is_ok());
        // With LendingProtocol alone it is a pseudo-account and must start at 0.
        let lending = state_with(&["LendingProtocol"]);
        expect_err(
            run::<ValidNewAccountRoot>(&lending, &[created(h(1), amm)], &typed("AMMCreate"), "tesSUCCESS", 10),
            "wrong starting sequence",
        );
        // Off: a Payment-made AMMID root is judged as an ordinary account (sequence 0 is wrong, not the type).
        let bad = root(0, json!({"AMMID": "01".repeat(32), "Flags": PSEUDO_FLAGS}));
        expect_err(
            run::<ValidNewAccountRoot>(&off, &[created(h(1), bad)], &typed("Payment"), "tesSUCCESS", 10),
            "wrong starting sequence",
        );
    }

    // ---- ValidClawback ---------------------------------------------------------------------------------------

    /// The holder's USD line with the holder holding `held` (positive). HOLDER > ISSUER, so the holder is the
    /// high side and the balance (low's view) is the negation.
    fn holder_line(held: &str) -> Value {
        let bal = match held.strip_prefix('-') {
            Some(owed) => owed.to_string(),
            None if held == "0" => "0".to_string(),
            None => format!("-{held}"),
        };
        json!({"LedgerEntryType": "RippleState", "Flags": 0,
               "Balance": {"currency": "USD", "issuer": "0000000000000000000000000000000000000001", "value": bal},
               "LowLimit": usd(&ISSUER, "0"), "HighLimit": usd(&HOLDER, "1000")})
    }

    fn usd_line_key() -> Hash256 {
        keylet::ripple_state_key(&HOLDER, &ISSUER, &crate::tx::offer::amount_currency20(&json!({"currency": "USD"})).expect("usd"))
    }

    fn iou_clawback(value: &str) -> crate::ledger::transactor::TxFields {
        tx(json!({"TransactionType": "Clawback", "Account": a(&ISSUER), "Fee": "10", "Sequence": 1,
                  "Amount": {"currency": "USD", "issuer": a(&HOLDER), "value": value}}))
    }

    fn mpt_clawback(value: &str, holder: Option<&[u8; 20]>) -> crate::ledger::transactor::TxFields {
        let mut t = json!({"TransactionType": "Clawback", "Account": a(&ISSUER), "Fee": "10", "Sequence": 1,
                           "Amount": {"mpt_issuance_id": MPT_ID, "value": value}});
        if let Some(hd) = holder {
            t["Holder"] = json!(a(hd));
        }
        tx(t)
    }

    fn mptoken(holder: &[u8; 20], amount: u64) -> Value {
        json!({"LedgerEntryType": "MPToken", "Flags": 0, "Account": a(holder), "MPTokenIssuanceID": MPT_ID,
               "MPTAmount": amount.to_string(), "OwnerNode": "0"})
    }

    #[test]
    fn clawback_valid_iou_and_mpt() {
        let s = state_with(&["MPTokensV2"]);
        let k = usd_line_key();
        let r = run::<ValidClawback>(&s, &[modified(k, holder_line("100"), holder_line("90"))], &iou_clawback("10"), "tesSUCCESS", 10);
        assert!(r.is_ok(), "{r:?}");
        // Asking for more than held claws what is there.
        let r = run::<ValidClawback>(&s, &[modified(k, holder_line("100"), holder_line("0"))], &iou_clawback("150"), "tesSUCCESS", 10);
        assert!(r.is_ok(), "{r:?}");
        // Full clawback deleting the line: no after reads as zero.
        let r = run::<ValidClawback>(&s, &[deleted(k, holder_line("100"))], &iou_clawback("100"), "tesSUCCESS", 10);
        assert!(r.is_ok(), "{r:?}");
        let r = run::<ValidClawback>(&s, &[modified(h(9), mptoken(&HOLDER, 100), mptoken(&HOLDER, 90))], &mpt_clawback("10", Some(&HOLDER)), "tesSUCCESS", 10);
        assert!(r.is_ok(), "{r:?}");
        // Other transaction types are not judged; a tec Clawback with no line touched passes.
        let two = [modified(k, holder_line("100"), holder_line("90")), modified(h(8), holder_line("1"), holder_line("2"))];
        assert!(run::<ValidClawback>(&s, &two, &typed("Payment"), "tesSUCCESS", 10).is_ok());
        assert!(run::<ValidClawback>(&s, &[], &iou_clawback("10"), "tecNO_LINE", 10).is_ok());
    }

    #[test]
    fn clawback_count_and_failure_rules() {
        let s = state_with(&[]);
        let k = usd_line_key();
        let two = [modified(k, holder_line("100"), holder_line("90")), modified(h(8), holder_line("1"), holder_line("2"))];
        expect_err(run::<ValidClawback>(&s, &two, &iou_clawback("10"), "tesSUCCESS", 10), "more than one trustline");
        let two_mpt = [modified(h(8), mptoken(&HOLDER, 5), mptoken(&HOLDER, 4)), modified(h(9), mptoken(&OTHER, 5), mptoken(&OTHER, 4))];
        expect_err(run::<ValidClawback>(&s, &two_mpt, &mpt_clawback("1", Some(&HOLDER)), "tesSUCCESS", 10), "more than one mptokens");
        expect_err(
            run::<ValidClawback>(&s, &[modified(k, holder_line("100"), holder_line("90"))], &iou_clawback("10"), "tecNO_PERMISSION", 10),
            "trustlines were changed despite failure",
        );
        expect_err(
            run::<ValidClawback>(&s, &[modified(h(9), mptoken(&HOLDER, 100), mptoken(&HOLDER, 90))], &mpt_clawback("10", Some(&HOLDER)), "tecNO_PERMISSION", 10),
            "mptokens were changed despite failure",
        );
        // A negative holder balance fails with or without MPTokensV2.
        for s in [state_with(&[]), state_with(&["MPTokensV2"])] {
            expect_err(
                run::<ValidClawback>(&s, &[modified(k, holder_line("100"), holder_line("-80"))], &iou_clawback("10"), "tesSUCCESS", 10),
                "balance is negative",
            );
        }
    }

    #[test]
    fn clawback_balance_rules_fail_only_with_mptokens_v2() {
        let on = state_with(&["MPTokensV2"]);
        let off = state_with(&[]);
        let k = usd_line_key();
        let eur_key = h(7);
        let both = |r_on: Result<(), String>, r_off: Result<(), String>, needle: &str| {
            expect_err(r_on, needle);
            assert!(r_off.is_ok(), "{needle}: {r_off:?}");
        };
        let bad_delta = [modified(k, holder_line("100"), holder_line("80"))];
        both(
            run::<ValidClawback>(&on, &bad_delta, &iou_clawback("10"), "tesSUCCESS", 10),
            run::<ValidClawback>(&off, &bad_delta, &iou_clawback("10"), "tesSUCCESS", 10),
            "balance change is invalid",
        );
        let grew = [modified(k, holder_line("100"), holder_line("110"))];
        expect_err(run::<ValidClawback>(&on, &grew, &iou_clawback("10"), "tesSUCCESS", 10), "balance change is invalid");
        let wrong_line = [modified(eur_key, holder_line("100"), holder_line("90"))];
        both(
            run::<ValidClawback>(&on, &wrong_line, &iou_clawback("10"), "tesSUCCESS", 10),
            run::<ValidClawback>(&off, &wrong_line, &iou_clawback("10"), "tesSUCCESS", 10),
            "changed the wrong line",
        );
        let zero = [modified(k, holder_line("100"), holder_line("90"))];
        both(
            run::<ValidClawback>(&on, &zero, &iou_clawback("0"), "tesSUCCESS", 10),
            run::<ValidClawback>(&off, &zero, &iou_clawback("0"), "tesSUCCESS", 10),
            "amount is invalid",
        );
        both(
            run::<ValidClawback>(&on, &zero, &iou_clawback("-10"), "tesSUCCESS", 10),
            run::<ValidClawback>(&off, &zero, &iou_clawback("-10"), "tesSUCCESS", 10),
            "amount is invalid",
        );
        // An IOU clawback where only an MPToken changed: with MPTokensV2 it is judged (no line: wrong line).
        let only_mpt = [modified(h(9), mptoken(&HOLDER, 100), mptoken(&HOLDER, 90))];
        both(
            run::<ValidClawback>(&on, &only_mpt, &iou_clawback("10"), "tesSUCCESS", 10),
            run::<ValidClawback>(&off, &only_mpt, &iou_clawback("10"), "tesSUCCESS", 10),
            "changed the wrong line",
        );
        let line_and_mpt = [modified(k, holder_line("100"), holder_line("90")), modified(h(9), mptoken(&HOLDER, 100), mptoken(&HOLDER, 90))];
        expect_err(run::<ValidClawback>(&on, &line_and_mpt, &mpt_clawback("10", Some(&HOLDER)), "tesSUCCESS", 10), "both changed");
        assert!(run::<ValidClawback>(&off, &line_and_mpt, &mpt_clawback("10", Some(&HOLDER)), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn clawback_mpt_failures() {
        let on = state_with(&["MPTokensV2"]);
        let tok = [modified(h(9), mptoken(&HOLDER, 100), mptoken(&HOLDER, 90))];
        expect_err(run::<ValidClawback>(&on, &tok, &mpt_clawback("10", None), "tesSUCCESS", 10), "missing holder");
        let gone = [deleted(h(9), mptoken(&HOLDER, 100))];
        expect_err(run::<ValidClawback>(&on, &gone, &mpt_clawback("10", Some(&HOLDER)), "tesSUCCESS", 10), "token is missing");
        let other = [modified(h(9), mptoken(&OTHER, 100), mptoken(&OTHER, 90))];
        expect_err(run::<ValidClawback>(&on, &other, &mpt_clawback("10", Some(&HOLDER)), "tesSUCCESS", 10), "wrong token");
        expect_err(run::<ValidClawback>(&on, &tok, &mpt_clawback("20", Some(&HOLDER)), "tesSUCCESS", 10), "balance change is invalid");
        expect_err(run::<ValidClawback>(&on, &tok, &mpt_clawback("0", Some(&HOLDER)), "tesSUCCESS", 10), "amount is invalid");
        // Before MPTokensV2 an MPT clawback's single MPToken is not judged at all.
        let off = state_with(&[]);
        assert!(run::<ValidClawback>(&off, &tok, &mpt_clawback("20", Some(&HOLDER)), "tesSUCCESS", 10).is_ok());
    }

    // ---- ValidPseudoAccounts ---------------------------------------------------------------------------------

    /// A vault's pseudo-account with `extra` applied (a null removes the field).
    fn vault_pseudo(extra: Value) -> Value {
        let mut v = root(0, json!({"VaultID": "05".repeat(32), "Flags": PSEUDO_FLAGS}));
        for (k, x) in extra.as_object().expect("obj") {
            v = with(v, k, x.clone());
        }
        v
    }

    #[test]
    fn pseudo_accounts() {
        let s = state_with(&["SingleAssetVault"]);
        let good = vault_pseudo(json!({}));
        let ok = run::<ValidPseudoAccounts>(&s, &[modified(h(1), good.clone(), vault_pseudo(json!({"Balance": "5"})))], &account_set(), "tesSUCCESS", 10);
        assert!(ok.is_ok(), "{ok:?}");
        // An ordinary account is not judged; a zeroed sponsorship count is absent.
        let plain = root(5, json!({}));
        assert!(run::<ValidPseudoAccounts>(&s, &[modified(h(2), plain.clone(), plain.clone())], &account_set(), "tesSUCCESS", 10).is_ok());
        let zero_count = vault_pseudo(json!({"SponsoredOwnerCount": 0}));
        assert!(run::<ValidPseudoAccounts>(&s, &[modified(h(1), good.clone(), zero_count)], &account_set(), "tesSUCCESS", 10).is_ok());

        let cases = [
            (json!({"VaultID": null}), "has 0 pseudo-account fields"),
            (json!({"AMMID": "05".repeat(32)}), "has 2 pseudo-account fields"),
            (json!({"LoanBrokerID": "05".repeat(32)}), "has 2 pseudo-account fields"),
            (json!({"Sequence": 12345}), "sequence changed"),
            (json!({"Flags": 0x0020_0000}), "flags are not set"),
            (json!({"RegularKey": a(&OTHER)}), "regular key"),
            (json!({"SponsoredOwnerCount": 1}), "sponsorship field"),
            (json!({"SponsoringOwnerCount": 1}), "sponsorship field"),
            (json!({"SponsoringAccountCount": 1}), "sponsorship field"),
            (json!({"Sponsor": a(&OTHER)}), "sponsorship field"),
        ];
        let off = state_with(&[]);
        for (m, needle) in cases {
            let touch = [modified(h(1), good.clone(), vault_pseudo(m))];
            expect_err(run::<ValidPseudoAccounts>(&s, &touch, &account_set(), "tesSUCCESS", 10), needle);
            assert!(run::<ValidPseudoAccounts>(&off, &touch, &account_set(), "tesSUCCESS", 10).is_ok(), "{needle} off");
        }
        // An ordinary account set to sequence 0 looks like a pseudo-account: three findings.
        let r = run::<ValidPseudoAccounts>(&s, &[modified(h(2), plain.clone(), root(0, json!({})))], &account_set(), "tesSUCCESS", 10);
        let why = r.expect_err("seq 0");
        for needle in ["has 0 pseudo-account fields", "sequence changed", "flags are not set"] {
            assert!(why.contains(needle), "{needle} in {why}");
        }
        // Deletion is ignored.
        assert!(run::<ValidPseudoAccounts>(&s, &[deleted(h(2), root(0, json!({})))], &account_set(), "tesSUCCESS", 10).is_ok());
    }

    // ---- ValidPseudoAccounts: fixCleanup3_5_0 ownership (R13) ------------------------------------------------

    /// The pseudo-accounts of rippled 3.5.0's InvariantsPseudoAccount_test.cpp (testVaultOwnership,
    /// testLoanBrokerOwnership, testAMMOwnership, testOwnEntriesAllowed), built by hand: a vault V (pseudo PV, an
    /// IOU asset USD/ISSUER, share issuance SHARE), a loan broker B on V (pseudo PB) with a loan, another broker B2
    /// with its own loan, and an AMM (pseudo PA) of XRP / USD.ISSUER.
    const PV: [u8; 20] = [0x51; 20];
    const PB: [u8; 20] = [0x52; 20];
    const PA: [u8; 20] = [0x53; 20];
    const LP: [u8; 20] = [0x54; 20];
    const LPT_CUR: &str = "03930D02208264E2E40EC1B0C09E4DB96EE197B1";
    const SHARE: &str = "000000025151515151515151515151515151515151515151";

    fn k(b: u8) -> Hash256 {
        Hash256([b; 32])
    }

    fn pseudo_root(acct: &[u8; 20], field: &str, id: Hash256) -> Value {
        json!({"LedgerEntryType": "AccountRoot", "Account": a(acct), "Balance": "0", "Flags": PSEUDO_FLAGS,
               "OwnerCount": 1, "Sequence": 0, field: key_hex(&id)})
    }

    fn ownership_state(amendments: &[&str]) -> crate::ledger::state::LedgerState {
        let mut s = state_with(amendments);
        let put = super::super::testkit::put;
        put(&mut s, keylet::account_root_key(&PV), &pseudo_root(&PV, "VaultID", k(0xA1)));
        put(&mut s, keylet::account_root_key(&PB), &pseudo_root(&PB, "LoanBrokerID", k(0xB1)));
        put(&mut s, keylet::account_root_key(&PA), &pseudo_root(&PA, "AMMID", k(0xC1)));
        put(&mut s, keylet::account_root_key(&HOLDER), &root(5, json!({"Account": a(&HOLDER)})));
        put(&mut s, k(0xA1), &json!({"LedgerEntryType": "Vault", "Account": a(&PV), "Owner": a(&HOLDER),
                                     "Asset": {"currency": "USD", "issuer": a(&ISSUER)}, "ShareMPTID": SHARE}));
        put(&mut s, k(0xB1), &json!({"LedgerEntryType": "LoanBroker", "Account": a(&PB), "Owner": a(&HOLDER),
                                     "VaultID": key_hex(&k(0xA1))}));
        put(&mut s, k(0xB2), &json!({"LedgerEntryType": "LoanBroker", "Account": a(&OTHER), "Owner": a(&HOLDER),
                                     "VaultID": key_hex(&k(0xA2))}));
        put(&mut s, k(0xD1), &json!({"LedgerEntryType": "Loan", "LoanBrokerID": key_hex(&k(0xB1))}));
        put(&mut s, k(0xD2), &json!({"LedgerEntryType": "Loan", "LoanBrokerID": key_hex(&k(0xB2))}));
        put(&mut s, k(0xC1), &json!({"LedgerEntryType": "AMM", "Account": a(&PA),
                                     "Asset": {"currency": "XRP"}, "Asset2": {"currency": "USD", "issuer": a(&ISSUER)},
                                     "LPTokenBalance": {"currency": LPT_CUR, "issuer": a(&PA), "value": "100"}}));
        put(&mut s, k(0xE1), &json!({"LedgerEntryType": "Credential", "Subject": a(&PV), "Issuer": a(&HOLDER)}));
        s
    }

    /// `owner`'s root directory page gaining `added` (the page existed with one unrelated entry, or is new).
    fn link(owner: &[u8; 20], added: &[Hash256], new_page: bool) -> Touch {
        let dir = keylet::owner_dir_key(owner);
        let page = |ix: Vec<String>| json!({"LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": a(owner),
                                            "RootIndex": key_hex(&dir), "Indexes": ix});
        let mut after: Vec<String> = vec![key_hex(&k(0x01))];
        after.extend(added.iter().map(key_hex));
        if new_page {
            created(dir, page(after[1..].to_vec()))
        } else {
            modified(dir, page(vec![key_hex(&k(0x01))]), page(after))
        }
    }

    /// Run with fixCleanup3_5_0 on and off: off always passes (pre-3.5.0), on gives `on`.
    fn owned(touches: &[Touch], on: Result<(), &str>) {
        let off = run::<ValidPseudoAccounts>(&ownership_state(&["SingleAssetVault"]), touches, &account_set(), "tesSUCCESS", 10);
        assert_eq!(off, Ok(()), "without fixCleanup3_5_0 nothing a pseudo-account owns is checked");
        for amendments in [&["fixCleanup3_5_0"][..], &["fixCleanup3_5_0", "SingleAssetVault"][..]] {
            let r = run::<ValidPseudoAccounts>(&ownership_state(amendments), touches, &account_set(), "tesSUCCESS", 10);
            match on {
                Ok(()) => assert_eq!(r, Ok(()), "{amendments:?}"),
                Err(needle) => expect_err(r, needle),
            }
        }
    }

    fn trust_line_key(x: &[u8; 20], y: &[u8; 20], cur: &str) -> Hash256 {
        keylet::ripple_state_key(x, y, &crate::tx::offer::amount_currency20(&json!({"currency": cur})).expect("cur"))
    }

    fn put_line(s: &mut crate::ledger::state::LedgerState, x: &[u8; 20], y: &[u8; 20], cur: &str) -> Hash256 {
        let (lo, hi) = if x < y { (x, y) } else { (y, x) };
        let key = trust_line_key(x, y, cur);
        super::super::testkit::put(s, key, &json!({"LedgerEntryType": "RippleState", "Flags": 0,
            "Balance": {"currency": cur, "issuer": "0000000000000000000000000000000000000001", "value": "0"},
            "LowLimit": {"currency": cur, "issuer": a(lo), "value": "0"},
            "HighLimit": {"currency": cur, "issuer": a(hi), "value": "0"}}));
        key
    }

    #[test]
    fn a_pseudo_account_may_not_be_pinned_under_fix_cleanup_3_5_0() {
        // A credential naming the vault's pseudo-account, linked into its directory (testVaultOwnership).
        owned(&[link(&PV, &[k(0xE1)], false)], Err("may not own Credential"));
        // The same for the broker's and the AMM's pseudo-accounts.
        owned(&[link(&PB, &[k(0xE1)], false)], Err("may not own Credential"));
        owned(&[link(&PA, &[k(0xE1)], true)], Err("may not own Credential"));
        // A key with no ledger entry behind it.
        owned(&[link(&PV, &[k(0x99)], false)], Err("links a missing object"));
        // Another vault's broker; another broker's loan.
        owned(&[link(&PV, &[k(0xB2)], false)], Err("may not own LoanBroker"));
        owned(&[link(&PB, &[k(0xD2)], false)], Err("may not own Loan"));
    }

    #[test]
    fn unrelated_trust_lines_may_not_be_linked_to_a_pseudo_account() {
        let mut s = ownership_state(&["fixCleanup3_5_0"]);
        let eur = put_line(&mut s, &HOLDER, &OTHER, "EUR");
        for owner in [PV, PA] {
            expect_err(
                run::<ValidPseudoAccounts>(&s, &[link(&owner, &[eur], false)], &account_set(), "tesSUCCESS", 10),
                "may not own RippleState",
            );
        }
        // The AMM's LP-token currency, but a line the AMM account is not on.
        let stray = put_line(&mut s, &HOLDER, &OTHER, LPT_CUR);
        expect_err(run::<ValidPseudoAccounts>(&s, &[link(&PA, &[stray], false)], &account_set(), "tesSUCCESS", 10), "RippleState");
    }

    /// testOwnEntriesAllowed: what real transactions link is the pseudo-account's own.
    #[test]
    fn a_pseudo_accounts_own_entries_are_allowed() {
        let mut s = ownership_state(&["fixCleanup3_5_0", "SingleAssetVault"]);
        // Vault: its share issuance, its USD holding, a broker on it.
        let mut share = [0u8; 24];
        share.copy_from_slice(&hex::decode(SHARE).expect("hex"));
        let share_key = keylet::mpt_issuance_key(&share);
        super::super::testkit::put(&mut s, share_key, &json!({"LedgerEntryType": "MPTokenIssuance", "Issuer": a(&PV), "Sequence": 2}));
        let vault_usd = put_line(&mut s, &PV, &ISSUER, "USD");
        // Broker: its loan and its vault-asset holding.
        let broker_usd = put_line(&mut s, &PB, &ISSUER, "USD");
        // AMM: the AMM object, the USD pool line, an LP's LP-token line.
        let pool_usd = put_line(&mut s, &PA, &ISSUER, "USD");
        let lp_line = put_line(&mut s, &LP, &PA, LPT_CUR);
        let touches = [
            link(&PV, &[share_key, vault_usd, k(0xB1)], false),
            link(&PB, &[k(0xD1), broker_usd], false),
            link(&PA, &[k(0xC1), pool_usd, lp_line], true),
        ];
        assert_eq!(run::<ValidPseudoAccounts>(&s, &touches, &account_set(), "tesSUCCESS", 10), Ok(()));
        // A holding of an MPT vault asset: the pseudo-account's MPToken.
        let mut mpt_vault = ownership_state(&["fixCleanup3_5_0"]);
        let mpt = "000000071111111111111111111111111111111111111111";
        let mut id = [0u8; 24];
        id.copy_from_slice(&hex::decode(mpt).expect("hex"));
        super::super::testkit::put(&mut mpt_vault, k(0xA1), &json!({"LedgerEntryType": "Vault", "Account": a(&PV),
            "Asset": {"mpt_issuance_id": mpt}, "ShareMPTID": SHARE}));
        let tok = keylet::mptoken_key(&keylet::mpt_issuance_key(&id), &PV);
        super::super::testkit::put(&mut mpt_vault, tok, &json!({"LedgerEntryType": "MPToken", "Account": a(&PV),
            "MPTokenIssuanceID": mpt}));
        assert_eq!(run::<ValidPseudoAccounts>(&mpt_vault, &[link(&PV, &[tok], false)], &account_set(), "tesSUCCESS", 10), Ok(()));
        // Someone else's MPToken of the same issuance is not the vault's holding.
        let theirs = keylet::mptoken_key(&keylet::mpt_issuance_key(&id), &HOLDER);
        super::super::testkit::put(&mut mpt_vault, theirs, &json!({"LedgerEntryType": "MPToken", "Account": a(&HOLDER),
            "MPTokenIssuanceID": mpt}));
        expect_err(run::<ValidPseudoAccounts>(&mpt_vault, &[link(&PV, &[theirs], false)], &account_set(), "tesSUCCESS", 10), "MPToken");
    }

    #[test]
    fn only_added_entries_of_pseudo_owners_are_judged() {
        let s = ownership_state(&["fixCleanup3_5_0"]);
        // An ordinary account's directory: not judged.
        assert_eq!(run::<ValidPseudoAccounts>(&s, &[link(&HOLDER, &[k(0xE1)], false)], &account_set(), "tesSUCCESS", 10), Ok(()));
        // An entry already on the page before the transaction: not an addition.
        let dir = keylet::owner_dir_key(&PV);
        let page = json!({"LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": a(&PV), "RootIndex": key_hex(&dir),
                          "Indexes": [key_hex(&k(0xE1))]});
        let mut moved = page.clone();
        moved["IndexNext"] = json!("1");
        assert_eq!(run::<ValidPseudoAccounts>(&s, &[modified(dir, page.clone(), moved)], &account_set(), "tesSUCCESS", 10), Ok(()));
        // A deleted page is ignored; a book directory (no Owner) is not an owner directory.
        assert_eq!(run::<ValidPseudoAccounts>(&s, &[deleted(dir, page)], &account_set(), "tesSUCCESS", 10), Ok(()));
        let book = json!({"LedgerEntryType": "DirectoryNode", "Flags": 0, "RootIndex": key_hex(&k(0x77)),
                          "Indexes": [key_hex(&k(0xE1))], "TakerPaysCurrency": "00".repeat(20)});
        assert_eq!(run::<ValidPseudoAccounts>(&s, &[created(k(0x77), book)], &account_set(), "tesSUCCESS", 10), Ok(()));
        // Not gated on the result: a failed transaction's fee claim never links anything, but the check runs.
        expect_err(run::<ValidPseudoAccounts>(&s, &[link(&PV, &[k(0xE1)], false)], &account_set(), "tecNO_PERMISSION", 10), "Credential");
    }

    /// The SingleAssetVault-gated field errors come first: with SAV on they fail before the ownership check, and
    /// with SAV off they are only logged and the ownership check still runs (rippled's finalize order).
    #[test]
    fn pseudo_field_errors_then_ownership() {
        let s = ownership_state(&["fixCleanup3_5_0"]);
        let bad_root = modified(keylet::account_root_key(&PV), pseudo_root(&PV, "VaultID", k(0xA1)),
            { let mut r = pseudo_root(&PV, "VaultID", k(0xA1)); r["Flags"] = json!(0); r });
        expect_err(run::<ValidPseudoAccounts>(&s, &[bad_root.clone(), link(&PV, &[k(0xE1)], false)], &account_set(), "tesSUCCESS", 10), "may not own Credential");
        assert_eq!(run::<ValidPseudoAccounts>(&s, &[bad_root.clone()], &account_set(), "tesSUCCESS", 10), Ok(()));
        let s = ownership_state(&["fixCleanup3_5_0", "SingleAssetVault"]);
        expect_err(run::<ValidPseudoAccounts>(&s, &[bad_root, link(&PV, &[k(0xE1)], false)], &account_set(), "tesSUCCESS", 10), "flags are not set");
    }

    // ---- NoModifiedUnmodifiableFields ------------------------------------------------------------------------

    fn broker() -> Value {
        json!({"LedgerEntryType": "LoanBroker", "Flags": 0, "PreviousTxnID": "AA".repeat(32), "PreviousTxnLgrSeq": 5,
               "Sequence": 7, "OwnerNode": "0", "VaultNode": "1", "VaultID": "05".repeat(32), "Account": a(&OTHER),
               "Owner": a(&ISSUER), "LoanSequence": 1, "ManagementFeeRate": 10, "CoverRateMinimum": 100,
               "CoverRateLiquidation": 50, "DebtTotal": "100"})
    }

    fn with(mut v: Value, k: &str, x: Value) -> Value {
        if x.is_null() {
            v.as_object_mut().expect("obj").remove(k);
        } else {
            v[k] = x;
        }
        v
    }

    /// AlphaNet's managed vaults and futures.
    #[test]
    fn unmodifiable_fields_of_alphanets_entries() {
        let on = state_with(&["LendingProtocol", "ManagedVault", "PerpetualFutures"]);
        let lending_only = state_with(&["LendingProtocol"]);
        let e = |ty: &str| json!({"LedgerEntryType": ty, "Flags": 0, "Account": a(&OTHER), "VaultID": "05".repeat(32), "MarketID": "06".repeat(32), "LotSize": "5"});
        for (ty, f, v) in [
            ("VaultManager", "VaultID", json!("07".repeat(32))),
            ("VaultManager", "Account", json!(a(&ISSUER))),
            ("VaultPosition", "VaultID", json!("07".repeat(32))),
            ("PerpExchange", "Account", json!(a(&ISSUER))),
            ("PerpExchange", "Flags", json!(1)),
            ("PerpMarket", "LotSize", json!("6")),
            ("PerpMarket", "IndexOracles", json!([{"PriceOracle": {"OracleDocumentID": 1}}])),
            ("MarginAccount", "Account", json!(a(&ISSUER))),
            ("MarginPosition", "MarketID", json!("07".repeat(32))),
            ("PerpOrder", "LimitPrice", json!("3")),
        ] {
            let said = |st: &_, after: Value| {
                run::<NoModifiedUnmodifiableFields>(st, &[modified(h(1), e(ty), after)], &account_set(), "tesSUCCESS", 10)
            };
            expect_err(said(&on, with(e(ty), f, v.clone())), f);
            assert!(said(&lending_only, with(e(ty), f, v)).is_ok(), "{ty} {f} without its amendment");
            assert!(said(&on, with(e(ty), "DebtTotal", json!("5"))).is_ok(), "{ty}: another field");
        }
        // 3.5.0: a broker's flags, once LendingProtocolV1_2 is on.
        let private = [modified(h(1), broker(), with(broker(), "Flags", json!(0x10000)))];
        assert!(run::<NoModifiedUnmodifiableFields>(&on, &private, &account_set(), "tesSUCCESS", 10).is_ok());
        let v1_2 = state_with(&["LendingProtocol", "LendingProtocolV1_2"]);
        expect_err(run::<NoModifiedUnmodifiableFields>(&v1_2, &private, &account_set(), "tesSUCCESS", 10), "Flags");
    }

    #[test]
    fn unmodifiable_loan_broker_fields() {
        let on = state_with(&["LendingProtocol"]);
        let off = state_with(&[]);
        let b = broker();
        // Threading, mutable fields and the default-vs-absent spelling of a field pass.
        let fine = with(with(with(b.clone(), "PreviousTxnID", json!("BB".repeat(32))), "DebtTotal", json!("200")), "OwnerNode", Value::Null);
        let r = run::<NoModifiedUnmodifiableFields>(&on, &[modified(h(1), b.clone(), fine)], &account_set(), "tesSUCCESS", 10);
        assert!(r.is_ok(), "{r:?}");
        let mods = [
            ("Sequence", json!(8)),
            ("OwnerNode", json!("1")),
            ("VaultNode", json!("2")),
            ("VaultID", json!("06".repeat(32))),
            ("Account", json!(a(&ISSUER))),
            ("Owner", json!(a(&OTHER))),
            ("ManagementFeeRate", json!(11)),
            ("CoverRateMinimum", json!(101)),
            ("CoverRateLiquidation", json!(51)),
            ("LedgerEntryType", json!("Loan")),
        ];
        for (f, v) in mods {
            let touch = [modified(h(1), b.clone(), with(b.clone(), f, v))];
            expect_err(run::<NoModifiedUnmodifiableFields>(&on, &touch, &account_set(), "tesSUCCESS", 10), "changed an unchangeable field");
            assert!(run::<NoModifiedUnmodifiableFields>(&off, &touch, &account_set(), "tesSUCCESS", 10).is_ok(), "{f} off");
        }
        // LedgerIndex, when both sides carry it; and any type's LedgerEntryType.
        let root_a = with(root(5, json!({})), "LedgerIndex", json!("01".repeat(32)));
        let touch = [modified(h(2), root_a.clone(), with(root_a.clone(), "LedgerIndex", json!("02".repeat(32))))];
        expect_err(run::<NoModifiedUnmodifiableFields>(&on, &touch, &account_set(), "tesSUCCESS", 10), "LedgerIndex");
        let touch = [modified(h(2), root_a.clone(), with(root_a, "LedgerEntryType", json!("Offer")))];
        expect_err(run::<NoModifiedUnmodifiableFields>(&on, &touch, &account_set(), "tesSUCCESS", 10), "LedgerEntryType");
        // Created and deleted objects are not judged.
        assert!(run::<NoModifiedUnmodifiableFields>(&on, &[deleted(h(1), b)], &account_set(), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn unmodifiable_fields_compare_values_not_spellings() {
        // The genesis account, as decoded state spells it and as the engine writes it.
        const GENESIS_R: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";
        const GENESIS_HEX: &str = "b5f762798a53d543a014caf8b297cff8f2f937e8";
        let on = state_with(&["LendingProtocol"]);
        let before = with(with(with(broker(), "Owner", json!(GENESIS_R)), "OwnerNode", json!(16)), "VaultNode", json!("A"));
        let respelled = with(with(with(before.clone(), "Owner", json!(GENESIS_HEX)), "OwnerNode", json!("10")), "VaultNode", json!(10));
        let r = run::<NoModifiedUnmodifiableFields>(&on, &[modified(h(1), before.clone(), respelled)], &account_set(), "tesSUCCESS", 10);
        assert!(r.is_ok(), "{r:?}");
        let loan_r = with(loan(0), "Borrower", json!(GENESIS_R));
        let loan_hex = with(with(loan(0), "Borrower", json!(GENESIS_HEX.to_uppercase())), "LoanBrokerNode", json!(0));
        let r = run::<NoModifiedUnmodifiableFields>(&on, &[modified(h(2), loan_r, loan_hex)], &account_set(), "tesSUCCESS", 10);
        assert!(r.is_ok(), "{r:?}");
        // Real changes under mixed spellings still fail.
        for (f, x) in [("Owner", json!(a(&OTHER))), ("OwnerNode", json!("11")), ("VaultNode", json!(11))] {
            let touch = [modified(h(1), before.clone(), with(before.clone(), f, x))];
            expect_err(run::<NoModifiedUnmodifiableFields>(&on, &touch, &account_set(), "tesSUCCESS", 10), f);
        }
    }

    fn loan(flags_: u32) -> Value {
        json!({"LedgerEntryType": "Loan", "Flags": flags_, "PreviousTxnID": "AA".repeat(32), "PreviousTxnLgrSeq": 5,
               "OwnerNode": "0", "LoanBrokerNode": "0", "LoanBrokerID": "05".repeat(32), "LoanSequence": 1,
               "Borrower": a(&HOLDER), "LoanOriginationFee": "1000", "InterestRate": 500, "StartDate": 1000,
               "PaymentInterval": 60, "GracePeriod": 60, "PeriodicPayment": "10", "PrincipalOutstanding": "100",
               "LoanScale": -3})
    }

    #[test]
    fn unmodifiable_loan_fields_and_flags() {
        let all = state_with(&["LendingProtocol", "LendingProtocolV1_1"]);
        let no_v11 = state_with(&["LendingProtocol"]);
        let l = loan(0);
        // Payment-like changes and a respelled Number pass.
        let paid = with(with(l.clone(), "PrincipalOutstanding", json!("90")), "LoanOriginationFee", json!("1e3"));
        let r = run::<NoModifiedUnmodifiableFields>(&all, &[modified(h(1), l.clone(), paid)], &account_set(), "tesSUCCESS", 10);
        assert!(r.is_ok(), "{r:?}");
        for (f, v) in [
            ("Borrower", json!(a(&OTHER))),
            ("LoanOriginationFee", json!("1001")),
            ("InterestRate", json!(501)),
            ("StartDate", json!(1001)),
            ("PaymentInterval", json!(61)),
            ("GracePeriod", Value::Null),
            ("LoanScale", json!(-2)),
            ("LoanBrokerID", json!("06".repeat(32))),
        ] {
            let touch = [modified(h(1), l.clone(), with(l.clone(), f, v))];
            expect_err(run::<NoModifiedUnmodifiableFields>(&all, &touch, &account_set(), "tesSUCCESS", 10), f);
        }
        let flag_cases = [
            (LSF_LOAN_OVERPAYMENT, 0, "lsfLoanOverpayment"),
            (0, LSF_LOAN_OVERPAYMENT, "lsfLoanOverpayment"),
            (LSF_LOAN_DEFAULT, 0, "lsfLoanDefault"),
        ];
        for (bf, af, needle) in flag_cases {
            let touch = [modified(h(1), loan(bf), loan(af))];
            expect_err(run::<NoModifiedUnmodifiableFields>(&all, &touch, &account_set(), "tesSUCCESS", 10), needle);
            assert!(run::<NoModifiedUnmodifiableFields>(&no_v11, &touch, &account_set(), "tesSUCCESS", 10).is_ok(), "{needle} pre-V1_1");
        }
        // Defaulting a loan sets the flag: allowed.
        assert!(run::<NoModifiedUnmodifiableFields>(&all, &[modified(h(1), loan(0), loan(LSF_LOAN_DEFAULT))], &account_set(), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn unmodifiable_vault_fields_need_lending_v1_1() {
        let all = state_with(&["LendingProtocol", "LendingProtocolV1_1"]);
        let no_v11 = state_with(&["LendingProtocol"]);
        let v = json!({"LedgerEntryType": "Vault", "Flags": 0, "PreviousTxnID": "AA".repeat(32), "PreviousTxnLgrSeq": 5,
                       "Sequence": 3, "OwnerNode": "0", "Owner": a(&ISSUER), "Account": a(&OTHER),
                       "Asset": {"currency": "XRP"}, "AssetsTotal": "100", "ShareMPTID": "00".repeat(24),
                       "WithdrawalPolicy": 1, "VaultKind": 1, "SubscriptionDate": 1000, "RedemptionDate": 9000});
        // A deposit and an Asset spelled with the zero currency pass.
        let dep = with(with(v.clone(), "AssetsTotal", json!("200")), "Asset", json!({"currency": "0".repeat(40)}));
        let r = run::<NoModifiedUnmodifiableFields>(&all, &[modified(h(1), v.clone(), dep)], &account_set(), "tesSUCCESS", 10);
        assert!(r.is_ok(), "{r:?}");
        for (f, x) in [
            ("VaultKind", json!(2)),
            ("SubscriptionDate", json!(1001)),
            ("RedemptionDate", Value::Null),
            ("Asset", json!({"currency": "USD", "issuer": a(&ISSUER)})),
            ("ShareMPTID", json!("01".repeat(24))),
            ("WithdrawalPolicy", json!(2)),
        ] {
            let touch = [modified(h(1), v.clone(), with(v.clone(), f, x))];
            expect_err(run::<NoModifiedUnmodifiableFields>(&all, &touch, &account_set(), "tesSUCCESS", 10), f);
            assert!(run::<NoModifiedUnmodifiableFields>(&no_v11, &touch, &account_set(), "tesSUCCESS", 10).is_ok(), "{f} pre-V1_1");
        }
    }

    // ---- ValidAmounts ----------------------------------------------------------------------------------------

    fn check_obj(send_max: Value) -> Value {
        json!({"LedgerEntryType": "Check", "Flags": 0, "Account": a(&ISSUER), "Destination": a(&HOLDER),
               "SendMax": send_max, "Sequence": 1, "OwnerNode": "0", "DestinationNode": "0"})
    }

    #[test]
    fn amounts_in_range() {
        let on = state_with(&["fixCleanup3_2_0"]);
        let off = state_with(&[]);
        let good = [
            created(h(1), check_obj(json!("100000000000000000"))),
            created(h(2), check_obj(json!({"mpt_issuance_id": MPT_ID, "value": "9223372036854775807"}))),
            created(h(3), check_obj(usd(&ISSUER, "-9999999999999999e80"))),
            modified(h(4), root(5, json!({})), root(5, json!({"Balance": "-5"}))),
            created(h(5), json!({"LedgerEntryType": "AMM", "Flags": 0, "LPTokenBalance": usd(&ISSUER, "5"),
                                 "VoteSlots": [{"VoteEntry": {"Account": a(&HOLDER), "TradingFee": 5, "VoteWeight": 100000}}],
                                 "AuctionSlot": {"Account": a(&HOLDER), "Price": usd(&ISSUER, "1"), "Expiration": 5}})),
        ];
        let r = run::<ValidAmounts>(&on, &good, &account_set(), "tesSUCCESS", 10);
        assert!(r.is_ok(), "{r:?}");
        let bad = [
            check_obj(json!({"mpt_issuance_id": MPT_ID, "value": "9223372036854775808"})),
            check_obj(json!({"mpt_issuance_id": MPT_ID, "value": "-2"})),
            check_obj(json!("100000000000000001")),
            check_obj(json!("-100000000000000001")),
        ];
        for b in bad {
            let touch = [created(h(1), b)];
            expect_err(run::<ValidAmounts>(&on, &touch, &account_set(), "tesSUCCESS", 10), "non-canonical MPT or XRP amount");
            assert!(run::<ValidAmounts>(&off, &touch, &account_set(), "tesSUCCESS", 10).is_ok());
        }
        // Nested: an STAmount inside an array element and inside an inner object.
        let nested = json!({"LedgerEntryType": "AMM", "Flags": 0,
                            "AuctionSlot": {"Account": a(&HOLDER), "Price": {"mpt_issuance_id": MPT_ID, "value": "-1"}}});
        expect_err(run::<ValidAmounts>(&on, &[created(h(1), nested)], &account_set(), "tesSUCCESS", 10), "AuctionSlot.Price");
        let in_array = json!({"LedgerEntryType": "Oracle", "Flags": 0,
                              "PriceDataSeries": [{"PriceData": {"Amount": "200000000000000000"}}]});
        expect_err(run::<ValidAmounts>(&on, &[created(h(1), in_array)], &account_set(), "tesSUCCESS", 10), "PriceDataSeries");
        // A deleted object is not judged.
        assert!(run::<ValidAmounts>(&on, &[deleted(h(1), check_obj(json!("100000000000000001")))], &account_set(), "tesSUCCESS", 10).is_ok());
    }

    // ---- ObjectHasPseudoAccount ------------------------------------------------------------------------------

    #[test]
    fn deleted_objects_take_their_pseudo_account() {
        let pseudo_key = keylet::account_root_key(&OTHER);
        let mut with_account = state_with(&["fixCleanup3_3_0"]);
        super::super::testkit::put(&mut with_account, pseudo_key, &root(0, json!({"VaultID": "05".repeat(32)})));
        let off = {
            let mut s = state_with(&[]);
            super::super::testkit::put(&mut s, pseudo_key, &root(0, json!({})));
            s
        };
        for ty in ["Vault", "AMM", "LoanBroker", "PerpExchange", "VaultManager"] {
            let obj = json!({"LedgerEntryType": ty, "Flags": 0, "Account": a(&OTHER)});
            let touch = [deleted(h(1), obj.clone())];
            expect_err(
                run::<ObjectHasPseudoAccount>(&with_account, &touch, &typed("VaultDelete"), "tesSUCCESS", 10),
                &format!("deleted {ty}"),
            );
            assert!(run::<ObjectHasPseudoAccount>(&off, &touch, &typed("VaultDelete"), "tesSUCCESS", 10).is_ok());
            // The pseudo-account deleted in the same transaction: fine.
            let both = [deleted(h(1), obj), deleted(pseudo_key, root(0, json!({"VaultID": "05".repeat(32)})))];
            assert!(run::<ObjectHasPseudoAccount>(&with_account, &both, &typed("VaultDelete"), "tesSUCCESS", 10).is_ok());
        }
        let no_account = json!({"LedgerEntryType": "Vault", "Flags": 0});
        expect_err(
            run::<ObjectHasPseudoAccount>(&with_account, &[deleted(h(1), no_account)], &typed("VaultDelete"), "tesSUCCESS", 10),
            "missing pseudo-account field",
        );
        // Other types, and modifications, are not judged.
        let offer = json!({"LedgerEntryType": "Offer", "Flags": 0, "Account": a(&OTHER)});
        assert!(run::<ObjectHasPseudoAccount>(&with_account, &[deleted(h(1), offer)], &account_set(), "tesSUCCESS", 10).is_ok());
        let vault = json!({"LedgerEntryType": "Vault", "Flags": 0, "Account": a(&OTHER)});
        assert!(run::<ObjectHasPseudoAccount>(&with_account, &[modified(h(1), vault.clone(), vault)], &account_set(), "tesSUCCESS", 10).is_ok());
    }

    #[test]
    fn pseudo_field_list_matches_the_field_table() {
        let flagged: Vec<&str> = field_meta::all()
            .iter()
            .filter(|f| f.meta & field_meta::SMD_PSEUDO_ACCOUNT != 0)
            .map(|f| f.name)
            .collect();
        let mut expected = PSEUDO_ACCOUNT_FIELDS.to_vec();
        expected.sort_unstable();
        let mut got = flagged.clone();
        got.sort_unstable();
        assert_eq!(got, expected);
    }

    #[test]
    fn abouts_fit_one_row() {
        for about in [
            NoXRPTrustLines::ABOUT,
            NoDeepFreezeTrustLinesWithoutFreeze::ABOUT,
            ValidNewAccountRoot::ABOUT,
            ValidClawback::ABOUT,
            ValidPseudoAccounts::ABOUT,
            NoModifiedUnmodifiableFields::ABOUT,
            ValidAmounts::ABOUT,
            ObjectHasPseudoAccount::ABOUT,
        ] {
            assert!(about.chars().count() <= 60, "{about}");
        }
    }
}
