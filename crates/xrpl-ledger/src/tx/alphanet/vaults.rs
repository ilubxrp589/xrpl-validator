//! Vaults as AlphaNet keeps them (`VaultHelpers.cpp`, `VaultCreate.cpp`, `VaultSet.cpp`, `VaultDeposit.cpp`): counted by their parts on a
//! fixed grid (`LEVersion` 2, `LendingProtocolV1_2`), dealing in windows at one price and with fees (`VaultContinuousAccrual`), with
//! classes of debt before the equity (`StructuredCredit`), with a manager's positions (`ManagedVault`, `managers.rs`).

use super::managers;
use super::*;
use crate::tx::protocol::{Soe, VaultKind, VaultPhase};
use crate::tx::st_number::{number_field, number_from_json, round_number_to_asset, round_to_asset, round_to_scale, scale, set_number_field};
use crate::tx::vault_helpers::{self as vh, SuppressExpired};

const YEAR: i64 = 365 * 24 * 60 * 60;
const ROLLING: u32 = 2;
const TRUNCATED: Math = Math(Rounding::TowardsZero);

type Id = [u8; 20];
pub(super) type Token = [u8; 24];

/// Whether vaults are as AlphaNet's here: only its amendment gives them windows, fees and classes.
pub(crate) fn here(rules: &Sandbox) -> bool {
    enabled(rules, "VaultContinuousAccrual")
}

/// Whether a transaction has a field or a flag of AlphaNet's: the check of those is the mempool's (`xrpl-node`,
/// `mempool/known_types.rs`), and what is wrong with one reaches no ledger. Without any, the main network's check is right.
pub(crate) fn new_in(tx: &TxFields, rules: &Sandbox, fields: &[&str], flags: u64) -> bool {
    here(rules) && (fields.iter().any(|f| has(&tx.fields, f)) || tx.fields["Flags"].as_u64().unwrap_or(0) & flags != 0)
}

/// A vault that deals in windows (`VaultKind::Rolling`).
pub(crate) fn rolling(tx: &TxFields) -> bool {
    u32_of(&tx.fields, "VaultKind") == Some(2)
}

/// `getVaultDefaultVersion`.
fn version_now(sb: &Sandbox) -> u32 {
    match enabled(sb, "LendingProtocolV1_1") {
        true if enabled(sb, "LendingProtocolV1_2") && enabled(sb, "fixCleanup3_4_0") => 2,
        true => 1,
        false => 0,
    }
}

/// `VaultVersion::FixedPrecision`.
pub(crate) fn on_grid_now(v: &Value) -> bool {
    version(v) == 2
}

pub(super) fn version(v: &Value) -> u32 {
    u32_of(v, "LEVersion").unwrap_or(0)
}

pub(super) fn asset(v: &Value) -> Said<HeldAsset> {
    crate::tx::mpt::parse_asset(&v["Asset"]).ok_or(TxResult::TefBadLedger)
}

pub(super) fn pool(v: &Value) -> Said<Id> {
    account(v, "Account").ok_or(TxResult::TefBadLedger)
}

fn integral(a: &HeldAsset) -> bool {
    !matches!(a, HeldAsset::Iou { .. })
}

pub(super) fn sum(asset: HeldAsset, n: Number, how: Math) -> Said<Amount> {
    Amount::from_number(asset, n, how.0).map_err(|_| TxResult::TefException)
}

pub(super) fn plus(a: &Amount, b: &Amount) -> Said<Amount> {
    match a.asset {
        HeldAsset::Iou { .. } => a.iou_add(*b, Rounding::ToNearest).map_err(|_| TxResult::TefException),
        _ => sum(a.asset, NEAR.add(a.number(), b.number())?, NEAR),
    }
}

/// `tenthBipsOfValue`.
pub(super) fn part(n: Number, rate: u32, how: Math) -> Said<Number> {
    how.div(how.mul(n, int(i64::from(rate)))?, int(UNITY))
}

pub(super) fn put(e: &mut Value, f: &str, n: Number) {
    set_number_field(e, f, n, Soe::Default);
}

pub(super) fn put_u(e: &mut Value, f: &str, n: u32) {
    if n != 0 {
        e[f] = json!(n);
    } else if let Some(all) = e.as_object_mut() {
        all.remove(f);
    }
}

/// The entry is written, its sums in the vault's asset as that can be held (`associateAsset`, [`fit`]).
pub(super) fn keep(sb: &mut Sandbox, k: Hash256, e: &mut Value, asset: HeldAsset) -> Step {
    fit(e, asset)?;
    put_json(sb, k, e);
    Ok(())
}

