//! What a bond pays each of its units (amendment `CouponPayments`): `CouponScheduleCreate.cpp`, `CouponScheduleSet.cpp`,
//! `CouponScheduleDelete.cpp`, `CouponPay.cpp`, `CouponClaim.cpp`, `CouponHelpers.cpp`.
//!
//! A coupon raises what the schedule has paid per unit so far. What that means to a holder is worked out when their units next
//! change or they claim (`settle`), so every place where a holding of tokens grows or shrinks calls it first.

use super::*;
use crate::tx::number::{Number, Rounding::Downward, Rounding::ToNearest, Rounding::Upward};
use crate::tx::protocol::Soe;
use crate::tx::st_number::{number_field, set_number_field};

const KIND: &str = "CouponSchedule";
/// `lsfMPTCouponSchedule`, on the bond.
const SCHEDULED: u32 = 0x0100;
/// `tfCouponForfeit`.
const FORFEIT: u32 = 0x0001_0000;

/// A bond with a schedule, which must go first.
pub(crate) fn has_schedule(issuance: &Value) -> bool {
    flags(issuance) & SCHEDULED != 0
}

fn key(bond: &[u8; 24]) -> Hash256 {
    index(b'j', &[bond])
}

fn bond(v: &Value) -> Result<[u8; 24], TxResult> {
    let id = v["MPTokenIssuanceID"].as_str().and_then(|s| hex::decode(s).ok());
    id.and_then(|b| b.try_into().ok()).ok_or(TxResult::Malformed)
}

fn paid_in(s: &Value) -> Result<HeldAsset, TxResult> {
    crate::tx::mpt::parse_asset(&s["CouponAsset"]).ok_or(TxResult::TefBadLedger)
}

/// An amount the entry gathers. It leaves out no XRP at all.
fn sum(e: &Value, f: &str, of: HeldAsset) -> Amount {
    amount(e, f).unwrap_or(Amount::zero(of))
}

fn set_sum(e: &mut Value, f: &str, a: &Amount) {
    if a.is_zero() && a.asset == HeldAsset::Xrp {
        gone(e, f);
    } else {
        e[f] = a.to_json();
    }
}

fn gone(e: &mut Value, f: &str) {
    if let Some(all) = e.as_object_mut() {
        all.remove(f);
    }
}

/// A count that is left out at none.
fn count(e: &mut Value, f: &str, by: i64) {
    match i64::from(u32_of(e, f).unwrap_or(0)) + by {
        0 => gone(e, f),
        n => e[f] = json!(n),
    }
}

fn plus(a: &Amount, b: &Amount, mode: Rounding) -> Option<Amount> {
    match a.asset {
        HeldAsset::Iou { .. } => a.iou_add(*b, mode).ok(),
        _ => Some(Amount { mantissa: a.mantissa.checked_add(b.mantissa).filter(|s| *s <= i64::MAX as u64)?, ..*a }),
    }
}

fn units(n: u64) -> Option<Number> {
    Number::from_parts(false, u128::from(n), 0, ToNearest).ok()
}

// ---- a holder's part ------------------------------------------------------------------------------------------------

/// `couponSettleIfScheduled`: before the units of a holding of `issuance` change. The caller writes the holding.
pub(crate) fn settle(sb: &mut Sandbox, issuance: &Value, held: &mut Value) {
    if !has_schedule(issuance) {
        // Left by a schedule that is gone.
        if has(held, "CouponIndex") {
            gone(held, "CouponIndex");
        }
        return;
    }
    let Some(k) = bond(held).ok().map(|id| key(&id)) else { return };
    let Some(mut s) = read(sb, &k, KIND) else { return };
    let was = s.clone();
    settle_with(sb, &mut s, held);
    if s != was {
        put_json(sb, k, &s);
    }
}

