//! What AlphaNet's vaults pay out: `VaultWithdraw.cpp`, `VaultClawback.cpp`, `VaultDelete.cpp`, `VaultHelpers.cpp`. What goes in, and
//! what a vault is worth, is in `vaults.rs`.

use super::vaults::*;
use super::*;
use crate::tx::credential::credentials_valid;
use crate::tx::protocol::VaultPhase;
use crate::tx::st_number::{number_field, round_to_asset, round_to_scale};
use crate::tx::vault::{should_waive_withdrawal, withdraw_destination, withdrawal_transfer_rate};
use crate::tx::vault_helpers::{self as vh, check_vault_domain, SuppressExpired, WaiveUnrealizedLoss};

type Id = [u8; 20];

const PRIVATE: u32 = 0x0001_0000;

/// What overflows in the sums of a payment out is `tecPATH_DRY`.
fn dry(r: TxResult) -> TxResult {
    if r == TxResult::TefException { TxResult::PathDry } else { r }
}

/// The shares of the equity and of each class.
fn shares(v: &Value) -> Vec<Token> {
    token_of(v, "ShareMPTID").into_iter().chain(tranches(v).iter().filter_map(|t| token_of(t, "ShareMPTID"))).collect()
}

fn issuance(sb: &Sandbox, share: &Token) -> Option<Value> {
    json_at(sb, &keylet::mpt_issuance_key(share))
}

pub(super) fn outstanding(sb: &Sandbox, share: &Token) -> u64 {
    issuance(sb, share).map_or(0, |i| dec_field(&i, "OutstandingAmount"))
}

/// `isSoleHolderOfVault`: every class that has shares out is this account's alone.
fn sole_holder(sb: &Sandbox, id: &Id, v: &Value) -> bool {
    let mut out = shares(v).into_iter().filter_map(|s| issuance(sb, &s)).filter(|i| dec_field(i, "OutstandingAmount") != 0).peekable();
    out.peek().is_some() && out.all(|i| vh::is_sole_shareholder(sb, id, &i))
}

/// `isOnlyClassOutstanding`.
fn only_class(sb: &Sandbox, v: &Value, share: &Token) -> bool {
    shares(v).iter().all(|s| s == share || outstanding(sb, s) == 0)
}

/// What a payment out is worked out with: the class it is of, and whether the vault's loss is waived.
struct Deal {
    asset: HeldAsset,
    share: Token,
    class: Option<usize>,
    out: u64,
    /// `classTotalForWithdrawal`.
    worth: Number,
    /// `struckPriceInForce`.
    price: Option<Number>,
}

impl Deal {
    fn new(tx: &TxFields, sb: &Sandbox, k: &Hash256, v: &Value, waive: bool) -> Said<Deal> {
        let (share, class) = class_of(v, tx).ok_or(TxResult::TecInternal)?;
        let mut worth = net(sb, k, v)?;
        if !waive {
            worth = NEAR.sub(worth, number_field(v, "LossUnrealized"))?;
        }
        let classes = has(v, "Tranches");
        if classes {
            worth = class_worth(sb, v, class, worth)?;
        }
        let price = if classes || waive { None } else { struck(sb, v, "StruckPrice") };
        Ok(Deal { asset: asset(v)?, share, class, out: outstanding(sb, &share), worth, price })
    }

    fn shares(&self, n: u64) -> Amount {
        Amount { asset: HeldAsset::Mpt(self.share), negative: false, mantissa: n, exponent: 0 }
    }

    /// `sharesToAssetsWithdraw`.
    fn assets_of(&self, shares: &Amount) -> Said<Amount> {
        let n = match self.price {
            Some(p) => NEAR.mul(shares.number(), p)?,
            None if self.worth <= ZERO => return Ok(Amount::zero(self.asset)),
            None => NEAR.div(NEAR.mul(self.worth, shares.number())?, whole(self.out))?,
        };
        sum(self.asset, n, NEAR)
    }

