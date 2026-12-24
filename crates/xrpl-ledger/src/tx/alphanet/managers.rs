//! Somebody who trades with a vault's money, within a mandate and with money of their own at stake (amendment `ManagedVault`):
//! `VaultManagerSet.cpp`, `VaultManagerCover.cpp`, `VaultManagerClaim.cpp`, `VaultManagerDelete.cpp`, `VaultMark.cpp`, `VaultTrade.cpp`,
//! `VaultManagerHelpers.cpp`.

use super::vaults::{asset, keep, named, part, pool, put, put_u, sum, worth};
use super::*;
use crate::flow::payment_flow::{amount_from_json, flow};
use crate::flow::payment_sandbox::PaymentSandbox;
use crate::flow::steps::OfferCrossing;
use crate::ledger::directory::dir_items;
use crate::tx::misc::{create_pseudo_account, PseudoOwner};
use crate::tx::st_number::{number_field, number_from_json, round_to_asset, scale};

const MANAGER: &str = "VaultManager";
const POSITION: &str = "VaultPosition";
const HALTED: TxResult = TxResult::Own("tecDEALING_HALTED");
const CONFLICT: TxResult = TxResult::Own("tecROLE_CONFLICT");
const YEAR: i64 = 365 * 24 * 60 * 60;

type Id = [u8; 20];

fn on(sb: &Sandbox) -> bool {
    enabled(sb, "ManagedVault")
}

pub(crate) fn manager_key(vault: &Hash256) -> Hash256 {
    index(b'9', &[&vault.0])
}

pub(super) fn position_key(vault: &Hash256, a: &HeldAsset) -> Hash256 {
    match a {
        HeldAsset::Xrp => index(b'!', &[&vault.0, &[0; 40]]),
        HeldAsset::Iou { currency, issuer } => index(b'!', &[&vault.0, issuer, currency]),
        HeldAsset::Mpt(id) => index(b'!', &[&vault.0, id]),
    }
}

fn manager(sb: &Sandbox, vault: &Hash256) -> Option<Value> {
    read(sb, &manager_key(vault), MANAGER).filter(|_| on(sb))
}

fn asset_in(v: &Value, f: &str) -> Said<HeldAsset> {
    crate::tx::mpt::parse_asset(&v[f]).ok_or(TxResult::Malformed)
}

/// The entries of a mandate: which asset, and its terms.
pub(super) fn mandate(e: &Value) -> Vec<(HeldAsset, Value)> {
    let all = e["Mandate"].as_array().into_iter().flatten().map(|m| &m["MandateEntry"]);
    all.filter_map(|m| Some((asset_in(m, "Asset").ok()?, m.clone()))).collect()
}

// ---- what waits, and who is who -------------------------------------------------------------------------------------

fn due(sb: &Sandbox, m: &Value) -> bool {
    has(m, "PendingUpdate") && now(sb) >= u32_of(m, "PendingUntil").unwrap_or(0)
}

pub(super) const ROLES: [&str; 3] = ["Manager", "Valuer", "Guardian"];

/// `effectiveVaultRoles`: manager, valuer, guardian.
fn roles(sb: &Sandbox, m: &Value) -> [Option<Id>; 3] {
    let waits = &m["PendingUpdate"];
    ROLES.map(|r| account(waits, r).filter(|_| due(sb, m)).or(account(m, r)))
}

/// `isVaultRoleHolder`.
pub(super) fn has_role(sb: &Sandbox, vault: &Hash256, who: &Id) -> bool {
    manager(sb, vault).is_some_and(|m| roles(sb, &m).contains(&Some(*who)))
}

pub(super) const TERMS: [&str; 9] = [
    "DeployedMaximum", "CoverRateMinimum", "CoverRateLiquidation", "ManagementFeeRate", "PerformanceFeeRate", "MarkMoveLimit", "MarkHaltPeriod",
    "MarkStaleAfter", "Timelock",
];
const REQUIRED: [&str; 5] = ["DeployedMaximum", "MarkMoveLimit", "MarkHaltPeriod", "MarkStaleAfter", "Timelock"];

fn set_term(m: &mut Value, f: &str, v: &Value) {
    if v.as_u64() == Some(0) && !REQUIRED.contains(&f) {
        put_u(m, f, 0);
    } else {
        m[f] = v.clone();
    }
}

