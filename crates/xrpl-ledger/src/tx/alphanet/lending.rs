//! Lending as AlphaNet has it: brokers that lend on collateral or to members of a domain only, on vaults counted by their parts.
//! `LoanBrokerSet.cpp`, `LoanBrokerCoverDeposit.cpp`, `LoanBrokerCoverWithdraw.cpp`, `LoanBrokerCoverClawback.cpp`, `LoanSet.cpp`,
//! `LoanPay.cpp`, `LoanManage.cpp`, `LoanDelete.cpp`. What the main network has of these is in `tx/loan_broker.rs` and `tx/loan.rs`,
//! which ask here where vaults are as AlphaNet's ([`vaults::here`]).

use super::accrual::{self, accrues};
use super::collateral::{self as col, above, book_loss, can_post, can_return, cover_by, cured, debt, digit, give_back, held, math, move_line, on_line, price, secured_by, shares_line, transfer, would_move, Id, DEFAULTED};
use super::loans::carried;
use super::managers::manager_key;
use super::vaults::{asset, base, change, credit, fits_grid, grid, grid_after, on_grid_now, part, pool, put, put_u, scheduled, strike_again, sum, Change};
use super::*;
use crate::tx::loan::{conservation_arithmetic, conservation_balances, debt_after, minimum_cover, store, ConservationModel};
use crate::tx::loan_math::{self as lm, LoanPaymentParts, LoanPaymentType, LoanRules};
use crate::tx::protocol::{LedgerFormat, LOAN, LOAN_BROKER, VAULT};
use crate::tx::st_number::{number_field, number_from_json, round_to_asset, round_to_scale};
use crate::tx::vault::{prior_balance, withdraw_destination};

const IMPAIRED: u32 = 0x0002_0000;
const PRIVATE: u32 = 0x0001_0000;
/// The flags of a `LoanPay`.
const OVERPAY: u32 = 0x0001_0000;
const IN_FULL: u32 = 0x0002_0000;
const LATE: u32 = 0x0004_0000;
pub(crate) const ADD: u32 = 0x0008_0000;
pub(crate) const TAKE: u32 = 0x0010_0000;
const LIQUIDATE: u32 = 0x0020_0000;
/// The flags of a `LoanManage`.
const DEFAULT: u32 = 0x0001_0000;
const IMPAIR: u32 = 0x0002_0000;
const UNIMPAIR: u32 = 0x0004_0000;
const CALL: u32 = 0x0008_0000;
const RECOVER_LEASE: u32 = 0x0010_0000;

/// What a `LoanBrokerSet` can say that the main network's cannot.
pub(crate) const BROKER_TERMS: [&str; 9] = [
    "DomainID", "CollateralAsset", "PriceOracles", "PriceMaxAge", "LTVInitial", "LTVMaintenance", "LTVLiquidation", "MarginCallPeriod", "LiquidationBonus",
];
pub(crate) const PRIVATE_BROKER: u64 = PRIVATE as u64;

/// A loan with its broker and its vault.
struct Lent {
    id: Hash256,
    loan: Value,
    broker_id: Hash256,
    broker: Value,
    vault_id: Hash256,
    vault: Value,
    asset: HeldAsset,
}

fn lent(sb: &Sandbox, id: Option<Hash256>) -> Said<Lent> {
    let id = id.ok_or(TxResult::NoEntry)?;
    let loan = read(sb, &id, "Loan").ok_or(TxResult::NoEntry)?;
    let bad = TxResult::TefBadLedger;
    let broker_id = hash(&loan, "LoanBrokerID").ok_or(bad)?;
    let broker = read(sb, &broker_id, "LoanBroker").ok_or(bad)?;
    let vault_id = hash(&broker, "VaultID").ok_or(bad)?;
    let vault = read(sb, &vault_id, "Vault").ok_or(bad)?;
    let asset = asset(&vault)?;
    Ok(Lent { id, loan, broker_id, broker, vault_id, vault, asset })
}

fn write(sb: &mut Sandbox, k: Hash256, e: &mut Value, format: &LedgerFormat, asset: HeldAsset) -> Step {
    step(math(store(sb, k, e, format, Some(asset)))?)
}

impl Lent {
    fn keep_loan(&mut self, sb: &mut Sandbox) -> Step {
        write(sb, self.id, &mut self.loan, &LOAN, self.asset)
    }

    fn keep(&mut self, sb: &mut Sandbox) -> Step {
        write(sb, self.vault_id, &mut self.vault, &VAULT, self.asset)?;
        write(sb, self.broker_id, &mut self.broker, &LOAN_BROKER, self.asset)?;
        self.keep_loan(sb)
    }

    fn borrower(&self) -> Said<Id> {
        account(&self.loan, "Borrower").ok_or(TxResult::TefBadLedger)
    }

    fn payments_left(&self) -> u32 {
        u32_of(&self.loan, "PaymentRemaining").unwrap_or(0)
    }
}

/// What a step that failed answers leaves nothing behind.
fn whole(sb: &mut Sandbox, body: impl FnOnce(&mut Sandbox) -> Step) -> TxResult {
    let entry = sb.snapshot();
    let r = told(body(sb));
    if !r.is_success() {
        sb.restore_snapshot(entry);
    }
    r
}

// ---- the broker -----------------------------------------------------------------------------------------------------

/// `checkListedOracles`: each is there and has a price for the pair.
fn oracles_there(tx: &TxFields, sb: &Sandbox, of: HeldAsset, asset: HeldAsset) -> Step {
    let code = |a: HeldAsset| match a {
        HeldAsset::Iou { currency, .. } => currency,
        _ => [0; 20],
    };
    for listed in tx.fields["PriceOracles"].as_array().into_iter().flatten() {
        let oracle = col::oracle(sb, listed).ok_or(TxResult::NoEntry)?;
        no(col::prices(&oracle, (code(of), code(asset))).next().is_none(), TxResult::NoEntry)?;
    }
    Ok(())
}

