//! Leased accounts (amendment `AccountLeasing`, off on AlphaNet too so far): `LeaseHelpers.cpp`, and what it adds to loans, payments,
//! sponsorships and deletions. The XRP of such a loan stays with an account of the ledger's own, which pays the base reserve of the
//! accounts that the borrower makes. Whoever acts for it is the borrower, or the broker's owner once the loan is given up.
//!
//! With it comes the reaping of an account that lives on another's reserve and has less than its own (`tfSponsorshipReap`).

use super::coupons::vault_cash;
use super::vaults::{put, sum};
use super::*;
use crate::ledger::fees::reserve_base;
use crate::tx::st_number::number_field;

type Id = [u8; 20];

/// `lsfLoanLease`, `lsfLoanDefault`, `lsfLoanImpaired`.
pub(crate) const LEASE: u32 = 0x0008_0000;
const DEFAULTED: u32 = 0x0001_0000;
const IMPAIRED: u32 = 0x0002_0000;
/// `tfLoanLease`.
const ASKED: u32 = 0x0002_0000;

pub(crate) fn on(sb: &Sandbox) -> bool {
    enabled(sb, "AccountLeasing")
}

/// Whether a `LoanSet` asks for one.
pub(crate) fn asked(tx: &TxFields, sb: &Sandbox) -> bool {
    flags(&tx.fields) & ASKED != 0 && on(sb)
}

fn is_lease(loan: &Value) -> bool {
    flags(loan) & LEASE != 0
}

/// `isLoanPaidOff`.
fn paid_off(loan: &Value) -> bool {
    u32_of(loan, "PaymentRemaining").unwrap_or(0) == 0 && flags(loan) & DEFAULTED == 0
}

/// The account that has the loan's money, and its root.
fn purse(sb: &Sandbox, loan: &Value) -> Said<(Id, Value)> {
    account(loan, "Account").and_then(|id| Some((id, root(sb, &id)?))).ok_or(TxResult::TefBadLedger)
}

/// `leaseLoanOfSponsor`: the loan that a sponsor's account belongs to.
pub(super) fn loan_of(sb: &Sandbox, sponsor: &Id) -> Option<Value> {
    let loan = hash(&root(sb, sponsor)?, "LoanID").and_then(|k| read(sb, &k, "Loan"))?;
    (is_lease(&loan) && account(&loan, "Account") == Some(*sponsor)).then_some(loan)
}

/// `leaseActingSponsor`: who speaks for such a sponsor.
pub(crate) fn acting(sb: &Sandbox, sponsor: &Id) -> Option<Id> {
    let loan = loan_of(sb, sponsor)?;
    if flags(&loan) & DEFAULTED == 0 {
        return account(&loan, "Borrower");
    }
    account(&read(sb, &hash(&loan, "LoanBrokerID")?, "LoanBroker")?, "Owner")
}

/// `leaseLocked`: the reserves it pays, for so many accounts more.
fn locked(sb: &Sandbox, purse: &Value, more: i64) -> u64 {
    let n = i64::from(u32_of(purse, "SponsoringAccountCount").unwrap_or(0)) + more;
    reserve_base(sb).saturating_mul(n.max(0) as u64)
}

/// `leaseFree`: what it has beside them.
fn free(sb: &Sandbox, purse: &Value, more: i64) -> u64 {
    sponsor::drops(purse, "Balance").saturating_sub(locked(sb, purse, more))
}

fn give(sb: &mut Sandbox, from: &Id, to: &Id, drops: u64) -> Step {
    if drops == 0 {
        return Ok(());
    }
    step(holding::account_send(sb, from, to, &xrp(drops)?, true))
}

fn xrp(drops: u64) -> Said<Amount> {
    sum(HeldAsset::Xrp, int(drops as i64), NEAR)
}

// ---- the loan -------------------------------------------------------------------------------------------------------

