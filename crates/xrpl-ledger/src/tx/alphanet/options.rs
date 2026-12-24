//! Rights to buy or sell later at a price agreed now (amendment `Options`): `OptionPairCreate.cpp`, `OptionCreate.cpp`,
//! `OptionSettle.cpp`, `OptionHelpers.cpp`. Ported as that code is, with what looks like a mistake in it (the public lab repo's
//! `findings/2026-12-23-options-settling.md`): a ledger must come out as xrpld's does.

use std::collections::BTreeMap;

use super::*;
use crate::flow::st_amount::{mul_round, StAmount};
use crate::ledger::directory::{dir_insert_with, dir_items, dir_remove};
use crate::tx::misc::{create_pseudo_account, PseudoOwner};

const OFFER: &str = "OptionOffer";
const PUT: u32 = 0x0001_0000;
const MARKET: u32 = 0x0002_0000;
const SELL: u32 = 0x0008_0000;
/// OptionSettle's.
const EXPIRE: u32 = 0x0001_0000;
const CLOSE: u32 = 0x0002_0000;

type Issue = ([u8; 20], [u8; 20]);

/// An issued currency or XRP: its code, and its issuer (nobody: XRP).
fn issue(asset: &HeldAsset) -> Issue {
    match asset {
        HeldAsset::Iou { currency, issuer } => (*currency, *issuer),
        _ => ([0; 20], [0; 20]),
    }
}

fn asset_of(v: &Value, f: &str) -> Option<HeldAsset> {
    crate::tx::mpt::parse_asset(v.get(f)?)
}

fn pair_key(a: Issue, b: Issue) -> Hash256 {
    let (low, high) = if a <= b { (a, b) } else { (b, a) };
    index(b'#', &[&low.1, &low.0, &high.1, &high.0])
}

/// A series: the asset, the strike in whole units, the day.
struct Series {
    asset: HeldAsset,
    strike: u64,
    ends: u32,
}

impl Series {
    fn parts(&self) -> Vec<u8> {
        let (currency, issuer) = issue(&self.asset);
        [&issuer[..], &currency, &self.strike.to_be_bytes(), &self.ends.to_be_bytes()].concat()
    }
    fn key(&self) -> Hash256 {
        index(b'$', &[&self.parts()])
    }
    /// `getOptionBookBase`: the book, its last eight bytes the premium.
    fn book(&self, premium: u64) -> Hash256 {
        let mut key = index(b'B', &[&self.parts()]);
        key.0[24..].copy_from_slice(&premium.to_be_bytes());
        key
    }
}

/// `static_cast<std::int64_t>(Number(amount))`.
fn whole(a: &Amount) -> u64 {
    a.number().to_drops(Rounding::ToNearest).unwrap_or(0) as u64
}

/// `mulRound(price, quantity, asset, false)`.
fn times(price: &Amount, quantity: u32) -> Result<Amount, TxResult> {
    let native = price.asset == HeldAsset::Xrp;
    let one = StAmount { native, negative: price.negative, mantissa: price.mantissa, exponent: price.exponent };
    let n = if native { StAmount::drops(u64::from(quantity)) } else { StAmount::iou_me(false, crate::tx::offer::norm16((u128::from(quantity), 0))) };
    let r = mul_round(&one, &n, native, false).map_err(|_| TxResult::TefException)?;
    Ok(Amount { asset: price.asset, negative: r.negative, mantissa: r.mantissa, exponent: r.exponent })
}

/// So many of the asset.
fn units(asset: HeldAsset, quantity: u32) -> Result<Amount, TxResult> {
    Amount::new(asset, u128::from(quantity), 0, false, Rounding::ToNearest).map_err(|_| TxResult::TefException)
}

pub(super) fn pair_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (a, b) = asset_of(&tx.fields, "Asset").zip(asset_of(&tx.fields, "Asset2")).ok_or(TxResult::Malformed)?;
    no(sb.exists(&pair_key(issue(&a), issue(&b))), TxResult::Duplicate)
}

