//! An issued currency with an entry of its own (amendment `TokenIssuance`): `TokenIssuanceCreate.cpp`, `TokenIssuanceSet.cpp`,
//! `TokenIssuanceDestroy.cpp`, `TokenConvert.cpp`, `TokenIssuanceHelpers.cpp`. The entry counts what holders have, may cap it (beside
//! a token it is bound to), may lock the currency, and may set its transfer fee.
//!
//! What the rest of the engine asks here (`moved`, `over_cap`, `headroom`, `rate`, `locked`) is nothing at all where the amendment is
//! not enabled.

use super::*;
use crate::flow::amounts::IouAmount;
use crate::tx::number::{Number, Rounding::ToNearest, Rounding::TowardsZero};
use crate::tx::protocol::Soe;
use crate::tx::st_number::{number_field, round_number_to_asset, set_number_field};

const KIND: &str = "TokenIssuance";
/// `sha512Half("TokenIssuance")`: asked at every movement of an issued currency, so not worked out each time.
const FEATURE: &str = "0CB4230A82BBC8857D7A8E33AA00F914ECED6E6478A31F3F105A5CFD0E4E0C93";
const EXCEEDED: TxResult = TxResult::Own("tecSUPPLY_EXCEEDED");
const LOCKED: u32 = 0x1;
const CANNOT_LOCK: u32 = 0x2;
const WRAPPED: u32 = 0x4;

type Id = [u8; 20];

fn on(sb: &Sandbox) -> bool {
    amendments::enabled(sb, FEATURE)
}

fn key(issuer: &Id, currency: &Id) -> Hash256 {
    index(b'J', &[issuer, currency])
}

/// The entry of a currency, where there can be one.
fn entry(sb: &Sandbox, issuer: &Id, currency: &Id) -> Option<(Hash256, Value)> {
    if !on(sb) {
        return None;
    }
    let k = key(issuer, currency);
    Some((k, read(sb, &k, KIND)?))
}

fn whole(n: u64) -> Number {
    Number::from_parts(false, u128::from(n), 0, ToNearest).unwrap_or(Number::ZERO)
}

/// Ten to the `by` times as much.
fn shifted(n: Number, by: i32) -> Number {
    if n.is_zero() {
        return n;
    }
    Number::from_parts(n.negative, u128::from(n.mantissa), n.exponent + by, ToNearest).unwrap_or(Number::ZERO)
}

fn plus(a: Number, b: Number) -> Number {
    a.add(b, ToNearest).unwrap_or(a)
}

fn minus(a: Number, b: Number) -> Number {
    a.sub(b, ToNearest).unwrap_or(a)
}

/// `tokenScaledCeil`: in units of the token it is bound to.
fn units_up(n: Number, scale: u32) -> Number {
    let all = shifted(n, scale as i32);
    let cut = all.truncate();
    if cut < all { plus(cut, whole(1)) } else { cut }
}

/// `tokenBaseUnits`.
fn units_of(n: Number, scale: u32) -> Option<u64> {
    let all = shifted(n, scale as i32);
    let fits = n >= Number::ZERO && all <= whole(1_000_000_000_000_000_000);
    if fits { u64::try_from(all.to_drops(TowardsZero).ok()?).ok() } else { None }
}

/// What the cap leaves for the currency beside the token it is bound to; None: no cap.
fn left_of_cap(e: &Value, get: &dyn Fn(&Hash256) -> Option<Value>) -> Option<Option<u64>> {
    let most = has(e, "MaximumAmount").then(|| dec_field(e, "MaximumAmount"))?;
    let bound = token_id(e).and_then(|id| get(&keylet::mpt_issuance_key(&id)));
    Some(most.checked_sub(bound.map_or(0, |i| dec_field(&i, "OutstandingAmount"))))
}

fn token_id(e: &Value) -> Option<[u8; 24]> {
    hex::decode(e["MPTokenIssuanceID"].as_str()?).ok()?.try_into().ok()
}

fn scale(e: &Value) -> u32 {
    u32_of(e, "TokenScale").unwrap_or(0)
}

