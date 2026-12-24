//! What a loan is secured by (amendment `LoanCollateral`): the asset a broker lends on, its price by oracles, margin calls, liquidation,
//! and what is left to be recovered after a default. `LendingHelpers.cpp`.
//!
//! The collateral lies with the broker's own account. If it is of the vault's asset, it shares that account's line with the broker's cover,
//! and what comes and goes is counted by what the line gained and lost (`loanLineSend`).
//!
//! Not here: loans that lease an account (`AccountLeasing`, off on AlphaNet), and vaults that count interest as it is earned (accounting
//! method 2, which no vault can have where `LendingProtocolV1_2` is on).

use super::vaults::{asset, base, change, credit, grid, on_grid_now, part, pool, put, scale_of, sum, Change};
use super::*;
use crate::tx::loan_math::{self as lm, LoanPaymentParts, LoanRules};
use crate::tx::st_number::{number_field, round_to_asset, round_to_scale};

pub(super) type Id = [u8; 20];
pub(super) const DEFAULTED: u32 = 0x0001_0000;
pub(super) const TOO_LITTLE: TxResult = TxResult::Own("tecINSUFFICIENT_COLLATERAL");
pub(super) const STALE: TxResult = TxResult::Own("tecSTALE_PRICE");
/// Seconds from the clock of the world to the ledger's.
const EPOCH: i64 = 946_684_800;

/// A result of the loan arithmetic: what throws in xrpld is `tefEXCEPTION`.
pub(super) fn math<T>(r: lm::M<T>) -> Said<T> {
    r.map_err(|_| TxResult::TefException)
}

/// What a broker lends on.
pub(super) fn secured_by(broker: &Value) -> Option<HeldAsset> {
    crate::tx::mpt::parse_asset(broker.get("CollateralAsset")?)
}

pub(super) fn none_of(asset: HeldAsset) -> Amount {
    Amount { asset, negative: false, mantissa: 0, exponent: 0 }
}

pub(super) fn some(a: &Amount) -> bool {
    !a.is_zero() && !a.negative
}

/// The collateral of a loan, if there is any.
pub(super) fn held(loan: &Value) -> Option<Amount> {
    amount(loan, "CollateralAmount").filter(some)
}

fn hold(loan: &mut Value, a: &Amount) {
    loan["CollateralAmount"] = a.to_json();
}

/// `loanCoverSharesCollateralLine`.
pub(super) fn shares_line(broker: &Value, asset: HeldAsset) -> bool {
    matches!(asset, HeldAsset::Iou { .. }) && secured_by(broker) == Some(asset)
}

/// `loanAdjustCover`.
pub(super) fn cover_by(broker: &mut Value, asset: HeldAsset, by: Number) -> Step {
    let was = number_field(broker, "CoverAvailable");
    let then = if shares_line(broker, asset) { sum(asset, DOWN.add(was, by)?, DOWN)?.number() } else { NEAR.add(was, by)? };
    put(broker, "CoverAvailable", then);
    Ok(())
}

// ---- what moves on a line, to its last digit ------------------------------------------------------------------------

/// `loanLineBalance`: the account's balance as the entry has it.
pub(super) fn on_line(sb: &Sandbox, id: &Id, asset: HeldAsset) -> Amount {
    match asset {
        HeldAsset::Xrp => Amount { mantissa: balance(sb, id), ..none_of(asset) },
        _ => holding::account_holds(sb, id, &asset, false, false),
    }
}

/// The exponent of an amount: of an issued currency's nothing, the least there is.
pub(super) fn digit(a: &Amount) -> i32 {
    if a.is_zero() && !a.integral() { -100 } else { a.exponent }
}

pub(super) fn cut(a: &Amount, digit: i32) -> Said<Amount> {
    round_to_scale(*a, digit, Rounding::Downward).map_err(|_| TxResult::TefException)
}

/// `loanLandingSends`: so much more on a balance, in two parts of which the second is what the first left out by its digits.
fn landing(asset: HeldAsset, on: Number, more: Number) -> Said<(Amount, Amount)> {
    let target = sum(asset, DOWN.add(on, more)?, DOWN)?.number();
    let first = sum(asset, DOWN.sub(target, on)?, DOWN)?;
    let landed = sum(asset, NEAR.add(on, first.number())?, NEAR)?.number();
    Ok((first, sum(asset, NEAR.sub(target, landed)?, NEAR)?))
}