/// `couponSettleMPToken`.
fn settle_with(sb: &Sandbox, s: &mut Value, held: &mut Value) {
    let Ok(asset) = paid_in(s) else { return };
    let so_far = sum(s, "AccruedPerUnit", asset);
    let n = dec_field(held, "MPTAmount") + dec_field(held, "LockedAmount");
    if n != 0 {
        let index = sum(held, "CouponIndex", asset);
        if so_far.number() <= index.number() {
            return;
        }
        let whose = account(held, "Account");
        if whose.is_some_and(|id| !crate::tx::misc::is_pseudo_account(sb, &id)) {
            let had = sum(held, "CouponAccrued", asset);
            // What does not fit is left out, and the index moves on all the same.
            if let Some(now) = grown(&had, &so_far, &index, n) {
                held["CouponAccrued"] = now.to_json();
                if had.is_zero() && !now.is_zero() {
                    count(s, "ClaimantCount", 1);
                }
            }
        }
    }
    held["CouponIndex"] = so_far.to_json();
}

fn grown(had: &Amount, so_far: &Amount, index: &Amount, n: u64) -> Option<Amount> {
    let each = so_far.number().sub(index.number(), Downward).ok()?;
    let more = Amount::from_number(had.asset, units(n)?.mul(each, Downward).ok()?, Downward).ok()?;
    let fits = had.is_zero() || more.is_zero() || can_add(had, &more);
    if fits { plus(had, &more, Downward) } else { None }
}

// ---- the schedule ---------------------------------------------------------------------------------------------------

pub(super) fn create_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    const CONFIDENTIAL: u32 = 0x80;
    const CAN_ESCROW: u32 = 0x08;
    const CAN_TRANSFER: u32 = 0x20;
    const LOCKABLE: u32 = 0x4000_0000;
    let id = bond(&tx.fields)?;
    no(sb.exists(&key(&id)), TxResult::Duplicate)?;
    let issuance = json_at(sb, &keylet::mpt_issuance_key(&id)).ok_or(TxResult::ObjectNotFound)?;
    no(flags(&issuance) & CONFIDENTIAL != 0, TxResult::NoPermission)?;
    let asset = paid_in(&tx.fields).map_err(|_| TxResult::Malformed)?;
    let source = match &asset {
        HeldAsset::Xrp => None,
        HeldAsset::Iou { issuer, .. } => Some((root(sb, issuer).ok_or(TxResult::NoIssuer)?, LOCKABLE)),
        HeldAsset::Mpt(of) => {
            Some((json_at(sb, &keylet::mpt_issuance_key(of)).ok_or(TxResult::ObjectNotFound)?, CAN_ESCROW | CAN_TRANSFER))
        }
    };
    let payer = account(&issuance, "Issuer").ok_or(TxResult::TefBadLedger)?;
    if payer != tx.account {
        // The shares of a vault, whose owner sets it for them.
        let vault = root(sb, &payer).ok_or(TxResult::TecInternal)?;
        let vault = hash(&vault, "VaultID").ok_or(TxResult::NoPermission)?;
        let vault = read(sb, &vault, "Vault").ok_or(TxResult::TecInternal)?;
        no(account(&vault, "Owner") != Some(tx.account), TxResult::NoPermission)?;
        no(crate::tx::mpt::parse_asset(&vault["Asset"]) != Some(asset), TxResult::NoPermission)?;
    }
    match source.filter(|_| issuer(&asset) != payer) {
        Some((source, needs)) => no(flags(&source) & needs != needs, TxResult::NoPermission),
        None => Ok(()),
    }
}

pub(super) fn create(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let id = bond(f)?;
    let bond_key = keylet::mpt_issuance_key(&id);
    let mut issuance = json_at(sb, &bond_key).ok_or(TxResult::TecInternal)?;
    let asset = paid_in(f)?;
    let k = key(&id);
    let mut s = json!({"LedgerEntryType": KIND, "Flags": 0, "Owner": hex::encode(tx.account), "Account": issuance["Issuer"],
                       "MPTokenIssuanceID": f["MPTokenIssuanceID"], "CouponAsset": f["CouponAsset"]});
    for f in ["AccruedPerUnit", "PoolAmount"] {
        set_sum(&mut s, f, &Amount::zero(asset));
    }
    let terms: &[&str] = if has(f, "CouponAmount") { &["CouponAmount", "CouponInterval", "FirstCouponTime"] } else { &[] };
    for name in terms.iter().chain(&["Expiration", "CallNoticePeriod", "EarliestCallTime"]).filter(|n| has(f, n)) {
        s[*name] = f[*name].clone();
    }
    let rate = holding::asset_transfer_rate(sb, &asset);
    if rate != PARITY {
        s["TransferRate"] = json!(rate);
    }
    let prior = balance(sb, &tx.account).saturating_add(tx.account_fee());
    s["OwnerNode"] = listed(sb, &tx.account, &k);
    owner_count_add(sb, &tx.account, 1);
    no(prior < reserve(sb, &tx.account, 0), TxResult::InsufficientReserve)?;
    put_json(sb, k, &s);
    issuance["Flags"] = json!(flags(&issuance) | SCHEDULED);
    put_json(sb, bond_key, &issuance);
    Ok(())
}