/// `supplyWouldExceed`.
pub(super) fn past(e: &Value, sb: &Sandbox, issued: Number) -> bool {
    match left_of_cap(e, &|k| json_at(sb, k)) {
        None => false,
        Some(None) => true,
        Some(Some(room)) => units_up(issued, scale(e)) > whole(room),
    }
}

/// By how much what is out grows when `holder` gets (or gives back) `by`: a holder who owes the issuer counts as having none.
fn growth(sb: &Sandbox, holder: &Id, issuer: &Id, currency: &Id, by: Number, gets: bool) -> Number {
    let line = json_at(sb, &keylet::ripple_state_key(holder, issuer, currency));
    let on_it = line.and_then(|l| amount(&l, "Balance")).map_or(Number::ZERO, |a| a.number());
    let held = if holder < issuer { on_it } else { on_it.negated() };
    let then = if gets { plus(held, by) } else { minus(held, by) };
    let above = |n: Number| if n < Number::ZERO { Number::ZERO } else { n };
    minus(above(then), above(held))
}

fn number_of(amt: (u128, i32)) -> Number {
    Number::from_parts(false, amt.0, amt.1, ToNearest).unwrap_or(Number::ZERO)
}

// ---- what the rest of the engine asks -------------------------------------------------------------------------------

/// `adjustTokenIssuance`: before `holder`'s line with the issuer moves by `amt`, what is out moves with it.
pub(crate) fn moved(sb: &mut Sandbox, holder: &Id, issuer: &Id, currency: &Id, amt: (u128, i32), gets: bool) {
    let Some((k, mut e)) = entry(sb, issuer, currency) else { return };
    let grows = growth(sb, holder, issuer, currency, number_of(amt), gets);
    if grows.is_zero() {
        return;
    }
    let next = plus(number_field(&e, "IssuedAmount"), grows);
    let asset = HeldAsset::Iou { currency: *currency, issuer: *issuer };
    set_number_field(&mut e, "IssuedAmount", round_number_to_asset(asset, next, ToNearest).unwrap_or(next), Soe::Default);
    put_json(sb, k, &e);
}

/// Whether the issuer's sending `amt` to `holder` would pass the cap (`EnforceSupplyCap::Yes`): `tecSUPPLY_EXCEEDED`.
pub(crate) fn over_cap(sb: &Sandbox, holder: &Id, issuer: &Id, currency: &Id, amt: (u128, i32)) -> Option<TxResult> {
    let (_, e) = entry(sb, issuer, currency)?;
    let grows = growth(sb, holder, issuer, currency, number_of(amt), true);
    let over = grows > Number::ZERO && past(&e, sb, plus(number_field(&e, "IssuedAmount"), grows));
    over.then_some(EXCEEDED)
}

/// `tokenIssuanceHeadroom`: what the issuer may still give out, by the entries `get` reads; None: as much as it likes.
pub(crate) fn headroom(sb: &Sandbox, issuer: &Id, currency: &Id, get: &dyn Fn(&Hash256) -> Option<Value>) -> Option<IouAmount> {
    if !on(sb) {
        return None;
    }
    let e = get(&key(issuer, currency)).filter(|e| e["LedgerEntryType"] == KIND)?;
    let Some(room) = left_of_cap(&e, get)? else { return Some(IouAmount::ZERO) };
    let used = units_up(number_field(&e, "IssuedAmount"), scale(&e));
    let free = minus(whole(room), used);
    Some(if free <= Number::ZERO { IouAmount::ZERO } else { IouAmount::from_number(shifted(free, -(scale(&e) as i32))) })
}

/// `mptBoundHeadroom`: what the issuer may still give out of a token that shares its cap with a currency.
pub(crate) fn token_headroom(sb: &Sandbox, issuance: &Value) -> Option<u64> {
    let e = hash(issuance, "TokenIssuanceID").filter(|_| on(sb)).and_then(|k| read(sb, &k, KIND))?;
    let most = has(&e, "MaximumAmount").then(|| dec_field(&e, "MaximumAmount"))?;
    let room = whole(most.saturating_sub(dec_field(issuance, "OutstandingAmount")));
    let used = units_up(number_field(&e, "IssuedAmount"), scale(&e));
    Some(if used >= room { 0 } else { units_of(minus(room, used), 0).unwrap_or(0) })
}

