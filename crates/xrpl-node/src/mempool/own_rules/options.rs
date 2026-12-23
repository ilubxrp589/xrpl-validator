//! `OptionPairCreate`, `OptionCreate` and `OptionSettle` (amendment `Options`), as AlphaNet's build `c755b98` has them:
//! `OptionPairCreate.cpp`, `OptionCreate.cpp`, `OptionSettle.cpp`, `OptionHelpers.cpp`.
//!
//! What is not predicted: whom an offer is matched with (the book is walked in key order, which the mempool's reader cannot
//! do), so nothing of an OptionCreate beyond its pair and what its seller must lock; and an OptionSettle of an offer that was
//! matched, unless it expires it. An offer in the book whose premium is in another currency stops an OptionCreate that meets
//! it with an exception (`tefEXCEPTION`), which is not seen here either.

use xrpl_ledger::flow::st_amount::{mul_round, StAmount};
use xrpl_ledger::tx::mpt::HeldAsset;
use xrpl_ledger::tx::st_number::Amount;

use super::super::amount::{amount, asset, more};
use super::super::preflight::flags;
use super::super::stobject::Field;
use super::super::templates::entry_may_have;
use super::ledger::{Entry, Ledger};
use super::{after_fee, hash, index, is_bad_currency, number, sequence, value, Code, Outcome, Unknown, NO_TIME};
use super::{AMOUNT, ASSET, ASSET2, EXPIRATION, F, OWNER};

const TT_PAIR_CREATE: u16 = 250;
const TT_CREATE: u16 = 251;
const LT_OPTION_PAIR: u16 = 0x0217;
const LT_OPTION_OFFER: u16 = 0x0219;

const QUANTITY: F = (2, 188);
pub(super) const STRIKE_PRICE: F = (6, 239);
pub(super) const PREMIUM: F = (6, 240);
const OPTION_ID: F = (5, 241);
const OPTION_OFFER_ID: F = (5, 242);
const SEALED_OPTIONS: F = (15, 243);

const TF_PUT: u32 = 0x0001_0000;
const TF_SELL: u32 = 0x0008_0000;
const TF_EXPIRE: u32 = 0x0001_0000;
const TF_CLOSE: u32 = 0x0002_0000;
const TF_EXERCISE: u32 = 0x0004_0000;

/// An issue's currency and issuer, zero for XRP, in the order `Issue` compares.
fn issue(a: &HeldAsset) -> Option<([u8; 20], [u8; 20])> {
    match a {
        HeldAsset::Xrp => Some(([0; 20], [0; 20])),
        HeldAsset::Iou { currency, issuer } => Some((*currency, *issuer)),
        HeldAsset::Mpt(_) => None,
    }
}

/// `keylet::optionPair`: the lesser issue first, each its issuer and then its currency.
fn pair_key(a: &HeldAsset, b: &HeldAsset) -> Option<[u8; 32]> {
    let (a, b) = (issue(a)?, issue(b)?);
    let (low, high) = if a <= b { (a, b) } else { (b, a) };
    Some(index(b'#', &[&low.1, &low.0, &high.1, &high.0]))
}

/// `static_cast<std::int64_t>(Number(strikePrice))`, or None where it throws. (Nearest, as `Number` rounds by default.)
fn strike_of(price: &Amount) -> Option<i64> {
    let n = i128::from(price.mantissa);
    let whole = match price.exponent {
        e @ 0..=3 => n * 10i128.pow(e.unsigned_abs()),
        4.. if n != 0 => return None,
        4.. => 0,
        e => {
            let unit = 10i128.checked_pow(e.unsigned_abs()).unwrap_or(i128::MAX);
            let (q, r) = (n / unit, n % unit);
            q + i128::from(r > unit / 2 || (r * 2 == unit && q % 2 == 1))
        }
    };
    i64::try_from(if price.negative { -whole } else { whole }).ok()
}

fn series_key(underlying: &HeldAsset, strike: i64, expiration: u32) -> Option<[u8; 32]> {
    let (currency, issuer) = issue(underlying)?;
    Some(index(b'$', &[&issuer, &currency, &strike.to_be_bytes(), &expiration.to_be_bytes()]))
}

