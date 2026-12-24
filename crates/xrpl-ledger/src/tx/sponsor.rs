//! Who pays: the reserve of an entry, of an account, and a transaction's fee (amendment `Sponsor`, on AlphaNet only;
//! `SponsorHelpers.cpp`, `AccountRootHelpers.cpp` of its build).
//!
//! Three counts stand beside an account's OwnerCount: the entries others pay for (SponsoredOwnerCount), the entries it pays for
//! (SponsoringOwnerCount) and the accounts it pays for (SponsoringAccountCount); an account that another one pays for names it (Sponsor).
//! On a network without the amendment none of these fields exists, and each function here is what the engine did before.

use serde_json::{json, Value};
use xrpl_core::types::Hash256;

use crate::ledger::sandbox::Sandbox;
use crate::ledger::transactor::{TxFields, TxResult};
use crate::ledger::{fees, keylet};
use crate::tx::offer::{decode20, json_at, owner_count_add, put_json};

type Id = [u8; 20];

/// The amendment's ID.
const SPONSOR: &str = "BE1F90581635DBCEBFC4678C4B54FEDDC1A17B50FD02CFE765A4132A342126AC";

/// SponsorFlags: `spfSponsorFee`, `spfSponsorReserve`.
pub const PAYS_FEE: u64 = 1;
pub const PAYS_RESERVE: u64 = 2;

fn count(v: &Value, field: &str) -> i64 {
    v.get(field).and_then(Value::as_u64).unwrap_or(0) as i64
}

pub(crate) fn drops(v: &Value, field: &str) -> u64 {
    v.get(field).and_then(|b| b.as_str()?.parse().ok()).unwrap_or(0)
}

fn root(sb: &Sandbox, id: &Id) -> Option<Value> {
    json_at(sb, &keylet::account_root_key(id))
}

/// `keylet::sponsorship(sponsor, sponsee)`.
pub fn sponsorship_key(sponsor: &Id, sponsee: &Id) -> Hash256 {
    crate::shamap::hash::sha512_half(&[&[0, b'>'], &sponsor[..], &sponsee[..]].concat())
}

/// The transaction's sponsor, if it pays this.
pub fn of(tx: &TxFields, pays: u64) -> Option<Id> {
    let flags = tx.fields.get("SponsorFlags")?.as_u64()?;
    if flags & pays == 0 {
        return None;
    }
    decode20(tx.fields.get("Sponsor")?.as_str()?)
}

/// `getEffectiveTxReserveSponsor`: who pays the reserve of what this transaction makes for the account.
pub fn payer(tx: &TxFields, account: &Id) -> Option<Id> {
    of(tx, PAYS_RESERVE).filter(|_| *account == tx.account)
}

/// `accountReserve(view, root, {owners, accounts})`: what the account must hold with so many entries and accounts more.
pub fn reserve(sb: &Sandbox, root: &Value, owners: i64, accounts: i64) -> u64 {
    let owns = (count(root, "OwnerCount") - count(root, "SponsoredOwnerCount") + count(root, "SponsoringOwnerCount") + owners).max(0) as u64;
    let own = i64::from(root.get("Sponsor").is_none());
    let bases = (own + count(root, "SponsoringAccountCount") + accounts).max(0) as u64;
    fees::reserve_base(sb).saturating_mul(bases).saturating_add(fees::reserve_inc(sb).saturating_mul(owns))
}

/// `ownerCount(root)`: the entries whose reserve the account itself pays.
pub fn owns(root: &Value) -> i64 {
    (count(root, "OwnerCount") - count(root, "SponsoredOwnerCount") + count(root, "SponsoringOwnerCount")).max(0)
}

/// `checkReserve`: whether the account, or who pays for it, holds enough for so many entries and accounts more. `balance` is
/// the account's own, of which the caller knows from when.
#[allow(clippy::too_many_arguments)]
pub fn check(sb: &Sandbox, tx: &TxFields, account: &Id, balance: u64, by: Option<Id>, owners: i64, accounts: i64, code: TxResult) -> Result<(), TxResult> {
    let mine = root(sb, account).ok_or(TxResult::TefInternal)?;
    let Some(by) = by else {
        return if balance < reserve(sb, &mine, owners, accounts) { Err(code) } else { Ok(()) };
    };
    let theirs = root(sb, &by).ok_or(TxResult::TecInternal)?;
    let set_aside = json_at(sb, &sponsorship_key(&by, account));
    if of(tx, PAYS_RESERVE).is_some() && set_aside.is_none() && tx.fields.get("SponsorSignature").is_none() {
        return Err(TxResult::TecInternal);
    }
    if owners > 0 && set_aside.is_some_and(|s| count(&s, "RemainingOwnerCount") < owners) {
        return Err(code);
    }
    if drops(&theirs, "Balance") < reserve(sb, &theirs, owners, accounts) { Err(code) } else { Ok(()) }
}

