//! Sponsorships (amendment `Sponsor`): XRP and a number of entries set aside for somebody (`SponsorshipSet.cpp`), and who pays
//! the reserve of an entry or an account that is there already (`SponsorshipTransfer.cpp`). Who pays for what a transaction makes
//! is `tx::sponsor`'s, and leased accounts are [`lease`]'s.

use super::*;
use crate::ledger::invariants::entry_owner_count;

const KIND: &str = "Sponsorship";
type Id = [u8; 20];

// ---- SponsorshipSet -------------------------------------------------------------------------------------------------

const DELETE: u32 = 0x0010_0000;
/// The transaction's flags that set and clear one of the entry's.
const SIGNS: [(u32, u32, u32); 2] = [(0x0001_0000, 0x0002_0000, 0x0001_0000), (0x0004_0000, 0x0008_0000, 0x0002_0000)];

fn delta(v: &Value, f: &str) -> i128 {
    v.get(f).and_then(|a| a.as_str()?.parse().ok()).unwrap_or(0)
}

fn count(v: &Value, f: &str) -> i64 {
    v.get(f).and_then(Value::as_i64).unwrap_or(0)
}

/// Who gives and who is given.
fn both(tx: &TxFields) -> (Id, Id) {
    let who = |f| account(&tx.fields, f).unwrap_or(tx.account);
    (who("CounterpartySponsor"), who("Sponsee"))
}

pub(super) fn set_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (by, to) = both(tx);
    let f = &tx.fields;
    no(by == to, TxResult::TecInternal)?;
    let roots = [root(sb, &by).ok_or(TxResult::NoDst)?, root(sb, &to).ok_or(TxResult::NoDst)?];
    no(roots.iter().any(crate::tx::misc::is_pseudo_root), TxResult::TecPseudoAccount)?;
    let old = read(sb, &sponsor::sponsorship_key(&by, &to), KIND);
    if flags(f) & DELETE != 0 {
        return no(old.is_none(), TxResult::NoEntry);
    }
    let was = old.clone().unwrap_or_default();
    let entries = count(&was, "RemainingOwnerCount") + count(f, "RemainingOwnerCountDelta");
    no(entries > i64::from(u32::MAX), TxResult::LimitExceeded)?;
    let below = |f_: &str, n: i128| has(f, f_) && n <= 0;
    let nothing_new = below("FeeAmountDelta", delta(f, "FeeAmountDelta")) || below("RemainingOwnerCountDelta", count(f, "RemainingOwnerCountDelta").into());
    let left = delta(&was, "FeeAmount") + delta(f, "FeeAmountDelta") > 0 || entries > 0;
    no(old.is_none() && nothing_new || !left, TxResult::NoPermission)
}

pub(super) fn set(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (by, to) = both(tx);
    let f = &tx.fields;
    let key = sponsor::sponsorship_key(&by, &to);
    let old = read(sb, &key, KIND);
    if flags(f) & DELETE != 0 {
        return ended(sb, &key, &old.ok_or(TxResult::TecInternal)?);
    }
    let pays = |sb: &mut Sandbox, n: i128| {
        if let Some(mut r) = root(sb, &by) {
            r["Balance"] = json!((delta(&r, "Balance") - n).to_string());
            put_json(sb, keylet::account_root_key(&by), &r);
        }
    };
    let Some(mut s) = old else {
        let fee = delta(f, "FeeAmountDelta");
        let left = i128::from(balance(sb, &by)) - fee;
        no(left < 0 || left < i128::from(reserve(sb, &by, 1)), TxResult::Unfunded)?;
        let mut s = json!({"LedgerEntryType": KIND, "Owner": hex::encode(by), "Sponsee": hex::encode(to), "Flags": 0});
        if fee > 0 {
            s["FeeAmount"] = json!(fee.to_string());
            pays(sb, fee);
        }
        if delta(f, "MaxFee") > 0 {
            s["MaxFee"] = f["MaxFee"].clone();
        }
        sponsor::set_count(&mut s, "RemainingOwnerCount", count(f, "RemainingOwnerCountDelta"));
        s["Flags"] = json!(signs(0, flags(f)));
        s["OwnerNode"] = listed(sb, &by, &key);
        s["SponseeNode"] = listed(sb, &to, &key);
        owner_count_add(sb, &by, 1);
        put_json(sb, key, &s);
        return Ok(());
    };
    if has(f, "FeeAmountDelta") {
        let was = delta(&s, "FeeAmount");
        let more = delta(f, "FeeAmountDelta").max(-was);
        no(more > i128::from(balance(sb, &by)), TxResult::Unfunded)?;
        pays(sb, more);
        no(balance(sb, &by) < reserve(sb, &by, 0), TxResult::Unfunded)?;
        set_or_drop(&mut s, "FeeAmount", was + more);
    }
    if has(f, "MaxFee") {
        set_or_drop(&mut s, "MaxFee", delta(f, "MaxFee"));
    }
    if has(f, "RemainingOwnerCountDelta") {
        let n = count(&s, "RemainingOwnerCount") + count(f, "RemainingOwnerCountDelta");
        sponsor::set_count(&mut s, "RemainingOwnerCount", n);
    }
    s["Flags"] = json!(signs(flags(&s), flags(f)));
    put_json(sb, key, &s);
    Ok(())
}