fn nothing_waits(m: &mut Value) {
    if let Some(all) = m.as_object_mut() {
        all.remove("PendingUpdate");
        all.remove("PendingUntil");
    }
}

/// `applyDuePendingUpdate`.
fn apply_due(sb: &Sandbox, m: &mut Value) {
    if !due(sb, m) {
        return;
    }
    let waits = m["PendingUpdate"].clone();
    for f in ROLES.iter().chain(&TERMS).chain(&["Mandate"]).filter(|f| has(&waits, f)) {
        set_term(m, f, &waits[*f]);
    }
    nothing_waits(m);
}

/// `checkVaultRoles`.
fn may_be(sb: &Sandbox, v: &Value, r: &[Option<Id>; 3]) -> Step {
    let owner = account(v, "Owner");
    no(r[0] == r[1] || r[0] == r[2] || r[1] == r[2] || r[1] == owner || r[2] == owner, CONFLICT)?;
    let lends = || dir_items(sb, &keylet::owner_dir_key(&pool(v).unwrap_or_default())).iter().any(|k| read(sb, k, "LoanBroker").is_some());
    no(r[0] == owner && lends(), CONFLICT)
}

// ---- what it holds --------------------------------------------------------------------------------------------------

pub(super) fn held(sb: &Sandbox, v: &Value, a: &HeldAsset) -> Said<Number> {
    Ok(holding::account_holds(sb, &pool(v)?, a, false, false).number())
}

/// `positionValue`: at its mark.
pub(super) fn value(sb: &Sandbox, v: &Value, a: &HeldAsset, p: &Value) -> Said<Number> {
    Ok(sum(asset(v)?, DOWN.mul(held(sb, v, a)?, number_field(p, "MarkPrice"))?, DOWN)?.number())
}

/// `vaultPositionsValue`.
pub(super) fn positions(sb: &Sandbox, vault: &Hash256, v: &Value) -> Said<Number> {
    let Some(m) = manager(sb, vault) else { return Ok(ZERO) };
    let mut all = ZERO;
    for (a, _) in mandate(&m) {
        if let Some(p) = read(sb, &position_key(vault, &a), POSITION) {
            all = NEAR.add(all, value(sb, v, &a, &p)?)?;
        }
    }
    Ok(all)
}

/// `checkVaultMarks`: no dealing after a jump of a mark, nor on an old one.
pub(super) fn marks(sb: &Sandbox, vault: &Hash256, v: &Value) -> Step {
    let Some(m) = manager(sb, vault) else { return Ok(()) };
    no(now(sb) < u32_of(v, "MarkHaltUntil").unwrap_or(0), HALTED)?;
    let old = |p: Value| now(sb).saturating_sub(u32_of(&p, "LastMarkTime").unwrap_or(0)) > u32_of(&m, "MarkStaleAfter").unwrap_or(0);
    no(mandate(&m).iter().any(|(a, _)| read(sb, &position_key(vault, a), POSITION).is_some_and(old)), TxResult::Own("tecSTALE_MARK"))
}

/// `minimumManagerCover`.
pub(super) fn least_cover(n: Number, m: &Value) -> Said<Number> {
    part(n, u32_of(m, "CoverRateMinimum").unwrap_or(0), UP)
}

// ---- the manager's entry --------------------------------------------------------------------------------------------

const VETO: u32 = 0x0001_0000;
const CANCEL: u32 = 0x0002_0000;
const HALT: u32 = 0x0004_0000;
const OWN: u32 = VETO | CANCEL | HALT;

fn may_hold(sb: &Sandbox, f: &Value, of_vault: &HeldAsset) -> Step {
    for (a, _) in mandate(f) {
        no(a == *of_vault, TxResult::WrongAsset)?;
        match &a {
            HeldAsset::Xrp => {}
            HeldAsset::Iou { issuer, .. } => no(root(sb, issuer).is_none(), TxResult::NoIssuer)?,
            HeldAsset::Mpt(id) => no(!sb.exists(&keylet::mpt_issuance_key(id)), TxResult::ObjectNotFound)?,
        }
    }
    Ok(())
}

