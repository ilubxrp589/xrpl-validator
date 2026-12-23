//! Feature `pq`, AlphaNet's profile: the transaction types of AlphaNet's build `c755b98` that the engine has no rules of
//! its own for (53 of them: contracts, the Firewall, repos, coupons, options, perpetual futures and the rest), and where
//! a `CounterpartySignature` may stand there. Until 2026-12-23 the engine refused each by its number, and that signature on
//! every type but LoanSet, though AlphaNet applies them.
//!
//! For these types it checks what every transaction shares: the amendment, the flags of a type that defines none of its
//! own, the signatures, the sequence, the fee. Their own rules are not ported, so the mempool may call such a transaction
//! `Valid` where xrpld refuses it. Who must sign second is `authority/second.rs`'s.
//!
//! Read in XRPLF's public branches as AlphaNet's `server_definitions` `2E6A6538…` numbers them: `transactions.macro`
//! (`.amendment`, the fields), each type's `getFlagsMask`, `checkExtraFeatures` and `calculateBaseFee`.
//! `docs/post-quantum/second-signer-2026-12-23.md`.

use super::context::amendment_enabled;
use super::preflight::Refusal;
use super::sign::TT_LOAN_SET;
use super::stobject::{get, inner, Field};
use super::ter;

pub(crate) const TT_SET_REGULAR_KEY: u16 = 5;
pub(crate) const TT_SIGNER_LIST_SET: u16 = 12;
pub(crate) const TT_DELEGATE_SET: u16 = 64;
pub(crate) const TT_FIREWALL_SET: u16 = 211;
pub(crate) const TT_FIREWALL_DELETE: u16 = 212;
pub(crate) const TT_WITHDRAW_PREAUTH: u16 = 213;
pub(crate) const TT_FIREWALL_LIMIT_SET: u16 = 241;
pub(crate) const TT_LOAN_TRANSFER: u16 = 243;

/// `CounterpartySignature`, `FirewallID`, `ContractCode`.
pub(crate) const COUNTERPARTY_SIGNATURE: (u8, u8) = (14, 37);
pub(crate) const FIREWALL_ID: (u8, u8) = (5, 252);
const CONTRACT_CODE: (u8, u8) = (7, 51);
/// `createByteMultiplier` (`ContractUtils.h`): drops for each byte of a contract's code.
const CONTRACT_BYTE_DROPS: u64 = 500;

/// Whether these types exist: AlphaNet's profile.
pub(crate) fn applies() -> bool {
    super::key_moves::applies()
}

/// The type's amendment (None: not one of these types, or not these rules).
pub(crate) fn type_feature(tt: u16) -> Option<&'static str> {
    if !applies() {
        return None;
    }
    Some(match tt {
        103..=108 => "SmartContract",
        200 => "Beneficiary",
        202..=205 => "TokenIssuance",
        206..=210 => "Repo",
        211..=213 => "Firewall",
        218..=222 => "CouponPayments",
        223 => "TokenPaychan",
        224..=226 => "Subscription",
        227..=230 => "AMMCurves",
        231..=240 => "PerpetualFutures",
        241 => "FirewallLimits",
        243 => "StructuredCredit",
        244..=249 => "ManagedVault",
        250..=252 => "Options",
        _ => return None,
    })
}

/// Whether the type has flags of its own, which are not checked. (Some of these types define `getFlagsMask` and return the
/// universal mask: they are not here.)
pub(crate) fn own_flags(tt: u16) -> bool {
    applies() && matches!(tt, 103 | 202 | 203 | 221 | 224 | 233 | 235..=237 | 239..=241 | 244 | 245 | 247 | 251 | 252)
}

