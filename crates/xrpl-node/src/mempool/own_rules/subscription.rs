//! `SubscriptionSet`, `SubscriptionCancel` and `SubscriptionClaim` (amendment `Subscription`), as AlphaNet's build `c755b98`
//! has them: `SubscriptionSet.cpp`, `SubscriptionCancel.cpp`, `SubscriptionClaim.cpp`, `SubscriptionHelpers.h`.

use xrpl_ledger::ledger::keylet;
use xrpl_ledger::tx::mpt::{AuthType, HeldAsset};
use xrpl_ledger::tx::st_number::Amount;

use super::super::amount::{amount, illegal, issuer, more};
use super::super::context::amendment_enabled;
use super::super::preflight::flags;
use super::super::stobject::Field;
use super::ledger::{can_add, positive, Entry, Ledger};
use super::{hash, index, is_bad_currency, number, sequence, value, who, Code, Outcome, Unknown, NOT_KNOWN, NO_TIME};
use super::{ACCOUNT, AMOUNT, BALANCE, DESTINATION, DESTINATION_TAG, EXPIRATION, F};

const TT_SET: u16 = 224;
const TT_CANCEL: u16 = 225;
const LT_SUBSCRIPTION: u16 = 0x0209;
const SUBSCRIPTION_ID: F = (5, 250);
const FREQUENCY: F = (2, 233);
const START_TIME: F = (2, 232);
const NEXT_CLAIM_TIME: F = (2, 231);
const TF_SINGLE_USE: u32 = 0x0001_0000;
const LSF_REQUIRE_DEST_TAG: u32 = 0x0002_0000;

/// `checkSubscriptionAmount`.
fn check_amount(a: &Amount) -> Result<(), &'static str> {
    if matches!(a.asset, HeldAsset::Mpt(_)) && amendment_enabled("MPTokensV1") == Some(false) {
        return Err("temDISABLED");
    }
    if illegal(a) || !positive(a) {
        return Err("temBAD_AMOUNT");
    }
    if is_bad_currency(&a.asset) { Err("temBAD_CURRENCY") } else { Ok(()) }
}