pub(super) fn set_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let f = &tx.fields;
    let (k, v) = named(tx, sb)?;
    let m = manager(sb, &k);
    let asked = flags(f) & OWN;
    if asked != 0 {
        let m = m.ok_or(TxResult::NoEntry)?;
        let who = if asked & CANCEL != 0 { account(&v, "Owner") } else { roles(sb, &m)[2] };
        no(who != Some(tx.account), TxResult::NoPermission)?;
        let waits = has(&m, "PendingUpdate") && now(sb) < u32_of(&m, "PendingUntil").unwrap_or(0);
        return no(asked & (VETO | CANCEL) != 0 && !waits, TxResult::NoEntry);
    }
    no(account(&v, "Owner") != Some(tx.account), TxResult::NoPermission)?;
    no(!super::vaults::may_have_manager(&v), TxResult::NoPermission)?;
    let own = asset(&v)?;
    let Some(m) = m else {
        let needs = ROLES.iter().chain(&REQUIRED).chain(&["Mandate"]);
        no(needs.into_iter().any(|n| !has(f, n)), TxResult::Malformed)?;
        may_hold(sb, f, &own)?;
        may_be(sb, &v, &ROLES.map(|r| account(f, r)))?;
        return step(holding::can_add_holding(sb, &own));
    };
    if has(f, "Mandate") {
        may_hold(sb, f, &own)?;
        let new = mandate(f);
        let dropped = |a: &HeldAsset| !new.iter().any(|(n, _)| n == a) && sb.exists(&position_key(&k, a));
        no(mandate(&m).iter().any(|(a, _)| dropped(a)), TxResult::HasObligations)?;
    }
    if ROLES.iter().any(|r| has(f, r)) {
        let was = roles(sb, &m);
        may_be(sb, &v, &[0, 1, 2].map(|i| account(f, ROLES[i]).or(was[i])))?;
    }
    Ok(())
}

/// `isLooseningField`: what gives the manager more room waits for the timelock.
pub(super) fn looser(f: &str, was: &Value, new: &Value) -> bool {
    if f == "DeployedMaximum" {
        return new.get(f).and_then(number_from_json) > Some(number_field(was, f));
    }
    let n = |e: &Value| u32_of(e, f).unwrap_or(0);
    match f {
        "ManagementFeeRate" | "MarkStaleAfter" | "MarkMoveLimit" | "PerformanceFeeRate" => n(new) > n(was),
        _ => n(new) < n(was),
    }
}

/// `isLooseningMandate`.
pub(super) fn wider(was: &[(HeldAsset, Value)], new: &[(HeldAsset, Value)]) -> bool {
    new.iter().any(|(a, n)| {
        let Some((_, o)) = was.iter().find(|(b, _)| a == b) else { return true };
        let (old, max) = (number_field(o, "PositionMaximum"), number_field(n, "PositionMaximum"));
        let domain = hash(o, "DomainID");
        (!old.is_zero() && (max.is_zero() || max > old)) || (domain.is_some() && hash(n, "DomainID") != domain)
    })
}

pub(super) fn set(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let me = tx.account;
    let (k, mut v) = named(tx, sb)?;
    let own = asset(&v)?;
    let mk = manager_key(&k);
    if let Some(mut m) = read(sb, &mk, MANAGER) {
        apply_due(sb, &mut m);
        let asked = flags(f) & OWN;
        if asked & HALT != 0 {
            let until = now(sb) + u32_of(&m, "MarkHaltPeriod").unwrap_or(0);
            if until > u32_of(&v, "MarkHaltUntil").unwrap_or(0) {
                put_u(&mut v, "MarkHaltUntil", until);
                put_json(sb, k, &v);
            }
            put_json(sb, mk, &m);
            return Ok(());
        }
        if asked != 0 {
            nothing_waits(&mut m);
            put_json(sb, mk, &m);
            return Ok(());
        }
        let mut waits = json!({});
        for r in ROLES.iter().filter(|r| has(f, r)) {
            if account(f, r) != account(&m, r) {
                waits[*r] = f[*r].clone();
            }
        }
        for t in TERMS.iter().filter(|t| has(f, t)) {
            if looser(t, &m, f) {
                waits[*t] = f[*t].clone();
            } else {
                set_term(&mut m, t, &f[*t]);
            }
        }
        if has(f, "Mandate") {
            if wider(&mandate(&m), &mandate(f)) {
                waits["Mandate"] = f["Mandate"].clone();
            } else {
                m["Mandate"] = f["Mandate"].clone();
                let left = m.get_mut("PendingUpdate").and_then(Value::as_object_mut).map(|w| {
                    w.remove("Mandate");
                    w.is_empty()
                });
                if left == Some(true) {
                    nothing_waits(&mut m);
                }
            }
        }
        if waits.as_object().is_some_and(|w| !w.is_empty()) {
            m["PendingUpdate"] = waits;
            let until = now(sb) + u32_of(&m, "Timelock").unwrap_or(0);
            put_u(&mut m, "PendingUntil", until);
        }
        return keep(sb, mk, &mut m, own);
    }
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    let node = listed(sb, &me, &mk);
    owner_count_add(sb, &me, 2);
    no(prior < reserve(sb, &me, 0), TxResult::InsufficientReserve)?;
    let account = create_pseudo_account(sb, &mk, PseudoOwner::Own("VaultManagerID"))?;
    step(holding::add_empty_holding(sb, &account, prior, &own))?;
    let mut m = json!({"LedgerEntryType": MANAGER, "Flags": 0, "VaultID": hex::encode_upper(k.0), "Account": hex::encode(account), "OwnerNode": node,
                       "Mandate": f["Mandate"]});
    for r in ROLES {
        m[r] = f[r].clone();
    }
    for t in TERMS.iter().filter(|t| has(f, t)) {
        set_term(&mut m, t, &f[*t]);
    }
    put_u(&mut m, "LastFeeTime", now(sb));
    let shares = shares_out(sb, &v);
    if shares > 0 {
        put(&mut m, "HighWaterMark", NEAR.div(worth(sb, &k, &v)?, int(shares))?);
    }
    keep(sb, mk, &mut m, own)
}