/// [`check`] of so many entries more for the transaction's account, with its balance before the fee.
pub fn affords(sb: &Sandbox, tx: &TxFields, owners: i64, code: TxResult) -> Result<(), TxResult> {
    let mine = root(sb, &tx.account).ok_or(TxResult::TefInternal)?;
    check(sb, tx, &tx.account, drops(&mine, "Balance").saturating_add(tx.account_fee()), payer(tx, &tx.account), owners, 0, code)
}

/// A count that is not kept when it is zero.
pub fn set_count(v: &mut Value, field: &str, n: i64) {
    let n = n.clamp(0, i64::from(u32::MAX));
    if n == 0 {
        v.as_object_mut().map(|o| o.remove(field));
    } else {
        v[field] = json!(n);
    }
}

/// More or less of a count of an entry that is there.
pub fn add(sb: &mut Sandbox, key: Hash256, field: &str, n: i64) {
    if let Some(mut e) = json_at(sb, &key) {
        let now = count(&e, field) + n;
        set_count(&mut e, field, now);
        put_json(sb, key, &e);
    }
}

/// `adjustOwnerCountSigned`: the account owns so many entries more or fewer, whose reserve `by` pays.
pub fn owner_count(sb: &mut Sandbox, account: &Id, by: Option<Id>, n: i64) {
    if let Some(by) = by {
        add(sb, keylet::account_root_key(account), "SponsoredOwnerCount", n);
        add(sb, keylet::account_root_key(&by), "SponsoringOwnerCount", n);
        if n > 0 {
            add(sb, sponsorship_key(&by, account), "RemainingOwnerCount", -n);
        }
    }
    owner_count_add(sb, account, n);
}

/// Who pays an entry's reserve (`getLedgerEntryReserveSponsor`).
pub fn of_entry(entry: &Value, field: &str) -> Option<Id> {
    decode20(entry.get(field)?.as_str()?)
}

/// `decreaseOwnerCountForObject`: the entry goes, and with it so many of its owner's count and of who paid for it.
pub fn gone(sb: &mut Sandbox, owner: &Id, entry: &Value, n: i64) {
    owner_count(sb, owner, of_entry(entry, "Sponsor"), -n);
}

/// The entry names who pays for it (`addSponsorToLedgerEntry`).
pub fn mark(entry: &mut Value, field: &str, by: Option<Id>) {
    if let Some(by) = by {
        entry[field] = json!(hex::encode(by));
    }
}

/// The side of a trust line that pays the reserve no longer: its count goes, and its sponsor's.
pub fn line_side_gone(sb: &mut Sandbox, line: &mut Value, high: bool, owner: &Id) {
    let field = if high { "HighSponsor" } else { "LowSponsor" };
    owner_count(sb, owner, of_entry(line, field), -1);
    line.as_object_mut().map(|o| o.remove(field));
}

/// Who takes a fee's place in the ledger, and how much of it the fee may take.
pub struct FeePayer {
    pub key: Hash256,
    pub field: &'static str,
    /// What is there.
    pub holds: u64,
    /// How much of that the fee may take: not a sponsor's reserve, not more than a sponsorship allows for one fee.
    pub may_take: u64,
    /// A sponsor pays, who is not charged a part of a fee it cannot pay whole.
    pub sponsor: bool,
}

/// `Transactor::getFeePayer`: the XRP a sponsor has set aside for the account (or for its delegate), or a sponsor who signs too,
/// or the delegate, or the account. `None` when that is not in the ledger.
pub fn fee_payer(sb: &Sandbox, tx: &TxFields) -> Option<FeePayer> {
    let initiator = tx.delegate().unwrap_or(tx.account);
    if let Some(by) = of(tx, PAYS_FEE) {
        let key = sponsorship_key(&by, &initiator);
        if let Some(s) = json_at(sb, &key) {
            let holds = drops(&s, "FeeAmount");
            let may_take = if s.get("MaxFee").is_some() { holds.min(drops(&s, "MaxFee")) } else { holds };
            return Some(FeePayer { key, field: "FeeAmount", holds, may_take, sponsor: true });
        }
        let theirs = root(sb, &by)?;
        let holds = drops(&theirs, "Balance");
        return Some(FeePayer { key: keylet::account_root_key(&by), field: "Balance", holds, may_take: holds.saturating_sub(reserve(sb, &theirs, 0, 0)), sponsor: true });
    }
    let holds = drops(&root(sb, &initiator)?, "Balance");
    Some(FeePayer { key: keylet::account_root_key(&initiator), field: "Balance", holds, may_take: holds, sponsor: false })
}