/// `loanLineMoveAmount`: how much of it the line of `id` would gain or lose.
pub(super) fn would_move(sb: &Sandbox, id: &Id, a: &Amount, to_it: bool) -> Said<Number> {
    if a.integral() {
        return Ok(a.number());
    }
    let line = on_line(sb, id, a.asset);
    if !to_it {
        return Ok(cut(a, digit(&line))?.number());
    }
    DOWN.sub(sum(a.asset, DOWN.add(line.number(), a.number())?, DOWN)?.number(), line.number())
}

/// `loanLineSend`: sent to or from `id` by `send`, in parts its line can hold; what the line gained or lost.
pub(super) fn send_on_line(sb: &mut Sandbox, id: &Id, a: &Amount, to_it: bool, mut send: impl FnMut(&mut Sandbox, &Amount) -> Step) -> Said<Number> {
    if a.integral() {
        if some(a) {
            send(sb, a)?;
        }
        return Ok(a.number());
    }
    let before = on_line(sb, id, a.asset);
    let (first, rest) = if to_it { landing(a.asset, before.number(), a.number())? } else { (cut(a, digit(&before))?, none_of(a.asset)) };
    for part in [first, rest].iter().filter(|p| some(p)) {
        send(sb, part)?;
    }
    let after = on_line(sb, id, a.asset).number();
    if to_it { DOWN.sub(after, before.number()) } else { UP.sub(before.number(), after) }
}

/// The same between two accounts, without the issuer's fee.
pub(super) fn move_line(sb: &mut Sandbox, id: &Id, other: &Id, a: &Amount, to_it: bool) -> Said<Number> {
    let (from, to) = if to_it { (*other, *id) } else { (*id, *other) };
    send_on_line(sb, id, a, to_it, |sb, part| step(holding::account_send(sb, &from, &to, part, true)))
}

// ---- its price and the loan against it ------------------------------------------------------------------------------