fn shares_out(sb: &Sandbox, v: &Value) -> i64 {
    let id = v["ShareMPTID"].as_str().and_then(|s| hex::decode(s).ok()).and_then(|b| <[u8; 24]>::try_from(b).ok());
    let e = id.and_then(|id| json_at(sb, &keylet::mpt_issuance_key(&id)));
    e.map_or(0, |e| dec_field(&e, "OutstandingAmount") as i64)
}

fn both(tx: &TxFields, sb: &Sandbox) -> Said<(Hash256, Value, Value)> {
    let k = hash(&tx.fields, "VaultID").ok_or(TxResult::NoEntry)?;
    let (v, m) = read(sb, &k, "Vault").zip(manager(sb, &k)).ok_or(TxResult::NoEntry)?;
    Ok((k, v, m))
}

pub(super) fn delete_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (_, v, m) = both(tx, sb)?;
    no(account(&v, "Owner") != Some(tx.account), TxResult::NoPermission)?;
    let busy = u32_of(&v, "ManagedPositionCount").unwrap_or(0) != 0 || !number_field(&m, "CoverAvailable").is_zero();
    no(busy, TxResult::HasObligations)
}

pub(super) fn delete(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (k, v, m) = both(tx, sb)?;
    let mk = manager_key(&k);
    let theirs = account(&m, "Account").ok_or(TxResult::TefBadLedger)?;
    crate::ledger::directory::owner_dir_remove(sb, &tx.account, &mk, page(&m, "OwnerNode"), false);
    step(holding::remove_empty_holding(sb, &theirs, &asset(&v)?))?;
    sb.delete(keylet::account_root_key(&theirs));
    holding::decrease_owner_count_for_object(sb, &tx.account, &m, 2);
    sb.delete(mk);
    Ok(())
}

// ---- the manager's own money at stake -------------------------------------------------------------------------------

const DEPOSIT: u32 = 0x0001_0000;
const WITHDRAW: u32 = 0x0002_0000;
const CLAW: u32 = 0x0004_0000;

/// `freeCover`.
fn free(sb: &Sandbox, k: &Hash256, v: &Value, m: &Value) -> Said<Number> {
    let needs = if u32_of(v, "ManagedPositionCount").unwrap_or(0) == 0 { ZERO } else { least_cover(positions(sb, k, v)?, m)? };
    NEAR.sub(number_field(m, "CoverAvailable"), needs)
}

/// `clawAmount`: of nothing, all there is.
fn clawed(free: Number, a: &Amount) -> Said<Amount> {
    if free <= ZERO {
        return Ok(Amount::zero(a.asset));
    }
    if a.is_zero() || a.number() > free { sum(a.asset, free, DOWN) } else { Ok(*a) }
}