/// `transferRate(view, issuer, currency)`, where the currency has a fee of its own.
pub(crate) fn rate(sb: &Sandbox, issuer: &Id, currency: &Id) -> Option<u32> {
    let (_, e) = entry(sb, issuer, currency)?;
    Some(1_000_000_000 + 10_000 * u32_of(&e, "TransferFee")?)
}

/// `isTokenLocked`.
pub(crate) fn locked(sb: &Sandbox, issuer: &Id, currency: &Id) -> bool {
    entry(sb, issuer, currency).is_some_and(|(_, e)| flags(&e) & LOCKED != 0)
}

/// Whether currencies may have entries here: what passes through an issuer is then given back before it is given out.
pub(crate) fn enabled(sb: &Sandbox) -> bool {
    on(sb)
}

// ---- the transactions -----------------------------------------------------------------------------------------------

fn currency(tx: &TxFields) -> Result<Id, TxResult> {
    code20(&tx.fields["Currency"]).ok_or(TxResult::Malformed)
}

/// `validateTokenBinding`.
fn may_bind(sb: &Sandbox, id: &[u8; 24], by: &Id, most: Option<u64>, digits: u32) -> Step {
    let token = json_at(sb, &keylet::mpt_issuance_key(id)).ok_or(TxResult::ObjectNotFound)?;
    no(account(&token, "Issuer") != Some(*by), TxResult::NoPermission)?;
    no(has(&token, "TokenIssuanceID"), TxResult::Duplicate)?;
    no(has(&token, "MaximumAmount").then(|| dec_field(&token, "MaximumAmount")) != most, TxResult::WrongAsset)?;
    no(u32_of(&token, "AssetScale").unwrap_or(0) != digits, TxResult::WrongAsset)
}

fn most(v: &Value) -> Option<u64> {
    has(v, "MaximumAmount").then(|| dec_field(v, "MaximumAmount"))
}

/// The token's side of the binding.
fn bind(sb: &mut Sandbox, id: &[u8; 24], to: &Hash256) -> Step {
    let k = keylet::mpt_issuance_key(id);
    let mut token = json_at(sb, &k).filter(|t| !has(t, "TokenIssuanceID")).ok_or(TxResult::TecInternal)?;
    token["TokenIssuanceID"] = json!(hex::encode_upper(to.0));
    put_json(sb, k, &token);
    Ok(())
}

pub(super) fn create_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    no(sb.exists(&key(&tx.account, &currency(tx)?)), TxResult::Duplicate)?;
    match token_id(&tx.fields) {
        Some(id) => may_bind(sb, &id, &tx.account, most(&tx.fields), scale(&tx.fields)),
        None => Ok(()),
    }
}

pub(super) fn create(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let code = currency(tx)?;
    let prior = balance(sb, &tx.account).saturating_add(tx.account_fee());
    no(prior < reserve(sb, &tx.account, 1), TxResult::InsufficientReserve)?;
    let k = key(&tx.account, &code);
    let marks = if flags(f) & CANNOT_LOCK_TX != 0 { CANNOT_LOCK } else { 0 };
    let mut e = json!({"LedgerEntryType": KIND, "Flags": marks, "Issuer": hex::encode(tx.account), "Currency": f["Currency"]});
    e["OwnerNode"] = listed(sb, &tx.account, &k);
    for name in ["MaximumAmount", "TokenScale", "TransferFee", "MPTokenMetadata", "MPTokenIssuanceID"].iter().filter(|n| has(f, n)) {
        e[*name] = f[*name].clone();
    }
    if scale(&e) == 0 {
        if let Some(all) = e.as_object_mut() {
            all.remove("TokenScale");
        }
    }
    if let Some(id) = token_id(f) {
        bind(sb, &id, &k)?;
    }
    put_json(sb, k, &e);
    owner_count_add(sb, &tx.account, 1);
    Ok(())
}

/// `tfTokenCannotLock`, `tfTokenLock`, `tfTokenUnlock`.
const CANNOT_LOCK_TX: u32 = 0x1;
const LOCK_TX: u32 = 0x2;
const UNLOCK_TX: u32 = 0x4;

