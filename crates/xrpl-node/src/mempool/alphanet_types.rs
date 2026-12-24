//! Feature `pq`, AlphaNet's profile: the transaction types of AlphaNet's build `c755b98` that the engine has no rules of
//! its own for (53 of them: contracts, the Firewall, repos, coupons, options, perpetual futures and the rest), and where
//! a `CounterpartySignature` may stand there. Until 2026-12-23 the engine refused each by its number, and that signature on
//! every type but LoanSet, though AlphaNet applies them.
//!
//! For these types it checks what every transaction shares: the amendment, the flags of a type that defines none of its
//! own, the signatures, the sequence, the fee. Their own rules are not ported, so the mempool may call such a transaction
//! `Valid` where xrpld refuses it; the Firewall's four are (`authority/firewall.rs`). Who must sign second is
//! `authority/second.rs`'s.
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

/// `CounterpartySignature`, `FirewallID`, `UnlistedAssets`, `LimitAmount`, `Period`, `ContractCode`, `Gas`.
pub(crate) const COUNTERPARTY_SIGNATURE: (u8, u8) = (14, 37);
pub(crate) const FIREWALL_ID: (u8, u8) = (5, 252);
const UNLISTED_ASSETS: (u8, u8) = (16, 248);
const LIMIT_AMOUNT: (u8, u8) = (6, 3);
const PERIOD: (u8, u8) = (2, 201);
const CONTRACT_CODE: (u8, u8) = (7, 51);
const GAS: (u8, u8) = (2, 84);
const BYTECODE: (u8, u8) = (7, 47);
/// `createByteMultiplier` (`ContractUtils.h`): drops for each byte of a contract's code.
const CONTRACT_BYTE_DROPS: u64 = 500;

/// Whether these types exist: AlphaNet's profile.
pub(crate) fn applies() -> bool {
    super::key_moves::applies()
}

/// The type's amendment (None: not one of these types, or not these rules).
pub(crate) fn type_feature(tt: u16) -> Option<&'static str> {
    feature_of(tt).filter(|_| applies())
}

/// The same, whatever the profile.
pub(crate) fn feature_of(tt: u16) -> Option<&'static str> {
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

/// The flags a type has of its own (`TxFlags.h`; None: only the universal ones). Some of these types define
/// `getFlagsMask` and return the universal mask: they are not here.
pub(crate) fn own_flags(tt: u16) -> Option<u32> {
    let flags = match tt {
        202 | TT_FIREWALL_LIMIT_SET => 0x0000_0001,
        203 => 0x0000_0007,
        221 | 224 | 235 | 240 => 0x0001_0000,
        245 => 0x0002_0000,
        233 | 239 => 0x0003_0000,
        236 | 244 | 247 | 252 => 0x0007_0000,
        251 => 0x000B_0000,
        103 => 0x000F_0000,
        237 => 0x001F_0000,
        _ => return None,
    };
    applies().then_some(flags)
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

/// How an account's firewall treats a type (`FirewallAction`, `transactions.macro`; checked against it below).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FirewallAction {
    /// Only to a destination the account preauthorized.
    Check,
    Allow,
    Block,
}

pub(crate) fn firewall_action(tt: u16) -> FirewallAction {
    match tt {
        0 | 1 | 13 | 14 | 16 | 25 | 27 => FirewallAction::Check,
        2..=5 | 8 | 10 | 12 | 15 | 17..=21 | 26 | 28 | 30 | 31 | 49..=64 | 71 | 86 | 89..=94 | 100..=102 | 211..=213 | 241 => {
            FirewallAction::Allow
        }
        _ => FirewallAction::Block,
    }
}

/// Whether an account may delegate the whole type (`.delegable`, `transactions.macro`).
pub(crate) fn delegable(tt: u16) -> bool {
    matches!(
        tt,
        0..=2 | 4 | 7 | 8 | 10 | 13..=20 | 25..=31 | 35..=40 | 49..=63 | 86..=89 | 91 | 92 | 103..=108 | 221 | 223..=230 | 235
            | 237..=240 | 250..=252
    )
}