pub(super) fn cover_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    const CLAWS: u32 = 0x8000_0000;
    const NO_FREEZE: u32 = 0x0020_0000;
    let me = tx.account;
    let k = hash(&tx.fields, "VaultID").ok_or(TxResult::NoEntry)?;
    let m = manager(sb, &k).ok_or(TxResult::NoEntry)?;
    let v = read(sb, &k, "Vault").ok_or(TxResult::TecInternal)?;
    let own = asset(&v)?;
    let theirs = account(&m, "Account").ok_or(TxResult::TefBadLedger)?;
    let a = amount(&tx.fields, "Amount").ok_or(TxResult::Malformed)?;
    if flags(&tx.fields) & CLAW != 0 {
        no(own == HeldAsset::Xrp || issuer(&own) != me, TxResult::NoPermission)?;
        no(a.asset != own, TxResult::WrongAsset)?;
        no(clawed(free(sb, &k, &v, &m)?, &a)?.is_zero(), TxResult::InsufficientFunds)?;
        let may = match &own {
            HeldAsset::Mpt(id) => {
                json_at(sb, &keylet::mpt_issuance_key(id)).is_some_and(|i| flags(&i) & crate::tx::mpt::LSF_MPT_CAN_CLAWBACK as u32 != 0)
            }
            _ => root(sb, &me).is_some_and(|r| flags(&r) & CLAWS != 0 && flags(&r) & NO_FREEZE == 0),
        };
        return no(!may, TxResult::NoPermission);
    }
    no(roles(sb, &m)[0] != Some(me), TxResult::NoPermission)?;
    no(a.asset != own, TxResult::WrongAsset)?;
    let short = |held: Amount| no(held.negative || held.number() < a.number(), TxResult::InsufficientFunds);
    if flags(&tx.fields) & DEPOSIT != 0 {
        step(holding::can_transfer(sb, &own, &me, &theirs))?;
        step(holding::check_deposit_freeze(sb, &me, &theirs, &own))?;
        step(holding::require_auth(sb, &own, &me, AuthType::StrongAuth))?;
        return short(holding::account_holds_full(sb, &me, &own, true, true).map_err(|_| TxResult::TefException)?);
    }
    no(a.number() > free(sb, &k, &v, &m)?, TxResult::InsufficientFunds)?;
    step(holding::can_transfer_waive(sb, &own, &theirs, &me, true))?;
    step(holding::require_auth(sb, &own, &me, AuthType::WeakAuth))?;
    if !holding::holding_exists(sb, &me, &own) {
        step(holding::can_add_holding(sb, &own))?;
    }
    step(holding::check_withdraw_freeze(sb, &theirs, &me, &me, &own))?;
    short(holding::account_holds(sb, &theirs, &own, true, true))
}

pub(super) fn cover(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let me = tx.account;
    let (k, v, mut m) = both(tx, sb)?;
    let own = asset(&v)?;
    let theirs = account(&m, "Account").ok_or(TxResult::TefBadLedger)?;
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    let mut a = amount(&tx.fields, "Amount").ok_or(TxResult::Malformed)?;
    let has = number_field(&m, "CoverAvailable");
    if flags(&tx.fields) & DEPOSIT != 0 {
        step(holding::account_send(sb, &me, &theirs, &a, true))?;
        put(&mut m, "CoverAvailable", NEAR.add(has, a.number())?);
        return keep(sb, manager_key(&k), &mut m, own);
    }
    let back = flags(&tx.fields) & WITHDRAW != 0;
    if !back {
        a = clawed(free(sb, &k, &v, &m)?, &a)?;
    }
    put(&mut m, "CoverAvailable", NEAR.sub(has, a.number())?);
    keep(sb, manager_key(&k), &mut m, own)?;
    if back {
        return step(holding::do_withdraw(sb, tx, &me, &me, &theirs, prior, &a));
    }
    step(holding::account_send(sb, &theirs, &me, &a, true))
}

// ---- fees and marks -------------------------------------------------------------------------------------------------

pub(super) fn claim_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let me = tx.account;
    let (k, v, m) = both(tx, sb)?;
    no(roles(sb, &m)[0] != Some(me), TxResult::NoPermission)?;
    marks(sb, &k, &v)?;
    let own = asset(&v)?;
    step(holding::require_auth(sb, &own, &me, AuthType::WeakAuth))?;
    if !holding::holding_exists(sb, &me, &own) {
        step(holding::can_add_holding(sb, &own))?;
    }
    step(holding::check_withdraw_freeze(sb, &pool(&v)?, &me, &me, &own))
}