pub(crate) fn fit(e: &mut Value, asset: HeldAsset) -> Step {
    const KEPT: [&str; 20] = [
        "AssetsTotal", "AssetsAvailable", "AssetsMaximum", "LossUnrealized", "YieldUnrealized", "AssetsDeployed", "UnearnedInterest", "CoverAvailable",
        "HighWaterMark", "CostBasis", "DebtTotal", "DebtMaximum", "PrincipalOutstanding", "TotalValueOutstanding", "ManagementFeeOutstanding",
        "AccruedInterest", "InterestAccrued", "DeployedMaximum", "RecoveryVault", "RecoveryCover",
    ];
    for f in KEPT.iter().filter(|f| has(e, f)).collect::<Vec<_>>() {
        let n = round_number_to_asset(asset, number_field(e, f), Rounding::ToNearest).map_err(|_| TxResult::TefException)?;
        set_number_field(e, f, n, if ["DeployedMaximum", "RecoveryVault", "RecoveryCover"].contains(f) { Soe::Required } else { Soe::Default });
    }
    // The sums of its classes too.
    for t in e.get_mut("Tranches").and_then(|t| t.as_array_mut()).into_iter().flatten() {
        fit(&mut t["Tranche"], asset)?;
    }
    Ok(())
}

// ---- what a vault is worth ------------------------------------------------------------------------------------------

/// `getAssetsTotal`.
pub(super) fn total(v: &Value) -> Said<Number> {
    if version(v) == 2 { DOWN.add(number_field(v, "AssetsAvailable"), number_field(v, "AssetsDeployed")) } else { Ok(number_field(v, "AssetsTotal")) }
}

/// `vaultAccruedInterest`.
fn earned(sb: &Sandbox, v: &Value) -> Said<Number> {
    let (open, rate) = (number_field(v, "UnearnedInterest"), number_field(v, "AccrualRate"));
    if open <= ZERO || rate <= ZERO {
        return Ok(ZERO);
    }
    let ran = DOWN.sub(DOWN.mul(rate, int(i64::from(now(sb))))?, number_field(v, "AccrualAnchor"))?;
    if ran <= ZERO {
        return Ok(ZERO);
    }
    let all = total(v)?;
    let then = sum(asset(v)?, DOWN.add(all, least(ran, open))?, DOWN)?.number();
    if then > all { DOWN.sub(then, all) } else { Ok(ZERO) }
}

/// `netAssetsTotal`.
pub(super) fn net(sb: &Sandbox, k: &Hash256, v: &Value) -> Said<Number> {
    let all = total(v)?;
    if !enabled(sb, "LendingProtocolV1_1") {
        return Ok(all);
    }
    NEAR.add(NEAR.add(all, earned(sb, v)?)?, managers::positions(sb, k, v)?)
}

/// `vaultNetAssetValue`.
pub(super) fn worth(sb: &Sandbox, k: &Hash256, v: &Value) -> Said<Number> {
    NEAR.sub(net(sb, k, v)?, number_field(v, "LossUnrealized"))
}

/// `getVaultBaseScale` of a vault on the grid.
pub(crate) fn base(v: &Value) -> Said<i32> {
    Ok(if integral(&asset(v)?) { 0 } else { -(u32_of(v, "Scale").unwrap_or(0) as i32) })
}

pub(super) fn scale_of(n: Number, asset: HeldAsset, how: Math) -> Said<i32> {
    scale(n, asset, how.0).map_err(|_| TxResult::TefException)
}

fn live(n: Number, asset: HeldAsset, base: i32) -> Said<i32> {
    if n.is_zero() { Ok(base) } else { Ok(base.max(scale_of(n, asset, DOWN)?)) }
}

/// `getVaultScale`.
pub(crate) fn grid(v: &Value) -> Said<i32> {
    let (all, asset) = (total(v)?, asset(v)?);
    if version(v) == 2 { live(all, asset, base(v)?) } else { scale_of(all, asset, NEAR) }
}

/// `posteriorScale`.
pub(super) fn grid_after(v: &Value, was: Number, by: Number) -> Said<i32> {
    let (then, asset) = (NEAR.add(was, by)?, asset(v)?);
    if version(v) == 2 { live(then, asset, base(v)?) } else { scale_of(then, asset, NEAR) }
}

/// `roundToPosteriorVaultScale`.
fn on_grid(v: &Value, a: &Amount, how: Math) -> Said<Amount> {
    if a.integral() {
        return Ok(*a);
    }
    round_to_scale(*a, grid_after(v, total(v)?, a.number())?, how.0).map_err(|_| TxResult::TefException)
}

/// `clampToAssetsTotalScale`, of what comes in.
fn clamped(v: &Value, a: &Amount) -> Said<Amount> {
    if a.integral() {
        return Ok(*a);
    }
    if version(v) != 2 {
        return vh::clamp_to_assets_total_scale(v, a, Rounding::ToNearest).map_err(|_| TxResult::TefException)?;
    }
    let a = on_grid(v, a, TRUNCATED)?;
    if a.is_zero() || a.negative { Err(TxResult::PrecisionLoss) } else { Ok(a) }
}