pub(super) fn pair(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (a, b) = asset_of(&tx.fields, "Asset").zip(asset_of(&tx.fields, "Asset2")).ok_or(TxResult::Malformed)?;
    let key = pair_key(issue(&a), issue(&b));
    let id = create_pseudo_account(sb, &key, PseudoOwner::Own("OptionPairID"))?;
    // By the currency, then the issuer.
    let (low, high) = if issue(&a) <= issue(&b) { ("Asset", "Asset2") } else { ("Asset2", "Asset") };
    let node = listed(sb, &id, &key);
    let p = json!({"LedgerEntryType": "OptionPair", "Flags": 0, "Account": hex::encode(id), "Asset": tx.fields[low], "Asset2": tx.fields[high], "OwnerNode": node});
    put_json(sb, key, &p);
    Ok(())
}

/// Somebody whose offer was met: which, whose, how many, at what premium.
struct Met {
    offer: Hash256,
    owner: [u8; 20],
    quantity: u32,
    premium: Amount,
}

fn sealed(owner: &[u8; 20], offer: &Hash256, quantity: u32) -> Value {
    json!({"SealedOption": {"Owner": hex::encode(owner), "OptionOfferID": hex::encode_upper(offer.0), "Quantity": quantity}})
}

fn seals(offer: &Value) -> Vec<Value> {
    offer["SealedOptions"].as_array().cloned().unwrap_or_default()
}

/// The seals of an offer but those with this other one (`withoutSealedOption`).
fn seals_without(offer: &Value, other: &Hash256) -> Vec<Value> {
    let is = |s: &Value| s.get("SealedOption").and_then(|s| hash(s, "OptionOfferID")) == Some(*other);
    seals(offer).into_iter().filter(|s| !is(s)).collect()
}

/// Walk the series' book, the lowest premium first, and seal up to `quantity` with the offers `takes` says yes to, for
/// `owner`'s offer `mine`.
fn meet(sb: &mut Sandbox, s: &Series, quantity: u32, owner: &[u8; 20], mine: &Hash256, takes: impl Fn(&Hash256, &Value) -> bool) -> Vec<Met> {
    let base = s.book(0);
    let mut met: Vec<Met> = Vec::new();
    let mut left = quantity;
    for dir in sb.keys_with_prefix(&base.0[..24]).into_iter().filter(|k| *k != base) {
        for id in dir_items(sb, &dir) {
            let Some(mut o) = json_at(sb, &id) else { continue };
            let open = u32_of(&o, "OpenInterest").unwrap_or(0);
            if open == 0 || !takes(&id, &o) {
                continue;
            }
            let (Some(who), Some(premium)) = (account(&o, "Owner"), amount(&o, "Premium")) else { continue };
            let n = open.min(left);
            o["OpenInterest"] = json!(open - n);
            let mut all = seals(&o);
            all.push(sealed(owner, mine, n));
            o["SealedOptions"] = json!(all);
            put_json(sb, id, &o);
            met.push(Met { offer: id, owner: who, quantity: n, premium });
            left -= n;
            if left == 0 {
                return met;
            }
        }
    }
    met
}

/// `accountHolds(…, ZeroIfFrozen)` against an amount; of XRP, all there is.
fn has_all(sb: &Sandbox, id: &[u8; 20], a: &Amount) -> Step {
    if a.asset == HeldAsset::Xrp {
        return no(balance(sb, id) < a.mantissa, TxResult::UnfundedPayment);
    }
    let held = holding::account_holds(sb, id, &a.asset, true, false);
    no(held.negative || held.number() < a.number(), TxResult::InsufficientFunds)
}

/// `transferTokens`.
fn transfer(sb: &mut Sandbox, from: &[u8; 20], to: &[u8; 20], a: &Amount) -> Step {
    has_all(sb, from, a)?;
    step(holding::account_send(sb, from, to, a, false))
}