fn offer_key(owner: &[u8; 20], sequence: u32) -> [u8; 32] {
    index(b'%', &[owner, &sequence.to_be_bytes()])
}

pub(super) fn preflight(top: &[Field<'_>], tt: u16) -> Result<(), &'static str> {
    match tt {
        TT_PAIR_CREATE => {
            let (a, b) = (value(top, ASSET).and_then(asset), value(top, ASSET2).and_then(asset));
            if a == b {
                return Err("temMALFORMED");
            }
            // `invalidAMMAsset`.
            if a.as_ref().is_some_and(is_bad_currency) || b.as_ref().is_some_and(is_bad_currency) {
                return Err("temBAD_CURRENCY");
            }
        }
        TT_CREATE if number(top, QUANTITY).unwrap_or(0) % 100 != 0 => return Err("temMALFORMED"),
        TT_CREATE => {}
        _ if (flags(top) & (TF_EXPIRE | TF_CLOSE | TF_EXERCISE)).count_ones() != 1 => return Err("temINVALID_FLAG"),
        _ => {}
    }
    Ok(())
}

pub(super) fn apply(top: &[Field<'_>], tt: u16, account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    match tt {
        TT_PAIR_CREATE => pair_create(top, l),
        TT_CREATE => create(top, account, l),
        _ => settle(top, account, l),
    }
}

fn pair_create(top: &[Field<'_>], l: &Ledger<'_>) -> Outcome {
    let pair = value(top, ASSET).and_then(asset).zip(value(top, ASSET2).and_then(asset));
    match pair.and_then(|(a, b)| pair_key(&a, &b)) {
        None => Unknown("the two assets are not read"),
        Some(key) if l.read(&key, LT_OPTION_PAIR).is_some() => Code("tecDUPLICATE", "there is such a pair"),
        Some(_) => Code("tesSUCCESS", "a new pair"),
    }
}

/// `OptionCreate::doApply` up to what its seller locks.
fn create(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    let read = (value(top, ASSET).and_then(asset), value(top, STRIKE_PRICE).and_then(amount), number(top, QUANTITY));
    let (Some(underlying), Some(strike), Some(quantity)) = read else { return Unknown("the option is not read") };
    if strike_of(&strike).is_none() {
        return Code("tefEXCEPTION", "the strike price is above 2^63 - 1");
    }
    let Some(pair) = pair_key(&underlying, &strike.asset) else { return Unknown("the pair is not read") };
    if l.read(&pair, LT_OPTION_PAIR).is_none() {
        return Code("tecNO_ENTRY", "no such pair");
    }
    let book = Unknown("whom it is matched with is not looked up");
    if flags(top) & TF_SELL == 0 || strike.negative || quantity == 0 {
        return book;
    }
    // `lockTokens`: a put's seller locks what the strike comes to, a call's the asset.
    let nearest = xrpl_ledger::tx::number::Rounding::ToNearest;
    let shares = |of: HeldAsset| Amount::new(of, u128::from(quantity), 0, false, nearest).ok();
    let locked = if flags(top) & TF_PUT != 0 { shares(strike.asset).and_then(|n| product(&strike, &n)) } else { shares(underlying) };
    let Some(locked) = locked else { return Unknown("what the seller locks is not counted") };
    if locked.asset == HeldAsset::Xrp {
        let has = l.balance(account).map(|b| after_fee(top, b));
        return match has {
            Some(has) if has < locked.mantissa => Code("tecUNFUNDED_PAYMENT", "less XRP than the seller must lock"),
            _ => book,
        };
    }
    match l.spendable(account, &locked.asset) {
        Some(has) if more(&locked, &has) => Code("tecINSUFFICIENT_FUNDS", "less than the seller must lock"),
        _ => book,
    }
}

/// `mulRound(price, quantity, price.asset(), false)`.
fn product(price: &Amount, quantity: &Amount) -> Option<Amount> {
    let native = price.asset == HeldAsset::Xrp;
    let st = |a: &Amount| StAmount { native, negative: a.negative, mantissa: a.mantissa, exponent: a.exponent };
    let p = mul_round(&st(price), &st(quantity), native, false).ok()?;
    Some(Amount { asset: price.asset, negative: p.negative, mantissa: p.mantissa, exponent: p.exponent })
}

/// `OptionSettle::preclaim` and `doApply`, but for an offer that was matched and is not expired.
fn settle(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    let (Some(option), Some(id)) = (hash(top, OPTION_ID), hash(top, OPTION_OFFER_ID)) else {
        return Unknown("the option is not read");
    };
    let asks = flags(top);
    if l.any(&option).is_none() {
        return Code("tecNO_ENTRY", "no such option");
    }
    let Some(offer) = l.any(&id) else { return Code("tecNO_TARGET", "no such offer") };
    if asks & (TF_CLOSE | TF_EXPIRE) == 0 && offer.flags() & TF_SELL != 0 {
        return Code("tecNO_PERMISSION", "a sold option is not exercised by its seller");
    }
    // Neither ID is asked for its type: an entry that has no Owner throws, and any other is somebody's.
    if !entry_may_have(offer.kind(), OWNER) {
        return Code("tefEXCEPTION", "OptionOfferID names an entry that has no Owner");
    }
    if offer.account(OWNER) != Some(*account) {
        return Code("tecNO_PERMISSION", "another account's offer");
    }
    if offer.kind() != LT_OPTION_OFFER {
        return Code("tecINTERNAL", "OptionOfferID names no option offer");
    }
    let expired = match (asks & TF_EXPIRE != 0, l.now, offer.number(EXPIRATION)) {
        (true, _, _) => true,
        (_, Some(now), Some(time)) => now >= time,
        _ => return NO_TIME,
    };
    if expired {
        return expire(&offer, l);
    }
    if offer.value(SEALED_OPTIONS).is_some_and(|s| !s.is_empty()) {
        return Unknown("the offer was matched: what settling it moves is not worked out");
    }
    // Only deleted, whatever a seller locked with it.
    let locked = offer.value(AMOUNT).and_then(amount).filter(|a| a.asset == HeldAsset::Xrp && !a.is_zero());
    if locked.is_some() {
        // `XRPNotCreated` counts what an offer holds.
        return Code("tecINVARIANT_FAILED", "the offer would be deleted with the XRP it locked");
    }
    Code("tesSUCCESS", "nobody took the offer: it is deleted")
}

/// `option::expireOffer`, after which the transaction answers tecEXPIRED.
fn expire(offer: &Entry, l: &Ledger<'_>) -> Outcome {
    let assets = offer.value(ASSET).and_then(asset).zip(offer.value(STRIKE_PRICE).and_then(amount));
    let pair = assets.and_then(|(a, strike)| pair_key(&a, &strike.asset));
    match pair {
        Some(key) if l.read(&key, LT_OPTION_PAIR).is_some() => Code("tecEXPIRED", "the offer is deleted, what it locked returned"),
        _ => Code("tecINTERNAL", "the offer's pair is not there"),
    }
}

pub(super) fn writes(top: &[Field<'_>], tt: u16, account: &[u8; 20]) -> Vec<[u8; 32]> {
    let (underlying, strike) = (value(top, ASSET).and_then(asset), value(top, STRIKE_PRICE).and_then(amount));
    match tt {
        TT_PAIR_CREATE => {
            let pair = underlying.zip(value(top, ASSET2).and_then(asset));
            pair.and_then(|(a, b)| pair_key(&a, &b)).into_iter().collect()
        }
        TT_CREATE => {
            let series = underlying.zip(strike.as_ref().and_then(strike_of)).zip(number(top, EXPIRATION));
            let series = series.and_then(|((a, strike), time)| series_key(&a, strike, time));
            series.into_iter().chain([offer_key(account, sequence(top))]).collect()
        }
        _ => hash(top, OPTION_OFFER_ID).into_iter().collect(),
    }
}