fn signs(mut now: u32, asked: u32) -> u32 {
    for (set, clear, flag) in SIGNS {
        now |= if asked & set != 0 { flag } else { 0 };
        now &= if asked & clear != 0 { !flag } else { !0 };
    }
    now
}

fn set_or_drop(s: &mut Value, f: &str, drops: i128) {
    if drops == 0 {
        s.as_object_mut().map(|o| o.remove(f));
    } else {
        s[f] = json!(drops.to_string());
    }
}

/// Those of an account that is deleted, whoever's they are.
pub(crate) fn all_ended(sb: &mut Sandbox, of: &Id) -> TxResult {
    for k in crate::ledger::directory::dir_items(sb, &keylet::owner_dir_key(of)) {
        if let Some(s) = read(sb, &k, KIND) {
            if let Err(refused) = ended(sb, &k, &s) {
                return refused;
            }
        }
    }
    TxResult::Success
}

/// `deleteSponsorshipObject`: what is left of the XRP goes back.
fn ended(sb: &mut Sandbox, key: &Hash256, s: &Value) -> Step {
    let (by, to) = account(s, "Owner").zip(account(s, "Sponsee")).ok_or(TxResult::TecInternal)?;
    crate::ledger::directory::owner_dir_remove(sb, &by, key, page(s, "OwnerNode"), false);
    crate::ledger::directory::owner_dir_remove(sb, &to, key, page(s, "SponseeNode"), false);
    sponsor::gone(sb, &by, s, 1);
    let mut r = root(sb, &by).ok_or(TxResult::TecInternal)?;
    r["Balance"] = json!((delta(&r, "Balance") + delta(s, "FeeAmount")).to_string());
    put_json(sb, keylet::account_root_key(&by), &r);
    sb.delete(*key);
    Ok(())
}

// ---- SponsorshipTransfer --------------------------------------------------------------------------------------------

const END: u32 = 0x0001_0000;
const CREATE: u32 = 0x0002_0000;
/// `tfSponsorshipReap`, which no network without `AccountLeasing` lets through.
const REAP: u32 = 0x0008_0000;

/// The field of the entry that names who pays for the account's side of it; None: the account does not own it, or nobody can pay for
/// such an entry.
fn field_of(sb: &Sandbox, e: &Value, key: &Hash256, owner: &Id) -> Option<&'static str> {
    const LOW: u32 = 0x0001_0000;
    const HIGH: u32 = 0x0002_0000;
    const ACCEPTED: u32 = 0x0001_0000;
    let is = |f: &str| account(e, f) == Some(*owner);
    let limit = |f: &str| crate::tx::offer::amount_issuer20(&e[f]) == Some(*owner);
    let mine = match e["LedgerEntryType"].as_str()? {
        "Check" | "Escrow" | "PayChannel" | "MPToken" | "Delegate" | "DepositPreauth" => is("Account"),
        "MPTokenIssuance" | "TokenIssuance" => is("Issuer"),
        "SignerList" => sb.exists(key) && *key == keylet::signers_key(owner),
        "Credential" => is(if flags(e) & ACCEPTED != 0 { "Subject" } else { "Issuer" }),
        "TransactionProposal" => is("Owner"),
        "RippleState" => {
            return if flags(e) & HIGH != 0 && limit("HighLimit") {
                Some("HighSponsor")
            } else if flags(e) & LOW != 0 && limit("LowLimit") {
                Some("LowSponsor")
            } else {
                None
            };
        }
        _ => false,
    };
    mine.then_some("Sponsor")
}

