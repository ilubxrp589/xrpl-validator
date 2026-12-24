//! Something given as security for cash, bought back with interest (amendment `Repo`): `RepoCreate.cpp`, `RepoAccept.cpp`,
//! `RepoCancel.cpp`, `RepoClose.cpp`, `RepoDefault.cpp`, `RepoHelpers.cpp`.

use super::*;
use crate::tx::number::{Number, NumberError, Rounding::ToNearest, Rounding::Upward};

const KIND: &str = "Repo";
const ACTIVE: TxResult = TxResult::Own("tecREPO_ACTIVE");
const PENDING: TxResult = TxResult::Own("tecREPO_PENDING");

/// `accruedInterest`: the price, times the seconds, at a yearly rate in thousandths of a percent.
fn interest(price: &Amount, rate: u32, seconds: u32) -> Result<Number, NumberError> {
    let n = |v: i64| Number::new(v, 0, ToNearest);
    let all = price.number().mul(n(i64::from(seconds))?, ToNearest)?;
    all.mul(n(i64::from(rate))?, ToNearest)?.div(n(100_000)?, ToNearest)?.div(n(31_536_000)?, ToNearest)
}

/// `repurchaseAmount`.
fn owed(r: &Value, now: u32) -> Result<Amount, TxResult> {
    let n = |f| u32_of(r, f);
    let price = amount(r, "PurchasePrice").ok_or(TxResult::TefBadLedger)?;
    let (rate, ends) = n("InterestRate").zip(n("MaturityDate")).ok_or(TxResult::TefBadLedger)?;
    let seconds = now.min(ends).saturating_sub(n("StartDate").unwrap_or(now));
    if rate == 0 || seconds == 0 {
        return Ok(price);
    }
    let odd = |_| TxResult::TefException;
    let extra = Amount::from_number(price.asset, interest(&price, rate, seconds).map_err(odd)?, Upward).map_err(|_| TxResult::TefException)?;
    match price.asset {
        HeldAsset::Iou { .. } => price.iou_add(extra, Upward).map_err(|_| TxResult::TefException),
        _ => Ok(Amount { mantissa: price.mantissa.checked_add(extra.mantissa).ok_or(TxResult::TefException)?, ..price }),
    }
}

/// `repurchaseFits`.
fn fits(price: &Amount, rate: u32, seconds: u32) -> bool {
    let most = match price.asset {
        HeldAsset::Xrp => 100_000_000_000_000_000,
        HeldAsset::Mpt(_) => i64::MAX,
        HeldAsset::Iou { .. } => return true,
    };
    let total = || interest(price, rate, seconds).and_then(|i| price.number().add(i, Upward));
    rate == 0 || seconds == 0 || total().and_then(|t| Ok(t <= Number::new(most, 0, ToNearest)?)).unwrap_or(false)
}

fn named(tx: &TxFields, sb: &Sandbox) -> Result<(Hash256, Value), TxResult> {
    let id = hash(&tx.fields, "RepoID").ok_or(TxResult::NoEntry)?;
    Ok((id, read(sb, &id, KIND).ok_or(TxResult::NoEntry)?))
}

fn parties(r: &Value) -> Result<([u8; 20], [u8; 20]), TxResult> {
    account(r, "Account").zip(account(r, "Counterparty")).ok_or(TxResult::TefBadLedger)
}

fn defaults_at(r: &Value) -> u64 {
    u64::from(u32_of(r, "MaturityDate").unwrap_or(0)) + u64::from(u32_of(r, "GracePeriod").unwrap_or(0))
}

fn collateral(r: &Value) -> Result<Amount, TxResult> {
    amount(r, "CollateralAmount").ok_or(TxResult::TefBadLedger)
}

/// `checkPayment`: why `from` cannot pay `to`, its fee beside it.
fn can_settle(sb: &Sandbox, from: &[u8; 20], to: &[u8; 20], a: &Amount, fee: u64, auth: AuthType) -> Step {
    step(holding::check_frozen(sb, from, &a.asset))?;
    step(holding::check_deep_frozen(sb, to, &a.asset))?;
    step(holding::require_auth(sb, &a.asset, from, AuthType::Legacy))?;
    step(holding::require_auth(sb, &a.asset, to, auth))?;
    step(holding::can_transfer(sb, &a.asset, from, to))?;
    let by = issuer(&a.asset);
    if a.asset == HeldAsset::Xrp {
        return no(holding::xrp_liquid(sb, from) < a.mantissa.saturating_add(fee), TxResult::InsufficientFunds);
    }
    if by == *from && matches!(a.asset, HeldAsset::Iou { .. }) {
        return Ok(());
    }
    let held = holding::account_holds(sb, from, &a.asset, true, true);
    let cost = if by == *from || by == *to {
        *a
    } else {
        holding::add_transfer_fee(a, holding::asset_transfer_rate(sb, &a.asset)).map_err(|_| TxResult::TefException)?
    };
    no(held.negative || held.number() < cost.number(), TxResult::InsufficientFunds)
}