/// `LoanBrokerSet::preclaim`, before its look at the broker: nobody lends the money of a vault they trade with.
pub(crate) fn may_be_broker(sb: &Sandbox, vault: &Hash256, who: &Id) -> Step {
    let Some(m) = read(sb, &manager_key(vault), "VaultManager").filter(|_| enabled(sb, "ManagedVault")) else { return Ok(()) };
    let me = Some(*who);
    no(account(&m, "Manager") == me || account(&m["PendingUpdate"], "Manager") == me, TxResult::Own("tecROLE_CONFLICT"))
}

/// The same, of a broker that is there.
pub(crate) fn may_change_broker(tx: &TxFields, sb: &Sandbox, broker: &Value, asset: HeldAsset) -> Step {
    let denied = TxResult::NoPermission;
    no(flags(broker) & PRIVATE == 0 && has(&tx.fields, "DomainID"), denied)?;
    if !has(&tx.fields, "PriceOracles") {
        return Ok(());
    }
    // `checkOracleReplacement`: others only once all are gone.
    let listed = broker["PriceOracles"].as_array().ok_or(denied)?;
    no(listed.iter().any(|o| col::oracle(sb, o).is_some()), denied)?;
    oracles_there(tx, sb, secured_by(broker).ok_or(denied)?, asset)
}

/// `checkCollateralSources`, of a new broker.
pub(crate) fn may_secure(tx: &TxFields, sb: &Sandbox, asset: HeldAsset) -> Step {
    const CLAWBACK: u32 = 0x8000_0000;
    let denied = TxResult::NoPermission;
    let Some(of) = secured_by(&tx.fields) else { return Ok(()) };
    let oracles = has(&tx.fields, "PriceOracles");
    if of == asset {
        no(oracles || u32_of(&tx.fields, "LiquidationBonus").unwrap_or(0) != 0, denied)?;
    } else {
        no(!oracles || matches!(asset, HeldAsset::Mpt(_)), denied)?;
        step(holding::can_add_holding(sb, &of))?;
    }
    let clawed = match &of {
        HeldAsset::Xrp => false,
        HeldAsset::Iou { issuer, .. } => root(sb, issuer).is_some_and(|r| flags(&r) & CLAWBACK != 0),
        HeldAsset::Mpt(id) => {
            let issuance = json_at(sb, &keylet::mpt_issuance_key(id)).ok_or(TxResult::TefException)?;
            u64::from(flags(&issuance)) & crate::tx::mpt::LSF_MPT_CAN_CLAWBACK != 0
        }
    };
    no(clawed, denied)?;
    if oracles { oracles_there(tx, sb, of, asset) } else { Ok(()) }
}

/// The rest of it: the domain is there, and the most it lends fits the vault.
pub(crate) fn broker_fits(tx: &TxFields, sb: &Sandbox, vault: &Value) -> Step {
    let domain = hash(&tx.fields, "DomainID").filter(|d| d.0 != [0; 32]);
    no(domain.is_some_and(|d| read(sb, &d, "PermissionedDomain").is_none()), TxResult::ObjectNotFound)?;
    let most = tx.fields.get("DebtMaximum").and_then(number_from_json).filter(|_| on_grid_now(vault));
    match most {
        Some(n) => no(!fits_grid(asset(vault)?, n, base(vault)?), TxResult::PrecisionLoss),
        None => Ok(()),
    }
}

/// `LoanBrokerSet::doApply`: what a broker that is there takes over.
pub(crate) fn change_broker(tx: &TxFields, broker: &mut Value) {
    for f in ["PriceOracles", "PriceMaxAge"].iter().filter(|_| has(&tx.fields, "PriceOracles")) {
        broker[*f] = tx.fields[*f].clone();
    }
    match hash(&tx.fields, "DomainID") {
        Some(d) if d.0 != [0; 32] => broker["DomainID"] = tx.fields["DomainID"].clone(),
        Some(_) => drop(broker.as_object_mut().map(|b| b.remove("DomainID"))),
        None => {}
    }
}

/// The terms of a new one, whose account gets a place for the collateral.
pub(crate) fn new_broker(tx: &TxFields, sb: &mut Sandbox, broker: &mut Value, prior: u64, asset: HeldAsset) -> Step {
    if let Some(of) = secured_by(&tx.fields) {
        if of != asset {
            step(holding::add_empty_holding(sb, &pool(broker)?, prior, &of))?;
        }
        broker["CollateralAsset"] = crate::tx::st_number::asset_to_json(&of);
        for f in BROKER_TERMS.iter().skip(2).filter(|f| has(&tx.fields, f) && tx.fields[**f].as_u64() != Some(0)) {
            broker[*f] = tx.fields[*f].clone();
        }
    }
    if flags(&tx.fields) & PRIVATE != 0 {
        broker["Flags"] = json!(PRIVATE);
        if has(&tx.fields, "DomainID") {
            broker["DomainID"] = tx.fields["DomainID"].clone();
        }
    }
    Ok(())
}

/// `LoanBrokerDelete::doApply`: the place for the collateral goes too.
pub(crate) fn unsecured(sb: &mut Sandbox, broker: &Value, asset: HeldAsset) -> TxResult {
    let gone = secured_by(broker).filter(|of| *of != asset);
    gone.zip(account(broker, "Account")).map_or(TxResult::Success, |(of, id)| holding::remove_empty_holding(sb, &id, &of))
}