pub(super) fn preflight(top: &[Field<'_>], tt: u16) -> Result<(), &'static str> {
    if tt == TT_CANCEL {
        return Ok(());
    }
    if tt == TT_SET {
        let has = |f| value(top, f).is_some();
        if has(SUBSCRIPTION_ID) {
            if has(DESTINATION) || has(START_TIME) {
                return Err("temMALFORMED");
            }
            if flags(top) & TF_SINGLE_USE != 0 {
                return Err("temINVALID_FLAG");
            }
        } else {
            if !has(DESTINATION) || !has(FREQUENCY) {
                return Err("temMALFORMED");
            }
            if who(top, DESTINATION) == who(top, ACCOUNT) {
                return Err("temDST_IS_SRC");
            }
        }
    }
    value(top, AMOUNT).and_then(amount).map_or(Ok(()), |a| check_amount(&a))
}

pub(super) fn apply(top: &[Field<'_>], tt: u16, account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    let named = hash(top, SUBSCRIPTION_ID).map(|id| l.read(&id, LT_SUBSCRIPTION));
    match (tt, named) {
        (TT_SET, None) => create(top, account, l),
        (_, None | Some(None)) => Code("tecNO_ENTRY", "no such subscription"),
        (TT_SET, Some(Some(s))) => change(top, account, &s, l),
        (TT_CANCEL, Some(Some(s))) => cancel(account, &s, l),
        (_, Some(Some(s))) => claim(top, account, &s, l),
    }
}

fn create(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    let (Some(a), Some(to)) = (value(top, AMOUNT).and_then(amount), who(top, DESTINATION)) else {
        return Unknown("the subscription is not read");
    };
    let Some(root) = l.root(&to) else { return Code("tecNO_DST", "no such destination") };
    if root.is_pseudo_account() {
        return Code("tecNO_PERMISSION", "the destination is a pseudo-account");
    }
    if root.flags() & LSF_REQUIRE_DEST_TAG != 0 && value(top, DESTINATION_TAG).is_none() {
        return Code("tecDST_TAG_NEEDED", "the destination asks for a tag");
    }
    if let Some(no) = refused(l, account, &to, &a, &a) {
        return no;
    }
    match l.has_reserve(top, account, 1) {
        Some(false) => return Code("tecINSUFFICIENT_RESERVE", "less than the reserve for one more entry"),
        None => return Unknown("the reserve is not known here"),
        Some(true) => {}
    }
    let (start, end) = (number(top, START_TIME), number(top, EXPIRATION));
    if start.is_none() && end.is_none() {
        return Code("tesSUCCESS", "a new subscription");
    }
    let Some(now) = l.now else { return NO_TIME };
    if start.is_some_and(|s| s < now) {
        return Code("tecNO_PERMISSION", "it starts in the past");
    }
    if end.is_some_and(|e| e < now || e < start.unwrap_or(now)) {
        return Code("tecEXPIRED", "it ends before it starts, or in the past");
    }
    Code("tesSUCCESS", "a new subscription")
}

fn change(top: &[Field<'_>], account: &[u8; 20], s: &Entry, l: &Ledger<'_>) -> Outcome {
    let read = (value(top, AMOUNT).and_then(amount), s.value(AMOUNT).and_then(amount), s.account(DESTINATION));
    let (Some(a), Some(old), Some(to)) = read else { return Unknown("the subscription is not read") };
    if s.account(ACCOUNT) != Some(*account) {
        return Code("tecNO_PERMISSION", "another account's subscription");
    }
    if a.asset != old.asset {
        return Code("tecWRONG_ASSET", "not the subscription's asset");
    }
    if let Some(no) = refused(l, account, &to, &a, &a) {
        return no;
    }
    match (number(top, EXPIRATION).filter(|e| *e != 0), l.now) {
        (Some(_), None) => NO_TIME,
        (Some(end), Some(now)) if end < now => Code("tecEXPIRED", "it ends in the past"),
        _ => Code("tesSUCCESS", "changed"),
    }
}

fn cancel(account: &[u8; 20], s: &Entry, l: &Ledger<'_>) -> Outcome {
    if [ACCOUNT, DESTINATION].iter().any(|f| s.account(*f) == Some(*account)) {
        return Code("tesSUCCESS", "cancelled by one of the two");
    }
    match (s.number(EXPIRATION), l.now) {
        (Some(_), None) => NO_TIME,
        (Some(end), Some(now)) if now >= end => Code("tesSUCCESS", "it has ended: anybody may cancel it"),
        _ => Code("tecNO_PERMISSION", "neither of the two, and it has not ended"),
    }
}

fn claim(top: &[Field<'_>], account: &[u8; 20], s: &Entry, l: &Ledger<'_>) -> Outcome {
    if s.account(DESTINATION) != Some(*account) {
        return Code("tecNO_PERMISSION", "not the subscription's destination");
    }
    let read = (value(top, AMOUNT).and_then(amount), s.value(AMOUNT).and_then(amount), s.value(BALANCE).and_then(amount));
    let ((Some(a), Some(most), Some(left)), Some(from)) = (read, s.account(ACCOUNT)) else {
        return Unknown("the subscription is not read");
    };
    if from == *account {
        return Code("tecINTERNAL", "a subscription to itself");
    }
    if l.root(&from).is_none() {
        return Code("tecNO_ENTRY", "the payer's account is gone");
    }
    if a.asset != most.asset {
        return Code("tecWRONG_ASSET", "not the subscription's asset");
    }
    if more(&a, &most) {
        return Code("tecLIMIT_EXCEEDED", "more than a period's amount");
    }
    let times = (l.now, s.number(NEXT_CLAIM_TIME), s.number(FREQUENCY));
    let (Some(now), Some(next), Some(every)) = times else { return NO_TIME };
    // A period that ended with a part of it unclaimed: the next one begins, whole.
    let ended = u64::from(now) >= u64::from(next) + u64::from(every);
    let left = if ended { most } else { left };
    if more(&a, &left) {
        return Code("tecINSUFFICIENT_FUNDS", "more than is left of the period");
    }
    if a.asset == HeldAsset::Xrp {
        match l.liquid(&from) {
            Some(has) if has < a.mantissa => return Code("tecINSUFFICIENT_FUNDS", "the payer has less above its reserve"),
            None => return Unknown("the payer's reserve is not known here"),
            _ => {}
        }
    } else {
        let Some(cost) = l.cost(&a, &from, account) else { return NOT_KNOWN };
        if let Some(no) = refused(l, &from, account, &a, &cost) {
            return no;
        }
    }
    if s.number(EXPIRATION).is_some_and(|end| now >= end) {
        return Code("tecEXPIRED", "the subscription has ended");
    }
    if now < next {
        return Code("tecTOO_SOON", "the period has not begun");
    }
    // `doTransferTokenHelper`: the payee's line or holding, made when there is none.
    if !l.has_place(account, &a.asset) {
        return Unknown("the payee has no line or holding of it yet");
    }
    Code("tesSUCCESS", "claimed")
}

/// `canTransferTokenHelper`: whether `from` may send `a` to `to`, and has what that costs. None: yes, or XRP.
fn refused(l: &Ledger<'_>, from: &[u8; 20], to: &[u8; 20], a: &Amount, cost: &Amount) -> Option<Outcome> {
    let by = issuer(&a.asset)?;
    if by == *from {
        return None;
    }
    may_send(l, from, to, &by, a, cost).unwrap_or(Some(NOT_KNOWN))
}

/// None: the rules are not known here. Some(None): it may.
fn may_send(l: &Ledger<'_>, from: &[u8; 20], to: &[u8; 20], by: &[u8; 20], a: &Amount, cost: &Amount) -> Option<Option<Outcome>> {
    let no = |code, why| Some(Some(Code(code, why)));
    let (auth, frozen) = match &a.asset {
        HeldAsset::Iou { currency, .. } => {
            if l.root(by).is_none() {
                return no("tecNO_ISSUER", "no such issuer");
            }
            if l.any(&keylet::ripple_state_key(from, by, currency).0).is_none() {
                return no("tecNO_LINE", "the payer has no trust line");
            }
            if l.holds(from, &a.asset)?.negative {
                return no("tecNO_PERMISSION", "the payer's line is the other way round");
            }
            (AuthType::Legacy, "tecFROZEN")
        }
        HeldAsset::Mpt(id) => {
            let issuance = keylet::mpt_issuance_key(id);
            if l.any(&issuance.0).is_none() || l.any(&keylet::mptoken_key(&issuance, from).0).is_none() {
                return no("tecOBJECT_NOT_FOUND", "no such token, or the payer has none");
            }
            (AuthType::WeakAuth, "tecLOCKED")
        }
        HeldAsset::Xrp => return Some(None),
    };
    for who in [from, to] {
        if let Some(code) = l.not_authorized(who, &a.asset, auth)? {
            return no(code, "one of the two is not authorized for the asset");
        }
    }
    for who in [from, to] {
        if l.is_frozen(who, &a.asset)? || l.is_deep_frozen(who, &a.asset)? {
            return no(frozen, "the asset is frozen for one of the two");
        }
    }
    if let Some(code) = l.not_transferable(&a.asset, from, to)? {
        return no(code, "the asset does not move between the two");
    }
    let has = l.holds(from, &a.asset)?;
    if !positive(&has) || more(cost, &has) {
        return no("tecINSUFFICIENT_FUNDS", "less than it costs the payer");
    }
    if !can_add(&has, a) {
        return no("tecPRECISION_LOSS", "the amounts do not add exactly enough");
    }
    Some(None)
}

/// The subscription it makes (`keylet::subscription`), or names.
pub(super) fn writes(top: &[Field<'_>], tt: u16, account: &[u8; 20]) -> Option<[u8; 32]> {
    match (hash(top, SUBSCRIPTION_ID), who(top, DESTINATION)) {
        (None, Some(to)) if tt == TT_SET => Some(index(b'k', &[account, &to, &sequence(top).to_be_bytes()])),
        (id, _) => id,
    }
}
