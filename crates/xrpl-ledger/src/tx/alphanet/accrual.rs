//! A vault that counts a loan's interest by the second (`sfAccountingMethod` 2, amendment `VaultContinuousAccrual`):
//! `LendingHelpers.cpp`, `accrueLoan` and `adjustAccrualRate`. The vault keeps the sum of its loans' rates, and one number that tells since
//! when; each loan keeps its own clock, and what it has earned and not been paid. A loan is settled before anything about it changes.
//!
//! A vault can be made so while `LendingProtocolV1_2` is off, and lends on afterwards.

use super::vaults::{asset as vault_asset, part, put, put_u, scheduled, sum};
use super::*;
use crate::tx::st_number::{number_field, round_to_asset};

/// `kVaultAccountingAccrual`.
const ACCRUAL: u32 = 2;
const YEAR: i64 = 365 * 24 * 60 * 60;
const IMPAIRED: u32 = 0x0002_0000;

/// `getAccountingMethod(vault) == kVaultAccountingAccrual`.
pub(crate) fn accrues(vault: &Value) -> bool {
    u32_of(vault, "AccountingMethod") == Some(ACCRUAL)
}

/// `continuous_accrual::loanVaultExposure`: with the principal, the interest that the books have already.
pub(crate) fn exposure(vault: &Value, loan: &Value) -> Said<Number> {
    let earned = floored(vault_asset(vault)?, loan, number_field(loan, "AccruedInterest"))?;
    NEAR.add(number_field(loan, "PrincipalOutstanding"), earned)
}

/// Down to the last digit that the loan's sums have.
fn floored(asset: HeldAsset, loan: &Value, n: Number) -> Said<Number> {
    let scale = loan["LoanScale"].as_i64().unwrap_or(0) as i32;
    round_to_asset(asset, n, scale, Rounding::Downward).map_err(|_| TxResult::TefException)
}

/// `loanAccrualRate`: what a loan brings its vault in a second.
pub(super) fn rate(loan: &Value, broker: &Value) -> Said<Number> {
    let (principal, yearly) = (number_field(loan, "PrincipalOutstanding"), u32_of(loan, "InterestRate").unwrap_or(0));
    if yearly == 0 || principal <= ZERO {
        return Ok(ZERO);
    }
    let interest = part(principal, yearly, NEAR)?;
    let fee = part(interest, u32_of(broker, "ManagementFeeRate").unwrap_or(0), NEAR)?;
    NEAR.div(NEAR.sub(interest, fee)?, int(YEAR))
}

/// Less of what the vault's loans are still to earn, and never less than nothing.
pub(super) fn expect_less(vault: &mut Value, by: Number) -> Step {
    let open = number_field(vault, "UnearnedInterest");
    put(vault, "UnearnedInterest", if open > by { NEAR.sub(open, by)? } else { ZERO });
    Ok(())
}

/// `adjustAccrualRate`: one of the loans, settled now, brings more or less from now on.
pub(super) fn turn(sb: &Sandbox, vault: &mut Value, by: Number) -> Step {
    let all = NEAR.add(number_field(vault, "AccrualRate"), by)?;
    let mut since = ZERO;
    if all > ZERO {
        since = NEAR.add(number_field(vault, "AccrualAnchor"), NEAR.mul(by, int(i64::from(now(sb))))?)?;
    }
    put(vault, "AccrualRate", if all > ZERO { all } else { ZERO });
    put(vault, "AccrualAnchor", since);
    Ok(())
}

/// `accrueLoan`: what the loan earned since it was last settled goes into the books.
pub(super) fn settle(sb: &Sandbox, loan: &mut Value, broker: &Value, vault: &mut Value, asset: HeldAsset) -> Step {
    let was = u32_of(loan, "LastAccrualTime").unwrap_or(0);
    put_u(loan, "LastAccrualTime", now(sb));
    if flags(loan) & IMPAIRED != 0 || now(sb) <= was {
        return Ok(());
    }
    let earned = NEAR.mul(rate(loan, broker)?, int(i64::from(now(sb) - was)))?;
    let since = NEAR.add(number_field(vault, "AccrualAnchor"), earned)?;
    put(vault, "AccrualAnchor", since);
    let before = number_field(loan, "AccruedInterest");
    let room = NEAR.sub(scheduled(loan)?, before)?;
    if room <= ZERO {
        return Ok(());
    }
    let n = floored(asset, loan, if earned < room { earned } else { room })?;
    if n <= ZERO {
        return Ok(());
    }
    put(loan, "AccruedInterest", NEAR.add(before, n)?);
    expect_less(vault, n)?;
    let all = sum(asset, DOWN.add(number_field(vault, "AssetsTotal"), n)?, DOWN)?.number();
    put(vault, "AssetsTotal", all);
    Ok(())
}

/// A new loan starts its clock, and the vault expects its interest.
pub(crate) fn begin(sb: &Sandbox, loan: &mut Value, broker: &Value, vault: &mut Value, interest: Number) -> Step {
    put_u(loan, "LastAccrualTime", now(sb));
    let open = NEAR.add(number_field(vault, "UnearnedInterest"), interest)?;
    put(vault, "UnearnedInterest", open);
    turn(sb, vault, rate(loan, broker)?)
}

/// A loan that is in trouble or given up is settled, and earns no more.
pub(super) fn stop(sb: &Sandbox, loan: &mut Value, broker: &Value, vault: &mut Value, asset: HeldAsset) -> Step {
    settle(sb, loan, broker, vault, asset)?;
    turn(sb, vault, rate(loan, broker)?.negated())
}

/// Before a payment: the loan is settled, and what it brings and what it still owes are noted.
pub(super) fn before_payment(sb: &Sandbox, loan: &mut Value, broker: &Value, vault: &mut Value, asset: HeldAsset) -> Said<(Number, Number)> {
    settle(sb, loan, broker, vault, asset)?;
    Ok((rate(loan, broker)?, scheduled(loan)?))
}

/// After it: the interest that the payment took off the schedule is first what the books have already; that is told, for it is not new to
/// them. The rest is not to be earned any more.
pub(super) fn after_payment(sb: &Sandbox, loan: &mut Value, broker: &Value, vault: &mut Value, before: (Number, Number)) -> Said<Number> {
    let paid = NEAR.sub(before.1, scheduled(loan)?)?;
    let earned = number_field(loan, "AccruedInterest");
    let known = if paid <= ZERO { ZERO } else if earned < paid { earned } else { paid };
    put(loan, "AccruedInterest", NEAR.sub(earned, known)?);
    let rest = NEAR.sub(paid, known)?;
    if rest > ZERO {
        expect_less(vault, rest)?;
    }
    turn(sb, vault, NEAR.sub(rate(loan, broker)?, before.0)?)?;
    Ok(known)
}