// ---- its cover ------------------------------------------------------------------------------------------------------

/// How much of a deposit the cover takes; none if it takes nothing of it.
pub(crate) fn cover_in(vault: &Value, broker: &Value, a: &Amount) -> Said<Amount> {
    let cover = number_field(broker, "CoverAvailable");
    if on_grid_now(vault) {
        return sum(a.asset, credit(vault, cover, a.number())?, NEAR);
    }
    round_to_scale(*a, super::vaults::scale_of(cover, a.asset, NEAR)?, Rounding::Downward).map_err(|_| TxResult::TefException)
}

/// `checkOptionalBrokerCoverInflow`.
pub(crate) fn cover_may_grow(vault: &Value, broker: &Value, a: &Amount) -> Step {
    if !on_grid_now(vault) {
        return Ok(());
    }
    let cover = number_field(broker, "CoverAvailable");
    no(grid_after(vault, cover, a.number())? != base(vault)?, TxResult::LimitExceeded)?;
    let limit = Number::new(9, 15 + base(vault)?, Rounding::ToNearest).map_err(|_| TxResult::TefException)?;
    no(Math(Rounding::TowardsZero).add(cover, a.number())? > limit, TxResult::LimitExceeded)
}

/// `debitToPosteriorBrokerCoverScale`: how much of it goes out.
pub(crate) fn cover_out(vault: &Value, broker: &Value, a: &Amount) -> Said<Amount> {
    if !on_grid_now(vault) || a.integral() {
        return Ok(*a);
    }
    let at = grid_after(vault, number_field(broker, "CoverAvailable"), a.number().negated())?;
    round_to_scale(*a, at, Rounding::TowardsZero).map_err(|_| TxResult::TefException)
}

/// `LoanBrokerCoverDeposit::doApply`, once the amount is known.
pub(crate) fn cover_deposited(sb: &mut Sandbox, broker: &mut Value, who: &Id, a: &Amount) -> Step {
    let me = pool(broker)?;
    let came = if shares_line(broker, a.asset) {
        no(would_move(sb, &me, a, true)? <= ZERO, TxResult::PrecisionLoss)?;
        move_line(sb, &me, who, a, true)?
    } else {
        step(holding::account_send(sb, who, &me, a, true))?;
        a.number()
    };
    cover_by(broker, a.asset, came)
}

/// `LoanBrokerCoverWithdraw::doApply`, once the amount is known.
pub(crate) fn cover_withdrawn(tx: &TxFields, sb: &mut Sandbox, broker: &mut Value, a: &Amount) -> Step {
    let me = pool(broker)?;
    let to = withdraw_destination(tx).ok_or(TxResult::TecInternal)?;
    let prior = prior_balance(sb, tx);
    let out = |sb: &mut Sandbox, part: &Amount| step(holding::do_withdraw(sb, tx, &tx.account, &to, &me, prior, part));
    let went = if shares_line(broker, a.asset) {
        no(would_move(sb, &me, a, false)? <= ZERO, TxResult::PrecisionLoss)?;
        col::send_on_line(sb, &me, a, false, out)?
    } else {
        out(sb, a)?;
        a.number()
    };
    cover_by(broker, a.asset, went.negated())
}

// ---- a loan is taken ------------------------------------------------------------------------------------------------

/// `checkCollateral` of `LoanSet::preclaim`.
pub(crate) fn may_borrow(tx: &TxFields, sb: &Sandbox, broker: &Value, borrower: &Id) -> Step {
    let given = amount(&tx.fields, "CollateralAmount");
    let Some(of) = secured_by(broker) else { return no(given.is_some(), TxResult::NoPermission) };
    let given = given.ok_or(col::TOO_LITTLE)?;
    no(given.asset != of, TxResult::WrongAsset)?;
    let me = pool(broker)?;
    can_post(sb, borrower, &me, &given)?;
    no(would_move(sb, &me, &given, true)? <= ZERO, TxResult::PrecisionLoss)
}

/// `LoanSet::doApply`: a private broker lends to members of its domain.
pub(crate) fn is_member(sb: &mut Sandbox, broker: &Value, borrower: &Id) -> Step {
    if flags(broker) & PRIVATE == 0 {
        return Ok(());
    }
    let domain = hash(broker, "DomainID").ok_or(TxResult::NoAuth)?;
    match crate::tx::misc::verify_valid_domain(sb, borrower, &domain) {
        TxResult::NoPermission => Err(TxResult::NoAuth),
        r => step(r),
    }
}

/// The XRP a borrower gives as collateral, which must be there beside the reserve.
pub(crate) fn xrp_given(tx: &TxFields) -> u64 {
    amount(&tx.fields, "CollateralAmount").filter(|a| a.asset == HeldAsset::Xrp).map_or(0, |a| a.mantissa)
}

/// The collateral goes to the broker, and must be enough at the lower price.
pub(crate) fn secure(tx: &TxFields, sb: &mut Sandbox, loan: &mut Value, broker: &Value, borrower: &Id, asset: HeldAsset) -> Step {
    let Some(given) = amount(&tx.fields, "CollateralAmount") else { return Ok(()) };
    let (low, _) = price(sb, broker, asset)?;
    transfer(sb, loan, broker, borrower, &given, true)?;
    let owed = debt(sb, loan, broker, asset)?;
    no(above(owed, held(loan).map_or(ZERO, |a| a.number()), low, broker, "LTVInitial")?, col::TOO_LITTLE)
}

// ---- it is paid -----------------------------------------------------------------------------------------------------

pub(crate) fn pay_preclaim(tx: &TxFields, sb: &Sandbox) -> TxResult {
    told(may_pay(tx, sb))
}