    /// `assetsToSharesWithdraw`.
    fn shares_of(&self, assets: &Amount, truncate: bool) -> Said<Amount> {
        let n = match self.price {
            Some(p) => NEAR.div(assets.number(), p)?,
            None if self.worth <= ZERO => return Ok(self.shares(0)),
            None => NEAR.div(NEAR.mul(whole(self.out), assets.number())?, self.worth)?,
        };
        sum(HeldAsset::Mpt(self.share), if truncate { n.truncate() } else { n }, NEAR)
    }
}

/// `clampVaultOutflow`: what the vault's sum can show of so much less.
fn clamped_out(v: &Value, a: &Amount) -> Said<Amount> {
    if !on_grid_now(v) {
        return vh::clamp_to_assets_total_scale(v, &a.negated(), Rounding::ToNearest).map_err(|_| TxResult::TefException)?;
    }
    if a.integral() {
        return Ok(*a);
    }
    let scale = grid_after(v, number_field(v, "AssetsAvailable"), a.number().negated())?;
    let a = round_to_scale(*a, scale, Rounding::TowardsZero).map_err(|_| TxResult::TefException)?;
    if a.is_zero() || a.negative { Err(TxResult::PrecisionLoss) } else { Ok(a) }
}

/// `checkDebitNotDust`: so much less has to show.
fn no_dust(v: &Value, a: &Amount) -> Step {
    let of = if on_grid_now(v) { number_field(v, "AssetsAvailable") } else { total(v)? };
    let dust = vh::debit_is_non_zero_dust(a.asset, of, a.number(), Rounding::ToNearest).map_err(|_| TxResult::PathDry)?;
    no(dust, TxResult::PrecisionLoss)
}

/// `reduceTrancheClaim`.
fn less_owed(v: &mut Value, class: usize, redeemed: u64, out: u64) -> Step {
    let mut all = tranches(v);
    for f in ["PrincipalOutstanding", "InterestAccrued"] {
        let n = number_field(&all[class], f);
        let left = if redeemed >= out { ZERO } else { NEAR.sub(n, NEAR.div(NEAR.mul(n, whole(redeemed))?, whole(out))?)? };
        put(&mut all[class], f, left);
    }
    put_tranches(v, &all);
    Ok(())
}

// ---- withdraw -------------------------------------------------------------------------------------------------------

fn waived(sb: &Sandbox, id: &Id, v: &Value, share: &Token) -> bool {
    match issuance(sb, share) {
        _ if has(v, "Tranches") => enabled(sb, "fixCleanup3_2_0") && sole_holder(sb, id, v),
        Some(i) => should_waive_withdrawal(sb, id, &i) == WaiveUnrealizedLoss::Yes,
        None => false,
    }
}

pub(crate) fn withdraw_preclaim(tx: &TxFields, sb: &Sandbox) -> TxResult {
    told(may_withdraw(tx, sb))
}