/// The schedule that a transaction of its owner names.
fn own(tx: &TxFields, sb: &Sandbox) -> Result<([u8; 24], Value), TxResult> {
    let id = bond(&tx.fields)?;
    let s = read(sb, &key(&id), KIND).ok_or(TxResult::NoEntry)?;
    no(account(&s, "Owner") != Some(tx.account), TxResult::NoPermission)?;
    Ok((id, s))
}

pub(super) fn set_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (_, s) = own(tx, sb)?;
    let notice = u32_of(&s, "CallNoticePeriod").ok_or(TxResult::NoPermission)?;
    let end = u32_of(&tx.fields, "Expiration").ok_or(TxResult::Malformed)?;
    no(u64::from(end) < u64::from(now(sb)) + u64::from(notice), TxResult::NoPermission)?;
    no(u32_of(&s, "EarliestCallTime").is_some_and(|c| end < c), TxResult::NoPermission)?;
    no(u32_of(&s, "Expiration").is_some_and(|was| end >= was), TxResult::NoPermission)
}

pub(super) fn set(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (id, mut s) = own(tx, sb)?;
    s["Expiration"] = tx.fields["Expiration"].clone();
    put_json(sb, key(&id), &s);
    Ok(())
}

pub(super) fn delete_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (id, s) = own(tx, sb)?;
    let issuance = json_at(sb, &keylet::mpt_issuance_key(&id)).ok_or(TxResult::ObjectNotFound)?;
    let owed = dec_field(&issuance, "OutstandingAmount") > 0 || u32_of(&s, "ClaimantCount").unwrap_or(0) > 0;
    no(owed, TxResult::HasObligations)?;
    let rest = sum(&s, "PoolAmount", paid_in(&s)?);
    if rest.is_zero() { Ok(()) } else { can_release(sb, &tx.account, &rest, false) }
}

pub(super) fn delete(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (id, s) = own(tx, sb)?;
    let k = key(&id);
    let prior = balance(sb, &tx.account).saturating_add(tx.account_fee());
    // The first page of the owner's directory does not stay when it is empty (`keepRoot` is false).
    crate::ledger::directory::owner_dir_remove(sb, &tx.account, &k, page(&s, "OwnerNode"), false);
    owner_count_add(sb, &tx.account, -1);
    let rest = sum(&s, "PoolAmount", paid_in(&s)?);
    if !rest.is_zero() {
        place(sb, &tx.account, &rest.asset, prior)?;
        release(sb, &account(&s, "Account").ok_or(TxResult::TefBadLedger)?, &tx.account, &rest, PARITY)?;
    }
    sb.delete(k);
    let bond_key = keylet::mpt_issuance_key(&id);
    if let Some(mut issuance) = json_at(sb, &bond_key) {
        issuance["Flags"] = json!(flags(&issuance) & !SCHEDULED);
        put_json(sb, bond_key, &issuance);
    }
    Ok(())
}

// ---- paying and claiming --------------------------------------------------------------------------------------------

/// `couponStep` and `poolAfter`: paid per unit from now on, what this coupon comes to, the pool with it.
fn coupon(s: &Value, each: &Amount, out: u64) -> Option<(Amount, Amount, Amount)> {
    let (so_far, pool) = (sum(s, "AccruedPerUnit", each.asset), sum(s, "PoolAmount", each.asset));
    let next = plus(&so_far, each, Upward)?;
    let rise = next.number().sub(so_far.number(), Upward).ok()?;
    if rise.sub(each.number(), Upward).ok()? > each.number() {
        return None;
    }
    let total = Amount::from_number(each.asset, units(out)?.mul(rise, Upward).ok()?, Upward).ok()?;
    let filled = plus(&pool, &total, ToNearest)?;
    (less(&filled, &pool).ok()? == total).then_some((next, total, filled))
}