fn may_pay(tx: &TxFields, sb: &Sandbox) -> Step {
    let me = tx.account;
    let said = flags(&tx.fields);
    let l = lent(sb, hash(&tx.fields, "LoanID"))?;
    let a = amount(&tx.fields, "Amount").ok_or(TxResult::TefInternal)?;
    no(l.borrower()? != me && said & LIQUIDATE == 0, TxResult::NoPermission)?;
    if said & (ADD | TAKE) != 0 {
        return may_change_collateral(sb, &l, &me, &a, said & ADD != 0);
    }
    no(said & OVERPAY != 0 && flags(&l.loan) & 0x0004_0000 == 0, TxResult::NoPermission)?;
    if l.payments_left() == 0 || number_field(&l.loan, "PrincipalOutstanding").is_zero() {
        let open = said & LIQUIDATE != 0 && flags(&l.loan) & DEFAULTED != 0 && col::claims(&l.loan)? > ZERO;
        no(!open, TxResult::Killed)?;
    }
    no(a.asset != l.asset, TxResult::WrongAsset)?;
    step(holding::check_frozen(sb, &me, &a.asset))?;
    step(holding::check_deep_frozen(sb, &pool(&l.vault)?, &a.asset))?;
    step(holding::require_auth(sb, &a.asset, &me, AuthType::Legacy))?;
    let has = holding::account_holds_full(sb, &me, &a.asset, true, true).map_err(|_| TxResult::TefException)?;
    no(has.number() < a.number(), TxResult::InsufficientFunds)?;
    if said & LIQUIDATE == 0 {
        return Ok(());
    }
    let t = col::terms(sb, &l.loan, &l.broker, &l.vault, &a)?;
    no(amount(&tx.fields, "DeliverMin").is_some_and(|m| m.asset != t.seized.asset), TxResult::WrongAsset)?;
    col::enough(tx, sb, &l.broker, &t.seized)?;
    can_return(sb, &pool(&l.broker)?, &me, t.seized.asset)
}

/// `preclaimCollateral`: the borrower adds to it or takes of it.
fn may_change_collateral(sb: &Sandbox, l: &Lent, me: &Id, a: &Amount, add: bool) -> Step {
    let denied = TxResult::NoPermission;
    let of = secured_by(&l.broker).ok_or(denied)?;
    no(a.asset != of, TxResult::WrongAsset)?;
    no(flags(&l.loan) & DEFAULTED != 0, denied)?;
    let repaid = l.payments_left() == 0;
    let broker = pool(&l.broker)?;
    let moves = |to_loan| no(would_move(sb, &broker, a, to_loan)? <= ZERO, TxResult::PrecisionLoss);
    if add {
        no(repaid, denied)?;
        can_post(sb, me, &broker, a)?;
        return moves(true);
    }
    let has = held(&l.loan).map_or(ZERO, |h| h.number());
    no(a.number() > has, TxResult::InsufficientFunds)?;
    can_return(sb, &broker, me, of)?;
    moves(false)?;
    if repaid {
        return Ok(());
    }
    let (low, high) = price(sb, &l.broker, l.asset)?;
    let owed = debt(sb, &l.loan, &l.broker, l.asset)?;
    no(super::has(&l.loan, "MarginCallTime") && above(owed, has, high, &l.broker, "LTVMaintenance")?, denied)?;
    // What stays is an amount of the collateral's asset (`held - amount`).
    let stays = sum(of, NEAR.sub(has, a.number())?, NEAR)?.number();
    no(above(owed, stays, low, &l.broker, "LTVInitial")?, col::TOO_LITTLE)
}

pub(crate) fn pay(tx: &TxFields, sb: &mut Sandbox) -> TxResult {
    whole(sb, |sb| paid(tx, sb))
}

fn paid(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let me = tx.account;
    let said = flags(&tx.fields);
    let mut l = lent(sb, hash(&tx.fields, "LoanID"))?;
    let a = amount(&tx.fields, "Amount").ok_or(TxResult::TefBadLedger)?;
    if said & (ADD | TAKE) != 0 {
        let add = said & ADD != 0;
        if !add {
            cured(sb, &mut l.loan, &l.broker, l.asset)?;
        }
        transfer(sb, &mut l.loan, &l.broker, &me, &a, add)?;
        if add {
            cured(sb, &mut l.loan, &l.broker, l.asset)?;
        }
        return l.keep_loan(sb);
    }
    if said & LIQUIDATE != 0 && flags(&l.loan) & DEFAULTED != 0 {
        let t = col::terms(sb, &l.loan, &l.broker, &l.vault, &a)?;
        let by = col::recovered(&l.loan, &l.vault, &l.broker, t.repay, None)?;
        let seized = col::seizure(&l.loan, &l.broker, t.price, by.credited(sb, &l.vault, &l.broker)?)?;
        seize(tx, sb, &mut l, &seized)?;
        col::recover(sb, &mut l.loan, &mut l.vault, &mut l.broker, &me, &by)?;
        return l.keep(sb);
    }
    let deal = prepared(sb, &mut l)?;
    let t = if said & LIQUIDATE != 0 { Some(col::terms(sb, &l.loan, &l.broker, &l.vault, &a)?) } else { None };
    let rules = LoanRules::of(sb);
    let parts = match &t {
        Some(t) => math(lm::loan_make_liquidation_payment(&rules, now(sb), l.asset, &mut l.loan, &l.broker, t.repay, t.past_due))??,
        None => {
            let kind = match said {
                f if f & LATE != 0 => LoanPaymentType::Late,
                f if f & IN_FULL != 0 => LoanPaymentType::Full,
                f if f & OVERPAY != 0 => LoanPaymentType::Overpayment,
                _ => LoanPaymentType::Regular,
            };
            math(lm::loan_make_payment(&rules, now(sb), l.asset, &mut l.loan, &l.broker, &a, kind))??
        }
    };
    let credits = deal.credits(&l, &parts)?;
    if let Some(t) = t {
        let to_broker = if deal.payee == me { ZERO } else { credits.to_broker };
        let seized = col::seizure(&l.loan, &l.broker, t.price, NEAR.add(credits.to_vault.number(), to_broker)?)?;
        seize(tx, sb, &mut l, &seized)?;
    }
    settled(sb, &mut l, &deal, &credits, &me, &parts)?;
    if l.payments_left() == 0 {
        give_back(sb, &mut l.loan, &l.broker)?;
    }
    l.keep(sb)
}