pub(super) fn create_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let f = &tx.fields;
    let to = account(f, "Counterparty").ok_or(TxResult::Malformed)?;
    no(root(sb, &to).is_none(), TxResult::NoDst)?;
    let price = amount(f, "PurchasePrice").ok_or(TxResult::Malformed)?;
    let (rate, ends) = u32_of(f, "InterestRate").zip(u32_of(f, "MaturityDate")).ok_or(TxResult::Malformed)?;
    no(!fits(&price, rate, ends.saturating_sub(now(sb))), TxResult::PrecisionLoss)?;
    let pledged = collateral(f)?;
    if pledged.asset != HeldAsset::Xrp {
        let by = issuer(&pledged.asset);
        no(by == tx.account || by == to, TxResult::NoPermission)?;
        no(root(sb, &by).is_none(), TxResult::NoIssuer)?;
    }
    can_lock(sb, &tx.account, &to, &pledged, false)
}

pub(super) fn create(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let (pledged, to) = (collateral(f)?, account(f, "Counterparty").ok_or(TxResult::Malformed)?);
    let prior = balance(sb, &tx.account).saturating_add(tx.account_fee());
    let needed = reserve(sb, &tx.account, 1);
    no(prior < needed, TxResult::InsufficientReserve)?;
    let xrp = pledged.asset == HeldAsset::Xrp;
    no(xrp && prior.saturating_sub(pledged.mantissa) < needed, TxResult::Unfunded)?;
    let key = index(b'M', &[&tx.account, &sequence(tx).to_be_bytes()]);
    let mut r = json!({"LedgerEntryType": KIND, "Flags": 0, "Account": hex::encode(tx.account), "Counterparty": hex::encode(to)});
    for name in ["CollateralAmount", "PurchasePrice", "InterestRate", "Expiration", "MaturityDate", "GracePeriod", "Data"] {
        if let Some(v) = f.get(name) {
            r[name] = v.clone();
        }
    }
    let rate = holding::asset_transfer_rate(sb, &pledged.asset);
    if !xrp && rate != PARITY {
        r["TransferRate"] = json!(rate);
    }
    r["OwnerNode"] = listed(sb, &tx.account, &key);
    r["DestinationNode"] = listed(sb, &to, &key);
    if let HeldAsset::Iou { issuer, .. } = &pledged.asset {
        r["IssuerNode"] = listed(sb, issuer, &key);
    }
    put_json(sb, key, &r);
    if xrp {
        let mut me = root(sb, &tx.account).ok_or(TxResult::TefInternal)?;
        me["Balance"] = json!((balance(sb, &tx.account).saturating_sub(pledged.mantissa)).to_string());
        put_json(sb, keylet::account_root_key(&tx.account), &me);
    } else {
        lock(sb, &tx.account, &pledged)?;
    }
    owner_count_add(sb, &tx.account, 1);
    Ok(())
}

pub(super) fn accept_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (_, r) = named(tx, sb)?;
    no(has(&r, "StartDate"), ACTIVE)?;
    let (seller, buyer) = parties(&r)?;
    no(buyer != tx.account, TxResult::NoPermission)?;
    no(u32_of(&r, "Expiration").is_some_and(|at| now(sb) >= at), TxResult::Expired)?;
    let price = amount(&r, "PurchasePrice").ok_or(TxResult::TefBadLedger)?;
    can_settle(sb, &tx.account, &seller, &price, tx.fee, AuthType::StrongAuth)
}

pub(super) fn accept(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (id, mut r) = named(tx, sb)?;
    let (seller, _) = parties(&r)?;
    let price = amount(&r, "PurchasePrice").ok_or(TxResult::TefBadLedger)?;
    step(holding::account_send(sb, &tx.account, &seller, &price, false))?;
    r["StartDate"] = json!(now(sb));
    put_json(sb, id, &r);
    Ok(())
}

/// `unlockTo`.
fn give(sb: &mut Sandbox, from: &[u8; 20], to: &[u8; 20], a: &Amount, rate: u64) -> Step {
    ensure_holding(sb, to, &a.asset);
    release(sb, from, to, a, rate)
}

/// `releaseCollateral`: to who gave it, or, less the issuer's fee, to the other.
fn give_collateral(sb: &mut Sandbox, r: &Value, to: &[u8; 20]) -> Step {
    let (seller, _) = parties(r)?;
    let rate = u32_of(r, "TransferRate").filter(|_| *to != seller).map_or(PARITY, u64::from);
    give(sb, &seller, to, &collateral(r)?, rate)
}

