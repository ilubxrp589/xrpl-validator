//! `BeneficiarySet` (amendment `Beneficiary`) and `PaymentChannelClawback` (`TokenPaychan`), as AlphaNet's build `c755b98`
//! has them: `BeneficiarySet.cpp`, `PaymentChannelClawback.cpp`.

use xrpl_ledger::ledger::keylet;
use xrpl_ledger::tx::mpt::HeldAsset;
use xrpl_ledger::tx::number::Rounding;
use xrpl_ledger::tx::st_number::Amount;

use super::super::amount::{amount, issuer, more};
use super::super::stobject::Field;
use super::ledger::{positive, Ledger};
use super::{hash, index, is_bad_currency, number, value, who, Code, Outcome, Unknown, ACCOUNT, AMOUNT, BALANCE, F};

const BENEFICIARY: F = (8, 254);
const TIME_LOCK: F = (2, 254);
const LT_BENEFICIARY: u16 = 0x0200;
/// `kMaxBeneficiaryTimeLock`: ten years of 365 days.
const MAX_TIME_LOCK: u32 = 315_360_000;

pub(super) const CHANNEL: F = (5, 22);
const LT_PAYCHAN: u16 = 0x0078;
const LSF_ALLOW_TRUST_LINE_CLAWBACK: u32 = 0x8000_0000;
const LSF_NO_FREEZE: u32 = 0x0020_0000;
const LT_ISSUANCE: u16 = 0x007E;
const LSF_MPT_CAN_CLAWBACK: u32 = 0x40;

pub(super) fn beneficiary_key(account: &[u8; 20]) -> [u8; 32] {
    index(b'F', &[account])
}

pub(super) fn beneficiary_preflight(top: &[Field<'_>]) -> Result<(), &'static str> {
    match (who(top, BENEFICIARY), number(top, TIME_LOCK)) {
        (None, None) => Ok(()),
        (Some(to), Some(time)) if Some(to) != who(top, ACCOUNT) && to != [0; 20] && (1..=MAX_TIME_LOCK).contains(&time) => Ok(()),
        _ => Err("temMALFORMED"),
    }
}

pub(super) fn beneficiary(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    let named = l.read(&beneficiary_key(account), LT_BENEFICIARY).is_some();
    let Some(to) = who(top, BENEFICIARY) else {
        return if named { Code("tesSUCCESS", "cleared") } else { Code("tecNO_ENTRY", "nobody is named") };
    };
    if l.root(&to).is_none() {
        return Code("tecNO_TARGET", "no such account");
    }
    if named {
        return Code("tesSUCCESS", "changed");
    }
    match l.has_reserve(top, account, 1) {
        Some(true) => Code("tesSUCCESS", "named"),
        Some(false) => Code("tecINSUFFICIENT_RESERVE", "less than the reserve for one more entry"),
        None => Unknown("the reserve is not known here"),
    }
}

pub(super) fn clawback_preflight(top: &[Field<'_>]) -> Result<(), &'static str> {
    let Some(a) = value(top, AMOUNT).and_then(amount) else { return Ok(()) };
    if a.asset == HeldAsset::Xrp || !positive(&a) {
        return Err("temBAD_AMOUNT");
    }
    if is_bad_currency(&a.asset) { Err("temBAD_CURRENCY") } else { Ok(()) }
}

pub(super) fn clawback(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    let no = |why| Code("tecNO_PERMISSION", why);
    let Some(channel) = hash(top, CHANNEL).and_then(|id| l.read(&id, LT_PAYCHAN)) else {
        return Code("tecNO_TARGET", "no such channel");
    };
    let read = channel.value(AMOUNT).and_then(amount).zip(channel.value(BALANCE).and_then(amount));
    let Some((held, paid)) = read else { return Unknown("the channel is not read") };
    let Some(by) = issuer(&held.asset) else { return no("XRP is not clawed back") };
    if *account != by || channel.account(ACCOUNT) == Some(by) {
        return no("only the issuer claws back, and not from itself");
    }
    let asked = value(top, AMOUNT).and_then(amount);
    if asked.is_some_and(|a| a.asset != held.asset) {
        return Code("tecWRONG_ASSET", "not what the channel holds");
    }
    match &held.asset {
        HeldAsset::Mpt(id) => match l.read(&keylet::mpt_issuance_key(id).0, LT_ISSUANCE) {
            None => return Code("tecOBJECT_NOT_FOUND", "no such issuance"),
            Some(e) if e.flags() & LSF_MPT_CAN_CLAWBACK == 0 => return no("the token cannot be clawed back"),
            Some(_) => {}
        },
        _ => {
            let flags = l.root(&by).map_or(0, |r| r.flags());
            if flags & LSF_ALLOW_TRUST_LINE_CLAWBACK == 0 || flags & LSF_NO_FREEZE != 0 {
                return no("the issuer may not claw back");
            }
        }
    }
    // `doApply`: what the destination has not claimed; all of it closes the channel, a part must leave exact amounts.
    let Some(left) = minus(&held, &paid) else { return Unknown("what is left is not counted") };
    if !positive(&left) {
        return Code("tecINTERNAL", "nothing is left in the channel");
    }
    let part = asked.filter(|a| more(&left, a));
    let exact = part.is_none_or(|a| exact_difference(&held, &a) && minus(&held, &a).is_some_and(|n| exact_difference(&n, &paid)));
    if exact { Code("tesSUCCESS", "clawed back") } else { Code("tecPRECISION_LOSS", "the amounts do not subtract exactly") }
}

/// `a - b` as `STAmount` has it.
fn minus(a: &Amount, b: &Amount) -> Option<Amount> {
    match a.asset {
        HeldAsset::Iou { .. } => a.iou_add(b.negated(), Rounding::ToNearest).ok(),
        _ => {
            let d = i128::from(a.mantissa) - i128::from(b.mantissa);
            Some(Amount { asset: a.asset, negative: d < 0, mantissa: u64::try_from(d.abs()).ok()?, exponent: 0 })
        }
    }
}

/// `isExactDifference(a, b)`.
fn exact_difference(a: &Amount, b: &Amount) -> bool {
    match a.asset {
        HeldAsset::Iou { .. } => minus(a, b).is_some_and(|d| {
            d.iou_add(*b, Rounding::ToNearest).is_ok_and(|s| s == *a) && minus(a, &d).is_some_and(|r| r == *b)
        }),
        _ => a.mantissa >= b.mantissa,
    }
}