/// `seizeCollateral`, if it is what the liquidator asks at least.
fn seize(tx: &TxFields, sb: &mut Sandbox, l: &mut Lent, seized: &Amount) -> Step {
    col::enough(tx, sb, &l.broker, seized)?;
    if !col::some(seized) {
        return Ok(());
    }
    transfer(sb, &mut l.loan, &l.broker, &tx.account, seized, false)
}

/// `PaymentSetup`.
struct Deal {
    payee: Id,
    to_owner: bool,
    /// The interest scheduled before.
    income: Number,
    scale: i32,
    /// The last digit of the line it is paid from, if that is the broker's own.
    digit: Option<i32>,
    /// Of a vault that earns by the second: what the loan brought before, and what it still owed.
    earning: Option<(Number, Number)>,
}

/// `PaymentCredits`.
struct Credits {
    to_vault: Amount,
    to_broker: Number,
}

/// `LoanPay::preparePayment`: who gets the fee; a loan in trouble no longer is.
fn prepared(sb: &Sandbox, l: &mut Lent) -> Said<Deal> {
    let scale = grid(&l.vault)?;
    let owner = account(&l.broker, "Owner").ok_or(TxResult::TefBadLedger)?;
    let rate = u32_of(&l.broker, "CoverRateMinimum").unwrap_or(0);
    let least = math(minimum_cover(sb, number_field(&l.broker, "DebtTotal"), rate, &l.vault, Some((l.asset, lm::loan_scale_of(&l.loan)))))?;
    let to_owner = number_field(&l.broker, "CoverAvailable") >= least
        && holding::check_deep_frozen(sb, &owner, &l.asset).is_success()
        && holding::require_auth(sb, &l.asset, &owner, AuthType::StrongAuth).is_success();
    let payee = if to_owner { owner } else { pool(&l.broker)? };
    if !to_owner {
        step(holding::check_deep_frozen(sb, &payee, &l.asset))?;
    }
    if flags(&l.loan) & IMPAIRED != 0 {
        unimpaired(sb, l)?;
    }
    let income = scheduled(&l.loan)?;
    let earning = accrues(&l.vault).then(|| accrual::before_payment(sb, &mut l.loan, &l.broker, &mut l.vault, l.asset)).transpose()?;
    Ok(Deal { payee, to_owner, income, scale, digit: None, earning })
}

impl Deal {
    /// `LoanPay::paymentCredits`: what of the payment the vault and the cover can hold.
    fn credits(&self, l: &Lent, parts: &LoanPaymentParts) -> Said<Credits> {
        let raw = col::paid_in(parts)?;
        let on_grid = on_grid_now(&l.vault);
        let n = if on_grid {
            credit(&l.vault, number_field(&l.vault, "AssetsAvailable"), raw)?
        } else {
            round_to_asset(l.asset, raw, self.scale, Rounding::Downward).map_err(|_| TxResult::TefException)?
        };
        let mut to_vault = sum(l.asset, n, NEAR)?;
        if let Some(d) = self.digit.filter(|_| !to_vault.integral()) {
            to_vault = col::cut(&to_vault, d)?;
        }
        let to_broker = if on_grid && !self.to_owner { credit(&l.vault, number_field(&l.broker, "CoverAvailable"), parts.fee_paid)? } else { parts.fee_paid };
        Ok(Credits { to_vault, to_broker })
    }
}