fn may_withdraw(tx: &TxFields, sb: &Sandbox) -> Step {
    let me = tx.account;
    let (k, v) = named(tx, sb)?;
    let fix = |name| enabled(sb, name);
    no(fix("LendingProtocolV1_1") && vh::vault_phase(sb, &v) == VaultPhase::Investment, TxResult::TooSoon)?;
    no(!deals_now(sb, &v), TxResult::TooSoon)?;
    no(managers::has_role(sb, &k, &me), TxResult::NoPermission)?;
    managers::marks(sb, &k, &v)?;
    let a = amount(&tx.fields, "Amount").ok_or(TxResult::Malformed)?;
    let (asset, pool) = (asset(&v)?, pool(&v)?);
    let (share, _) = class_of(&v, tx).ok_or(TxResult::WrongAsset)?;
    let of_shares = a.asset == HeldAsset::Mpt(share);
    no(a.asset != asset && !of_shares, TxResult::WrongAsset)?;
    let to = withdraw_destination(tx).ok_or(TxResult::TefInternal)?;
    step(holding::can_transfer_waive(sb, &asset, &pool, &to, fix("fixCleanup3_2_0")))?;
    no(u32_of(&v, "WithdrawalPolicy") != Some(1), TxResult::TefInternal)?;
    step(credentials_valid(sb, tx, &me))?;
    let fix340 = fix("fixCleanup3_4_0");
    no(fix340 && crate::tx::misc::is_pseudo_account(sb, &to), TxResult::TecPseudoAccount)?;
    if fix("fixCleanup3_1_3") && of_shares {
        let deal = Deal::new(tx, sb, &k, &v, waived(sb, &me, &v, &share)).map_err(dry)?;
        let paid = deal.assets_of(&a).map_err(dry)?;
        let paid = holding::subtract_transfer_fee(&paid, withdrawal_transfer_rate(sb, &me, &to, &asset)).map_err(|_| TxResult::PathDry)?;
        let ids = holding::credential_ids(tx);
        step(holding::can_withdraw(sb, &me, &to, &paid, has(&tx.fields, "DestinationTag"), ids.as_deref()))?;
    } else {
        step(holding::can_withdraw_tx(sb, tx))?;
    }
    let auth = if me == to { AuthType::WeakAuth } else { AuthType::StrongAuth };
    step(holding::require_auth(sb, &asset, &to, auth))?;
    if fix340 && me == to && !holding::holding_exists(sb, &to, &asset) {
        step(holding::can_add_holding(sb, &asset))?;
    }
    if fix340 && flags(&v) & PRIVATE != 0 && to != me && to != issuer(&asset) {
        let i = issuance(sb, &share).ok_or(TxResult::TefInternal)?;
        step(check_vault_domain(sb, &i, &me, SuppressExpired::No))?;
        step(check_vault_domain(sb, &i, &to, SuppressExpired::No))?;
    }
    if fix("fixCleanup3_3_0") {
        return step(holding::check_withdraw_freeze(sb, &pool, &me, &to, &asset));
    }
    step(holding::check_frozen(sb, &to, &asset))?;
    step(holding::check_frozen(sb, &me, &HeldAsset::Mpt(share)))
}

pub(crate) fn withdraw(tx: &TxFields, sb: &mut Sandbox) -> TxResult {
    told(withdrawn(tx, sb))
}

