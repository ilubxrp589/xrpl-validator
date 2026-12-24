//! What AlphaNet adds to lending: a loan sold to another vault's broker (amendment `StructuredCredit`), `LoanTransfer.cpp`,
//! `LendingHelpers.cpp`. Loans on vaults counted by their parts are in `tx/loan.rs`.

use super::vaults::{asset, base, change, grid, keep, on_grid_now, pool, put, put_u, scheduled, sum, too_large, version, Change};
use super::*;
use crate::tx::lending_helpers::{base_scale, minimum_broker_cover};
use crate::tx::loan::debt_after;
use crate::tx::loan_math::{is_payment_late, LoanRules};
use crate::tx::st_number::{number_field, round_to_asset};
use crate::tx::protocol::VaultPhase;
use crate::tx::vault_helpers::vault_phase;

const LOAN: &str = "Loan";
const BROKER: &str = "LoanBroker";
/// `kVaultAccountingAccrual`: interest counts as it is earned.
const ACCRUAL: u32 = 2;
/// `lsfLoanDefault`, `lsfLoanImpaired`.
const TROUBLED: u32 = 0x0001_0000 | 0x0002_0000;

/// `getAccountingMethod(vault) == kVaultAccountingAccrual`.
fn accrues(vault: &Value) -> bool {
    u32_of(vault, "AccountingMethod") == Some(ACCRUAL)
}

/// `loanVaultExposure`: what a loan is worth in its vault's books.
pub(super) fn carried(vault: &Value, loan: &Value) -> Said<Number> {
    let n = |f| number_field(loan, f);
    if accrues(vault) {
        let scale = loan["LoanScale"].as_i64().unwrap_or(0) as i32;
        let earned = round_to_asset(asset(vault)?, n("AccruedInterest"), scale, Rounding::Downward).map_err(|_| TxResult::TefException)?;
        return NEAR.add(n("PrincipalOutstanding"), earned);
    }
    if version(vault) >= 1 { Ok(n("PrincipalOutstanding")) } else { NEAR.sub(n("TotalValueOutstanding"), n("ManagementFeeOutstanding")) }
}

/// A broker, its key, its vault and the vault's key.
struct Side {
    id: Hash256,
    broker: Value,
    vault_id: Hash256,
    vault: Value,
}

fn side(sb: &Sandbox, id: Hash256) -> Option<Side> {
    let broker = read(sb, &id, BROKER)?;
    let vault_id = hash(&broker, "VaultID")?;
    let vault = read(sb, &vault_id, "Vault")?;
    Some(Side { id, broker, vault_id, vault })
}

impl Side {
    fn owner(&self) -> Option<[u8; 20]> {
        account(&self.broker, "Owner")
    }
    fn pseudo(&self) -> Said<[u8; 20]> {
        account(&self.broker, "Account").ok_or(TxResult::TefBadLedger)
    }
}

/// The loan, who sells it and who buys it.
fn deal(tx: &TxFields, sb: &Sandbox) -> Said<(Hash256, Value, Side, Side)> {
    let id = hash(&tx.fields, "LoanID").ok_or(TxResult::NoEntry)?;
    let loan = read(sb, &id, LOAN).ok_or(TxResult::NoEntry)?;
    let to = hash(&tx.fields, "LoanBrokerID").filter(|k| read(sb, k, BROKER).is_some()).ok_or(TxResult::NoEntry)?;
    let from = hash(&loan, "LoanBrokerID").and_then(|k| side(sb, k)).ok_or(TxResult::TefBadLedger)?;
    Ok((id, loan, from, side(sb, to).ok_or(TxResult::TefBadLedger)?))
}

