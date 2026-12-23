//! `TokenIssuanceCreate`, `TokenIssuanceSet`, `TokenIssuanceDestroy` and `TokenConvert` (amendment `TokenIssuance`), as
//! AlphaNet's build `c755b98` has them: an issuer's own entry for a currency, which may be bound to a token (an MPT), and one
//! form turned into the other. `TokenIssuanceCreate.cpp`, `…Set.cpp`, `…Destroy.cpp`, `TokenConvert.cpp`,
//! `TokenIssuanceHelpers.cpp`.

use xrpl_ledger::ledger::keylet;
use xrpl_ledger::tx::mpt::{AuthType, HeldAsset};
use xrpl_ledger::tx::number::Rounding::ToNearest;
use xrpl_ledger::tx::st_number::Amount;

use super::super::amount::{amount, issuer, more, number_rules};
use super::super::preflight::flags;
use super::super::stobject::{be_u16, Field};
use super::ledger::{positive, Entry, Ledger};
use super::{index, is_bad_currency, value, Code, Outcome, Unknown, AMOUNT, BALANCE, F, NOT_KNOWN};

const TT_CREATE: u16 = 202;
const TT_SET: u16 = 203;
const TT_CONVERT: u16 = 205;
const LT_TOKEN_ISSUANCE: u16 = 0x0202;
const LT_MPT_ISSUANCE: u16 = 0x007E;
const LT_RIPPLE_STATE: u16 = 0x0072;

const CURRENCY: F = (26, 254);
pub(super) const ISSUANCE_ID: F = (21, 1);
const TRANSFER_FEE: F = (1, 4);
const METADATA: F = (7, 30);
const TOKEN_SCALE: F = (16, 253);
const ASSET_SCALE: F = (16, 5);
const MAXIMUM_AMOUNT: F = (3, 24);
const OUTSTANDING_AMOUNT: F = (3, 25);
const LOCKED_AMOUNT: F = (3, 29);
const ISSUED_AMOUNT: F = (9, 248);
const TOKEN_ISSUANCE_ID: F = (5, 254);
const ISSUER: F = (8, 4);
const LOW_LIMIT: F = (6, 6);
const HIGH_LIMIT: F = (6, 7);

/// `kMaxTransferFee`, `kMaxMpTokenMetadataLength`, `kMaxTokenIssuanceAmount`, `kMaxTokenIssuanceScale`.
const MAX_TRANSFER_FEE: u16 = 50_000;
const MAX_METADATA: usize = 1_024;
const MAX_AMOUNT: u64 = 1_000_000_000_000_000;
const MAX_SCALE: u8 = 18;

const TF_CANNOT_LOCK: u32 = 1;
const TF_LOCK: u32 = 2;
const TF_UNLOCK: u32 = 4;
const LSF_LOCKED: u32 = 1;
const LSF_CANNOT_LOCK: u32 = 2;
const LSF_WRAPPED: u32 = 4;
const LSF_NO_FREEZE: u32 = 0x0020_0000;

fn long(v: Option<&[u8]>) -> Option<u64> {
    v?.try_into().ok().map(u64::from_be_bytes)
}

fn byte(v: Option<&[u8]>) -> Option<u8> {
    v?.first().copied()
}

fn token(v: Option<&[u8]>) -> Option<[u8; 24]> {
    v?.try_into().ok()
}