/// `LoanPay::settlePayment`: into the books, then the money moves.
fn settled(sb: &mut Sandbox, l: &mut Lent, deal: &Deal, credits: &Credits, payer: &Id, parts: &LoanPaymentParts) -> Step {
    let asset = l.asset;
    cured(sb, &mut l.loan, &l.broker, asset)?;
    no([parts.principal_paid, parts.interest_paid, parts.fee_paid].iter().any(|n| *n < ZERO), TxResult::LimitExceeded)?;
    let on_grid = on_grid_now(&l.vault);
    let known = deal.earning.map(|b| accrual::after_payment(sb, &mut l.loan, &l.broker, &mut l.vault, b)).transpose()?;
    let (free, all) = (number_field(&l.vault, "AssetsAvailable"), number_field(&l.vault, "AssetsTotal"));
    let mut deltas = math(lm::loan_payment_deltas(&l.vault, parts))?;
    if let Some(known) = known {
        deltas.assets_total_delta = NEAR.sub(deltas.assets_total_delta, known)?;
    }
    let owed = math(debt_after(on_grid, number_field(&l.broker, "DebtTotal"), deltas.debt_total_delta.negated(), asset, deal.scale))?;
    put(&mut l.broker, "DebtTotal", owed);
    let (to_vault, to_broker) = (credits.to_vault, credits.to_broker);
    if on_grid {
        let income = NEAR.sub(scheduled(&l.loan)?, deal.income)?;
        let by = Change { cash: Some(to_vault.number()), deployed: Some(parts.principal_paid.negated()), income: Some(income), ..Default::default() };
        change(&mut l.vault, &by)?;
    } else {
        put(&mut l.vault, "AssetsAvailable", NEAR.add(free, to_vault.number())?);
        put(&mut l.vault, "AssetsTotal", NEAR.add(all, deltas.assets_total_delta)?);
    }
    let fee_on_line = !deal.to_owner && *payer != deal.payee && shares_line(&l.broker, asset);
    if !deal.to_owner && !fee_on_line {
        cover_by(&mut l.broker, asset, to_broker)?;
    }
    for e in [&mut l.loan, &mut l.broker, &mut l.vault] {
        super::vaults::fit(e, asset)?;
    }
    let (free_now, all_now) = (number_field(&l.vault, "AssetsAvailable"), number_field(&l.vault, "AssetsTotal"));
    if free_now == free {
        // Too little for the vault to notice; of a loan's last payment the rest is forgiven.
        no(!on_grid || l.payments_left() != 0, TxResult::PrecisionLoss)?;
        if to_vault.is_zero() && (to_broker.is_zero() || deal.payee == *payer) {
            return lease::paid(sb, &l.loan);
        }
    }
    no(!on_grid && !deltas.assets_total_delta.is_zero() && all_now == all, TxResult::PrecisionLoss)?;
    no(!on_grid && deltas.assets_total_delta.is_zero() && all_now != all, TxResult::TecInternal)?;
    no(all_now < free_now, TxResult::TecInternal)?;

    let pool = pool(&l.vault)?;
    let model = ConservationModel::of(sb);
    let before = math(conservation_balances(sb, payer, &pool, &deal.payee, &asset, model))?;
    let fix340 = enabled(sb, "fixCleanup3_4_0");
    if !fix340 && !to_vault.is_zero() {
        step(holding::require_auth(sb, &asset, &pool, AuthType::StrongAuth))?;
    }
    if !to_broker.is_zero() {
        if deal.payee == *payer {
            let made = holding::add_empty_holding(sb, payer, balance(sb, payer), &asset);
            no(!made.is_success() && made != TxResult::Duplicate, made)?;
        }
        if !fix340 {
            step(holding::require_auth(sb, &asset, &deal.payee, AuthType::StrongAuth))?;
        }
    }
    sent(sb, l, deal, credits, payer, &pool, fee_on_line)?;
    if let Some(before) = before {
        if let Some(after) = math(conservation_balances(sb, payer, &pool, &deal.payee, &asset, model))? {
            math(conservation_arithmetic(&before, &after))?;
        }
    }
    lease::paid(sb, &l.loan)
}

/// `sendPaymentCredits`.
fn sent(sb: &mut Sandbox, l: &mut Lent, deal: &Deal, credits: &Credits, payer: &Id, vault: &Id, fee_on_line: bool) -> Step {
    let me = pool(&l.broker)?;
    let (to_vault, to_broker) = (credits.to_vault, credits.to_broker);
    if *payer == me {
        move_line(sb, &me, vault, &to_vault, false)?;
        if deal.payee != me && !to_broker.is_zero() {
            move_line(sb, &me, &deal.payee, &sum(l.asset, to_broker, NEAR)?, false)?;
        }
        return Ok(());
    }
    if !fee_on_line {
        let both = [(*vault, to_vault.number()), (deal.payee, to_broker)];
        return step(math(holding::account_send_multi(sb, payer, &l.asset, &both, true, Rounding::ToNearest))?);
    }
    step(holding::account_send(sb, payer, vault, &to_vault, true))?;
    let fee = move_line(sb, &me, payer, &sum(l.asset, to_broker, NEAR)?, true)?;
    cover_by(&mut l.broker, l.asset, fee)
}

// ---- it is in trouble -----------------------------------------------------------------------------------------------

pub(crate) fn manage_preclaim(tx: &TxFields, sb: &Sandbox) -> TxResult {
    told(may_manage(tx, sb))
}

fn may_manage(tx: &TxFields, sb: &Sandbox) -> Step {
    let denied = TxResult::NoPermission;
    let said = flags(&tx.fields);
    let l = lent(sb, hash(&tx.fields, "LoanID"))?;
    if said & RECOVER_LEASE != 0 {
        return lease::may_recover(sb, &l.loan);
    }
    let is = flags(&l.loan);
    no(is & DEFAULTED != 0 || (is & IMPAIRED != 0 && said & IMPAIR != 0) || (is & IMPAIRED == 0 && said & UNIMPAIR != 0), denied)?;
    no(l.payments_left() == 0, denied)?;
    if said & DEFAULT != 0 {
        may_default(sb, &l)?;
    }
    no(account(&l.broker, "Owner") != Some(tx.account), denied)?;
    if said & CALL == 0 {
        return Ok(());
    }
    // `preclaimMarginCall`
    let has = held(&l.loan).ok_or(denied)?;
    no(super::has(&l.loan, "MarginCallTime"), denied)?;
    let (_, high) = price(sb, &l.broker, l.asset)?;
    no(!above(debt(sb, &l.loan, &l.broker, l.asset)?, has.number(), high, &l.broker, "LTVMaintenance")?, denied)
}