pub(super) fn transfer_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let denied = TxResult::NoPermission;
    let (_, loan, from, to) = deal(tx, sb)?;
    no(from.id == to.id || from.vault_id == to.vault_id, denied)?;
    let (seller, buyer) = (from.owner(), to.owner());
    let me = Some(tx.account);
    no(me != seller && me != buyer, denied)?;
    if seller != buyer {
        let other = if me == seller { buyer } else { seller };
        let named = account(&tx.fields, "Counterparty").or(other);
        no(!has(&tx.fields, "CounterpartySignature") || named != other, denied)?;
    }
    no(has(&loan, "CollateralAmount"), denied)?;
    let what = asset(&from.vault)?;
    no(asset(&to.vault)? != what, TxResult::WrongAsset)?;
    let fee = |s: &Side| u32_of(&s.broker, "ManagementFeeRate").unwrap_or(0);
    no(version(&to.vault) != version(&from.vault) || fee(&to) != fee(&from), denied)?;
    let late = is_payment_late(&LoanRules::of(sb), now(sb), &loan);
    no(flags(&loan) & TROUBLED != 0 || u32_of(&loan, "PaymentRemaining").unwrap_or(0) == 0 || late, denied)?;
    no(account(&loan, "Borrower") == buyer, denied)?;
    no(!matches!(vault_phase(sb, &to.vault), VaultPhase::NoPhase | VaultPhase::Investment), denied)?;
    for s in [&from, &to] {
        step(holding::check_frozen(sb, &pool(&s.vault)?, &what))?;
    }
    if on_grid_now(&to.vault) {
        let scale = base(&from.vault)?;
        no(base(&to.vault)? != scale, denied)?;
        no(grid(&from.vault)? != scale || grid(&to.vault)? != scale, TxResult::LimitExceeded)?;
        no(too_large(&to.vault, scheduled(&loan)?)?, TxResult::LimitExceeded)?;
    }
    let price = carried(&from.vault, &loan)?;
    no(number_field(&to.vault, "AssetsAvailable") < price, TxResult::InsufficientFunds)?;
    let debt = NEAR.add(number_field(&to.broker, "DebtTotal"), price)?;
    let most = number_field(&to.broker, "DebtMaximum");
    no(!most.is_zero() && most < debt, TxResult::LimitExceeded)?;
    let cover = minimum_broker_cover(debt, u32_of(&to.broker, "CoverRateMinimum").unwrap_or(0), &to.vault).map_err(|_| TxResult::TefException)?;
    no(number_field(&to.broker, "CoverAvailable") < cover, TxResult::InsufficientFunds)
}

pub(super) fn transfer(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (id, mut loan, mut from, mut to) = deal(tx, sb)?;
    let what = asset(&from.vault)?;
    let price = carried(&from.vault, &loan)?;
    let cash = sum(what, price, NEAR)?;
    step(holding::account_send(sb, &pool(&to.vault)?, &pool(&from.vault)?, &cash, true))?;
    let on_grid = on_grid_now(&from.vault);
    let income = scheduled(&loan)?;
    let page = page(&loan, "LoanBrokerNode");
    for (s, paid, count) in [(&mut from, price, -1i64), (&mut to, price.negated(), 1)] {
        let lent = paid.negated();
        if on_grid {
            let income = if count < 0 { income.negated() } else { income };
            change(&mut s.vault, &Change { cash: Some(paid), deployed: Some(lent), income: Some(income), ..Default::default() })?;
        } else {
            let free = NEAR.add(number_field(&s.vault, "AssetsAvailable"), paid)?;
            put(&mut s.vault, "AssetsAvailable", free);
        }
        let scale = if on_grid { grid(&s.vault)? } else { base_scale(&s.vault, Rounding::ToNearest).map_err(|_| TxResult::TefException)? };
        let debt = debt_after(on_grid, number_field(&s.broker, "DebtTotal"), lent, what, scale).map_err(|_| TxResult::TefException)?;
        put(&mut s.broker, "DebtTotal", debt);
        let loans = i64::from(u32_of(&s.broker, "OwnerCount").unwrap_or(0)) + count;
        put_u(&mut s.broker, "OwnerCount", loans.max(0) as u32);
    }
    crate::ledger::directory::owner_dir_remove(sb, &from.pseudo()?, &id, page, false);
    loan["LoanBrokerID"] = json!(hex::encode_upper(to.id.0));
    loan["LoanBrokerNode"] = listed(sb, &to.pseudo()?, &id);
    for (k, e) in [(from.vault_id, &mut from.vault), (to.vault_id, &mut to.vault), (from.id, &mut from.broker), (to.id, &mut to.broker), (id, &mut loan)] {
        keep(sb, k, e, what)?;
    }
    Ok(())
}