/// Whether the type's template has a `CounterpartySignature`.
pub(crate) fn takes_counterparty(tt: u16) -> bool {
    let here = [
        TT_SET_REGULAR_KEY,
        TT_SIGNER_LIST_SET,
        TT_DELEGATE_SET,
        TT_FIREWALL_SET,
        TT_FIREWALL_DELETE,
        TT_WITHDRAW_PREAUTH,
        TT_FIREWALL_LIMIT_SET,
        TT_LOAN_TRANSFER,
    ];
    tt == TT_LOAN_SET || (applies() && here.contains(&tt))
}

fn has(top: &[Field<'_>], f: (u8, u8)) -> bool {
    get(top, f.0, f.1).is_some()
}

/// The two types whose template requires it.
pub(crate) fn structure(top: &[Field<'_>], tt: u16) -> Result<(), String> {
    if applies() && matches!(tt, TT_FIREWALL_DELETE | TT_WITHDRAW_PREAUTH) && !has(top, COUNTERPARTY_SIGNATURE) {
        return Err("invalidTransaction: Field 'CounterpartySignature' is required but missing.".into());
    }
    Ok(())
}

/// `checkExtraFeatures`: the second signature on a SetRegularKey or a SignerListSet needs Firewall, on a DelegateSet
/// FirewallLimits; a FirewallLimitSet needs Firewall beside its own amendment.
pub(crate) fn extra_features(top: &[Field<'_>], tt: u16) -> Result<(), Refusal> {
    let needs = match tt {
        TT_SET_REGULAR_KEY | TT_SIGNER_LIST_SET if has(top, COUNTERPARTY_SIGNATURE) => "Firewall",
        TT_DELEGATE_SET if has(top, COUNTERPARTY_SIGNATURE) => "FirewallLimits",
        TT_FIREWALL_LIMIT_SET => "Firewall",
        _ => return Ok(()),
    };
    if applies() && amendment_enabled(needs) == Some(false) {
        return Err(Refusal::Invalid(ter::reason("temDISABLED")));
    }
    Ok(())
}

/// What these types' `preflight` says of the second signature: the Firewall's own types are never inside a Batch, which
/// cannot carry it; its key (`preflightCheckSigningKey`, here its Passkey gates; LoanSet's own is in `preflight.rs`); and
/// none on a FirewallSet that creates a firewall.
pub(crate) fn preflight(top: &[Field<'_>], tt: u16) -> Result<(), Refusal> {
    let walls = [TT_FIREWALL_SET, TT_FIREWALL_DELETE, TT_WITHDRAW_PREAUTH, TT_FIREWALL_LIMIT_SET];
    if applies() && walls.contains(&tt) && super::preflight::is_inner_batch_txn(top) {
        return Err(Refusal::Invalid(ter::reason("temINVALID_INNER_BATCH")));
    }
    let second = get(top, COUNTERPARTY_SIGNATURE.0, COUNTERPARTY_SIGNATURE.1);
    let Some(second) = second.filter(|_| applies() && tt != TT_LOAN_SET) else { return Ok(()) };
    if tt == TT_FIREWALL_SET && !has(top, FIREWALL_ID) {
        return Err(Refusal::Invalid(ter::reason("temMALFORMED")));
    }
    super::passkey::check_passkey(&inner(second).unwrap_or_default())
}

/// `calculateBaseFee` where it is not the usual one, without the second signature (`default`: the usual; `increment`: an
/// owner reserve). A ContractCall's gas is not counted, so its floor here is lower than xrpld's.
pub(crate) fn base_fee(top: &[Field<'_>], tt: u16, default: u64, increment: u64) -> Option<u64> {
    if !applies() {
        return None;
    }
    match tt {
        // AMMBinCreate, OptionPairCreate.
        229 | 250 => Some(increment),
        // ContractCreate, ContractModify.
        103 | 104 => {
            let code = get(top, CONTRACT_CODE.0, CONTRACT_CODE.1).map_or(0, |f| f.value.len() as u64);
            Some(default.saturating_add(increment).saturating_add(code.saturating_mul(CONTRACT_BYTE_DROPS)))
        }
        _ => None,
    }
}
