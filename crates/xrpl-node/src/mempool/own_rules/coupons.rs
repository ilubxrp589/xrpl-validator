//! `CouponScheduleCreate`, `CouponScheduleSet`, `CouponScheduleDelete`, `CouponPay` and `CouponClaim` (amendment
//! `CouponPayments`), as AlphaNet's build `c755b98` has them: what a token's issuer, or a vault's owner, pays on each unit, and
//! its holders claim. `CouponScheduleCreate.cpp`, `…Set.cpp`, `…Delete.cpp`, `CouponPay.cpp`, `CouponClaim.cpp`,
//! `CouponHelpers.cpp`.
//!
//! Not predicted: a claim that is paid in anything but XRP (what arrives turns on the asset's own rules).

use xrpl_ledger::ledger::keylet;
use xrpl_ledger::tx::mpt::{AuthType, HeldAsset};
use xrpl_ledger::tx::number::Number;
use xrpl_ledger::tx::number::Rounding::{Downward, ToNearest, Upward};
use xrpl_ledger::tx::st_number::Amount;

use super::super::amount::{amount, asset, issuer, more, number_rules};
use super::super::preflight::flags;
use super::super::stobject::Field;
use super::ledger::{can_add, positive, Entry, Ledger};
use super::{index, number, value, Code, Outcome, Unknown, ACCOUNT, AMOUNT, ASSET, EXPIRATION, F, NOT_KNOWN, NO_TIME, OWNER};

const TT_CREATE: u16 = 218;
const TT_SET: u16 = 219;
const TT_DELETE: u16 = 220;
const TT_CLAIM: u16 = 221;
const LT_SCHEDULE: u16 = 0x0208;
const LT_ISSUANCE: u16 = 0x007E;
const LT_MPTOKEN: u16 = 0x007F;
const LT_VAULT: u16 = 0x0084;

const ISSUANCE_ID: F = (21, 1);
const COUPON_ASSET: F = (24, 254);
const COUPON_AMOUNT: F = (6, 251);
const COUPON_INTERVAL: F = (2, 240);
const FIRST_COUPON_TIME: F = (2, 239);
const CALL_NOTICE_PERIOD: F = (2, 238);
const EARLIEST_CALL_TIME: F = (2, 237);
const ACCRUED_PER_UNIT: F = (6, 250);
const POOL_AMOUNT: F = (6, 249);
const CLAIMANT_COUNT: F = (2, 235);
const COUPON_INDEX: F = (6, 247);
const COUPON_ACCRUED: F = (6, 248);
const OUTSTANDING_AMOUNT: F = (3, 25);
const MPT_AMOUNT: F = (3, 26);
const LOCKED_AMOUNT: F = (3, 29);
const ISSUER: F = (8, 4);
const VAULT_ID: F = (5, 35);
const ASSETS_AVAILABLE: F = (9, 2);

const TF_FORFEIT: u32 = 0x0001_0000;
const LSF_ALLOW_TRUST_LINE_LOCKING: u32 = 0x4000_0000;
const LSF_MPT_CAN_ESCROW: u32 = 0x08;
const LSF_MPT_CAN_TRANSFER: u32 = 0x20;
const LSF_MPT_CONFIDENTIAL: u32 = 0x80;