/// `LoanSet::preclaim`: XRP, and enough of it for one account.
pub(crate) fn may_begin(tx: &TxFields, sb: &Sandbox, asset: HeldAsset) -> Step {
    if !asked(tx, sb) {
        return Ok(());
    }
    no(!matches!(asset, HeldAsset::Xrp), TxResult::WrongAsset)?;
    let held = NEAR.sub(number_field(&tx.fields, "PrincipalRequested"), number_field(&tx.fields, "LoanOriginationFee"))?;
    no(held < int(reserve_base(sb) as i64), TxResult::InsufficientReserve)
}

/// The account that keeps the money.
pub(crate) fn begin(sb: &mut Sandbox, loan: &Hash256) -> Said<Id> {
    crate::tx::misc::create_pseudo_account(sb, loan, crate::tx::misc::PseudoOwner::Own("LoanID"))
}

/// `payLeaseOnPayoff`: the last payment frees what the accounts do not need.
pub(super) fn paid(sb: &mut Sandbox, loan: &Value) -> Step {
    if !is_lease(loan) || !paid_off(loan) {
        return Ok(());
    }
    let (id, purse) = purse(sb, loan)?;
    let to = account(loan, "Borrower").ok_or(TxResult::TefBadLedger)?;
    let left = free(sb, &purse, 0);
    give(sb, &id, &to, left)
}

/// `preclaimLeaseRecover`.
pub(super) fn may_recover(sb: &Sandbox, loan: &Value) -> Step {
    no(!is_lease(loan) || flags(loan) & DEFAULTED == 0, TxResult::NoPermission)?;
    let (_, purse) = purse(sb, loan).map_err(|_| TxResult::TecInternal)?;
    no(free(sb, &purse, 0) == 0, TxResult::PrecisionLoss)
}

/// What the vault and the cover lost by it.
pub(super) fn claims(loan: &mut Value, vault: Number, cover: Number) {
    if is_lease(loan) {
        put(loan, "LeaseClaimVault", vault);
        put(loan, "LeaseClaimCover", cover);
    }
}

/// `leaseRecover`: what is free goes to the vault first, then to the cover, and the rest to the borrower.
pub(super) fn recover(sb: &mut Sandbox, loan: &mut Value, broker: &mut Value, vault: &mut Value) -> Step {
    if !is_lease(loan) || flags(loan) & DEFAULTED == 0 {
        return Ok(());
    }
    let (id, purse) = purse(sb, loan)?;
    let mut left = free(sb, &purse, 0);
    for (claim, entry) in [("LeaseClaimVault", &mut *vault), ("LeaseClaimCover", &mut *broker)] {
        let due = number_field(loan, claim);
        // `claimDrops`: up to the next whole drop.
        let part = if due > ZERO { sum(HeldAsset::Xrp, due, UP)?.mantissa.min(left) } else { 0 };
        if part == 0 {
            continue;
        }
        let to = account(entry, "Account").ok_or(TxResult::TefBadLedger)?;
        give(sb, &id, &to, part)?;
        if claim == "LeaseClaimVault" {
            vault_cash(entry, &xrp(part)?)?;
        } else {
            let cover = NEAR.add(number_field(entry, "CoverAvailable"), int(part as i64))?;
            put(entry, "CoverAvailable", cover);
        }
        let rest = NEAR.sub(due, int(part as i64))?;
        put(loan, claim, if rest > ZERO { rest } else { ZERO });
        left -= part;
    }
    let to = account(loan, "Borrower").ok_or(TxResult::TefBadLedger)?;
    give(sb, &id, &to, left)
}

/// `LoanDelete::preclaim`: no account lives on it any more, and after a default all of it is recovered.
pub(super) fn may_end(sb: &Sandbox, loan: &Value) -> Step {
    if !is_lease(loan) {
        return Ok(());
    }
    let (_, purse) = purse(sb, loan).map_err(|_| TxResult::TecInternal)?;
    let kept = flags(loan) & DEFAULTED != 0 && sponsor::drops(&purse, "Balance") != 0;
    no(u32_of(&purse, "SponsoringAccountCount").unwrap_or(0) > 0 || kept, TxResult::HasObligations)
}

/// Its account goes with the loan. How many entries of the borrower that makes.
pub(crate) fn end(sb: &mut Sandbox, loan: &Value) -> Said<i64> {
    if !is_lease(loan) {
        return Ok(1);
    }
    let (id, purse) = purse(sb, loan)?;
    let to = account(loan, "Borrower").ok_or(TxResult::TefBadLedger)?;
    give(sb, &id, &to, sponsor::drops(&purse, "Balance"))?;
    sb.delete(keylet::account_root_key(&id));
    Ok(2)
}