/// `preclaimDefault`: when a loan can be given up depends on what secures it.
fn may_default(sb: &Sandbox, l: &Lent) -> Step {
    let how = if enabled(sb, "fixCleanup3_4_0") { ExpiryComparison::Exclusive } else { ExpiryComparison::Inclusive };
    let over = |at| holding::has_expired(sb, Some(at), how);
    let date = |f| u32_of(&l.loan, f).unwrap_or(0);
    let grace = date("NextPaymentDueDate").wrapping_add(date("GracePeriod"));
    let past = over(grace);
    let wait = TxResult::TooSoon;
    if !super::has(&l.loan, "CollateralAmount") {
        return no(!past, wait);
    }
    // All of it is gone already.
    let Some(has) = held(&l.loan) else { return Ok(()) };
    if has.asset == l.asset {
        return no(!past && !col::call_over(sb, &l.loan, &l.broker, debt(sb, &l.loan, &l.broker, l.asset)?, int(1))?, wait);
    }
    no(!past, wait)?;
    // Time for others to liquidate it, while it has a price.
    let end = grace.saturating_add(u32_of(&l.broker, "MarginCallPeriod").unwrap_or(0));
    no(price(sb, &l.broker, l.asset).is_ok() && !over(end), wait)
}

pub(crate) fn manage(tx: &TxFields, sb: &mut Sandbox) -> TxResult {
    whole(sb, |sb| managed(tx, sb))
}

fn managed(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let said = flags(&tx.fields);
    let mut l = lent(sb, hash(&tx.fields, "LoanID"))?;
    if said & DEFAULT != 0 {
        defaulted(sb, &mut l)?;
        lease::recover(sb, &mut l.loan, &mut l.broker, &mut l.vault)?;
        strike_again(sb, &l.vault_id, &mut l.vault)?;
        return l.keep(sb);
    }
    if said & RECOVER_LEASE != 0 {
        lease::recover(sb, &mut l.loan, &mut l.broker, &mut l.vault)?;
        return l.keep(sb);
    }
    if said & CALL != 0 {
        put_u(&mut l.loan, "MarginCallTime", now(sb));
        return l.keep_loan(sb);
    }
    if said & IMPAIR != 0 {
        impaired(sb, &mut l)?;
    } else if said & UNIMPAIR != 0 {
        unimpaired(sb, &mut l)?;
    } else {
        return Ok(());
    }
    strike_again(sb, &l.vault_id, &mut l.vault)?;
    write(sb, l.vault_id, &mut l.vault, &VAULT, l.asset)?;
    l.keep_loan(sb)
}

/// `LoanManage::impairLoan`.
fn impaired(sb: &Sandbox, l: &mut Lent) -> Step {
    if accrues(&l.vault) {
        // Whether it is late at all is asked below; if not, none of this is kept.
        accrual::stop(sb, &mut l.loan, &l.broker, &mut l.vault, l.asset)?;
    }
    if !on_grid_now(&l.vault) {
        return step(math(crate::tx::loan::LoanManageTransactor::impair_loan(sb, &mut l.loan, &mut l.vault, l.asset))?);
    }
    no(!lm::is_payment_late(&LoanRules::of(sb), now(sb), &l.loan), TxResult::TooSoon)?;
    let loss = carried(&l.vault, &l.loan)?;
    book_loss(&mut l.vault, loss)?;
    l.loan["Flags"] = json!(flags(&l.loan) | IMPAIRED);
    Ok(())
}

/// `LoanManage::unimpairLoan`.
fn unimpaired(sb: &Sandbox, l: &mut Lent) -> Step {
    if !on_grid_now(&l.vault) {
        step(math(crate::tx::loan::unimpair_loan(sb, &mut l.loan, &mut l.vault, l.asset))?)?;
        if accrues(&l.vault) {
            // The time in trouble earned nothing.
            return accrual::begin(sb, &mut l.loan, &l.broker, &mut l.vault, ZERO);
        }
        return Ok(());
    }
    let loss = carried(&l.vault, &l.loan)?;
    book_loss(&mut l.vault, loss.negated())?;
    l.loan["Flags"] = json!(flags(&l.loan) & !IMPAIRED);
    Ok(())
}

/// `defaultWithCollateral`: collateral of the vault's own asset pays first, all of the loan if it is enough.
fn defaulted(sb: &mut Sandbox, l: &mut Lent) -> Step {
    let asset = l.asset;
    let me = pool(&l.broker)?;
    let Some(has) = held(&l.loan).filter(|_| secured_by(&l.broker) == Some(asset)) else { return written_off(sb, l) };
    let rules = LoanRules::of(sb);
    let s = math(lm::settlement(&rules, now(sb), asset, &l.loan, &l.broker))?;
    if has.number() >= s.amount {
        let mut deal = prepared(sb, l)?;
        let line = on_line(sb, &me, asset);
        deal.digit = Some(digit(&line));
        let parts = math(lm::loan_make_liquidation_payment(&rules, now(sb), asset, &mut l.loan, &l.broker, s.amount, s.past_due))??;
        let credits = deal.credits(l, &parts)?;
        let cover = number_field(&l.broker, "CoverAvailable");
        settled(sb, l, &deal, &credits, &me, &parts)?;
        let went = DOWN.sub(line.number(), on_line(sb, &me, asset).number())?;
        let kept = DOWN.sub(number_field(&l.broker, "CoverAvailable"), cover)?;
        let left = DOWN.sub(DOWN.sub(has.number(), went)?, kept)?;
        return col::left_over(sb, &mut l.loan, &mut l.broker, left, false);
    }
    written_off(sb, l)?;
    let n = least(has.number(), col::claims(&l.loan)?);
    let by = col::recovered(&l.loan, &l.vault, &l.broker, n, Some(digit(&on_line(sb, &me, asset))))?;
    col::recover(sb, &mut l.loan, &mut l.vault, &mut l.broker, &me, &by)
}