pub(super) fn set_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    const NO_FREEZE: u32 = 0x0020_0000;
    let e = read(sb, &key(&tx.account, &currency(tx)?), KIND).ok_or(TxResult::NoEntry)?;
    no(flags(&e) & WRAPPED != 0, TxResult::NoPermission)?;
    if flags(&tx.fields) & LOCK_TX != 0 {
        no(flags(&e) & CANNOT_LOCK != 0, TxResult::NoPermission)?;
        no(root(sb, &tx.account).is_some_and(|r| flags(&r) & NO_FREEZE != 0), TxResult::NoPermission)?;
    }
    match token_id(&tx.fields) {
        Some(_) if has(&e, "MPTokenIssuanceID") => Err(TxResult::NoPermission),
        Some(id) => may_bind(sb, &id, &tx.account, most(&e), scale(&e)),
        None => Ok(()),
    }
}

pub(super) fn set(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let k = key(&tx.account, &currency(tx)?);
    let mut e = read(sb, &k, KIND).ok_or(TxResult::TecInternal)?;
    let mut marks = flags(&e);
    if flags(f) & LOCK_TX != 0 {
        marks |= LOCKED;
    } else if flags(f) & UNLOCK_TX != 0 {
        marks &= !LOCKED;
    }
    if flags(f) & CANNOT_LOCK_TX != 0 {
        marks |= CANNOT_LOCK;
    }
    e["Flags"] = json!(marks);
    for name in ["TransferFee", "MPTokenMetadata", "MPTokenIssuanceID"].iter().filter(|n| has(f, n)) {
        e[*name] = f[*name].clone();
    }
    if let Some(id) = token_id(f) {
        bind(sb, &id, &k)?;
    }
    put_json(sb, k, &e);
    Ok(())
}

pub(super) fn destroy_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let e = read(sb, &key(&tx.account, &currency(tx)?), KIND).ok_or(TxResult::NoEntry)?;
    no(flags(&e) & WRAPPED != 0, TxResult::NoPermission)?;
    no(!number_field(&e, "IssuedAmount").is_zero(), TxResult::HasObligations)?;
    let token = token_id(&e).and_then(|id| json_at(sb, &keylet::mpt_issuance_key(&id)));
    let out = |t: Value| dec_field(&t, "OutstandingAmount") != 0 || dec_field(&t, "LockedAmount") != 0;
    no(token.is_some_and(out), TxResult::HasObligations)
}

pub(super) fn destroy(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let k = key(&tx.account, &currency(tx)?);
    let e = read(sb, &k, KIND).ok_or(TxResult::TecInternal)?;
    if let Some(id) = token_id(&e) {
        let token_key = keylet::mpt_issuance_key(&id);
        if let Some(mut token) = json_at(sb, &token_key) {
            if let Some(all) = token.as_object_mut() {
                all.remove("TokenIssuanceID");
            }
            put_json(sb, token_key, &token);
        }
    }
    crate::ledger::directory::owner_dir_remove(sb, &tx.account, &k, page(&e, "OwnerNode"), false);
    holding::decrease_owner_count_for_object(sb, &tx.account, &e, 1);
    sb.delete(k);
    Ok(())
}

// ---- a currency into its token, and back ----------------------------------------------------------------------------

struct Swap {
    to_token: bool,
    issuer: Id,
    currency: Id,
    token: [u8; 24],
    units: u64,
    cash: Amount,
}