/// The vault that a payer is the account of.
fn vault_of(sb: &Sandbox, payer: &[u8; 20]) -> Option<(Hash256, Value)> {
    let k = hash(&root(sb, payer)?, "VaultID")?;
    Some((k, read(sb, &k, "Vault")?))
}

pub(super) fn pay_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (id, s) = own(tx, sb)?;
    let each = amount(&tx.fields, "Amount").ok_or(TxResult::Malformed)?;
    no(each.asset != paid_in(&s)?, TxResult::WrongAsset)?;
    no(u32_of(&s, "Expiration").is_some_and(|end| now(sb) >= end), TxResult::Expired)?;
    let issuance = json_at(sb, &keylet::mpt_issuance_key(&id)).ok_or(TxResult::ObjectNotFound)?;
    let out = dec_field(&issuance, "OutstandingAmount");
    no(out == 0, TxResult::NoPermission)?;
    let (_, total, _) = coupon(&s, &each, out).ok_or(TxResult::PrecisionLoss)?;
    let payer = account(&s, "Account").ok_or(TxResult::TefBadLedger)?;
    let vault = vault_of(sb, &payer);
    let short = |v: &(Hash256, Value)| number_field(&v.1, "AssetsAvailable") < total.number();
    no(vault.as_ref().is_some_and(short), TxResult::InsufficientFunds)?;
    if total.asset == HeldAsset::Xrp {
        return no(vault.is_none() && holding::xrp_liquid(sb, &payer) < total.mantissa, TxResult::InsufficientFunds);
    }
    no(issuer(&total.asset) == payer, TxResult::NoPermission)?;
    let held = holding::account_holds(sb, &payer, &total.asset, true, false);
    no(held.negative || held.number() < total.number(), TxResult::InsufficientFunds)
}

pub(super) fn pay_out(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (id, s) = own(tx, sb)?;
    let each = amount(&tx.fields, "Amount").ok_or(TxResult::Malformed)?;
    let out = json_at(sb, &keylet::mpt_issuance_key(&id)).map(|i| dec_field(&i, "OutstandingAmount")).ok_or(TxResult::TecInternal)?;
    let (next, total, pool) = coupon(&s, &each, out).ok_or(TxResult::TecInternal)?;
    let payer = account(&s, "Account").ok_or(TxResult::TefBadLedger)?;
    if total.asset == HeldAsset::Xrp {
        let left = balance(sb, &payer).checked_sub(total.mantissa).ok_or(TxResult::InsufficientFunds)?;
        let mut r = root(sb, &payer).ok_or(TxResult::TecInternal)?;
        r["Balance"] = json!(left.to_string());
        put_json(sb, keylet::account_root_key(&payer), &r);
    } else {
        lock(sb, &payer, &total)?;
    }
    if let Some((k, mut vault)) = vault_of(sb, &payer) {
        vault_cash(&mut vault, &total.negated())?;
        put_json(sb, k, &vault);
    }
    // Locking may have settled a holding of the same bond: the schedule as it is now.
    let mut s = read(sb, &key(&id), KIND).ok_or(TxResult::TecInternal)?;
    set_sum(&mut s, "AccruedPerUnit", &next);
    set_sum(&mut s, "PoolAmount", &pool);
    count(&mut s, "CouponCount", 1);
    s["LastCouponTime"] = json!(now(sb));
    put_json(sb, key(&id), &s);
    Ok(())
}

pub(super) fn claim_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let id = bond(&tx.fields)?;
    let s = read(sb, &key(&id), KIND).ok_or(TxResult::NoEntry)?;
    no(!sb.exists(&keylet::mptoken_key(&keylet::mpt_issuance_key(&id), &tx.account)), TxResult::NoEntry)?;
    let asset = paid_in(&s)?;
    no(amount(&tx.fields, "Amount").is_some_and(|a| a.asset != asset), TxResult::NoPermission)?;
    if flags(&tx.fields) & FORFEIT != 0 || asset == HeldAsset::Xrp || issuer(&asset) == tx.account {
        return Ok(());
    }
    step(holding::require_auth(sb, &asset, &tx.account, AuthType::Legacy))?;
    let frozen = if matches!(asset, HeldAsset::Mpt(_)) { TxResult::Locked } else { TxResult::Frozen };
    no(holding::is_frozen(sb, &tx.account, &asset), frozen)
}