fn currency(top: &[Field<'_>]) -> Option<[u8; 20]> {
    value(top, CURRENCY)?.try_into().ok()
}

fn key(issuer: &[u8; 20], currency: &[u8; 20]) -> [u8; 32] {
    index(b'J', &[issuer, currency])
}

pub(super) fn preflight(top: &[Field<'_>], tt: u16) -> Result<(), &'static str> {
    if tt == TT_CONVERT {
        let Some(a) = value(top, AMOUNT).and_then(amount) else { return Ok(()) };
        if a.asset == HeldAsset::Xrp || !positive(&a) {
            return Err("temBAD_AMOUNT");
        }
        let own = issuer(&a.asset) == super::who(top, super::ACCOUNT);
        return if own { Err("temMALFORMED") } else { Ok(()) };
    }
    if tt == TT_CREATE {
        let c = currency(top).unwrap_or_default();
        if c == [0; 20] || is_bad_currency(&HeldAsset::Iou { currency: c, issuer: [0; 20] }) {
            return Err("temBAD_CURRENCY");
        }
    }
    if tt == TT_SET && flags(top) & TF_LOCK != 0 && flags(top) & (TF_UNLOCK | TF_CANNOT_LOCK) != 0 {
        return Err("temINVALID_FLAG");
    }
    if value(top, TRANSFER_FEE).and_then(be_u16).is_some_and(|f| f > MAX_TRANSFER_FEE) {
        return Err("temBAD_TRANSFER_FEE");
    }
    if value(top, METADATA).is_some_and(|m| m.is_empty() || m.len() > MAX_METADATA) {
        return Err("temMALFORMED");
    }
    if tt == TT_CREATE {
        let (most, scale) = (long(value(top, MAXIMUM_AMOUNT)), byte(value(top, TOKEN_SCALE)));
        // What counts in units needs the unit.
        let counts = most.is_some() || value(top, ISSUANCE_ID).is_some();
        if most.is_some_and(|m| m == 0 || m > MAX_AMOUNT) || scale.is_some_and(|s| s > MAX_SCALE) || (counts && scale.is_none()) {
            return Err("temMALFORMED");
        }
    }
    Ok(())
}

pub(super) fn apply(top: &[Field<'_>], tt: u16, account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    if tt == TT_CONVERT {
        return convert(top, account, l).unwrap_or(NOT_KNOWN);
    }
    let Some(c) = currency(top) else { return Unknown("the currency is not read") };
    match (tt, l.read(&key(account, &c), LT_TOKEN_ISSUANCE)) {
        (TT_CREATE, Some(_)) => Code("tecDUPLICATE", "the currency has its entry"),
        (TT_CREATE, None) => create(top, account, l),
        (_, None) => Code("tecNO_ENTRY", "the currency has no entry"),
        (_, Some(t)) if t.flags() & LSF_WRAPPED != 0 => Code("tecNO_PERMISSION", "a wrapped currency is nobody's to change"),
        (TT_SET, Some(t)) => set(top, account, &t, l),
        (_, Some(t)) => destroy(&t, l),
    }
}

/// `validateTokenBinding`: why a currency with this maximum and scale may not be bound to the token.
fn not_bound(l: &Ledger<'_>, id: &[u8; 24], account: &[u8; 20], most: Option<u64>, scale: u8) -> Option<Outcome> {
    let Some(t) = l.read(&keylet::mpt_issuance_key(id).0, LT_MPT_ISSUANCE) else {
        return Some(Code("tecOBJECT_NOT_FOUND", "no such token"));
    };
    if t.account(ISSUER) != Some(*account) {
        return Some(Code("tecNO_PERMISSION", "another account's token"));
    }
    if t.has(TOKEN_ISSUANCE_ID) {
        return Some(Code("tecDUPLICATE", "the token is bound already"));
    }
    if long(t.value(MAXIMUM_AMOUNT)) != most || byte(t.value(ASSET_SCALE)).unwrap_or(0) != scale {
        return Some(Code("tecWRONG_ASSET", "the token has another maximum or scale"));
    }
    None
}

fn create(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    if let Some(id) = token(value(top, ISSUANCE_ID)) {
        let scale = byte(value(top, TOKEN_SCALE)).unwrap_or(0);
        if let Some(no) = not_bound(l, &id, account, long(value(top, MAXIMUM_AMOUNT)), scale) {
            return no;
        }
    }
    match l.had_reserve(top, account) {
        Some(true) => Code("tesSUCCESS", "a new entry"),
        Some(false) => Code("tecINSUFFICIENT_RESERVE", "less than the reserve for one more entry"),
        None => Unknown("the reserve is not known here"),
    }
}

fn set(top: &[Field<'_>], account: &[u8; 20], t: &Entry, l: &Ledger<'_>) -> Outcome {
    if flags(top) & TF_LOCK != 0 {
        let gave_up = l.root(account).is_some_and(|r| r.flags() & LSF_NO_FREEZE != 0);
        if t.flags() & LSF_CANNOT_LOCK != 0 || gave_up {
            return Code("tecNO_PERMISSION", "its issuer gave up locking it, or freezing");
        }
    }
    if let Some(id) = token(value(top, ISSUANCE_ID)) {
        if t.has(ISSUANCE_ID) {
            return Code("tecNO_PERMISSION", "it is bound already");
        }
        let scale = byte(t.value(TOKEN_SCALE)).unwrap_or(0);
        if let Some(no) = not_bound(l, &id, account, long(t.value(MAXIMUM_AMOUNT)), scale) {
            return no;
        }
    }
    Code("tesSUCCESS", "changed")
}

fn destroy(t: &Entry, l: &Ledger<'_>) -> Outcome {
    let out = || Code("tecHAS_OBLIGATIONS", "some of it is out");
    // An `STNumber`: its mantissa, eight bytes, and its exponent.
    if t.value(ISSUED_AMOUNT).is_some_and(|n| n.iter().take(8).any(|b| *b != 0)) {
        return out();
    }
    let bound = token(t.value(ISSUANCE_ID)).and_then(|id| l.read(&keylet::mpt_issuance_key(&id).0, LT_MPT_ISSUANCE));
    if bound.is_some_and(|m| [OUTSTANDING_AMOUNT, LOCKED_AMOUNT].iter().any(|f| long(m.value(*f)).unwrap_or(0) != 0)) {
        return out();
    }
    Code("tesSUCCESS", "destroyed")
}

/// `tokenBaseUnits`: how many whole units of 10^-scale the amount has (None: over 10^18).
fn units(a: &Amount, scale: u8) -> Option<u64> {
    const MOST: u128 = 1_000_000_000_000_000_000;
    let (m, e) = (u128::from(a.mantissa), a.exponent + i32::from(scale));
    let n = match e {
        _ if m == 0 => 0,
        0.. => 10u128.checked_pow(e.unsigned_abs()).and_then(|p| m.checked_mul(p)).filter(|n| *n <= MOST)?,
        _ => {
            let p = 10u128.checked_pow(e.unsigned_abs()).unwrap_or(u128::MAX);
            // Compared before it is cut to whole units.
            if m > MOST.saturating_mul(p) {
                return None;
            }
            m / p
        }
    };
    u64::try_from(n).ok()
}

/// `checkConvert`, and what `doApply` asks of the line's exact amounts. None: the rules are not known here.
fn convert(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Option<Outcome> {
    let no = |code, why| Some(Code(code, why));
    let _scale = number_rules();
    let Some(a) = value(top, AMOUNT).and_then(amount) else { return Some(Unknown("the amount is not read")) };
    let missing = || no("tecOBJECT_NOT_FOUND", "no such entry for the currency or the token");
    let unbound = || no("tecNO_PERMISSION", "the two are not bound");
    let (t, cur, by, id) = match a.asset {
        HeldAsset::Iou { currency, issuer } => {
            let Some(t) = l.read(&key(&issuer, &currency), LT_TOKEN_ISSUANCE) else { return missing() };
            let Some(id) = token(t.value(ISSUANCE_ID)) else { return unbound() };
            (t, currency, issuer, id)
        }
        HeldAsset::Mpt(id) => {
            let Some(m) = l.read(&keylet::mpt_issuance_key(&id).0, LT_MPT_ISSUANCE) else { return missing() };
            let Some(k) = m.value(TOKEN_ISSUANCE_ID).and_then(|k| <[u8; 32]>::try_from(k).ok()) else { return unbound() };
            let Some(t) = l.read(&k, LT_TOKEN_ISSUANCE) else { return no("tecINTERNAL", "the token's currency has no entry") };
            let c = t.value(CURRENCY).and_then(|c| <[u8; 20]>::try_from(c).ok()).zip(t.account(ISSUER));
            let Some((c, by)) = c else { return Some(Unknown("the currency's entry is not read")) };
            (t, c, by, id)
        }
        HeldAsset::Xrp => return Some(Unknown("not a token")),
    };
    let (iou, mpt) = (HeldAsset::Iou { currency: cur, issuer: by }, HeldAsset::Mpt(id));
    if t.flags() & LSF_LOCKED != 0 {
        return no("tecLOCKED", "the currency is locked");
    }
    let scale = byte(t.value(TOKEN_SCALE)).unwrap_or(0);
    if l.is_frozen(account, &iou)? || l.is_deep_frozen(account, &iou)? {
        return no("tecFROZEN", "the holder's line is frozen");
    }
    if l.is_frozen(account, &mpt)? {
        return no("tecLOCKED", "the token is locked");
    }
    if !l.has_place(account, &mpt) {
        return no("tecNO_ENTRY", "the holder has not taken the token");
    }
    for (asset, kind) in [(&mpt, AuthType::StrongAuth), (&iou, AuthType::Legacy)] {
        if let Some(code) = l.not_authorized(account, asset, kind)? {
            return no(code, "the holder is not authorized");
        }
    }
    let loss = || no("tecPRECISION_LOSS", "not a whole number of units, or more than the line can show");
    let into_token = matches!(a.asset, HeldAsset::Iou { .. });
    let n = if into_token { units(&a, scale).filter(|n| *n != 0) } else { Some(a.mantissa) };
    let Some(n) = n else { return loss() };
    let Ok(moved) = Amount::new(iou, u128::from(n), -i32::from(scale), false, ToNearest) else { return loss() };
    if !into_token && units(&moved, scale) != Some(n) {
        return loss();
    }
    let has = l.on(|s| xrpl_ledger::tx::holding::account_holds(s, account, if into_token { &iou } else { &mpt }, true, true))?;
    if more(if into_token { &moved } else { &a }, &has) {
        return no("tecINSUFFICIENT_FUNDS", "more than the holder has");
    }
    let line = l.read(&keylet::ripple_state_key(account, &by, &cur).0, LT_RIPPLE_STATE);
    let Some(line) = line else { return no("tecNO_LINE", "the holder has no line") };
    let low = *account < by;
    let read = line.value(BALANCE).and_then(amount).zip(line.value(if low { LOW_LIMIT } else { HIGH_LIMIT }).and_then(amount));
    let Some((balance, limit)) = read else { return Some(Unknown("the line is not read")) };
    let before = Amount { asset: iou, ..if low { balance } else { balance.negated() } };
    let change = if into_token { moved.negated() } else { moved };
    let Ok(after) = before.iou_add(change, ToNearest) else { return loss() };
    if !into_token && more(&after, &limit) {
        return no("tecLIMIT_EXCEEDED", "above the line's limit");
    }
    // The line must change by exactly what is turned.
    let exact = after.number().sub(before.number(), ToNearest).is_ok_and(|d| d == change.number());
    if !exact {
        return loss();
    }
    if into_token {
        let m = l.read(&keylet::mpt_issuance_key(&id).0, LT_MPT_ISSUANCE);
        let of = |f| m.as_ref().and_then(|m| long(m.value(f)));
        if of(MAXIMUM_AMOUNT).is_some_and(|most| of(OUTSTANDING_AMOUNT).unwrap_or(0).saturating_add(n) > most) {
            return no("tecSUPPLY_EXCEEDED", "above the token's maximum");
        }
    }
    no("tesSUCCESS", "turned into the other form")
}

/// The currency's entry.
pub(super) fn writes(top: &[Field<'_>], account: &[u8; 20]) -> Option<[u8; 32]> {
    currency(top).map(|c| key(account, &c))
}