// ---- an account that is leased --------------------------------------------------------------------------------------

/// `preclaimLeasedAccount`: a payment that makes one.
pub(crate) fn may_make(tx: &TxFields, sb: &Sandbox) -> Step {
    if !has(&tx.fields, "LoanID") {
        return Ok(());
    }
    no(!on(sb), TxResult::Disabled)?;
    let loan = hash(&tx.fields, "LoanID").and_then(|k| read(sb, &k, "Loan")).filter(is_lease).ok_or(TxResult::NoEntry)?;
    let over = u32_of(&loan, "PaymentRemaining").unwrap_or(0) == 0 || flags(&loan) & (DEFAULTED | IMPAIRED) != 0;
    no(account(&loan, "Borrower") != Some(tx.account) || over, TxResult::NoPermission)?;
    let (_, purse) = purse(sb, &loan)?;
    no(locked(sb, &purse, 1) > sponsor::drops(&purse, "Balance"), TxResult::InsufficientReserve)
}

/// Who pays the reserve of an account that a payment makes: the sender, or the loan it names.
pub(crate) fn payer(tx: &TxFields, sb: &Sandbox) -> Id {
    let loan = hash(&tx.fields, "LoanID").and_then(|k| read(sb, &k, "Loan"));
    loan.and_then(|l| account(&l, "Account")).unwrap_or(tx.account)
}

/// `SponsorshipTransfer::preclaim`: the borrower of a loan that is paid off takes one over.
pub(super) fn may_take(tx: &TxFields, sb: &Sandbox, now: Option<Id>) -> Step {
    let loan = now.and_then(|by| loan_of(sb, &by)).filter(|l| !has(&tx.fields, "ObjectID") && paid_off(l));
    no(loan.is_none_or(|l| account(&l, "Borrower") != Some(tx.account)), TxResult::NoPermission)
}

/// He gets what the loan's account need not keep for it.
pub(super) fn freed(sb: &mut Sandbox, from: &Id, to: &Id) -> Step {
    let purse = root(sb, from).ok_or(TxResult::TefInternal)?;
    let left = free(sb, &purse, -1);
    give(sb, from, to, left)
}

/// Reaping: only by who pays for it, only an account that cannot stand on its own, and only as it could be deleted.
pub(super) fn may_reap(tx: &TxFields, sb: &Sandbox, of: &Id, now: Option<Id>) -> Step {
    let denied = TxResult::NoPermission;
    no(has(&tx.fields, "Sponsor") || has(&tx.fields, "ObjectID"), denied)?;
    let by = now.ok_or(denied)?;
    let by = acting(sb, &by).unwrap_or(by);
    no(by != tx.account, TxResult::Own("tecNO_SPONSOR_PERMISSION"))?;
    let theirs = root(sb, of).ok_or(TxResult::TecInternal)?;
    no(sponsor::drops(&theirs, "Balance") >= sponsor::reserve(sb, &theirs, 0, 1), denied)?;
    step(crate::tx::account::nothing_owed(sb, of, &theirs, 255, Some(&by)))?;
    // XRP that it set aside for others is its own.
    let set_aside = |e: &Value| e["LedgerEntryType"] == "Sponsorship" && account(e, "Owner") == Some(*of) && has(e, "FeeAmount");
    let all = crate::ledger::directory::dir_items(sb, &keylet::owner_dir_key(of));
    no(all.iter().filter_map(|k| json_at(sb, k)).any(|e| set_aside(&e)), TxResult::HasObligations)
}

pub(super) fn reap(tx: &TxFields, sb: &mut Sandbox, of: &Id) -> Step {
    let mut as_theirs = tx.clone();
    as_theirs.account = *of;
    as_theirs.fields = json!({"Destination": hex::encode(tx.account), "DestinationTag": 0});
    step(crate::tx::account::AccountDeleteTransactor.do_apply(&as_theirs, sb))
}