pub(super) fn claim(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let id = bond(&tx.fields)?;
    let (k, held_key) = (key(&id), keylet::mptoken_key(&keylet::mpt_issuance_key(&id), &tx.account));
    let (mut s, mut held) = read(sb, &k, KIND).zip(json_at(sb, &held_key)).ok_or(TxResult::TecInternal)?;
    settle_with(sb, &mut s, &mut held);
    let asset = paid_in(&s)?;
    let owed = sum(&held, "CouponAccrued", asset);
    no(owed.is_zero() || owed.negative, TxResult::NoPermission)?;
    if flags(&tx.fields) & FORFEIT != 0 {
        gone(&mut held, "CouponAccrued");
        count(&mut s, "ClaimantCount", -1);
        put_json(sb, held_key, &held);
        put_json(sb, k, &s);
        return Ok(());
    }
    let due = amount(&tx.fields, "Amount").filter(|a| a.number() < owed.number()).unwrap_or(owed);
    let pool = sum(&s, "PoolAmount", asset);
    no(pool.number() < due.number(), TxResult::TecInternal)?;
    let (rest, left) = (less(&owed, &due)?, less(&pool, &due)?);
    no(less(&owed, &rest)? != due || less(&pool, &left)? != due, TxResult::PrecisionLoss)?;
    let payer = account(&s, "Account").ok_or(TxResult::TefBadLedger)?;
    // The coupon may be paid in the bond itself, whose holding the payment changes too.
    put_json(sb, held_key, &held);
    put_json(sb, k, &s);
    let prior = balance(sb, &tx.account).saturating_add(tx.account_fee());
    place(sb, &tx.account, &asset, prior)?;
    let rate = u32_of(&s, "TransferRate").map_or(PARITY, u64::from);
    if asset == HeldAsset::Xrp {
        let mut r = root(sb, &tx.account).ok_or(TxResult::TecInternal)?;
        r["Balance"] = json!((balance(sb, &tx.account) + due.mantissa).to_string());
        put_json(sb, keylet::account_root_key(&tx.account), &r);
    } else {
        release(sb, &payer, &tx.account, &due, rate)?;
    }
    let (mut s, mut held) = read(sb, &k, KIND).zip(json_at(sb, &held_key)).ok_or(TxResult::TecInternal)?;
    if rest.is_zero() {
        gone(&mut held, "CouponAccrued");
        count(&mut s, "ClaimantCount", -1);
    } else {
        held["CouponAccrued"] = rest.to_json();
    }
    set_sum(&mut s, "PoolAmount", &left);
    put_json(sb, held_key, &held);
    put_json(sb, k, &s);
    Ok(())
}

/// `adjustVaultCash`: money in or out of a vault, by the way the vault counts (`LEVersion`; 2: by its parts).
pub(super) fn vault_cash(vault: &mut Value, by: &Amount) -> Step {
    let odd = |_| TxResult::TefException;
    let part = |v: &Value, f: &str| number_field(v, f);
    if u32_of(vault, "LEVersion") != Some(2) {
        for f in ["AssetsTotal", "AssetsAvailable"] {
            let now = part(vault, f).add(by.number(), ToNearest).map_err(odd)?;
            set_number_field(vault, f, now, Soe::Default);
        }
        return Ok(());
    }
    let whole = |n: Number, mode| Amount::from_number(by.asset, n, mode).map(|a| a.number()).map_err(|_| TxResult::TefException);
    let free = whole(part(vault, "AssetsAvailable").add(by.number(), ToNearest).map_err(odd)?, ToNearest)?;
    no(free < Number::ZERO, TxResult::TefBadLedger)?;
    let all = whole(free.add(part(vault, "AssetsDeployed"), Downward).map_err(odd)?, Downward)?;
    set_number_field(vault, "AssetsAvailable", free, Soe::Default);
    set_number_field(vault, "AssetsTotal", all, Soe::Default);
    Ok(())
}