fn token(top: &[Field<'_>]) -> Option<[u8; 24]> {
    value(top, ISSUANCE_ID)?.try_into().ok()
}

fn key(id: &[u8; 24]) -> [u8; 32] {
    index(b'j', &[id])
}

pub(super) fn preflight(top: &[Field<'_>], tt: u16) -> Result<(), &'static str> {
    let id = token(top).unwrap_or_default();
    if id == [0; 24] {
        return Err("temMALFORMED");
    }
    let nothing = |f| value(top, f).and_then(amount).is_some_and(|a| !positive(&a));
    match tt {
        TT_CREATE => {
            if value(top, COUPON_ASSET).and_then(asset) == Some(HeldAsset::Mpt(id)) {
                return Err("temMALFORMED");
            }
            // Its dates: an amount, an interval and a first one, or none of them.
            let (first, end) = (number(top, FIRST_COUPON_TIME), number(top, EXPIRATION));
            let dates = [value(top, COUPON_AMOUNT).is_some(), number(top, COUPON_INTERVAL).is_some(), first.is_some()];
            if dates != [dates[0]; 3] {
                return Err("temMALFORMED");
            }
            if nothing(COUPON_AMOUNT) {
                return Err("temBAD_AMOUNT");
            }
            if number(top, COUPON_INTERVAL) == Some(0) || first == Some(0) {
                return Err("temMALFORMED");
            }
            if end.zip(first).is_some_and(|(end, first)| end <= first) {
                return Err("temBAD_EXPIRATION");
            }
            let (notice, call) = (number(top, CALL_NOTICE_PERIOD), number(top, EARLIEST_CALL_TIME));
            if notice == Some(0) || (call.is_some() && notice.is_none()) || call == Some(0) {
                return Err("temMALFORMED");
            }
            if call.zip(end).is_some_and(|(call, end)| call >= end) { Err("temBAD_EXPIRATION") } else { Ok(()) }
        }
        TT_SET if number(top, EXPIRATION) == Some(0) => Err("temMALFORMED"),
        TT_SET | TT_DELETE => Ok(()),
        _ if nothing(AMOUNT) => Err("temBAD_AMOUNT"),
        TT_CLAIM if flags(top) & TF_FORFEIT != 0 && value(top, AMOUNT).is_some() => Err("temMALFORMED"),
        _ => Ok(()),
    }
}

/// None: the rules are not known here.
type Said = Option<Outcome>;

fn no(code: &'static str, why: &'static str) -> Said {
    Some(Code(code, why))
}

pub(super) fn apply(top: &[Field<'_>], tt: u16, account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    let _scale = number_rules();
    let Some(id) = token(top) else { return Unknown("the token is not read") };
    let said = match (tt, l.read(&key(&id), LT_SCHEDULE)) {
        (TT_CREATE, Some(_)) => no("tecDUPLICATE", "the token has a schedule"),
        (TT_CREATE, None) => create(top, account, &id, l),
        (_, None) => no("tecNO_ENTRY", "the token has no schedule"),
        (TT_CLAIM, Some(s)) => claim(top, account, &id, &s, l),
        (_, Some(s)) if s.account(OWNER) != Some(*account) => no("tecNO_PERMISSION", "another account's schedule"),
        (TT_SET, Some(s)) => set(top, &s, l),
        (TT_DELETE, Some(s)) => delete(account, &id, &s, l),
        (_, Some(s)) => pay(top, &id, &s, l),
    };
    said.unwrap_or(NOT_KNOWN)
}

fn create(top: &[Field<'_>], account: &[u8; 20], id: &[u8; 24], l: &Ledger<'_>) -> Said {
    let Some(bond) = l.read(&keylet::mpt_issuance_key(id).0, LT_ISSUANCE) else {
        return no("tecOBJECT_NOT_FOUND", "no such token");
    };
    if bond.flags() & LSF_MPT_CONFIDENTIAL != 0 {
        return no("tecNO_PERMISSION", "the token's balances may be confidential");
    }
    let Some((paid_in, payer)) = value(top, COUPON_ASSET).and_then(asset).zip(bond.account(ISSUER)) else {
        return Some(Unknown("the coupon's asset is not read"));
    };
    // Its issuer's root, or the token's own entry.
    let source = match &paid_in {
        HeldAsset::Xrp => None,
        HeldAsset::Iou { issuer, .. } => match l.root(issuer) {
            None => return no("tecNO_ISSUER", "no such issuer"),
            some => some,
        },
        HeldAsset::Mpt(t) => match l.read(&keylet::mpt_issuance_key(t).0, LT_ISSUANCE) {
            None => return no("tecOBJECT_NOT_FOUND", "no such token to pay in"),
            some => some,
        },
    };
    if payer != *account {
        // A vault's shares, issued by its own account: the vault's owner declares, and it pays in what it holds.
        let vault = l.root(&payer).and_then(|r| r.value(VAULT_ID).and_then(|v| <[u8; 32]>::try_from(v).ok()));
        let Some(vault) = vault else { return no("tecNO_PERMISSION", "another account's token") };
        let Some(vault) = l.read(&vault, LT_VAULT) else { return no("tecOBJECT_NOT_FOUND", "no such vault") };
        if vault.account(OWNER) != Some(*account) || vault.value(ASSET).and_then(asset) != Some(paid_in) {
            return no("tecNO_PERMISSION", "not the vault's owner, or not what the vault holds");
        }
    }
    if let Some(source) = source.filter(|_| issuer(&paid_in) != Some(payer)) {
        let needs = match paid_in {
            HeldAsset::Mpt(_) => LSF_MPT_CAN_ESCROW | LSF_MPT_CAN_TRANSFER,
            _ => LSF_ALLOW_TRUST_LINE_LOCKING,
        };
        if source.flags() & needs != needs {
            return no("tecNO_PERMISSION", "the coupon's asset may not be locked");
        }
    }
    Some(match l.had_reserve(top, account) {
        Some(true) => Code("tesSUCCESS", "a new schedule"),
        Some(false) => Code("tecINSUFFICIENT_RESERVE", "less than the reserve for one more entry"),
        None => Unknown("the reserve is not known here"),
    })
}

fn set(top: &[Field<'_>], s: &Entry, l: &Ledger<'_>) -> Said {
    let Some(notice) = s.number(CALL_NOTICE_PERIOD) else { return no("tecNO_PERMISSION", "the schedule is not callable") };
    let (Some(end), Some(now)) = (number(top, EXPIRATION), l.now) else { return Some(NO_TIME) };
    let too_soon = u64::from(end) < u64::from(now) + u64::from(notice) || s.number(EARLIEST_CALL_TIME).is_some_and(|c| end < c);
    if too_soon || s.number(EXPIRATION).is_some_and(|was| end >= was) {
        return no("tecNO_PERMISSION", "before its notice or its first call, or no sooner than it ends");
    }
    no("tesSUCCESS", "called")
}

fn delete(account: &[u8; 20], id: &[u8; 24], s: &Entry, l: &Ledger<'_>) -> Said {
    let Some(bond) = l.read(&keylet::mpt_issuance_key(id).0, LT_ISSUANCE) else {
        return no("tecOBJECT_NOT_FOUND", "no such token");
    };
    if bond.long(OUTSTANDING_AMOUNT) != 0 || s.number(CLAIMANT_COUNT).unwrap_or(0) != 0 {
        return no("tecHAS_OBLIGATIONS", "some of the token is out, or a coupon is not claimed");
    }
    let Some(paid_in) = s.value(COUPON_ASSET).and_then(asset) else { return Some(Unknown("the schedule is not read")) };
    let rest = sum(s, POOL_AMOUNT, paid_in);
    if positive(&rest) {
        if let Some((code, why)) = l.not_released(account, &rest, false)? {
            return no(code, why);
        }
        if !l.has_place(account, &rest.asset) {
            return Some(Unknown("the owner has no line or holding of what is left"));
        }
    }
    no("tesSUCCESS", "removed")
}

/// An amount an entry gathers; an entry leaves it out while it is no drop at all.
fn sum(e: &Entry, f: F, of: HeldAsset) -> Amount {
    e.value(f).and_then(amount).unwrap_or(Amount::zero(of))
}

/// `a + b`, both of one asset, rounded as `mode` says for an issued one.
fn plus(a: &Amount, b: &Amount, mode: xrpl_ledger::tx::number::Rounding) -> Option<Amount> {
    match a.asset {
        HeldAsset::Iou { .. } => a.iou_add(*b, mode).ok(),
        _ => Some(Amount { mantissa: a.mantissa.checked_add(b.mantissa).filter(|s| *s <= i64::MAX as u64)?, ..*a }),
    }
}

fn units(n: u64) -> Option<Number> {
    Number::from_parts(false, u128::from(n), 0, ToNearest).ok()
}

/// `couponStep` and `poolAfter`: what a coupon on each unit comes to (None: it is lost beside what has gathered).
fn step(gathered: &Amount, each: &Amount, out: u64, pool: &Amount) -> Option<Amount> {
    let next = plus(gathered, each, Upward)?;
    let rise = next.number().sub(gathered.number(), Upward).ok()?;
    if rise.sub(each.number(), Upward).ok()? > each.number() {
        return None;
    }
    let total = Amount::from_number(each.asset, units(out)?.mul(rise, Upward).ok()?, Upward).ok()?;
    let filled = plus(pool, &total, ToNearest)?;
    let back = match each.asset {
        HeldAsset::Iou { .. } => filled.iou_add(pool.negated(), ToNearest).ok()?,
        _ => Amount { mantissa: filled.mantissa - pool.mantissa, ..filled },
    };
    (back == total).then_some(total)
}

fn pay(top: &[Field<'_>], id: &[u8; 24], s: &Entry, l: &Ledger<'_>) -> Said {
    let read = (value(top, AMOUNT).and_then(amount), s.value(COUPON_ASSET).and_then(asset), s.account(ACCOUNT));
    let (Some(each), Some(paid_in), Some(payer)) = read else { return Some(Unknown("the schedule is not read")) };
    if each.asset != paid_in {
        return no("tecWRONG_ASSET", "not what the schedule pays in");
    }
    match (s.number(EXPIRATION), l.now) {
        (Some(_), None) => return Some(NO_TIME),
        (Some(end), Some(now)) if now >= end => return no("tecEXPIRED", "the schedule has ended"),
        _ => {}
    }
    let Some(bond) = l.read(&keylet::mpt_issuance_key(id).0, LT_ISSUANCE) else {
        return no("tecOBJECT_NOT_FOUND", "no such token");
    };
    let out = bond.long(OUTSTANDING_AMOUNT);
    if out == 0 {
        return no("tecNO_PERMISSION", "none of the token is out");
    }
    let (gathered, pool) = (sum(s, ACCRUED_PER_UNIT, paid_in), sum(s, POOL_AMOUNT, paid_in));
    let Some(total) = step(&gathered, &each, out, &pool) else {
        return no("tecPRECISION_LOSS", "the coupon is lost beside what has gathered");
    };
    let short = || no("tecINSUFFICIENT_FUNDS", "less than the coupon comes to");
    let vault = l.root(&payer).and_then(|r| r.value(VAULT_ID).and_then(|v| <[u8; 32]>::try_from(v).ok()));
    let vault = vault.and_then(|v| l.read(&v, LT_VAULT));
    if vault.as_ref().and_then(|v| v.decimal(ASSETS_AVAILABLE)).is_some_and(|has| has < total.number()) {
        return short();
    }
    if total.asset == HeldAsset::Xrp {
        match l.liquid(&payer) {
            Some(has) if vault.is_none() && has < total.mantissa => return short(),
            None => return Some(Unknown("the payer's reserve is not known here")),
            _ => {}
        }
    } else if issuer(&total.asset) == Some(payer) {
        return no("tecNO_PERMISSION", "the payer's own asset cannot be locked");
    } else if more(&total, &l.spendable(&payer, &total.asset)?) {
        return short();
    }
    no("tesSUCCESS", "paid into the pool")
}

fn claim(top: &[Field<'_>], account: &[u8; 20], id: &[u8; 24], s: &Entry, l: &Ledger<'_>) -> Said {
    let Some(held) = l.read(&keylet::mptoken_key(&keylet::mpt_issuance_key(id), account).0, LT_MPTOKEN) else {
        return no("tecNO_ENTRY", "the account has none of the token");
    };
    let Some(paid_in) = s.value(COUPON_ASSET).and_then(asset) else { return Some(Unknown("the schedule is not read")) };
    let (gathered, pool) = (sum(s, ACCRUED_PER_UNIT, paid_in), sum(s, POOL_AMOUNT, paid_in));
    let asked = value(top, AMOUNT).and_then(amount);
    if asked.is_some_and(|a| a.asset != paid_in) {
        return no("tecNO_PERMISSION", "not what the schedule pays in");
    }
    let given_up = flags(top) & TF_FORFEIT != 0;
    if !given_up && issuer(&paid_in).is_some_and(|by| by != *account) {
        if let Some(code) = l.not_authorized(account, &paid_in, AuthType::Legacy)? {
            return no(code, "not authorized for what the schedule pays in");
        }
        if l.is_frozen(account, &paid_in)? {
            return no(if matches!(paid_in, HeldAsset::Mpt(_)) { "tecLOCKED" } else { "tecFROZEN" }, "what it pays in is frozen");
        }
    }
    // `couponSettleMPToken`: each unit's share since the last time.
    let of = |f| sum(&held, f, paid_in);
    let (since, mut due) = (of(COUPON_INDEX), of(COUPON_ACCRUED));
    let n = held.long(MPT_AMOUNT).saturating_add(held.long(LOCKED_AMOUNT));
    let pseudo = l.root(account).is_some_and(|r| r.is_pseudo_account());
    if n != 0 && more(&gathered, &since) && !pseudo {
        let rise = gathered.number().sub(since.number(), Downward).ok();
        let share = rise.zip(units(n)).and_then(|(r, n)| n.mul(r, Downward).ok());
        let share = share.and_then(|s| Amount::from_number(paid_in, s, Downward).ok());
        let Some(share) = share else { return Some(Unknown("the share is not counted")) };
        if can_add(&due, &share) {
            let Some(sum) = plus(&due, &share, Downward) else { return Some(Unknown("the share is not counted")) };
            due = sum;
        }
    }
    if !positive(&due) {
        return no("tecNO_PERMISSION", "there is nothing to claim");
    }
    if given_up {
        return no("tesSUCCESS", "given up");
    }
    let takes = asked.filter(|a| more(&due, a)).unwrap_or(due);
    if more(&takes, &pool) {
        return no("tefINTERNAL", "the pool has less");
    }
    if paid_in == HeldAsset::Xrp { no("tesSUCCESS", "claimed") } else { Some(Unknown("what arrives is not worked out")) }
}

/// The token's schedule.
pub(super) fn writes(top: &[Field<'_>]) -> Option<[u8; 32]> {
    token(top).map(|id| key(&id))
}