/// `getVaultOpenLimit`, `vaultOpenZoneCapacity`: how large a vault on the grid may become.
pub(crate) fn too_large(v: &Value, by: Number) -> Said<bool> {
    let limit = Number::new(9, 15 + base(v)?, Rounding::ToNearest).map_err(|_| TxResult::TefException)?;
    let then = TRUNCATED.add(TRUNCATED.add(total(v)?, number_field(v, "YieldUnrealized"))?, by)?;
    Ok(then > limit)
}

/// `checkOptionalVaultInflow`.
fn may_grow(v: &Value, a: &Amount) -> Step {
    if version(v) != 2 {
        return Ok(());
    }
    let a = on_grid(v, a, TRUNCATED)?;
    no(grid_after(v, total(v)?, a.number())? != base(v)?, TxResult::LimitExceeded)?;
    no(too_large(v, a.number())?, TxResult::LimitExceeded)
}

/// `isOnVaultBaseGrid`.
pub(super) fn fits_grid(asset: HeldAsset, n: Number, base: i32) -> bool {
    let same = |m: Said<Number>| m == Ok(n);
    holding::is_representable(&asset, n)
        && same(sum(asset, n, NEAR).map(|a| a.number()))
        && same(round_to_asset(asset, n, base, Rounding::TowardsZero).map_err(|_| TxResult::TefException))
}

/// `adjustVaultBalances`: a vault on the grid, by its parts.
#[derive(Default)]
pub(crate) struct Change {
    pub cash: Option<Number>,
    pub deployed: Option<Number>,
    pub loss: Option<Number>,
    pub income: Option<Number>,
}

pub(crate) fn change(v: &mut Value, by: &Change) -> Step {
    let asset = asset(v)?;
    let after = |v: &Value, f: &str, by: Option<Number>| NEAR.add(number_field(v, f), by.unwrap_or(ZERO));
    let free = sum(asset, after(v, "AssetsAvailable", by.cash)?, NEAR)?.number();
    let (out, loss, income) = (after(v, "AssetsDeployed", by.deployed)?, after(v, "LossUnrealized", by.loss)?, after(v, "YieldUnrealized", by.income)?);
    no([free, out, loss, income].iter().any(|n| *n < ZERO), TxResult::TefBadLedger)?;
    no(loss > out, TxResult::LimitExceeded)?;
    for (f, n) in [("AssetsAvailable", free), ("AssetsDeployed", out), ("LossUnrealized", loss), ("YieldUnrealized", income)] {
        put(v, f, n);
    }
    let all = sum(asset, total(v)?, DOWN)?.number();
    put(v, "AssetsTotal", all);
    Ok(())
}

/// `creditToPosteriorScale`: of so much more beside what there is (`was`), what the sum can hold.
pub(crate) fn credit(v: &Value, was: Number, more: Number) -> Said<Number> {
    let asset = asset(v)?;
    if integral(&asset) {
        return Ok(sum(asset, more, DOWN)?.number());
    }
    let then = DOWN.add(was, more)?;
    let then = round_to_asset(asset, then, live(then, asset, base(v)?)?, Rounding::Downward).map_err(|_| TxResult::TefException)?;
    Ok(sum(asset, DOWN.sub(then, was)?, DOWN)?.number())
}

/// `loanScheduledInterest`: what a loan still is to pay beside its principal and the broker's fee.
pub(crate) fn scheduled(loan: &Value) -> Said<Number> {
    let n = |f| number_field(loan, f);
    NEAR.sub(NEAR.sub(n("TotalValueOutstanding"), n("PrincipalOutstanding"))?, n("ManagementFeeOutstanding"))
}

// ---- windows --------------------------------------------------------------------------------------------------------

fn rolls(v: &Value) -> bool {
    u32_of(v, "VaultKind") == Some(ROLLING)
}

/// `sinceFirstWindow`.
fn since(sb: &Sandbox, v: &Value) -> Option<(u64, u64, u64)> {
    let start = u64::from(u32_of(v, "SubscriptionDate")?);
    let every = u64::from(u32_of(v, "DealingInterval").filter(|n| rolls(v) && *n != 0)?);
    Some((u64::from(now(sb)).checked_sub(start)?, start, every))
}

/// `inDealingWindow`.
pub(super) fn deals_now(sb: &Sandbox, v: &Value) -> bool {
    let window = u64::from(u32_of(v, "DealingWindow").unwrap_or(0));
    !rolls(v) || since(sb, v).is_some_and(|(ran, _, every)| ran % every < window)
}