fn withdrawn(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let me = tx.account;
    let fix340 = enabled(sb, "fixCleanup3_4_0");
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    let (k, mut v) = named(tx, sb)?;
    let (asset, pool) = (asset(&v)?, pool(&v)?);
    let (share, class) = class_of(&v, tx).ok_or(TxResult::TecInternal)?;
    let asked = amount(&tx.fields, "Amount").ok_or(TxResult::Malformed)?;
    let to = withdraw_destination(tx).ok_or(TxResult::TefInternal)?;
    let rate = withdrawal_transfer_rate(sb, &me, &to, &asset);
    let classes = has(&v, "Tranches");
    if !classes {
        strike(sb, &k, &mut v, outstanding(sb, &share))?;
    }
    let waive = waived(sb, &me, &v, &share);
    let mut before = Vec::new();
    if classes {
        settle_classes(sb, &mut v)?;
        before = margins(sb, &v)?;
    }
    let deal = Deal::new(tx, sb, &k, &v, waive)?;
    let of_shares = asked.asset != asset;
    let redeemed = if of_shares {
        asked
    } else {
        let gross = holding::add_transfer_fee(&asked, rate).map_err(|_| TxResult::PathDry)?;
        let n = deal.shares_of(&gross, fix340).map_err(dry)?;
        no(n.is_zero(), TxResult::PrecisionLoss)?;
        n
    };
    let mut paid = deal.assets_of(&redeemed).map_err(dry)?;
    let last = redeemed.mantissa == deal.out && only_class(sb, &v, &share);
    no(last && on_grid_now(&v) && !number_field(&v, "AssetsDeployed").is_zero(), TxResult::HasObligations)?;
    let free = number_field(&v, "AssetsAvailable");
    if fix340 && !last {
        no(of_shares && paid.is_zero() && !deal.worth.is_zero(), TxResult::PrecisionLoss)?;
        no_dust(&v, &paid)?;
    }
    let held = holding::account_holds(sb, &me, &redeemed.asset, !enabled(sb, "fixCleanup3_3_0"), false);
    no(held.mantissa < redeemed.mantissa, TxResult::InsufficientFunds)?;
    if fix340 && !last && !paid.is_zero() {
        no(free < paid.number(), TxResult::InsufficientFunds)?;
        paid = clamped_out(&v, &paid).map_err(dry)?;
    }
    no(free < paid.number(), TxResult::InsufficientFunds)?;
    let all = enabled(sb, "fixCleanup3_2_0") && last;
    if all {
        no(!number_field(&v, "LossUnrealized").is_zero(), TxResult::TefInternal)?;
        paid = sum(asset, free, NEAR)?;
    }
    let fee_rate = u32_of(&v, "RedemptionFee").unwrap_or(0);
    let token = json_at(sb, &keylet::mptoken_key(&keylet::mpt_issuance_key(&share), &me));
    let early = u32_of(&v, "RedemptionPeriod").unwrap_or(0) == 0 || now(sb) < token.and_then(|t| u32_of(&t, "RedemptionAfter")).unwrap_or(0);
    if !all && !waive && fee_rate != 0 && early {
        let n = part(paid.number(), fee_rate, NEAR)?;
        let n = round_to_asset(asset, n, scale_of(paid.number(), asset, NEAR)?, Rounding::Upward).map_err(|_| TxResult::TefException)?;
        let fee = sum(asset, n, NEAR)?;
        if fee.number() < paid.number() {
            paid = less(&paid, &fee)?;
            if fix340 {
                paid = clamped_out(&v, &paid)?;
            }
        }
    }
    let delivered = holding::subtract_transfer_fee(&paid, rate).map_err(|_| TxResult::TefException)?;
    no(!paid.is_zero() && delivered.is_zero(), TxResult::PrecisionLoss)?;
    if all && !on_grid_now(&v) {
        put(&mut v, "AssetsTotal", ZERO);
        put(&mut v, "AssetsAvailable", ZERO);
    } else {
        coupons::vault_cash(&mut v, &paid.negated())?;
    }
    if let Some(i) = class {
        less_owed(&mut v, i, redeemed.mantissa, deal.out)?;
    }
    if classes {
        let equity_gone = class.is_none() && redeemed.mantissa == deal.out;
        no(equity_gone && !only_class(sb, &v, &share), COVERAGE)?;
        no(uncovered(sb, &v, &before)?, COVERAGE)?;
    }
    step(holding::account_send(sb, &me, &pool, &redeemed, true))?;
    if account(&v, "Owner") != Some(me) {
        gone(holding::remove_empty_holding(sb, &me, &redeemed.asset))?;
    }
    keep(sb, k, &mut v, asset)?;
    step(holding::do_withdraw_split(sb, tx, &me, &to, &pool, prior, &delivered, &paid))
}

/// An emptied holding goes; one that something still leans on stays.
fn gone(r: TxResult) -> Step {
    if r == TxResult::HasObligations { Ok(()) } else { step(r) }
}

// ---- claw back ------------------------------------------------------------------------------------------------------

/// `clawbackAmount`: all of what the one who asks may take, if it does not say how much.
fn clawed(tx: &TxFields, v: &Value) -> Said<Amount> {
    let equity = token_of(v, "ShareMPTID").ok_or(TxResult::TefInternal)?;
    let mine = account(v, "Owner") == Some(tx.account);
    let all = if mine { HeldAsset::Mpt(equity) } else { asset(v)? };
    Ok(amount(&tx.fields, "Amount").unwrap_or(Amount::zero(all)))
}