fn out_of(sb: &mut Sandbox, owner: &[u8; 20], id: &Hash256, node: Option<u64>) {
    crate::ledger::directory::owner_dir_remove(sb, owner, id, node, false);
}

/// `deleteRepo`.
fn delete(sb: &mut Sandbox, id: Hash256, r: &Value) -> Step {
    let (seller, buyer) = parties(r)?;
    out_of(sb, &seller, &id, page(r, "OwnerNode"));
    out_of(sb, &buyer, &id, page(r, "DestinationNode"));
    if let Some(node) = page(r, "IssuerNode") {
        let what = if has(r, "Amount") { amount(r, "Amount") } else { amount(r, "CollateralAmount") };
        out_of(sb, &issuer(&what.ok_or(TxResult::TefBadLedger)?.asset), &id, Some(node));
    }
    owner_count_add(sb, &seller, -1);
    sb.delete(id);
    Ok(())
}

pub(super) fn cancel_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (_, r) = named(tx, sb)?;
    no(has(&r, "StartDate"), ACTIVE)?;
    let (seller, _) = parties(&r)?;
    no(seller != tx.account && u32_of(&r, "Expiration").is_some_and(|at| now(sb) < at), TxResult::NoPermission)?;
    can_release(sb, &seller, &collateral(&r)?, true)
}

pub(super) fn cancel(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (id, r) = named(tx, sb)?;
    give_collateral(sb, &r, &parties(&r)?.0)?;
    delete(sb, id, &r)
}

pub(super) fn close_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (_, r) = named(tx, sb)?;
    let (seller, buyer) = parties(&r)?;
    if let Some(waiting) = amount(&r, "Amount") {
        no(buyer != tx.account, TxResult::NoPermission)?;
        return can_release(sb, &tx.account, &waiting, true);
    }
    no(!has(&r, "StartDate"), PENDING)?;
    no(seller != tx.account, TxResult::NoPermission)?;
    no(u64::from(now(sb)) > defaults_at(&r), TxResult::Expired)?;
    can_release(sb, &seller, &collateral(&r)?, true)?;
    let owed = owed(&r, now(sb))?;
    let to = if can_receive(sb, &buyer, &owed.asset) { buyer } else { issuer(&owed.asset) };
    can_settle(sb, &tx.account, &to, &owed, tx.fee, AuthType::WeakAuth)
}

fn can_receive(sb: &Sandbox, id: &[u8; 20], asset: &HeldAsset) -> bool {
    holding::require_auth(sb, asset, id, AuthType::WeakAuth).is_success()
}

pub(super) fn close(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (id, mut r) = named(tx, sb)?;
    let (seller, buyer) = parties(&r)?;
    // `collect`: the cash that waited for who could not take it.
    if let Some(waiting) = amount(&r, "Amount") {
        if issuer(&waiting.asset) == seller {
            ensure_holding(sb, &buyer, &waiting.asset);
            step(holding::account_send(sb, &seller, &buyer, &waiting, false))?;
        } else {
            give(sb, &seller, &buyer, &waiting, PARITY)?;
        }
        return delete(sb, id, &r);
    }
    let owed = owed(&r, now(sb))?;
    if can_receive(sb, &buyer, &owed.asset) {
        ensure_holding(sb, &buyer, &owed.asset);
        step(holding::account_send(sb, &tx.account, &buyer, &owed, false))?;
        give_collateral(sb, &r, &tx.account)?;
        return delete(sb, id, &r);
    }
    // `closeForBuyer`: the cash waits, set apart.
    let by = issuer(&owed.asset);
    if by != seller {
        lock(sb, &seller, &owed)?;
    }
    give_collateral(sb, &r, &seller)?;
    if let Some(node) = page(&r, "IssuerNode") {
        out_of(sb, &issuer(&collateral(&r)?.asset), &id, Some(node));
        r.as_object_mut().map(|o| o.remove("IssuerNode"));
    }
    if matches!(owed.asset, HeldAsset::Iou { .. }) && by != seller {
        r["IssuerNode"] = listed(sb, &by, &id);
    }
    r["Amount"] = owed.to_json();
    put_json(sb, id, &r);
    Ok(())
}

pub(super) fn default_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (_, r) = named(tx, sb)?;
    no(!has(&r, "StartDate"), PENDING)?;
    no(has(&r, "Amount"), TxResult::NoPermission)?;
    no(u64::from(now(sb)) <= defaults_at(&r), TxResult::TooSoon)?;
    can_release(sb, &parties(&r)?.1, &collateral(&r)?, true)
}

pub(super) fn default(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (id, r) = named(tx, sb)?;
    give_collateral(sb, &r, &parties(&r)?.1)?;
    delete(sb, id, &r)
}