/// `dealingWindowEnd`.
fn window_end(sb: &Sandbox, v: &Value) -> u32 {
    let window = u64::from(u32_of(v, "DealingWindow").unwrap_or(0));
    since(sb, v).map_or(0, |(ran, start, every)| (start + ran - ran % every + window) as u32)
}

/// `struckPriceInForce`: for a deposit `StruckDepositPrice`, for a withdrawal `StruckPrice`.
pub(super) fn struck(sb: &Sandbox, v: &Value, price: &str) -> Option<Number> {
    let holds = rolls(v) && deals_now(sb, v) && u32_of(v, "StruckUntil").unwrap_or(0) == window_end(sb, v);
    Some(number_field(v, price)).filter(|p| holds && *p > ZERO)
}

/// `strikeWindowPrice`: the first who deals in a window sets its price.
pub(super) fn strike(sb: &Sandbox, k: &Hash256, v: &mut Value, shares: u64) -> Step {
    let end = window_end(sb, v);
    if !rolls(v) || !deals_now(sb, v) || u32_of(v, "StruckUntil").unwrap_or(0) == end || shares == 0 {
        return Ok(());
    }
    let all = net(sb, k, v)?;
    let rest = NEAR.sub(all, number_field(v, "LossUnrealized"))?;
    if rest <= ZERO {
        return Ok(());
    }
    prices(v, all, rest, shares)?;
    put_u(v, "StruckUntil", end);
    Ok(())
}

/// `setStruckPrices`: who puts in pays for all there is, who takes out gets what is not lost.
fn prices(v: &mut Value, all: Number, rest: Number, shares: u64) -> Step {
    let shares = whole(shares);
    put(v, "StruckDepositPrice", NEAR.div(all, shares)?);
    put(v, "StruckPrice", if rest > ZERO { NEAR.div(rest, shares)? } else { ZERO });
    Ok(())
}

/// `refreshStruckPrice`: a loan of the vault got into trouble, or out of it, and the window's prices are set again.
pub(super) fn strike_again(sb: &Sandbox, k: &Hash256, v: &mut Value) -> Step {
    let shares = token_of(v, "ShareMPTID").map_or(0, |t| payouts::outstanding(sb, &t));
    if !rolls(v) || !deals_now(sb, v) || u32_of(v, "StruckUntil").unwrap_or(0) != window_end(sb, v) || shares == 0 {
        return Ok(());
    }
    let all = net(sb, k, v)?;
    prices(v, all, NEAR.sub(all, number_field(v, "LossUnrealized"))?, shares)
}

pub(super) fn whole(n: u64) -> Number {
    Number::from_parts(false, u128::from(n), 0, Rounding::ToNearest).unwrap_or(ZERO)
}

// ---- classes --------------------------------------------------------------------------------------------------------

pub(super) fn token_of(v: &Value, f: &str) -> Option<Token> {
    hex::decode(v[f].as_str()?).ok()?.try_into().ok()
}

/// The share of a class of debt, by its place in the vault's list.
pub(crate) fn share_of_class(t: &Value) -> Option<Token> {
    token_of(&t["Tranche"], "ShareMPTID")
}

pub(super) fn tranches(v: &Value) -> Vec<Value> {
    v["Tranches"].as_array().into_iter().flatten().map(|t| t["Tranche"].clone()).collect()
}

pub(super) fn put_tranches(v: &mut Value, all: &[Value]) {
    v["Tranches"] = json!(all.iter().map(|t| json!({"Tranche": t})).collect::<Vec<_>>());
}

/// `trancheClaim`: principal and interest, up to now.
fn claim(sb: &Sandbox, v: &Value, t: &Value) -> Said<Number> {
    let owed = number_field(t, "PrincipalOutstanding");
    let mut all = NEAR.add(owed, number_field(t, "InterestAccrued"))?;
    let last = u32_of(v, "TrancheAccrualTime").unwrap_or(0);
    if now(sb) > last {
        let ran = NEAR.mul(owed, int(i64::from(now(sb) - last)))?;
        all = NEAR.add(all, NEAR.div(part(ran, u32_of(t, "InterestRate").unwrap_or(0), NEAR)?, int(YEAR))?)?;
    }
    Ok(all)
}

/// `vaultClassValue`: of `gross`, the classes in their order, the equity what is left.
pub(super) fn class_worth(sb: &Sandbox, v: &Value, class: Option<usize>, gross: Number) -> Said<Number> {
    let mut left = most(gross, ZERO);
    for (i, t) in tranches(v).iter().enumerate() {
        let n = least(claim(sb, v, t)?, left);
        if class == Some(i) {
            return Ok(n);
        }
        left = NEAR.sub(left, n)?;
    }
    Ok(left)
}