pub(super) fn claim(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let me = tx.account;
    let (k, mut v, mut m) = both(tx, sb)?;
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    let own = asset(&v)?;
    apply_due(sb, &mut m);
    // `computeFees`.
    let shares = shares_out(sb, &v);
    let net = worth(sb, &k, &v)?;
    let since = u32_of(&m, "LastFeeTime").unwrap_or(0);
    let mut yearly = ZERO;
    if since != 0 && now(sb) > since {
        let year = part(net, u32_of(&m, "ManagementFeeRate").unwrap_or(0), DOWN)?;
        yearly = DOWN.div(DOWN.mul(year, int(i64::from(now(sb) - since)))?, int(YEAR))?;
    }
    let (mark, mut gain) = (number_field(&m, "HighWaterMark"), ZERO);
    if shares > 0 && mark > ZERO {
        let price = DOWN.div(net, int(shares))?;
        if price > mark {
            gain = part(DOWN.mul(DOWN.sub(price, mark)?, int(shares))?, u32_of(&m, "PerformanceFeeRate").unwrap_or(0), DOWN)?;
        }
    }
    let odd = |_| TxResult::TefException;
    let digits = scale(number_field(&v, "AssetsTotal"), own, Rounding::Downward).map_err(odd)?;
    let fee = sum(own, round_to_asset(own, DOWN.add(yearly, gain)?, digits, Rounding::Downward).map_err(odd)?, DOWN)?;
    no(fee.number() > number_field(&v, "AssetsAvailable"), TxResult::InsufficientFunds)?;
    put_u(&mut m, "LastFeeTime", now(sb));
    if shares > 0 && (gain > ZERO || mark.is_zero()) {
        put(&mut m, "HighWaterMark", NEAR.div(NEAR.sub(net, fee.number())?, int(shares))?);
    }
    keep(sb, manager_key(&k), &mut m, own)?;
    if fee.is_zero() {
        return Ok(());
    }
    for f in ["AssetsTotal", "AssetsAvailable"] {
        let n = NEAR.sub(number_field(&v, f), fee.number())?;
        put(&mut v, f, n);
    }
    keep(sb, k, &mut v, own)?;
    step(holding::do_withdraw(sb, tx, &me, &me, &pool(&v)?, prior, &fee))
}

pub(super) fn mark_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (k, _, m) = both(tx, sb)?;
    no(roles(sb, &m)[1] != Some(tx.account), TxResult::NoPermission)?;
    no(!sb.exists(&position_key(&k, &asset_in(&tx.fields, "Asset")?)), TxResult::NoEntry)
}

pub(super) fn mark(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (k, mut v, mut m) = both(tx, sb)?;
    let pk = position_key(&k, &asset_in(&tx.fields, "Asset")?);
    let mut p = read(sb, &pk, POSITION).ok_or(TxResult::TecInternal)?;
    let was = m.clone();
    apply_due(sb, &mut m);
    if m != was {
        put_json(sb, manager_key(&k), &m);
    }
    let (old, new) = (number_field(&p, "MarkPrice"), number_field(&tx.fields, "MarkPrice"));
    let by = if new > old { NEAR.sub(new, old)? } else { NEAR.sub(old, new)? };
    if NEAR.div(NEAR.mul(by, int(UNITY))?, old)? > int(i64::from(u32_of(&m, "MarkMoveLimit").unwrap_or(0))) {
        let until = now(sb) + u32_of(&m, "MarkHaltPeriod").unwrap_or(0);
        if until > u32_of(&v, "MarkHaltUntil").unwrap_or(0) {
            put_u(&mut v, "MarkHaltUntil", until);
            put_json(sb, k, &v);
        }
    }
    p["MarkPrice"] = tx.fields["MarkPrice"].clone();
    p["LastMarkTime"] = json!(now(sb));
    put_json(sb, pk, &p);
    Ok(())
}

// ---- trading --------------------------------------------------------------------------------------------------------