/// The two types whose template requires it.
pub(crate) fn structure(top: &[Field<'_>], tt: u16) -> Result<(), String> {
    if applies() && matches!(tt, TT_FIREWALL_DELETE | TT_WITHDRAW_PREAUTH) && !has(top, COUNTERPARTY_SIGNATURE) {
        return Err("invalidTransaction: Field 'CounterpartySignature' is required but missing.".into());
    }
    Ok(())
}

/// `checkExtraFeatures`: the second signature on a SetRegularKey or a SignerListSet needs Firewall, on a DelegateSet
/// FirewallLimits; UnlistedAssets on a FirewallSet needs FirewallLimits, and a FirewallLimitSet Firewall, beside their own
/// amendment.
pub(crate) fn extra_features(top: &[Field<'_>], tt: u16) -> Result<(), Refusal> {
    let needs = match tt {
        TT_SET_REGULAR_KEY | TT_SIGNER_LIST_SET if has(top, COUNTERPARTY_SIGNATURE) => "Firewall",
        TT_DELEGATE_SET if has(top, COUNTERPARTY_SIGNATURE) => "FirewallLimits",
        TT_FIREWALL_SET if has(top, UNLISTED_ASSETS) => "FirewallLimits",
        TT_FIREWALL_LIMIT_SET => "Firewall",
        // Not on AlphaNet yet: a destination allowed with a limit (`authority/firewall.rs`).
        TT_WITHDRAW_PREAUTH if super::authority::firewall::next() && (has(top, LIMIT_AMOUNT) || has(top, PERIOD)) => {
            "FirewallLimits"
        }
        _ if super::own_rules::needs(top, tt).iter().any(|f| amendment_enabled(f) == Some(false)) => {
            return Err(Refusal::Invalid(ter::reason("temDISABLED")));
        }
        _ => return Ok(()),
    };
    if applies() && amendment_enabled(needs) == Some(false) {
        return Err(Refusal::Invalid(ter::reason("temDISABLED")));
    }
    Ok(())
}

/// Whether it is one of the Firewall's own four types.
pub(crate) fn is_a_firewalls(tt: u16) -> bool {
    matches!(tt, TT_FIREWALL_SET | TT_FIREWALL_DELETE | TT_WITHDRAW_PREAUTH | TT_FIREWALL_LIMIT_SET)
}

/// The Firewall's own types' `preflight` (`authority/firewall.rs`; never inside a Batch, which cannot carry the second
/// signature), DelegateSet's (`authority/delegate.rs`), and the second signature's key (`preflightCheckSigningKey`, here
/// its Passkey gates; LoanSet's own is in `preflight.rs`).
pub(crate) fn preflight(top: &[Field<'_>], tt: u16) -> Result<(), Refusal> {
    if applies() && is_a_firewalls(tt) && super::preflight::is_inner_batch_txn(top) {
        return Err(Refusal::Invalid(ter::reason("temINVALID_INNER_BATCH")));
    }
    if !applies() {
        return Ok(());
    }
    super::authority::firewall::preflight(top, tt).map_err(|code| Refusal::Invalid(ter::reason(code)))?;
    super::own_rules::preflight(top, tt).map_err(|code| Refusal::Invalid(ter::reason(code)))?;
    super::known_types::preflight(top, tt).map_err(|code| match &code[..3] {
        "tel" => Refusal::Held(ter::reason(code)),
        _ => Refusal::Invalid(ter::reason(code)),
    })?;
    let second = get(top, COUNTERPARTY_SIGNATURE.0, COUNTERPARTY_SIGNATURE.1);
    if let Some(second) = second.filter(|_| tt != TT_LOAN_SET) {
        super::passkey::check_passkey(&inner(second).unwrap_or_default())?;
    }
    if tt == TT_DELEGATE_SET {
        super::authority::delegate::preflight(top).map_err(|code| Refusal::Invalid(ter::reason(code)))?;
    }
    Ok(())
}

/// `calculateBaseFee` where it is not the usual one, without the second signature (`default`: the usual).
pub(crate) fn base_fee(top: &[Field<'_>], tt: u16, default: u64, fees: super::preclaim::Fees) -> Option<u64> {
    if !applies() {
        return None;
    }
    let code = get(top, CONTRACT_CODE.0, CONTRACT_CODE.1).map_or(0, |f| f.value.len() as u64).saturating_mul(CONTRACT_BYTE_DROPS);
    // Fuel, in millionths of a drop, rounded up.
    let fuel = || {
        let gas = get(top, GAS.0, GAS.1).and_then(|f| super::stobject::be_u32(f.value)).map_or(0, u64::from);
        gas.saturating_mul(fees.gas_price).div_ceil(1_000_000)
    };
    match tt {
        // EscrowCreate with code: nine base fees more, and 5 drops a byte.
        1 => {
            let code = get(top, BYTECODE.0, BYTECODE.1)?.value.len() as u64;
            Some(default.saturating_add(fees.base.saturating_mul(9)).saturating_add(code.saturating_mul(5)))
        }
        // EscrowFinish: its fuel, and its fulfillment as ever.
        2 => {
            get(top, GAS.0, GAS.1)?;
            let fulfilled = get(top, 7, 16).map_or(0, |f| fees.base.saturating_mul(32 + f.value.len() as u64 / 16));
            Some(default.saturating_add(fulfilled).saturating_add(fuel()))
        }
        // SponsorshipTransfer that reaps (AccountLeasing): an owner reserve.
        90 if super::preflight::flags(top) & 0x0008_0000 != 0 => Some(fees.increment),
        // AMMBinCreate, OptionPairCreate: an owner reserve.
        229 | 250 => Some(fees.increment),
        // ContractCreate: one more, and its code; ContractModify: only its code.
        103 => Some(default.saturating_add(fees.increment).saturating_add(code)),
        104 => Some(default.saturating_add(code)),
        // ContractCall: its fuel.
        108 => Some(default.saturating_add(fuel())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every type of AlphaNet's build, as its own `transactions.macro` declares it: its amendment, whether it may be
    /// delegated, and how a firewall treats it. A number it does not have is blocked.
    #[test]
    fn the_types_as_alphanets_source_declares_them() {
        crate::pq::force_profile(Some(crate::pq::Profile::AlphaNet));
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/vectors/alphanet_types_c755b98.json");
        let all: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let types = all["types"].as_array().unwrap();
        let mut bad = Vec::new();
        for t in types {
            let tt = u16::try_from(t["type"].as_u64().unwrap()).unwrap();
            let ours = (
                format!("{:?}", firewall_action(tt)),
                delegable(tt),
                super::super::preflight::type_feature(tt).map(|f| f.map(str::to_string)),
            );
            let theirs = (
                t["firewall"].as_str().unwrap().to_string(),
                t["delegable"].as_bool().unwrap(),
                Ok(t["amendment"].as_str().map(str::to_string)),
            );
            if ours != theirs {
                bad.push(format!("{} {tt}: {ours:?}, theirs {theirs:?}", t["name"]));
            }
        }
        crate::pq::force_profile(None);
        assert_eq!(types.len(), 141);
        assert!(bad.is_empty(), "{} differ:\n{}", bad.len(), bad.join("\n"));
        for tt in [6, 9, 11, 22, 96, 255] {
            assert_eq!((firewall_action(tt), delegable(tt)), (FirewallAction::Block, false), "{tt}");
        }
    }
}