/// `by` pays from now on for so many of the owner's entries, which are counted as theirs already.
fn takes_over(sb: &mut Sandbox, owner: &Id, by: &Id, n: i64) {
    add(sb, keylet::account_root_key(owner), "SponsoredOwnerCount", n);
    add(sb, keylet::account_root_key(by), "SponsoringOwnerCount", n);
    add(sb, sponsorship_key(by, owner), "RemainingOwnerCount", -n);
}

/// The entry a helper has just made for its owner, and counted as theirs, is paid for by a sponsor, if there is one.
pub fn pays(sb: &mut Sandbox, key: &Hash256, owner: &Id, by: Option<Id>, n: i64) {
    let Some(by) = by else { return };
    if let Some(mut e) = json_at(sb, key) {
        mark(&mut e, "Sponsor", Some(by));
        put_json(sb, *key, &e);
        takes_over(sb, owner, &by, n);
    }
}

/// [`pays`], of the owner's side of a trust line.
pub fn pays_line(sb: &mut Sandbox, key: &Hash256, owner: &Id, by: Option<Id>) {
    let Some(by) = by else { return };
    if let Some(mut line) = json_at(sb, key) {
        let low = line["LowLimit"]["issuer"].as_str().and_then(decode20) == Some(*owner);
        mark(&mut line, if low { "LowSponsor" } else { "HighSponsor" }, Some(by));
        put_json(sb, *key, &line);
        takes_over(sb, owner, &by, 1);
    }
}

/// Whether the amendment is on.
pub fn on(sb: &Sandbox) -> bool {
    crate::ledger::amendments::enabled(sb, SPONSOR)
}

/// [`check`] of entries more, asked before the fee is taken: what a sponsor who signs too will pay for the fee is not theirs any more.
pub fn check_before_fee(sb: &Sandbox, tx: &TxFields, account: &Id, balance: u64, by: Option<Id>, owners: i64, code: TxResult) -> Result<(), TxResult> {
    check(sb, tx, account, balance, by, owners, 0, code)?;
    let Some(by) = by else { return Ok(()) };
    let theirs = root(sb, &by).ok_or(TxResult::TecInternal)?;
    let due = fee_payer(sb, tx).filter(|p| p.key == keylet::account_root_key(&by)).map_or(0, |_| tx.fee);
    if drops(&theirs, "Balance").saturating_sub(due) < reserve(sb, &theirs, owners, 0) { Err(code) } else { Ok(()) }
}

/// `Transactor::checkSponsor`: a sponsor who does not sign has set something aside for the account (or for its delegate), and does
/// not ask to sign for this.
pub fn may_name(tx: &TxFields, sb: &Sandbox) -> Result<(), TxResult> {
    /// What of a sponsorship its sponsor wants to sign for: `lsfSponsorshipRequireSignForFee`, `lsfSponsorshipRequireSignForReserve`.
    const SIGNS: [(u64, u64); 2] = [(PAYS_FEE, 0x0001_0000), (PAYS_RESERVE, 0x0002_0000)];
    const NO: TxResult = TxResult::Own("terNO_PERMISSION");
    let Some(by) = tx.fields.get("Sponsor").and_then(|s| decode20(s.as_str()?)) else { return Ok(()) };
    if tx.delegate().is_some() && of(tx, PAYS_RESERVE).is_some() {
        return Err(TxResult::Own("temINVALID"));
    }
    root(sb, &by).ok_or(TxResult::NoAccount)?;
    if tx.fields.get("SponsorSignature").is_some() {
        return Ok(());
    }
    let s = json_at(sb, &sponsorship_key(&by, &tx.delegate().unwrap_or(tx.account))).ok_or(NO)?;
    let wants = |(pays, flag)| of(tx, pays).is_some() && count(&s, "Flags") as u64 & flag != 0;
    if SIGNS.into_iter().any(wants) { Err(NO) } else { Ok(()) }
}