/// `collateralPrice`: the lower and the higher of the middle prices, of one unit of collateral in units of the vault's asset.
pub(super) fn price(sb: &Sandbox, broker: &Value, vault_asset: HeldAsset) -> Said<(Number, Number)> {
    let of = secured_by(broker).ok_or(TxResult::TecInternal)?;
    if of == vault_asset {
        return Ok((int(1), int(1)));
    }
    let code = |a: HeldAsset| match a {
        HeldAsset::Xrp => Ok([0; 20]),
        HeldAsset::Iou { currency, .. } => Ok(currency),
        HeldAsset::Mpt(_) => Err(TxResult::TecInternal),
    };
    let pair = (code(of)?, code(vault_asset)?);
    let drops = int(1_000_000);
    let unit = match (of, vault_asset) {
        (HeldAsset::Xrp, _) => NEAR.div(int(1), drops)?,
        (_, HeldAsset::Xrp) => drops,
        _ => int(1),
    };
    let oldest = i64::from(now(sb)) + EPOCH - i64::from(u32_of(broker, "PriceMaxAge").unwrap_or(0));
    let listed = broker["PriceOracles"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut all = Vec::new();
    for o in listed.iter().filter_map(|o| oracle(sb, o)).filter(|o| i64::from(u32_of(o, "LastUpdateTime").unwrap_or(0)) >= oldest) {
        let Some((n, scale)) = prices(&o, pair).find_map(|p| Some((u64::from_str_radix(p["AssetPrice"].as_str()?, 16).ok().filter(|n| *n != 0)?, u32_of(p, "Scale").unwrap_or(0)))) else {
            continue;
        };
        let plain = HeldAsset::Iou { currency: [1; 20], issuer: [1; 20] };
        let quote = Amount::new(plain, u128::from(n), -(scale as i32), false, Rounding::ToNearest).map_err(|_| TxResult::TefException)?;
        all.push(NEAR.mul(quote.number(), unit)?);
    }
    no(all.len() < listed.len() / 2 + 1, STALE)?;
    all.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    Ok((all[(all.len() - 1) / 2], all[all.len() / 2]))
}

/// The oracle a list names.
pub(super) fn oracle(sb: &Sandbox, listed: &Value) -> Option<Value> {
    let o = &listed["PriceOracle"];
    read(sb, &keylet::oracle_key(&account(o, "Owner")?, u32_of(o, "OracleDocumentID")?), "Oracle")
}

/// Its prices for this pair of currencies.
pub(super) fn prices(oracle: &Value, pair: ([u8; 20], [u8; 20])) -> impl Iterator<Item = &Value> {
    let series = oracle["PriceDataSeries"].as_array().map(Vec::as_slice).unwrap_or_default();
    series.iter().map(|p| &p["PriceData"]).filter(move |p| code20(&p["BaseAsset"]).zip(code20(&p["QuoteAsset"])) == Some(pair))
}

/// `loanCollateralDebt`.
pub(super) fn debt(sb: &Sandbox, loan: &Value, broker: &Value, asset: HeldAsset) -> Said<Number> {
    math(lm::collateral_debt(&LoanRules::of(sb), now(sb), asset, loan, broker))
}

/// `loanLTVAbove`: whether the debt is more than this share of what the collateral is worth.
pub(super) fn above(debt: Number, held: Number, price: Number, broker: &Value, level: &str) -> Said<bool> {
    let worth = NEAR.mul(held, price)?;
    let level = part(int(1), u32_of(broker, level).unwrap_or(0), NEAR)?;
    Ok(worth <= ZERO || NEAR.div(debt, worth)? > level)
}

/// `loanMarginCallExpired`.
pub(super) fn call_over(sb: &Sandbox, loan: &Value, broker: &Value, debt: Number, price: Number) -> Said<bool> {
    let Some(called) = u32_of(loan, "MarginCallTime") else { return Ok(false) };
    let until = u64::from(called) + u64::from(u32_of(broker, "MarginCallPeriod").unwrap_or(0));
    Ok(u64::from(now(sb)) >= until && above(debt, held(loan).map_or(ZERO, |a| a.number()), price, broker, "LTVMaintenance")?)
}

fn uncalled(loan: &mut Value) {
    if let Some(all) = loan.as_object_mut() {
        all.remove("MarginCallTime");
    }
}

/// `clearMarginCallIfCured`.
pub(super) fn cured(sb: &Sandbox, loan: &mut Value, broker: &Value, asset: HeldAsset) -> Step {
    if !has(loan, "MarginCallTime") {
        return Ok(());
    }
    if u32_of(loan, "PaymentRemaining").unwrap_or(0) == 0 {
        uncalled(loan);
        return Ok(());
    }
    let Some(held) = held(loan) else {
        uncalled(loan);
        return Ok(());
    };
    let Ok((_, high)) = price(sb, broker, asset) else { return Ok(()) };
    if !above(debt(sb, loan, broker, asset)?, held.number(), high, broker, "LTVMaintenance")? {
        uncalled(loan);
    }
    Ok(())
}

// ---- it comes and goes ----------------------------------------------------------------------------------------------

/// `canPostCollateral`.
pub(super) fn can_post(sb: &Sandbox, who: &Id, broker: &Id, a: &Amount) -> Step {
    step(holding::can_transfer(sb, &a.asset, who, broker))?;
    step(holding::check_deposit_freeze(sb, who, broker, &a.asset))?;
    step(holding::require_auth(sb, &a.asset, who, AuthType::StrongAuth))?;
    let has = holding::account_holds_full(sb, who, &a.asset, true, true).map_err(|_| TxResult::TefException)?;
    no(has.number() < a.number(), TxResult::InsufficientFunds)
}

/// `canReturnCollateral`.
pub(super) fn can_return(sb: &Sandbox, broker: &Id, to: &Id, asset: HeldAsset) -> Step {
    step(holding::can_transfer(sb, &asset, broker, to))?;
    step(holding::check_withdraw_freeze(sb, broker, to, to, &asset))?;
    step(holding::require_auth(sb, &asset, to, AuthType::StrongAuth))
}

/// `loanCollateralTransfer`.
pub(super) fn transfer(sb: &mut Sandbox, loan: &mut Value, broker: &Value, other: &Id, a: &Amount, to_loan: bool) -> Step {
    let has = held(loan).unwrap_or(none_of(a.asset));
    no(!to_loan && has.number() < a.number(), TxResult::TecInternal)?;
    let moved = move_line(sb, &pool(broker)?, other, a, to_loan)?;
    let then = if to_loan {
        sum(a.asset, DOWN.add(has.number(), moved)?, DOWN)?
    } else if a.number() == has.number() {
        none_of(a.asset)
    } else {
        sum(a.asset, DOWN.sub(has.number(), moved)?, DOWN)?
    };
    hold(loan, &then);
    Ok(())
}

/// `loanReturnCollateral`: all of it to the borrower, if they can have it.
pub(super) fn give_back(sb: &mut Sandbox, loan: &mut Value, broker: &Value) -> Step {
    let Some(all) = held(loan) else { return Ok(()) };
    let borrower = account(loan, "Borrower").ok_or(TxResult::TefBadLedger)?;
    if can_return(sb, &pool(broker)?, &borrower, all.asset).is_err() {
        return Ok(());
    }
    transfer(sb, loan, broker, &borrower, &all, false)
}

/// `loanSettleSetOffRemainder`: what is left of collateral that paid the loan itself.
pub(super) fn left_over(sb: &mut Sandbox, loan: &mut Value, broker: &mut Value, left: Number, to_cover: bool) -> Step {
    let asset = amount(loan, "CollateralAmount").ok_or(TxResult::TefBadLedger)?.asset;
    if to_cover {
        cover_by(broker, asset, left)?;
        hold(loan, &none_of(asset));
        return Ok(());
    }
    hold(loan, &sum(asset, most(left, ZERO), DOWN)?);
    give_back(sb, loan, broker)
}

// ---- liquidation ----------------------------------------------------------------------------------------------------

/// `LoanLiquidation`.
pub(super) struct Terms {
    pub repay: Number,
    pub seized: Amount,
    pub price: Number,
    pub past_due: bool,
}

/// `liquidationSeizureFloor`: the collateral that so much repaid is worth, with the bonus; `None` if the asset cannot say it.
fn worth_of(broker: &Value, of: HeldAsset, price: Number, repaid: Number) -> Said<Option<Amount>> {
    let bonus = i64::from(u32_of(broker, "LiquidationBonus").unwrap_or(0));
    let n = NEAR.div(NEAR.div(NEAR.mul(repaid, int(UNITY + bonus))?, int(UNITY))?, price)?;
    if holding::is_representable(&of, n) { sum(of, n, DOWN).map(Some) } else { Ok(None) }
}

/// `loanLiquidationSeizure`.
pub(super) fn seizure(loan: &Value, broker: &Value, price: Number, repaid: Number) -> Said<Amount> {
    let all = amount(loan, "CollateralAmount").ok_or(TxResult::TefBadLedger)?;
    let worth = worth_of(broker, all.asset, price, repaid)?;
    Ok(worth.filter(|w| w.number() < all.number()).unwrap_or(all))
}

/// `vaultCreditCeiling`.
fn credited_up(vault: &Value, n: Number) -> Said<Number> {
    let asset = asset(vault)?;
    let up = |n, at| round_to_asset(asset, n, at, Rounding::Upward).map_err(|_| TxResult::TefException);
    if !on_grid_now(vault) {
        return up(n, grid(vault)?);
    }
    if !matches!(asset, HeldAsset::Iou { .. }) {
        return Ok(sum(asset, n, UP)?.number());
    }
    let was = number_field(vault, "AssetsAvailable");
    let then = UP.add(was, n)?;
    let at = if then.is_zero() { base(vault)? } else { base(vault)?.max(scale_of(then, asset, UP)?) };
    Ok(sum(asset, UP.sub(up(then, at)?, was)?, UP)?.number())
}

/// `loanLiquidationTerms`: what somebody pays of a loan and gets for it.
pub(super) fn terms(sb: &Sandbox, loan: &Value, broker: &Value, vault: &Value, a: &Amount) -> Said<Terms> {
    let denied = TxResult::NoPermission;
    let asset = asset(vault)?;
    let of = secured_by(broker).filter(|of| *of != asset).ok_or(denied)?;
    let all = held(loan).ok_or(denied)?;
    let (_, high) = price(sb, broker, asset)?;
    let scale = lm::loan_scale_of(loan);
    let to_scale = |n, how| round_to_asset(asset, n, scale, how).map_err(|_| TxResult::TefException);
    let bonus = u32_of(broker, "LiquidationBonus").unwrap_or(0);
    let lost = flags(loan) & DEFAULTED != 0;
    let (cap, late_due, past_due) = if lost {
        let open = claims(loan)?;
        no(open <= ZERO, denied)?;
        (open, ZERO, false)
    } else {
        let s = math(lm::settlement(&LoanRules::of(sb), now(sb), asset, loan, broker))?;
        let date = |f| u64::from(u32_of(loan, f).unwrap_or(0));
        let past_grace = u64::from(now(sb)) > date("NextPaymentDueDate") + date("GracePeriod");
        let too_much = above(s.debt, all.number(), high, broker, "LTVLiquidation")?;
        no(!too_much && !past_grace && !call_over(sb, loan, broker, s.debt, high)?, denied)?;
        let mut cap = s.amount;
        if !past_grace {
            // `repayToHealth`: enough for the loan to be as safe as a new one.
            let level = u32_of(broker, "LTVInitial").unwrap_or(0);
            let worth = NEAR.mul(all.number(), high)?;
            let of_all = UNITY * UNITY;
            let short = NEAR.sub(s.debt, part(worth, level, NEAR)?)?;
            let n = NEAR.div(NEAR.mul(short, int(of_all))?, int(of_all - i64::from(level) * (UNITY + i64::from(bonus))))?;
            cap = least(cap, to_scale(n, Rounding::Upward)?);
        }
        (cap, s.late_due, s.past_due)
    };
    let mut repay = least(to_scale(a.number(), Rounding::TowardsZero)?, cap);
    let seized = match worth_of(broker, of, high, repay)?.filter(|w| w.number() <= all.number()) {
        Some(worth) => worth,
        None => {
            let n = NEAR.div(NEAR.mul(NEAR.mul(all.number(), high)?, int(UNITY))?, int(UNITY + i64::from(bonus)))?;
            repay = to_scale(n, Rounding::Upward)?;
            if lost {
                repay = credited_up(vault, repay)?;
            }
            all
        }
    };
    no(repay <= ZERO || repay < late_due, TxResult::InsufficientPayment)?;
    Ok(Terms { repay, seized, price: high, past_due })
}

/// `seizesDeliverMin`.
pub(super) fn enough(tx: &TxFields, sb: &Sandbox, broker: &Value, seized: &Amount) -> Step {
    let Some(least) = amount(&tx.fields, "DeliverMin") else { return Ok(()) };
    no(would_move(sb, &pool(broker)?, seized, false)? < least.number(), TxResult::PathPartial)
}

// ---- after a default ------------------------------------------------------------------------------------------------

/// `loanRecoveryClaims`: what the vault and the cover still miss.
pub(super) fn claims(loan: &Value) -> Said<Number> {
    NEAR.add(number_field(loan, "RecoveryVault"), number_field(loan, "RecoveryCover"))
}

pub(super) fn claim(loan: &mut Value, vault: Number, cover: Number) {
    crate::tx::st_number::set_number_field(loan, "RecoveryVault", vault, crate::tx::protocol::Soe::Required);
    crate::tx::st_number::set_number_field(loan, "RecoveryCover", cover, crate::tx::protocol::Soe::Required);
}

/// `setRecoveryClaims`.
pub(super) fn set_claims(loan: &mut Value, vault: Number, cover: Number) {
    uncalled(loan);
    if held(loan).is_some() {
        claim(loan, vault, cover);
    }
}

/// `LoanRecoveryCredits`.
pub(super) struct Recovered {
    to_vault: Amount,
    to_vault_rest: Amount,
    vault_claim: Number,
    to_cover: Number,
    cover_claim: Number,
    vault_repaid: bool,
    cover_repaid: bool,
}

/// `loanRecoveryCredits`.
pub(super) fn recovered(loan: &Value, vault: &Value, broker: &Value, repay: Number, digit: Option<i32>) -> Said<Recovered> {
    let asset = asset(vault)?;
    let (of_vault, of_cover) = (number_field(loan, "RecoveryVault"), number_field(loan, "RecoveryCover"));
    let mut raw = least(repay, of_vault);
    if let Some(d) = digit.filter(|_| matches!(asset, HeldAsset::Iou { .. })) {
        raw = round_to_asset(asset, raw, d, Rounding::Downward).map_err(|_| TxResult::TefException)?;
    }
    let (free, cover) = (number_field(vault, "AssetsAvailable"), number_field(broker, "CoverAvailable"));
    let on_grid = on_grid_now(vault);
    let (to_vault, to_vault_rest, vault_claim) = if on_grid {
        let n = credit(vault, free, raw)?;
        (sum(asset, n, NEAR)?, none_of(asset), n)
    } else {
        let n = round_to_asset(asset, raw, grid(vault)?, Rounding::Downward).map_err(|_| TxResult::TefException)?;
        let (first, rest) = landing(asset, free, n)?;
        (first, rest, n)
    };
    let vault_repaid = repay >= of_vault;
    let raw = if vault_repaid { least(NEAR.sub(repay, of_vault)?, of_cover) } else { ZERO };
    let (to_cover, cover_claim) = if on_grid {
        let n = credit(vault, cover, raw)?;
        (n, n)
    } else {
        let after = sum(asset, UP.sub(of_cover, raw)?, UP)?.number();
        let fall = NEAR.sub(of_cover, after)?;
        (DOWN.sub(sum(asset, DOWN.add(cover, fall)?, DOWN)?.number(), cover)?, fall)
    };
    let cover_repaid = vault_repaid && repay >= NEAR.add(of_vault, of_cover)?;
    Ok(Recovered { to_vault, to_vault_rest, vault_claim, to_cover, cover_claim, vault_repaid, cover_repaid })
}

impl Recovered {
    /// `recoverySends`.
    fn sends(&self) -> Said<(Amount, Amount)> {
        let asset = self.to_vault.asset;
        Ok((sum(asset, self.vault_claim, UP)?, sum(asset, self.to_cover, UP)?))
    }

    /// What the vault and the cover get, and at most what who pays it pays (`loanRecoveryPaid`).
    pub(super) fn credited(&self, sb: &Sandbox, vault: &Value, broker: &Value) -> Said<Number> {
        let (fall, cover) = self.sends()?;
        let paid = NEAR.add(would_move(sb, &pool(vault)?, &fall, true)?, would_move(sb, &pool(broker)?, &cover, true)?)?;
        let got = NEAR.add(NEAR.add(self.to_vault.number(), self.to_vault_rest.number())?, self.to_cover)?;
        Ok(least(paid, got))
    }
}

/// `loanMakeRecoveryPayment`: by somebody, or by the broker's own account out of collateral of the vault's asset.
pub(super) fn recover(sb: &mut Sandbox, loan: &mut Value, vault: &mut Value, broker: &mut Value, payer: &Id, by: &Recovered) -> Step {
    let asset = asset(vault)?;
    let (of_vault, of_cover) = (number_field(loan, "RecoveryVault"), number_field(loan, "RecoveryCover"));
    coupons::vault_cash(vault, &by.to_vault)?;
    if !by.to_vault_rest.is_zero() {
        for f in ["AssetsAvailable", "AssetsTotal"] {
            let n = sum(asset, number_field(vault, f), NEAR)?.number();
            put(vault, f, n);
        }
        coupons::vault_cash(vault, &by.to_vault_rest)?;
    }
    let left = |repaid, was, by| if repaid { Ok(ZERO) } else { NEAR.sub(was, by) };
    let cover_left = left(by.cover_repaid, of_cover, by.cover_claim)?;
    claim(loan, left(by.vault_repaid, of_vault, by.vault_claim)?, cover_left);
    let (me, pool) = (pool(broker)?, pool(vault)?);
    let (fall, cover) = by.sends()?;
    if *payer == me {
        let paid = move_line(sb, &me, &pool, &fall, false)?;
        cover_by(broker, asset, by.to_cover)?;
        let all = amount(loan, "CollateralAmount").ok_or(TxResult::TefBadLedger)?;
        let rest = DOWN.sub(DOWN.sub(all.number(), paid)?, by.to_cover)?;
        return left_over(sb, loan, broker, rest, !by.cover_repaid && cover_left > ZERO);
    }
    move_line(sb, &pool, payer, &fall, true)?;
    let paid = move_line(sb, &me, payer, &cover, true)?;
    cover_by(broker, asset, paid)?;
    if by.cover_repaid { give_back(sb, loan, broker) } else { Ok(()) }
}

/// The loss a loan in trouble is booked as, or no longer is.
pub(super) fn book_loss(vault: &mut Value, by: Number) -> Step {
    change(vault, &Change { loss: Some(by), ..Default::default() })
}

/// What a payment comes to for the vault and for the broker.
pub(super) fn paid_in(parts: &LoanPaymentParts) -> Said<Number> {
    NEAR.add(parts.principal_paid, parts.interest_paid)
}