fn xrp_moved(sb: &mut Sandbox, id: &[u8; 20], to: u64) -> Step {
    let mut r = root(sb, id).ok_or(TxResult::TecInternal)?;
    r["Balance"] = json!(to.to_string());
    put_json(sb, keylet::account_root_key(id), &r);
    Ok(())
}

/// `lockTokens`: tokens go to the pair's account; XRP goes nowhere, only the offer says so.
fn set_apart(sb: &mut Sandbox, pair: &[u8; 20], id: &[u8; 20], a: &Amount) -> Step {
    has_all(sb, id, a)?;
    if a.asset == HeldAsset::Xrp {
        return xrp_moved(sb, id, balance(sb, id) - a.mantissa);
    }
    step(holding::account_send(sb, id, pair, a, false)).map_err(|_| TxResult::TecInternal)
}

/// `unlockTokens`.
fn give_back(sb: &mut Sandbox, pair: &[u8; 20], id: &[u8; 20], a: &Amount) -> Step {
    if a.asset == HeldAsset::Xrp {
        return xrp_moved(sb, id, balance(sb, id) + a.mantissa);
    }
    step(holding::account_send(sb, pair, id, a, false)).map_err(|_| TxResult::TecInternal)
}

pub(super) fn create(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let fl = flags(f);
    let (put, market, sell) = (fl & PUT != 0, fl & MARKET != 0, fl & SELL != 0);
    let bad = TxResult::Malformed;
    let (strike, premium) = amount(f, "StrikePrice").zip(amount(f, "Premium")).ok_or(bad)?;
    let asset = asset_of(f, "Asset").ok_or(bad)?;
    let (quantity, ends) = u32_of(f, "Quantity").zip(u32_of(f, "Expiration")).ok_or(bad)?;
    let pair = read(sb, &pair_key(issue(&asset), issue(&strike.asset)), "OptionPair").ok_or(TxResult::NoEntry)?;
    let pair = account(&pair, "Account").ok_or(TxResult::TefBadLedger)?;
    let s = Series { asset, strike: whole(&strike), ends };
    let me = tx.account;
    let key = index(b'%', &[&me, &sequence(tx).to_be_bytes()]);
    let limit = premium.number();
    let met = meet(sb, &s, quantity, &me, &key, |_, o| {
        let theirs = flags(o);
        let price = amount(o, "Premium").map(|p| p.number());
        // A put meets puts; a call meets both.
        (!put || theirs & PUT != 0)
            && !(sell && theirs & SELL != 0)
            && (market || price.is_some_and(|p| if sell { p >= limit } else { p <= limit }))
    });
    let open = quantity - met.iter().map(|m| m.quantity).sum::<u32>();
    let locked = if put { times(&strike, quantity)? } else { units(asset, quantity)? };
    if sell {
        set_apart(sb, &pair, &me, &locked)?;
    }
    for m in &met {
        let due = times(&m.premium, m.quantity)?;
        let (from, to) = if sell { (m.owner, me) } else { (me, m.owner) };
        transfer(sb, &from, &to, &due)?;
    }
    // `createOffer`: the balance as it stands.
    no(balance(sb, &me) < reserve(sb, &me, 1), TxResult::InsufficientReserve)?;
    owner_count_add(sb, &me, 1);
    let dir = s.book(premium.mantissa);
    let (currency, by) = issue(&asset);
    let page = json!({"TakerPaysIssuer": hex::encode_upper(by), "TakerPaysCurrency": hex::encode_upper(currency), "Strike": format!("{:x}", s.strike),
                      "Expiration": ends, "ExchangeRate": format!("{:x}", premium.mantissa)});
    let seals: Vec<Value> = met.iter().map(|m| sealed(&m.owner, &m.offer, m.quantity)).collect();
    let mut o = json!({"LedgerEntryType": OFFER, "Flags": fl, "Owner": hex::encode(me), "StrikePrice": f["StrikePrice"], "Asset": f["Asset"],
                       "Expiration": ends, "Quantity": quantity, "OpenInterest": open, "Premium": f["Premium"],
                       "Amount": if sell { locked.to_json() } else { json!("0") }, "SealedOptions": seals, "BookDirectory": hex::encode_upper(dir.0)});
    o["OwnerNode"] = listed(sb, &me, &key);
    o["BookNode"] = json!(format!("{:x}", dir_insert_with(sb, &dir, None, &key, Some(&page), true)));
    put_json(sb, key, &o);
    let series = s.key();
    if !sb.exists(&series) {
        let node = listed(sb, &by, &series);
        let e = json!({"LedgerEntryType": "Option", "Flags": 0, "StrikePrice": f["StrikePrice"], "Asset": f["Asset"], "Expiration": ends, "OwnerNode": node});
        put_json(sb, series, &e);
    }
    Ok(())
}

