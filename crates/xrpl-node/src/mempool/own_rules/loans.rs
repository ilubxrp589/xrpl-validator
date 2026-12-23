//! `LoanTransfer` (amendment `StructuredCredit`), as AlphaNet's build `c755b98` has it: a loan sold by one broker to another,
//! from vault to vault. `LoanTransfer.cpp`. Who must sign for the other broker is `authority/second.rs`'s.
//!
//! Its rules up to what the two vaults hold: whether the buyer's vault and cover are enough is not worked out.

use super::super::amount::asset;
use super::super::stobject::Field;
use super::ledger::{Entry, Ledger};
use super::{hash, value, who, Code, Outcome, Unknown, ACCOUNT, ASSET, F, NOT_KNOWN, NO_TIME, OWNER};
use xrpl_ledger::tx::mpt::HeldAsset;

const LT_LOAN: u16 = 0x0089;
const LT_BROKER: u16 = 0x0088;
const LT_VAULT: u16 = 0x0084;

const LOAN_ID: F = (5, 38);
const BROKER_ID: F = (5, 37);
const VAULT_ID: F = (5, 35);
const COUNTERPARTY: F = (8, 26);
const COUNTERPARTY_SIGNATURE: F = (14, 37);
const BORROWER: F = (8, 25);
const COLLATERAL_AMOUNT: F = (6, 253);
const MANAGEMENT_FEE_RATE: F = (1, 22);
const PAYMENT_REMAINING: F = (2, 59);
const NEXT_PAYMENT_DUE_DATE: F = (2, 58);
const LE_VERSION: F = (16, 6);
const VAULT_KIND: F = (16, 22);
const SUBSCRIPTION_DATE: F = (2, 75);
const REDEMPTION_DATE: F = (2, 76);
/// `lsfLoanDefault`, `lsfLoanImpaired`.
const LSF_IN_TROUBLE: u32 = 0x0003_0000;

pub(super) fn preflight(top: &[Field<'_>]) -> Result<(), &'static str> {
    let zero = |f| hash(top, f) == Some([0; 32]);
    if zero(LOAN_ID) || zero(BROKER_ID) { Err("temINVALID") } else { Ok(()) }
}

pub(super) fn apply(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    let no = |why| Code("tecNO_PERMISSION", why);
    let of = |e: &Entry, f| e.value(f).and_then(|v| <[u8; 32]>::try_from(v).ok());
    let loan = hash(top, LOAN_ID).and_then(|k| l.read(&k, LT_LOAN));
    let (Some(loan), Some(to)) = (loan, hash(top, BROKER_ID)) else { return Code("tecNO_ENTRY", "no such loan") };
    let Some(buying) = l.read(&to, LT_BROKER) else { return Code("tecNO_ENTRY", "no such broker") };
    let from = of(&loan, BROKER_ID);
    let vaults = |b: &Entry| of(b, VAULT_ID).and_then(|k| Some((k, l.read(&k, LT_VAULT)?)));
    let selling = from.and_then(|k| l.read(&k, LT_BROKER));
    let pair = selling.as_ref().and_then(vaults).zip(vaults(&buying));
    let (Some(selling), Some(((v1, from_vault), (v2, to_vault)))) = (selling, pair) else {
        return Code("tefBAD_LEDGER", "a broker or a vault of the two is not there");
    };
    if from == Some(to) || v1 == v2 {
        return no("the same broker, or the same vault");
    }
    let (seller, buyer) = (selling.account(OWNER), buying.account(OWNER));
    if Some(*account) != seller && Some(*account) != buyer {
        return no("neither of the two brokers' owner");
    }
    if seller != buyer {
        let other = if Some(*account) == seller { buyer } else { seller };
        if value(top, COUNTERPARTY_SIGNATURE).is_none() || who(top, COUNTERPARTY).is_some_and(|c| Some(c) != other) {
            return no("the other broker's owner has not signed");
        }
    }
    if loan.has(COLLATERAL_AMOUNT) {
        return no("the loan has collateral");
    }
    let (Some(a), Some(b)) = (from_vault.value(ASSET).and_then(asset), to_vault.value(ASSET).and_then(asset)) else {
        return Unknown("the vaults are not read");
    };
    if a != b {
        return Code("tecWRONG_ASSET", "the two vaults hold different assets");
    }
    let byte = |e: &Entry, f| e.value(f).and_then(|v| v.first().copied()).unwrap_or(0);
    let rate = |e: &Entry| e.value(MANAGEMENT_FEE_RATE).map(<[u8]>::to_vec).filter(|r| r.iter().any(|b| *b != 0));
    if byte(&from_vault, LE_VERSION) != byte(&to_vault, LE_VERSION) || rate(&selling) != rate(&buying) {
        return no("the two vaults count, or the two brokers charge, otherwise");
    }
    if loan.flags() & LSF_IN_TROUBLE != 0 || loan.number(PAYMENT_REMAINING).unwrap_or(0) == 0 {
        return no("the loan is in default, impaired or paid off");
    }
    let Some(now) = l.now else { return NO_TIME };
    if now > loan.number(NEXT_PAYMENT_DUE_DATE).unwrap_or(0) {
        return no("a payment is late");
    }
    if loan.account(BORROWER) == buyer {
        return no("the borrower's own broker");
    }
    // A closed-ended vault buys while it invests: from the second after it opened, until it pays back.
    if byte(&to_vault, VAULT_KIND) == 1 {
        let dates = to_vault.number(SUBSCRIPTION_DATE).zip(to_vault.number(REDEMPTION_DATE));
        if !dates.is_some_and(|(opens, ends)| now > opens && now < ends) {
            return no("the buyer's vault does not invest now");
        }
    }
    for v in [&from_vault, &to_vault] {
        match v.account(ACCOUNT).and_then(|id| l.is_frozen(&id, &a)) {
            None => return NOT_KNOWN,
            Some(true) => return Code(if matches!(a, HeldAsset::Mpt(_)) { "tecLOCKED" } else { "tecFROZEN" }, "frozen for a vault"),
            Some(false) => {}
        }
    }
    Unknown("whether the buyer's vault and cover are enough is not worked out")
}