pub(super) fn trade_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let f = &tx.fields;
    let (k, v, m) = both(tx, sb)?;
    no(roles(sb, &m)[0] != Some(tx.account), TxResult::NoPermission)?;
    let (gets, gives) = amount(f, "Amount").zip(amount(f, "SendMax")).ok_or(TxResult::Malformed)?;
    let own = asset(&v)?;
    let opens = gives.asset == own;
    no(!opens && gets.asset != own, TxResult::WrongAsset)?;
    let traded = if opens { gets.asset } else { gives.asset };
    let waits = &m["PendingUpdate"];
    let in_force = if due(sb, &m) && has(waits, "Mandate") { mandate(waits) } else { mandate(&m) };
    let terms = in_force.iter().find(|(a, _)| *a == traded).map(|(_, t)| t).ok_or(TxResult::WrongAsset)?;
    let domain = hash(f, "DomainID");
    no(hash(terms, "DomainID").is_some_and(|d| domain != Some(d)), TxResult::NoPermission)?;
    no(domain.is_some_and(|d| read(sb, &d, "PermissionedDomain").is_none()), TxResult::NoPermission)?;
    let pool = pool(&v)?;
    step(holding::check_frozen(sb, &pool, &gets.asset))?;
    step(holding::check_frozen(sb, &pool, &gives.asset))?;
    if !opens {
        return no(gives.number() > held(sb, &v, &traded)?, TxResult::InsufficientFunds);
    }
    no(now(sb) < u32_of(&v, "MarkHaltUntil").unwrap_or(0), HALTED)?;
    let over = super::vaults::is_closed_ended(&v) && now(sb) >= u32_of(&v, "RedemptionDate").unwrap_or(0);
    no(over, TxResult::NoPermission)?;
    no(has(waits, "Mandate") && !mandate(waits).iter().any(|(a, _)| *a == traded), TxResult::NoPermission)?;
    let _ = k;
    no(gives.number() > number_field(&v, "AssetsAvailable"), TxResult::InsufficientFunds)
}