pub(super) fn settle_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let id = |f| hash(&tx.fields, f);
    no(id("OptionID").is_none_or(|k| !sb.exists(&k)), TxResult::NoEntry)?;
    let o = id("OptionOfferID").and_then(|k| json_at(sb, &k)).ok_or(TxResult::NoTarget)?;
    no(flags(&tx.fields) & (CLOSE | EXPIRE) == 0 && flags(&o) & SELL != 0, TxResult::NoPermission)?;
    no(account(&o, "Owner") != Some(tx.account), TxResult::NoPermission)
}

/// `deleteOffer`.
fn delete(sb: &mut Sandbox, id: Hash256, o: &Value) -> Step {
    let owner = account(o, "Owner").ok_or(TxResult::TefBadLedger)?;
    unlisted(sb, &owner, &id, page(o, "OwnerNode"));
    if let (Some(dir), Some(node)) = (hash(o, "BookDirectory"), page(o, "BookNode")) {
        dir_remove(sb, &dir, &id, Some(node), true);
    }
    owner_count_add(sb, &owner, -1);
    sb.delete(id);
    Ok(())
}

pub(super) fn settle(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let id = hash(f, "OptionOfferID").ok_or(TxResult::Malformed)?;
    // Another kind of entry under this name: xrpld throws.
    let o = read(sb, &id, OFFER).ok_or(TxResult::TefException)?;
    let option = hash(f, "OptionID").and_then(|k| json_at(sb, &k)).ok_or(TxResult::TecInternal)?;
    let fl = flags(f);
    let pair_of = |sb: &Sandbox, e: &Value| -> Result<[u8; 20], TxResult> {
        let (a, strike) = asset_of(e, "Asset").zip(amount(e, "StrikePrice")).ok_or(TxResult::TefException)?;
        let pair = read(sb, &pair_key(issue(&a), issue(&strike.asset)), "OptionPair").ok_or(TxResult::TecInternal)?;
        account(&pair, "Account").ok_or(TxResult::TefBadLedger)
    };
    if expired(sb, u32_of(&o, "Expiration")) || fl & EXPIRE != 0 {
        let pair = pair_of(sb, &o)?;
        expire(sb, &pair, id, &o)?;
        // The changes stay (`processPersistentChanges`; `ledger::apply::settle_expired`).
        return Err(TxResult::Expired);
    }
    if seals(&o).is_empty() {
        return delete(sb, id, &o);
    }
    let pair = pair_of(sb, &option)?;
    let (asset, strike) = asset_of(&option, "Asset").zip(amount(&option, "StrikePrice")).ok_or(TxResult::TefException)?;
    let s = Series { asset, strike: whole(&strike), ends: u32_of(&o, "Expiration").unwrap_or(0) };
    if fl & CLOSE != 0 {
        return close(sb, &pair, &tx.account, id, &o, &s);
    }
    // `exerciseOffer`: at the strike of the option that is named.
    let put = flags(&o) & PUT != 0;
    for seal in seals(&o) {
        let seal = &seal["SealedOption"];
        let (owner, other) = account(seal, "Owner").zip(hash(seal, "OptionOfferID")).ok_or(TxResult::TefBadLedger)?;
        let mut theirs = read(sb, &other, OFFER).ok_or(TxResult::NoTarget)?;
        let n = u32_of(seal, "Quantity").unwrap_or(0);
        let (shares, cash) = (units(asset, n)?, times(&strike, n)?);
        let (out, back) = if put { (cash, shares) } else { (shares, cash) };
        give_back(sb, &pair, &tx.account, &out)?;
        transfer(sb, &tx.account, &owner, &back)?;
        if u32_of(&theirs, "Quantity") == Some(n) {
            delete(sb, other, &theirs)?;
        } else {
            let was = amount(&theirs, "Amount").ok_or(TxResult::TefBadLedger)?;
            theirs["Amount"] = less(&was, &out)?.to_json();
            put_json(sb, other, &theirs);
        }
    }
    delete(sb, id, &o)
}