/// `LoanManage::defaultLoan`: the cover pays its part, the vault bears the rest.
fn written_off(sb: &mut Sandbox, l: &mut Lent) -> Step {
    let asset = l.asset;
    let (me, pool) = (pool(&l.broker)?, pool(&l.vault)?);
    let on_grid = on_grid_now(&l.vault);
    let earns = accrues(&l.vault);
    if earns && flags(&l.loan) & IMPAIRED == 0 {
        accrual::stop(sb, &mut l.loan, &l.broker, &mut l.vault, asset)?;
    }
    let rate = |f| u32_of(&l.broker, f).unwrap_or(0);
    let owed = number_field(&l.broker, "DebtTotal");
    let lost = carried(&l.vault, &l.loan)?;
    if earns {
        let never = NEAR.sub(scheduled(&l.loan)?, number_field(&l.loan, "AccruedInterest"))?;
        if never > ZERO {
            accrual::expect_less(&mut l.vault, never)?;
        }
    }
    let has = number_field(&l.broker, "CoverAvailable");
    let liable = least(part(part(owed, rate("CoverRateMinimum"), UP)?, rate("CoverRateLiquidation"), UP)?, lost);
    let shared = shares_line(&l.broker, asset);
    let mut cover = if !on_grid {
        let at = lm::loan_scale_of(&l.loan);
        let n = round_to_asset(asset, liable, at, Rounding::Upward).map_err(|_| TxResult::TefException)?;
        sum(asset, least(n, has), DOWN)?
    } else if matches!(asset, HeldAsset::Iou { .. }) {
        sum(asset, credit(&l.vault, number_field(&l.vault, "AssetsAvailable"), least(liable, has))?, NEAR)?
    } else {
        sum(asset, least(liable, has), Math(Rounding::TowardsZero))?
    };
    if shared {
        cover = sum(asset, would_move(sb, &me, &cover, false)?, NEAR)?;
    }
    let missing = NEAR.sub(lost, cover.number())?;
    let was_impaired = flags(&l.loan) & IMPAIRED != 0;
    let scale = grid(&l.vault)?;
    if on_grid {
        let loss = was_impaired.then(|| lost.negated());
        let by = Change { cash: Some(cover.number()), deployed: Some(lost.negated()), loss, income: Some(scheduled(&l.loan)?.negated()) };
        change(&mut l.vault, &by)?;
    } else {
        off_the_books(l, lost, missing, cover.number(), scale, was_impaired)?;
    }
    let owed = math(debt_after(on_grid, owed, lost.negated(), asset, scale))?;
    put(&mut l.broker, "DebtTotal", owed);
    cover_by(&mut l.broker, asset, cover.number().negated())?;
    col::set_claims(&mut l.loan, missing, cover.number());
    lease::claims(&mut l.loan, missing, cover.number());
    l.loan["Flags"] = json!(flags(&l.loan) | DEFAULTED);
    for f in ["TotalValueOutstanding", "PrincipalOutstanding", "ManagementFeeOutstanding", "AccruedInterest"] {
        put(&mut l.loan, f, ZERO);
    }
    for f in ["PaymentRemaining", "NextPaymentDueDate"] {
        put_u(&mut l.loan, f, 0);
    }
    if cover.is_zero() {
        return Ok(());
    }
    if shared {
        return move_line(sb, &me, &pool, &cover, false).map(drop);
    }
    step(holding::account_send(sb, &me, &pool, &cover, true))
}

/// The vault's side of it, of a vault that is not counted by its parts.
fn off_the_books(l: &mut Lent, lost: Number, missing: Number, cover: Number, scale: i32, was_impaired: bool) -> Step {
    let asset = l.asset;
    let bad = TxResult::TefBadLedger;
    let mut all = number_field(&l.vault, "AssetsTotal");
    no(all < missing, bad)?;
    all = NEAR.sub(all, round_to_asset(asset, missing, scale, Rounding::Downward).map_err(|_| TxResult::TefException)?)?;
    let free = NEAR.add(number_field(&l.vault, "AssetsAvailable"), cover)?;
    if all < free && matches!(asset, HeldAsset::Iou { .. }) {
        let dust = NEAR.sub(free, all)?;
        if free.external_exponent() - dust.external_exponent() > 13 {
            all = free;
        }
    }
    no(all < free, TxResult::TecInternal)?;
    put(&mut l.vault, "AssetsTotal", all);
    put(&mut l.vault, "AssetsAvailable", free);
    if was_impaired {
        let booked = number_field(&l.vault, "LossUnrealized");
        no(booked < lost, bad)?;
        let n = math(lm::adjust_imprecise_number(booked, lost.negated(), asset, scale))?;
        put(&mut l.vault, "LossUnrealized", n);
    }
    Ok(())
}

// ---- it is over -----------------------------------------------------------------------------------------------------

/// `LoanDelete::preclaim`, of its collateral.
pub(crate) fn may_delete_loan(tx: &TxFields, sb: &Sandbox) -> Step {
    let l = lent(sb, hash(&tx.fields, "LoanID"))?;
    lease::may_end(sb, &l.loan)?;
    let Some(all) = held(&l.loan) else { return Ok(()) };
    let me = pool(&l.broker)?;
    if flags(&l.loan) & DEFAULTED != 0 && col::claims(&l.loan)? > ZERO {
        // Somebody can still recover something with it.
        return no(would_move(sb, &me, &all, false)? > ZERO, TxResult::HasObligations);
    }
    can_return(sb, &me, &l.borrower()?, all.asset).map_err(|_| TxResult::NoPermission)
}

/// `LoanDelete::doApply`: the borrower gets it back.
pub(crate) fn release_collateral(sb: &mut Sandbox, loan: &mut Value, broker: &Value) -> Step {
    if flags(loan) & DEFAULTED != 0 && !col::claims(loan)?.is_zero() {
        return Ok(());
    }
    give_back(sb, loan, broker)
}