/// `settleTranches`.
pub(super) fn settle_classes(sb: &Sandbox, v: &mut Value) -> Step {
    let mut all = tranches(v);
    for t in &mut all {
        let interest = NEAR.sub(claim(sb, v, t)?, number_field(t, "PrincipalOutstanding"))?;
        put(t, "InterestAccrued", interest);
    }
    put_tranches(v, &all);
    let last = u32_of(v, "TrancheAccrualTime").unwrap_or(0);
    v["TrancheAccrualTime"] = json!(last.max(now(sb)));
    Ok(())
}

/// `trancheMargins`: how much more each class could be owed with the equity it needs behind it.
pub(super) fn margins(sb: &Sandbox, v: &Value) -> Said<Vec<Number>> {
    let gross = NEAR.sub(total(v)?, number_field(v, "LossUnrealized"))?;
    let mut claims = ZERO;
    let mut all = Vec::new();
    for t in tranches(v) {
        claims = NEAR.add(claims, claim(sb, v, &t)?)?;
        let allowed = UNITY as u32 - u32_of(&t, "SubordinationMinimum").unwrap_or(0);
        all.push(NEAR.sub(part(gross, allowed, NEAR)?, claims)?);
    }
    Ok(all)
}

/// `trancheCoverageBreached`: with money lent, a class has less behind it than it needs, and less than it had.
pub(super) fn uncovered(sb: &Sandbox, v: &Value, before: &[Number]) -> Said<bool> {
    Ok(total(v)? > number_field(v, "AssetsAvailable") && margins(sb, v)?.iter().zip(before).any(|(now, was)| *now < ZERO && now < was))
}

/// `vaultClassForTx`: the class a transaction deals in: its share, and which tranche (None: the equity).
pub(crate) fn class_of(v: &Value, tx: &TxFields) -> Option<(Token, Option<usize>)> {
    let equity = token_of(v, "ShareMPTID")?;
    let find = |share: Token| {
        if share == equity {
            return Some((share, None));
        }
        tranches(v).iter().position(|t| token_of(t, "ShareMPTID") == Some(share)).map(|i| (share, Some(i)))
    };
    let paid = match amount(&tx.fields, "Amount").map(|a| a.asset) {
        Some(HeldAsset::Mpt(id)) => find(id),
        _ => None,
    };
    if has(&tx.fields, "ShareMPTID") {
        let named = find(token_of(&tx.fields, "ShareMPTID")?)?;
        return if paid.is_some_and(|p| p.0 != named.0) { None } else { Some(named) };
    }
    paid.or(Some((equity, None)))
}

// ---- a new vault ----------------------------------------------------------------------------------------------------

/// What `VaultCreate::preclaim` asks more on AlphaNet.
pub(crate) fn may_create(tx: &TxFields, sb: &Sandbox) -> TxResult {
    let most = tx.fields.get("AssetsMaximum").and_then(number_from_json);
    let Some((n, asset)) = most.zip(asset(&tx.fields).ok()).filter(|_| version_now(sb) == 2) else { return TxResult::Success };
    let digits = if integral(&asset) { 0 } else { u32_of(&tx.fields, "Scale").unwrap_or(6) };
    told(no(!fits_grid(asset, n, -(digits as i32)), TxResult::PrecisionLoss))
}

/// The entry of a new vault, made as on every network, with what AlphaNet's have more; `shares`: how the first share was made.
pub(crate) fn created(tx: &TxFields, sb: &mut Sandbox, k: Hash256, mut v: Value, shares: &holding::MptCreateArgs) -> TxResult {
    told(finish(tx, sb, k, &mut v, shares))
}

fn finish(tx: &TxFields, sb: &mut Sandbox, k: Hash256, v: &mut Value, shares: &holding::MptCreateArgs) -> Step {
    let f = &tx.fields;
    if let Some(classes) = f["Tranches"].as_array().filter(|t| !t.is_empty()) {
        let mut all = Vec::new();
        for (i, t) in classes.iter().map(|t| &t["Tranche"]).enumerate() {
            let args = holding::MptCreateArgs {
                sequence: 2 + i as u32,
                metadata: t["MPTokenMetadata"].as_str().map(str::to_uppercase),
                ..shares.clone()
            };
            let id = holding::create_mpt_issuance(sb, &args)?;
            let mut class = json!({"ShareMPTID": hex::encode_upper(id)});
            for name in ["InterestRate", "SubordinationMinimum"] {
                put_u(&mut class, name, u32_of(t, name).unwrap_or(0));
            }
            all.push(class);
        }
        put_tranches(v, &all);
        v["TrancheAccrualTime"] = json!(now(sb));
    }
    let version = version_now(sb);
    put_u(v, "LEVersion", version);
    if version != 0 {
        let kind = u32_of(f, "VaultKind").unwrap_or(0);
        put_u(v, "VaultKind", kind);
        let terms: &[&str] = match kind {
            1 => &["SubscriptionDate", "RedemptionDate"],
            ROLLING => &["SubscriptionDate", "DealingInterval", "DealingWindow"],
            _ => &[],
        };
        for name in terms {
            v[*name] = f[*name].clone();
        }
        // Interest as it runs (2) only where vaults are not on the grid.
        let usual = if version == 1 && enabled(sb, "fixCleanup3_4_0") { 2 } else { 1 };
        put_u(v, "AccountingMethod", u32_of(f, "AccountingMethod").unwrap_or(usual));
        for name in ["DepositFee", "RedemptionFee", "RedemptionPeriod"] {
            put_u(v, name, u32_of(f, name).unwrap_or(0));
        }
    }
    let asset = asset(v)?;
    keep(sb, k, v, asset)
}