/// `expireOffer`.
fn expire(sb: &mut Sandbox, pair: &[u8; 20], id: Hash256, o: &Value) -> Step {
    let owner = account(o, "Owner").ok_or(TxResult::TefBadLedger)?;
    if let Some(locked) = amount(o, "Amount").filter(|a| flags(o) & SELL != 0 && a.mantissa > 0) {
        give_back(sb, pair, &owner, &locked)?;
    }
    for seal in seals(o) {
        let Some(other) = hash(&seal["SealedOption"], "OptionOfferID") else { continue };
        if let Some(mut theirs) = json_at(sb, &other).filter(|t| has(t, "SealedOptions")) {
            theirs["SealedOptions"] = json!(seals_without(&theirs, &id));
            put_json(sb, other, &theirs);
        }
    }
    delete(sb, id, o)
}

/// `closeOffer`: somebody else must take the place, for each who was met.
fn close(sb: &mut Sandbox, pair: &[u8; 20], me: &[u8; 20], id: Hash256, o: &Value, s: &Series) -> Step {
    let (put, sell) = (flags(o) & PUT != 0, flags(o) & SELL != 0);
    if let Some(locked) = amount(o, "Amount").filter(|a| sell && a.mantissa > 0) {
        give_back(sb, pair, me, &locked)?;
    }
    let mut met: BTreeMap<[u8; 32], u32> = BTreeMap::new();
    for seal in seals(o) {
        let seal = &seal["SealedOption"];
        let other = hash(seal, "OptionOfferID").ok_or(TxResult::TefBadLedger)?;
        no(!sb.exists(&other), TxResult::NoEntry)?;
        *met.entry(other.0).or_default() += u32_of(seal, "Quantity").unwrap_or(0);
    }
    for (other, quantity) in met {
        let other = Hash256(other);
        let owner = json_at(sb, &other).and_then(|t| account(&t, "Owner")).ok_or(TxResult::TefBadLedger)?;
        let new = meet(sb, s, quantity, &owner, &other, |k, item| {
            *k != other && (!put || flags(item) & PUT != 0) && (!sell || flags(item) & SELL != 0)
        });
        // What was sealed so far goes with everything else this did.
        no(new.iter().map(|m| m.quantity).sum::<u32>() < quantity, TxResult::TecFailedProcessing)?;
        if !sell {
            for m in &new {
                transfer(sb, &m.owner, me, &times(&m.premium, m.quantity)?)?;
            }
        }
        if let Some(mut theirs) = json_at(sb, &other).filter(|t| has(t, "SealedOptions")) {
            let mut all = seals_without(&theirs, &id);
            all.extend(new.iter().map(|m| sealed(&m.owner, &m.offer, m.quantity)));
            theirs["SealedOptions"] = json!(all);
            put_json(sb, other, &theirs);
        }
    }
    delete(sb, id, &json_at(sb, &id).unwrap_or_else(|| o.clone()))
}