pub(crate) fn clawback_preclaim(tx: &TxFields, sb: &Sandbox) -> TxResult {
    told(may_claw_back(tx, sb))
}

fn may_claw_back(tx: &TxFields, sb: &Sandbox) -> Step {
    const CAN_CLAWBACK: u32 = 0x40;
    const LINES_CLAWBACK: u32 = 0x8000_0000;
    const NO_FREEZE: u32 = 0x0020_0000;
    let denied = TxResult::NoPermission;
    let (k, v) = named(tx, sb)?;
    let asset = asset(&v)?;
    let holder = account(&tx.fields, "Holder").ok_or(TxResult::Malformed)?;
    let (share, _) = class_of(&v, tx).ok_or(TxResult::WrongAsset)?;
    let i = issuance(sb, &share).ok_or(TxResult::TefInternal)?;
    no(enabled(sb, "fixCleanup3_5_0") && root(sb, &holder).is_none(), TxResult::NoAccount)?;
    no(enabled(sb, "fixCleanup3_4_0") && crate::tx::misc::is_pseudo_account(sb, &holder), TxResult::TecPseudoAccount)?;
    managers::marks(sb, &k, &v)?;
    let owner = account(&v, "Owner");
    no(!has(&tx.fields, "Amount") && asset != HeldAsset::Xrp && Some(issuer(&asset)) == owner, TxResult::WrongAsset)?;
    let a = clawed(tx, &v)?;
    if a.asset == HeldAsset::Mpt(share) {
        no(owner != Some(tx.account), denied)?;
        let empty = number_field(&v, "AssetsTotal").is_zero() && number_field(&v, "AssetsAvailable").is_zero();
        no(dec_field(&i, "OutstandingAmount") == 0 || !empty, denied)?;
        return no(!a.is_zero() && a != holding::account_holds(sb, &holder, &a.asset, false, false), TxResult::LimitExceeded);
    }
    no(a.asset != asset, TxResult::WrongAsset)?;
    no(asset == HeldAsset::Xrp || tx.account != issuer(&asset) || tx.account == holder, denied)?;
    match &asset {
        HeldAsset::Mpt(id) => {
            let i = issuance(sb, id).ok_or(TxResult::ObjectNotFound)?;
            no(flags(&i) & CAN_CLAWBACK == 0, denied)
        }
        _ => {
            let r = root(sb, &tx.account).ok_or(TxResult::TefInternal)?;
            no(flags(&r) & LINES_CLAWBACK == 0 || flags(&r) & NO_FREEZE != 0, denied)
        }
    }
}

/// `assetsToClawback`: the assets that come back, and the shares that go for them.
fn taken(tx: &TxFields, sb: &Sandbox, k: &Hash256, v: &Value, holder: &Id, a: &Amount) -> Said<(Amount, Amount)> {
    let fix340 = enabled(sb, "fixCleanup3_4_0");
    let (share, _) = class_of(v, tx).ok_or(TxResult::TecInternal)?;
    let i = issuance(sb, &share).ok_or(TxResult::TefInternal)?;
    let sole = if has(v, "Tranches") { sole_holder(sb, holder, v) } else { vh::is_sole_shareholder(sb, holder, &i) };
    let waive = fix340 && sole;
    let deal = Deal::new(tx, sb, k, v, waive)?;
    let mut shares = if !a.is_zero() {
        deal.shares_of(a, fix340)?
    } else if waive {
        deal.shares(deal.out)
    } else {
        holding::account_holds(sb, holder, &HeldAsset::Mpt(share), false, false)
    };
    let mut assets = deal.assets_of(&shares)?;
    let free = number_field(v, "AssetsAvailable");
    if assets.number() > free {
        assets = sum(deal.asset, free, NEAR)?;
        shares = deal.shares_of(&assets, true)?;
        assets = deal.assets_of(&shares)?;
        no(assets.number() > free, TxResult::TecInternal)?;
    }
    let last = shares.mantissa == deal.out && only_class(sb, v, &share);
    no(on_grid_now(v) && last && !number_field(v, "AssetsDeployed").is_zero(), TxResult::HasObligations)?;
    if fix340 && !assets.is_zero() {
        assets = clamped_out(v, &assets)?;
    }
    Ok((assets, shares))
}