/// `checkConvert`.
fn swap(tx: &TxFields, sb: &Sandbox) -> Result<Swap, TxResult> {
    let me = tx.account;
    let a = amount(&tx.fields, "Amount").ok_or(TxResult::Malformed)?;
    let (e, token) = match &a.asset {
        HeldAsset::Iou { currency, issuer } => {
            let e = read(sb, &key(issuer, currency), KIND).ok_or(TxResult::ObjectNotFound)?;
            let id = token_id(&e).ok_or(TxResult::NoPermission)?;
            (e, id)
        }
        HeldAsset::Mpt(id) => {
            let token = json_at(sb, &keylet::mpt_issuance_key(id)).ok_or(TxResult::ObjectNotFound)?;
            let k = hash(&token, "TokenIssuanceID").ok_or(TxResult::NoPermission)?;
            (read(sb, &k, KIND).ok_or(TxResult::TecInternal)?, *id)
        }
        HeldAsset::Xrp => return Err(TxResult::Malformed),
    };
    let by = account(&e, "Issuer").ok_or(TxResult::TefBadLedger)?;
    let code = code20(&e["Currency"]).ok_or(TxResult::TefBadLedger)?;
    let (iou, mpt) = (HeldAsset::Iou { currency: code, issuer: by }, HeldAsset::Mpt(token));
    let digits = scale(&e);
    no(flags(&e) & LOCKED != 0, TxResult::Locked)?;
    no(holding::is_frozen(sb, &me, &iou) || !holding::check_deep_frozen(sb, &me, &iou).is_success(), TxResult::Frozen)?;
    no(holding::is_frozen(sb, &me, &mpt), TxResult::Locked)?;
    no(!sb.exists(&keylet::mptoken_key(&keylet::mpt_issuance_key(&token), &me)), TxResult::NoEntry)?;
    step(holding::require_auth(sb, &mpt, &me, AuthType::StrongAuth))?;
    step(holding::require_auth(sb, &iou, &me, AuthType::Legacy))?;
    let to_token = a.asset == iou;
    let units = if to_token { units_of(a.number(), digits).filter(|n| *n != 0).ok_or(TxResult::PrecisionLoss)? } else { a.mantissa };
    let cash = Amount::from_number(iou, shifted(whole(units), -(digits as i32)), ToNearest).map_err(|_| TxResult::TefException)?;
    if to_token {
        let held = holding::account_holds(sb, &me, &iou, true, false);
        no(held.number() < cash.number(), TxResult::InsufficientFunds)?;
    } else {
        no(units_of(cash.number(), digits) != Some(units), TxResult::PrecisionLoss)?;
        no(holding::account_holds(sb, &me, &mpt, true, true).mantissa < units, TxResult::InsufficientFunds)?;
        let line = json_at(sb, &keylet::ripple_state_key(&me, &by, &code)).ok_or(TxResult::NoLine)?;
        let low = me < by;
        let limit = amount(&line, if low { "LowLimit" } else { "HighLimit" }).ok_or(TxResult::TefBadLedger)?;
        let on_it = amount(&line, "Balance").ok_or(TxResult::TefBadLedger)?;
        let held = Amount { asset: iou, ..if low { on_it } else { on_it.negated() } };
        let then = held.iou_add(cash, ToNearest).map_err(|_| TxResult::TefException)?;
        no(limit.number() < then.number(), TxResult::LimitExceeded)?;
    }
    Ok(Swap { to_token, issuer: by, currency: code, token, units, cash })
}

pub(super) fn convert_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    swap(tx, sb).map(|_| ())
}

pub(super) fn convert(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let s = swap(tx, sb)?;
    let me = tx.account;
    let on_line = |sb: &Sandbox| {
        let line = json_at(sb, &keylet::ripple_state_key(&me, &s.issuer, &s.currency));
        let n = line.and_then(|l| amount(&l, "Balance")).map_or(Number::ZERO, |a| a.number());
        if me < s.issuer { n } else { n.negated() }
    };
    let token_key = keylet::mpt_issuance_key(&s.token);
    let before = on_line(sb);
    if s.to_token {
        step(holding::account_send(sb, &me, &s.issuer, &s.cash, true))?;
        no(minus(before, on_line(sb)) != s.cash.number(), TxResult::PrecisionLoss)?;
        let token = json_at(sb, &token_key).ok_or(TxResult::TecInternal)?;
        let full = |m: u64| m.checked_sub(s.units).is_none_or(|rest| dec_field(&token, "OutstandingAmount") > rest);
        no(most(&token).is_some_and(full), EXCEEDED)?;
        return step(crate::tx::mpt::direct_send_no_fee(sb, &token_key, &s.issuer, &me, s.units));
    }
    step(crate::tx::mpt::direct_send_no_fee(sb, &token_key, &me, &s.issuer, s.units))?;
    step(holding::account_send(sb, &s.issuer, &me, &s.cash, true))?;
    no(minus(on_line(sb), before) != s.cash.number(), TxResult::PrecisionLoss)
}