// ---- its terms ------------------------------------------------------------------------------------------------------

pub(super) fn named(tx: &TxFields, sb: &Sandbox) -> Said<(Hash256, Value)> {
    let k = hash(&tx.fields, "VaultID").ok_or(TxResult::NoEntry)?;
    Ok((k, read(sb, &k, "Vault").ok_or(TxResult::NoEntry)?))
}

pub(crate) fn set_preclaim(tx: &TxFields, sb: &Sandbox) -> TxResult {
    told(may_set(tx, sb))
}

fn may_set(tx: &TxFields, sb: &Sandbox) -> Step {
    const PRIVATE: u32 = 0x0001_0000;
    const REQUIRE_AUTH: u32 = 0x04;
    let f = &tx.fields;
    let (_, v) = named(tx, sb)?;
    no(account(&v, "Owner") != Some(tx.account), TxResult::NoPermission)?;
    let most = f.get("AssetsMaximum").and_then(number_from_json);
    let asset = asset(&v)?;
    no(enabled(sb, "fixCleanup3_5_0") && most.is_some_and(|n| !holding::is_representable(&asset, n)), TxResult::PrecisionLoss)?;
    let shares = token_of(&v, "ShareMPTID").and_then(|t| json_at(sb, &keylet::mpt_issuance_key(&t))).ok_or(TxResult::TefInternal)?;
    let dearer = ["DepositFee", "RedemptionFee"].iter().any(|n| u32_of(f, n).unwrap_or(0) > u32_of(&v, n).unwrap_or(0));
    no(dec_field(&shares, "OutstandingAmount") != 0 && dearer, TxResult::NoPermission)?;
    if let Some(domain) = hash(f, "DomainID") {
        no(flags(&v) & PRIVATE == 0, TxResult::NoPermission)?;
        no(domain.0 != [0; 32] && read(sb, &domain, "PermissionedDomain").is_none(), TxResult::ObjectNotFound)?;
        no(flags(&shares) & REQUIRE_AUTH == 0, TxResult::TefInternal)?;
    }
    let on_grid = |n| Ok::<bool, TxResult>(fits_grid(asset, n, if version(&v) == 2 { base(&v)? } else { grid(&v)? }));
    match most.filter(|_| enabled(sb, "LendingProtocolV1_2")) {
        Some(n) => no(!on_grid(n)?, TxResult::PrecisionLoss),
        None => Ok(()),
    }
}

pub(crate) fn set(tx: &TxFields, sb: &mut Sandbox) -> TxResult {
    told(changed(tx, sb))
}

fn changed(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let (k, mut v) = named(tx, sb)?;
    if has(f, "Data") {
        v["Data"] = f["Data"].clone();
    }
    if let Some(n) = f.get("AssetsMaximum").and_then(number_from_json) {
        no(!n.is_zero() && n < total(&v)?, TxResult::LimitExceeded)?;
        put(&mut v, "AssetsMaximum", n);
    }
    for name in ["DepositFee", "RedemptionFee", "RedemptionPeriod"] {
        if let Some(n) = u32_of(f, name) {
            put_u(&mut v, name, n);
        }
    }
    if let Some(domain) = hash(f, "DomainID") {
        let classes = tranches(&v);
        for t in std::iter::once(&v).chain(&classes).filter_map(|e| token_of(e, "ShareMPTID")) {
            let tk = keylet::mpt_issuance_key(&t);
            let mut issuance = json_at(sb, &tk).ok_or(TxResult::TefInternal)?;
            if domain.0 != [0; 32] {
                issuance["DomainID"] = json!(hex::encode_upper(domain.0));
            } else if let Some(all) = issuance.as_object_mut() {
                all.remove("DomainID");
            }
            put_json(sb, tk, &issuance);
        }
    }
    let asset = asset(&v)?;
    keep(sb, k, &mut v, asset)
}