pub(crate) fn clawback(tx: &TxFields, sb: &mut Sandbox) -> TxResult {
    told(clawed_back(tx, sb))
}

fn clawed_back(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (k, mut v) = named(tx, sb)?;
    let (asset, pool) = (asset(&v)?, pool(&v)?);
    let holder = account(&tx.fields, "Holder").ok_or(TxResult::Malformed)?;
    let (share, class) = class_of(&v, tx).ok_or(TxResult::TecInternal)?;
    let a = clawed(tx, &v)?;
    let out = outstanding(sb, &share);
    if has(&v, "Tranches") {
        settle_classes(sb, &mut v)?;
    }
    let owner = account(&v, "Owner");
    let (assets, shares) = if owner == Some(tx.account) && a.asset == HeldAsset::Mpt(share) {
        (Amount::zero(asset), holding::account_holds(sb, &holder, &a.asset, false, false))
    } else {
        taken(tx, sb, &k, &v, &holder, &a).map_err(dry)?
    };
    no(shares.is_zero(), TxResult::PrecisionLoss)?;
    if enabled(sb, "fixCleanup3_4_0") {
        no_dust(&v, &assets)?;
    }
    coupons::vault_cash(&mut v, &assets.negated())?;
    if let Some(i) = class {
        less_owed(&mut v, i, shares.mantissa, out)?;
    }
    step(holding::account_send(sb, &holder, &pool, &shares, true))?;
    if owner != Some(holder) {
        gone(holding::remove_empty_holding(sb, &holder, &shares.asset))?;
    }
    if !assets.is_zero() {
        step(holding::account_send(sb, &pool, &tx.account, &assets, true))?;
        no(holding::account_holds(sb, &pool, &asset, false, false).number() < ZERO, TxResult::TefInternal)?;
    }
    keep(sb, k, &mut v, asset)
}

// ---- the end --------------------------------------------------------------------------------------------------------

/// What `VaultDelete::preclaim` asks more on AlphaNet: no manager, and no shares of a class out.
pub(crate) fn may_delete(sb: &Sandbox, k: &Hash256, v: &Value) -> TxResult {
    let managed = enabled(sb, "ManagedVault") && sb.exists(&managers::manager_key(k));
    let busy = !total(v).is_ok_and(|n| n.is_zero()) || managed || shares(v).iter().any(|s| outstanding(sb, s) != 0);
    told(no(busy, TxResult::HasObligations))
}

/// The classes' shares go with the vault.
pub(crate) fn delete_classes(sb: &mut Sandbox, v: &Value, owner: &Id, pool: &Id) -> TxResult {
    told(classes_deleted(sb, v, owner, pool))
}

fn classes_deleted(sb: &mut Sandbox, v: &Value, owner: &Id, pool: &Id) -> Step {
    for share in tranches(v).iter().filter_map(|t| token_of(t, "ShareMPTID")) {
        let k = keylet::mpt_issuance_key(&share);
        let i = json_at(sb, &k).ok_or(TxResult::TefInternal)?;
        if sb.exists(&keylet::mptoken_key(&k, owner)) {
            step(holding::remove_empty_holding(sb, owner, &HeldAsset::Mpt(share)))?;
        }
        crate::ledger::directory::owner_dir_remove(sb, pool, &k, page(&i, "OwnerNode"), false);
        holding::decrease_owner_count_for_object(sb, pool, &i, 1);
        sb.delete(k);
    }
    Ok(())
}