/// What is sponsored, its key and its field: an entry of the account, or its root.
fn target(tx: &TxFields, sb: &Sandbox, of: &Id) -> Said<(Hash256, Value, &'static str)> {
    if !has(&tx.fields, "ObjectID") {
        return Ok((keylet::account_root_key(of), root(sb, of).ok_or(TxResult::TefInternal)?, "Sponsor"));
    }
    let key = hash(&tx.fields, "ObjectID").ok_or(TxResult::Malformed)?;
    let e = json_at(sb, &key).ok_or(TxResult::NoEntry)?;
    let field = field_of(sb, &e, &key, of).ok_or(TxResult::NoPermission)?;
    Ok((key, e, field))
}

pub(super) fn transfer_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let f = &tx.fields;
    let by = sponsor::of(tx, sponsor::PAYS_RESERVE);
    no(by.is_some_and(|by| root(sb, &by).is_none()), TxResult::TecInternal)?;
    let of = account(f, "Sponsee").unwrap_or(tx.account);
    no(root(sb, &of).is_none(), if has(f, "Sponsee") { TxResult::NoAccount } else { TxResult::TecInternal })?;
    let (_, e, field) = target(tx, sb, &of)?;
    let now = sponsor::of_entry(&e, field);
    let account = !has(f, "ObjectID");
    let lent = now.filter(|_| account);
    let wrong = match flags(f) & (END | CREATE | REAP) {
        CREATE => by.is_none() || now.is_some(),
        END => {
            let acting = lent.and_then(|by| lease::acting(sb, &by));
            by.is_some() || now.is_none() || (now != Some(tx.account) && tx.account != of && acting != Some(tx.account))
        }
        REAP => return lease::may_reap(tx, sb, &of, now),
        _ if by.is_none() && lease::on(sb) => return lease::may_take(tx, sb, now),
        // moved to another sponsor
        _ => by.is_none() || now.is_none() || now == by || lent.is_some_and(|by| lease::loan_of(sb, &by).is_some()),
    };
    no(wrong, TxResult::NoPermission)
}

pub(super) fn transfer(tx: &TxFields, sb: &mut Sandbox) -> Step {
    const SHORT: TxResult = TxResult::InsufficientReserve;
    let f = &tx.fields;
    let of = account(f, "Sponsee").unwrap_or(tx.account);
    let (key, e, field) = target(tx, sb, &of)?;
    let old = sponsor::of_entry(&e, field);
    let me = keylet::account_root_key(&of);
    // An entry counts among the entries, an account among the accounts, of who pays for it.
    let entry = has(f, "ObjectID");
    let n = if entry { entry_owner_count(&e) } else { 1 };
    let (entries, accounts) = if entry { (n, 0) } else { (0, 1) };
    let counted = if entry { "SponsoringOwnerCount" } else { "SponsoringAccountCount" };
    if flags(f) & END != 0 {
        let old = old.ok_or(TxResult::TefInternal)?;
        let before = balance(sb, &of) + if of == tx.account { tx.account_fee() } else { 0 };
        if !entry || amendments::fix_cleanup_3_4_0(sb) {
            sponsor::check(sb, tx, &of, before, None, entries, accounts, SHORT)?;
        }
        if entry {
            sponsor::add(sb, me, "SponsoredOwnerCount", -n);
        }
        sponsor::add(sb, keylet::account_root_key(&old), counted, -n);
        return named(sb, &key, field, None);
    }
    if flags(f) & REAP != 0 {
        return lease::reap(tx, sb, &of);
    }
    // Who takes over a leased account names nobody else, and is given what it freed.
    let named_by = sponsor::of(tx, sponsor::PAYS_RESERVE);
    if let Some(from) = old.filter(|_| named_by.is_none()) {
        lease::freed(sb, &from, &tx.account)?;
    }
    let by = named_by.unwrap_or(tx.account);
    sponsor::check(sb, tx, &of, balance(sb, &of), Some(by), entries, accounts, SHORT)?;
    match old {
        Some(old) => sponsor::add(sb, keylet::account_root_key(&old), counted, -n),
        None if entry => sponsor::add(sb, me, "SponsoredOwnerCount", n),
        None => {}
    }
    sponsor::add(sb, keylet::account_root_key(&by), counted, n);
    if entry {
        sponsor::add(sb, sponsor::sponsorship_key(&by, &of), "RemainingOwnerCount", -n);
    }
    named(sb, &key, field, Some(by))
}

fn named(sb: &mut Sandbox, key: &Hash256, field: &str, by: Option<Id>) -> Step {
    let mut e = json_at(sb, key).ok_or(TxResult::TefInternal)?;
    e.as_object_mut().map(|o| o.remove(field));
    sponsor::mark(&mut e, field, by);
    put_json(sb, *key, &e);
    Ok(())
}