// ---- money into it --------------------------------------------------------------------------------------------------

pub(super) const COVERAGE: TxResult = TxResult::Own("tecTRANCHE_COVERAGE");

pub(crate) fn deposit_preclaim(tx: &TxFields, sb: &Sandbox) -> TxResult {
    told(may_deposit(tx, sb))
}

fn may_deposit(tx: &TxFields, sb: &Sandbox) -> Step {
    const PRIVATE: u32 = 0x0001_0000;
    const LOCKED: u32 = 0x1;
    let me = tx.account;
    let (k, v) = named(tx, sb)?;
    let ended = matches!(vh::vault_phase(sb, &v), VaultPhase::Investment | VaultPhase::Redemption);
    no(enabled(sb, "LendingProtocolV1_1") && ended, TxResult::Expired)?;
    no(!deals_now(sb, &v), TxResult::TooSoon)?;
    no(managers::has_role(sb, &k, &me), TxResult::NoPermission)?;
    managers::marks(sb, &k, &v)?;
    let a = amount(&tx.fields, "Amount").ok_or(TxResult::Malformed)?;
    let asset = asset(&v)?;
    no(a.asset != asset, TxResult::WrongAsset)?;
    let pool = pool(&v)?;
    step(holding::can_transfer(sb, &asset, &me, &pool))?;
    let (share, class) = class_of(&v, tx).ok_or(TxResult::WrongAsset)?;
    let issuance = json_at(sb, &keylet::mpt_issuance_key(&share)).ok_or(TxResult::TefInternal)?;
    no(HeldAsset::Mpt(share) == a.asset || flags(&issuance) & LOCKED != 0, TxResult::TefInternal)?;
    if class.is_some() {
        let equity = token_of(&v, "ShareMPTID").and_then(|t| json_at(sb, &keylet::mpt_issuance_key(&t)));
        no(equity.is_none_or(|e| dec_field(&e, "OutstandingAmount") == 0), COVERAGE)?;
    }
    step(holding::check_deposit_freeze(sb, &me, &pool, &asset))?;
    if flags(&v) & PRIVATE != 0 && account(&v, "Owner") != Some(me) {
        step(vh::check_vault_domain(sb, &issuance, &me, SuppressExpired::Yes))?;
    }
    step(holding::require_auth(sb, &asset, &me, AuthType::Legacy))?;
    let paid = on_grid(&v, &a, TRUNCATED)?;
    no(paid.is_zero(), TxResult::PrecisionLoss)?;
    let held = holding::account_holds_full(sb, &me, &asset, true, true).map_err(|_| TxResult::TefException)?;
    no(held.number() < paid.number(), TxResult::InsufficientFunds)?;
    if !paid.integral() && issuer(&asset) != me {
        // `isZeroAtScale`: nothing of it, beside what they have.
        let seen = round_to_scale(a, scale_of(held.number(), asset, NEAR)?, Rounding::ToNearest).map_err(|_| TxResult::TefException)?;
        no(seen.is_zero(), TxResult::PrecisionLoss)?;
    }
    Ok(())
}

pub(crate) fn deposit(tx: &TxFields, sb: &mut Sandbox) -> TxResult {
    told(deposited(tx, sb))
}