pub(super) fn trade(tx: &TxFields, sb: &mut Sandbox) -> Step {
    const PARTIAL: u32 = 0x0002_0000;
    let f = &tx.fields;
    let (k, v, mut m) = both(tx, sb)?;
    let mk = manager_key(&k);
    let was = m.clone();
    apply_due(sb, &mut m);
    if m != was {
        put_json(sb, mk, &m);
    }
    let own = asset(&v)?;
    let (pool, owner) = (pool(&v)?, account(&v, "Owner").ok_or(TxResult::TefBadLedger)?);
    let (gets, gives) = amount(f, "Amount").zip(amount(f, "SendMax")).ok_or(TxResult::Malformed)?;
    let opens = gives.asset == own;
    let traded = if opens { gets.asset } else { gives.asset };
    let had = held(sb, &v, &traded)?;
    if !holding::holding_exists(sb, &pool, &gets.asset) {
        let prior = balance(sb, &owner);
        step(holding::add_empty_holding(sb, &pool, prior, &gets.asset))?;
    }
    // Its line takes as much as the trade brings.
    let line = match &gets.asset {
        HeldAsset::Iou { currency, issuer } => {
            Some((keylet::ripple_state_key(&pool, issuer, currency), if pool < *issuer { "LowLimit" } else { "HighLimit" }))
        }
        _ => None,
    };
    let mut limit = Value::Null;
    if let Some((lk, side)) = &line {
        let mut l = json_at(sb, lk).ok_or(TxResult::TecInternal)?;
        limit = l[*side].clone();
        l[*side]["value"] = json!("9999999999999999e80");
        put_json(sb, *lk, &l);
    }
    // Tokens in the books of orders come with MPTokensV2, which this engine has not.
    let (deliver, most) = amount_from_json(&f["Amount"]).zip(amount_from_json(&f["SendMax"])).ok_or(TxResult::PathDry)?;
    let r = {
        let mut ps = PaymentSandbox::new(sb);
        let part = flags(f) & PARTIAL != 0;
        flow(&mut ps, &deliver, pool, pool, &[], true, part, false, OfferCrossing::No, None, Some(&most), hash(f, "DomainID"))
    };
    if let Some((lk, side)) = &line {
        if let Some(mut l) = json_at(sb, lk) {
            l[*side] = limit;
            put_json(sb, *lk, &l);
        }
    }
    let retry = matches!(r.ter, TxResult::TerNoLine | TxResult::NoRipple | TxResult::NoAccount | TxResult::TerNoAuth | TxResult::TerLocked);
    step(if retry { TxResult::PathDry } else { r.ter })?;
    if let Some(least) = f.get("DeliverMin").and_then(amount_from_json) {
        no(r.out.lt(&least.amount), TxResult::PathPartial)?;
    }
    let real = |asset: HeldAsset, a: &crate::flow::amounts::EitherAmount| {
        let (mantissa, exponent) = a.mantissa_exp();
        Amount { asset, negative: false, mantissa: mantissa as u64, exponent }
    };
    let (spent, got) = (real(gives.asset, &r.input), real(gets.asset, &r.out));
    let (mut v, mut m) = (read(sb, &k, "Vault").ok_or(TxResult::TecInternal)?, read(sb, &mk, MANAGER).ok_or(TxResult::TecInternal)?);
    let pk = position_key(&k, &traded);
    let add = |v: &mut Value, n: Number| -> Step {
        for f in ["AssetsTotal", "AssetsAvailable"] {
            let n = NEAR.add(number_field(v, f), n)?;
            put(v, f, n);
        }
        Ok(())
    };
    if !opens {
        let mut p = read(sb, &pk, POSITION).ok_or(TxResult::TecInternal)?;
        add(&mut v, got.number())?;
        let cost = number_field(&p, "CostBasis");
        let part_cost = DOWN.div(DOWN.mul(cost, spent.number())?, had)?;
        put(&mut p, "CostBasis", NEAR.sub(cost, part_cost)?);
        if got.number() < part_cost {
            // A loss: the manager's money first, a part of it.
            let loss = NEAR.sub(part_cost, got.number())?;
            let cap = part(number_field(&m, "CoverAvailable"), u32_of(&m, "CoverRateLiquidation").unwrap_or(0), DOWN)?;
            let covered = sum(own, least(loss, cap), NEAR)?;
            if !covered.is_zero() && !covered.negative {
                let theirs = account(&m, "Account").ok_or(TxResult::TefBadLedger)?;
                step(holding::account_send(sb, &theirs, &pool, &covered, true))?;
                let left = NEAR.sub(number_field(&m, "CoverAvailable"), covered.number())?;
                put(&mut m, "CoverAvailable", left);
                keep(sb, mk, &mut m, own)?;
                add(&mut v, covered.number())?;
            }
        }
        if held(sb, &v, &traded)?.is_zero() {
            crate::ledger::directory::owner_dir_remove(sb, &owner, &pk, page(&p, "OwnerNode"), false);
            holding::decrease_owner_count_for_object(sb, &owner, &p, 1);
            put_json(sb, pk, &p);
            sb.delete(pk);
            let n = u32_of(&v, "ManagedPositionCount").unwrap_or(1) - 1;
            put_u(&mut v, "ManagedPositionCount", n);
            step(holding::remove_empty_holding(sb, &pool, &traded))?;
        } else {
            keep(sb, pk, &mut p, own)?;
        }
        return keep(sb, k, &mut v, own);
    }
    add(&mut v, spent.number().negated())?;
    if let Some(mut p) = read(sb, &pk, POSITION) {
        let cost = NEAR.add(number_field(&p, "CostBasis"), spent.number())?;
        put(&mut p, "CostBasis", cost);
        keep(sb, pk, &mut p, own)?;
    } else {
        let node = listed(sb, &owner, &pk);
        owner_count_add(sb, &owner, 1);
        no(balance(sb, &owner) < reserve(sb, &owner, 0), TxResult::InsufficientReserve)?;
        let mut p = json!({"LedgerEntryType": POSITION, "Flags": 0, "VaultID": hex::encode_upper(k.0), "OwnerNode": node,
                           "Asset": crate::tx::st_number::asset_to_json(&traded), "LastMarkTime": now(sb)});
        put(&mut p, "MarkPrice", NEAR.div(spent.number(), got.number())?);
        put(&mut p, "CostBasis", spent.number());
        keep(sb, pk, &mut p, own)?;
        let n = u32_of(&v, "ManagedPositionCount").unwrap_or(0) + 1;
        put_u(&mut v, "ManagedPositionCount", n);
    }
    keep(sb, k, &mut v, own)?;
    let out = positions(sb, &k, &v)?;
    no(out > number_field(&m, "DeployedMaximum"), TxResult::LimitExceeded)?;
    let terms = mandate(&m).into_iter().find(|(a, _)| *a == traded).ok_or(TxResult::TecInternal)?.1;
    let cap = number_field(&terms, "PositionMaximum");
    let p = read(sb, &pk, POSITION).ok_or(TxResult::TecInternal)?;
    no(!cap.is_zero() && value(sb, &v, &traded, &p)? > cap, TxResult::LimitExceeded)?;
    no(least_cover(out, &m)? > number_field(&m, "CoverAvailable"), TxResult::LimitExceeded)
}