fn deposited(tx: &TxFields, sb: &mut Sandbox) -> Step {
    const PRIVATE: u32 = 0x0001_0000;
    let me = tx.account;
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    let (k, mut v) = named(tx, sb)?;
    let (asset, pool) = (asset(&v)?, pool(&v)?);
    let paid = on_grid(&v, &amount(&tx.fields, "Amount").ok_or(TxResult::Malformed)?, TRUNCATED)?;
    no(paid.is_zero(), TxResult::TecInternal)?;
    let (share, class) = class_of(&v, tx).ok_or(TxResult::TecInternal)?;
    let share_key = keylet::mpt_issuance_key(&share);
    let out = json_at(sb, &share_key).map(|i| dec_field(&i, "OutstandingAmount")).ok_or(TxResult::TefInternal)?;
    let classes = has(&v, "Tranches");
    let mut before = Vec::new();
    if classes {
        settle_classes(sb, &mut v)?;
        before = margins(sb, &v)?;
    }
    let gross = net(sb, &k, &v)?;
    let worth = if classes { class_worth(sb, &v, class, gross)? } else { gross };
    if classes {
        let impaired = match class {
            Some(i) => worth < claim(sb, &v, &tranches(&v)[i])?,
            None => worth.is_zero() && out != 0,
        };
        no(impaired, TxResult::Own("tecTRANCHE_IMPAIRED"))?;
    }
    if flags(&v) & PRIVATE != 0 && account(&v, "Owner") != Some(me) {
        step(holding::enforce_mptoken_authorization(sb, &share, &me, prior))?;
    } else {
        if !sb.exists(&keylet::mptoken_key(&share_key, &me)) {
            step(holding::authorize_mptoken(sb, prior, &share, &me, 0, None))?;
        }
        if flags(&v) & PRIVATE != 0 {
            step(holding::authorize_mptoken(sb, prior, &share, &pool, 0, Some(&me)))?;
        }
    }
    if !classes {
        strike(sb, &k, &mut v, out)?;
    }
    let mut fee = Amount::zero(asset);
    let rate = u32_of(&v, "DepositFee").unwrap_or(0);
    if rate != 0 && !total(&v)?.is_zero() {
        let n = part(paid.number(), rate, NEAR)?;
        let n = round_to_asset(asset, n, scale_of(paid.number(), asset, NEAR)?, Rounding::Upward).map_err(|_| TxResult::TefException)?;
        fee = sum(asset, n, NEAR)?;
    }
    let net_paid = less(&paid, &fee)?;
    no(net_paid.is_zero() || net_paid.negative, TxResult::PrecisionLoss)?;
    // What overflows here is `tecPATH_DRY`.
    let dry = |r: TxResult| if r == TxResult::TefException { TxResult::PathDry } else { r };
    let price = if classes { None } else { struck(sb, &v, "StruckDepositPrice") };
    let worth = if classes { worth } else { net(sb, &k, &v)? };
    let digits = u32_of(&v, "Scale").unwrap_or(0) as i32;
    let priced = || -> Said<(u64, Amount)> {
        let n = net_paid.number();
        let shares = match price {
            Some(p) => NEAR.div(n, p)?,
            None if worth <= ZERO => shifted(n, digits)?,
            None => NEAR.div(NEAR.mul(whole(out), n)?, worth)?,
        };
        let shares = sum(HeldAsset::Mpt(share), shares.truncate(), NEAR)?.mantissa;
        no(shares == 0, TxResult::PrecisionLoss)?;
        let cost = match price {
            Some(p) => NEAR.mul(whole(shares), p)?,
            None if worth <= ZERO => shifted(whole(shares), -digits)?,
            None => NEAR.div(NEAR.mul(worth, whole(shares))?, whole(out))?,
        };
        let cost = sum(asset, cost, NEAR)?;
        no(cost.number() > n, TxResult::TecInternal)?;
        let mut all = plus(&cost, &fee)?;
        if enabled(sb, "fixCleanup3_4_0") {
            all = clamped(&v, &all)?;
            let held = holding::account_holds(sb, &me, &asset, true, true);
            no(!all.integral() && plus(&held, &all.negated())? == held, TxResult::PrecisionLoss)?;
        }
        Ok((shares, all))
    };
    let (shares, all) = priced().map_err(dry)?;
    may_grow(&v, &all)?;
    super::coupons::vault_cash(&mut v, &all)?;
    if let Some(i) = class {
        let mut classes = tranches(&v);
        let owed = NEAR.add(number_field(&classes[i], "PrincipalOutstanding"), all.number())?;
        put(&mut classes[i], "PrincipalOutstanding", owed);
        put_tranches(&mut v, &classes);
    }
    let limit = number_field(&v, "AssetsMaximum");
    no(!limit.is_zero() && total(&v)? > limit, TxResult::LimitExceeded)?;
    no(classes && uncovered(sb, &v, &before)?, COVERAGE)?;
    keep(sb, k, &mut v, asset)?;
    step(holding::account_send(sb, &me, &pool, &all, true))?;
    let given = Amount { asset: HeldAsset::Mpt(share), negative: false, mantissa: shares, exponent: 0 };
    step(holding::account_send(sb, &pool, &me, &given, true))?;
    let period = u32_of(&v, "RedemptionPeriod").unwrap_or(0);
    if period != 0 {
        let hk = keylet::mptoken_key(&share_key, &me);
        if let Some(mut held) = json_at(sb, &hk) {
            held["RedemptionAfter"] = json!(now(sb).saturating_add(period));
            put_json(sb, hk, &held);
        }
    }
    Ok(())
}

fn shifted(n: Number, by: i32) -> Said<Number> {
    if n.is_zero() {
        return Ok(n);
    }
    Number::from_parts(n.negative, u128::from(n.mantissa), n.exponent + by, Rounding::ToNearest).map_err(|_| TxResult::TefException)
}

/// Whether the vault ends on a day of its own.
pub(super) fn is_closed_ended(v: &Value) -> bool {
    vh::vault_kind(v) == VaultKind::ClosedEnded
}

/// Whether it deals in windows, or ends on a day: only those may have a manager.
pub(super) fn may_have_manager(v: &Value) -> bool {
    is_closed_ended(v) || rolls(v)
}
