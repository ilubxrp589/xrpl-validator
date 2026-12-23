//! The ten types of PerpetualFutures, as AlphaNet's build `c755b98` has them: `PerpExchangeSet`, `PerpExchangeDelete`,
//! `PerpMarketSet`, `PerpMarketDelete`, `MarginDeposit`, `MarginWithdraw`, `PerpOrderCreate`, `PerpOrderCancel`,
//! `PerpLiquidate`, `PerpRefresh` (the `.cpp` of each), `PerpHelpers.cpp`.
//!
//! Not predicted: what an order, a liquidation, a refresh or a new market comes to (they read oracles and books), and whether
//! a trader's positions leave a withdrawal free.

use xrpl_ledger::tx::mpt::{AuthType, HeldAsset};
use xrpl_ledger::tx::number::Number;
use xrpl_ledger::tx::number::Rounding::{Downward, ToNearest, Upward};
use xrpl_ledger::tx::st_number::{round_to_asset, Amount};
use xrpl_ledger::ledger::keylet;

use super::super::amount::{amount, asset, illegal, issuer, more, number_rules};
use super::super::context::amendment_enabled;
use super::super::preflight::{flags, is_inner_batch_txn};
use super::super::stobject::{fields, get, inner, xrp_drops, Field};
use super::ledger::{decimal, positive, Entry, Ledger};
use super::{after_fee, hash, index, number, sequence, value, who, Code, Outcome, Unknown, NOT_KNOWN, NO_TIME};
use super::{ACCOUNT, AMOUNT, ASSET, BALANCE, DESTINATION, EXPIRATION, F, OWNER};

const TT_EXCHANGE_SET: u16 = 231;
const TT_EXCHANGE_DELETE: u16 = 232;
const TT_MARKET_SET: u16 = 233;
const TT_MARKET_DELETE: u16 = 234;
const TT_DEPOSIT: u16 = 235;
const TT_WITHDRAW: u16 = 236;
const TT_ORDER: u16 = 237;
const TT_CANCEL: u16 = 238;
const TT_LIQUIDATE: u16 = 239;
const LT_EXCHANGE: u16 = 0x020F;
const LT_MARKET: u16 = 0x0210;
const LT_MARGIN: u16 = 0x0211;
const LT_POSITION: u16 = 0x0212;
const LT_ORDER: u16 = 0x0213;
const LT_ISSUANCE: u16 = 0x007E;

const EXCHANGE_ID: F = (5, 245);
const MARKET_ID: F = (5, 246);
const MARGIN_ACCOUNT_ID: F = (5, 247);
pub(super) const DOMAIN_ID: F = (5, 34);
const DATA: F = (7, 27);
const SCALE: F = (16, 4);
const MARKET_STATUS: F = (16, 249);
const MAKER_FEE: F = (2, 204);
const TAKER_FEE: F = (2, 205);
const OWNER_FEE_SHARE: F = (2, 206);
const BUILDER_FEE_MAX: F = (2, 207);
const BUILDER_FEE: F = (2, 208);
const COVER_RATE_MINIMUM: F = (2, 62);
const LIQUIDATION_PENALTY: F = (2, 215);
const LIQUIDATION_REWARD_MIN: F = (9, 218);
const LIQUIDATION_CHUNK_MIN: F = (9, 219);
const MARKET_COUNT: F = (2, 209);
const MARGIN_ACCOUNT_COUNT: F = (2, 210);
const BAD_DEBT: F = (9, 212);
const ASSETS_TOTAL: F = (9, 4);
const COVER_AVAILABLE: F = (9, 8);
const OWNER_FEES: F = (9, 210);
const OPEN_INTEREST_NOTIONAL: F = (9, 213);
const BASE_ASSET: F = (26, 1);
const QUOTE_ASSET: F = (26, 2);
const INDEX_ORACLES: F = (15, 246);
const ORACLE_DOCUMENT_ID: F = (2, 51);
const INDEX_MAX_LEDGERS: F = (2, 211);
const PRICE_TICK: F = (9, 214);
const LOT_SIZE: F = (9, 215);
const MARGIN_TIERS: F = (15, 247);
const NOTIONAL_MAX: F = (9, 216);
const INITIAL_MARGIN_RATE: F = (2, 212);
const MAINTENANCE_MARGIN_RATE: F = (2, 213);
const OPEN_INTEREST_MAX: F = (9, 217);
const OPEN_INTEREST: [F; 2] = [(9, 226), (9, 227)];
const ORDER_PRICE_BAND: F = (2, 214);
const ORDER_COUNT: F = (2, 216);
const LIMIT_PRICE: F = (9, 236);
const SIZE: F = (9, 230);
const OFFER_SEQUENCE: F = (2, 25);
const BUILDER: F = (8, 252);
const MARKETS: F = (19, 254);

/// `PerpHelpers.h`, `Protocol.h`: a rate's whole, a fee's most (a tenth), and how many there may be.
const UNITY: u32 = 100_000;
const MAX_FEE: u32 = 10_000;
const MAX_ORACLES: usize = 5;
const MAX_TIERS: usize = 3;
const MAX_MARKETS: u32 = 64;
const MAX_DATA: usize = 256;
const SETTLED: u8 = 2;

const TF_SETTLE: u32 = 0x0001_0000;
const TF_ISOLATED_ONLY: u32 = 0x0002_0000;
const TF_COVER: u32 = 0x0001_0000;
const TF_OWNER_FEES: u32 = 0x0002_0000;
const TF_DELETE_ACCOUNT: u32 = 0x0004_0000;
const TF_SELL: u32 = 0x0001_0000;
/// PostOnly, ImmediateOrCancel, FillOrKill.
const TF_HOW: u32 = 0x0016_0000;
const TF_TO_BOOK: u32 = 0x0001_0000;
const TF_TAKEOVER: u32 = 0x0002_0000;
const TF_SETTLE_STALE: u32 = 0x0001_0000;
const LSF_MPT_CAN_TRANSFER: u32 = 0x20;

const MALFORMED: Result<(), &str> = Err("temMALFORMED");

fn num(top: &[Field<'_>], f: F) -> Option<Number> {
    value(top, f).and_then(decimal)
}

fn above_zero(n: &Number) -> bool {
    *n > Number::ZERO
}

pub(super) fn preflight(top: &[Field<'_>], tt: u16) -> Result<(), &'static str> {
    if (TT_EXCHANGE_SET..=TT_MARKET_DELETE).contains(&tt) && is_inner_batch_txn(top) {
        return Err("temINVALID_INNER_BATCH");
    }
    let _scale = number_rules();
    let has = |f: &F| value(top, *f).is_some();
    let zero = |f: F| hash(top, f) == Some([0; 32]);
    let over = |f: F, most: u32| number(top, f).is_some_and(|v| v > most);
    let own = flags(top);
    let sum = value(top, AMOUNT).and_then(amount);
    let bad = match tt {
        TT_EXCHANGE_SET => return exchange_preflight(top),
        TT_EXCHANGE_DELETE => zero(EXCHANGE_ID),
        TT_MARKET_SET => return market_preflight(top),
        TT_MARKET_DELETE => zero(MARKET_ID),
        TT_DEPOSIT => {
            if !zero(EXCHANGE_ID) && sum.is_some_and(|a| !positive(&a) || illegal(&a)) {
                return Err("temBAD_AMOUNT");
            }
            zero(EXCHANGE_ID)
        }
        TT_WITHDRAW => {
            if zero(EXCHANGE_ID) {
                return MALFORMED;
            }
            if (own & (TF_COVER | TF_OWNER_FEES | TF_DELETE_ACCOUNT)).count_ones() > 1 {
                return Err("temINVALID_FLAG");
            }
            // Nothing, only to close the account.
            if sum.is_some_and(|a| illegal(&a) || (a.is_zero() && own & TF_DELETE_ACCOUNT == 0)) {
                return Err("temBAD_AMOUNT");
            }
            who(top, DESTINATION) == Some([0; 20])
        }
        TT_ORDER => {
            let (price, size) = (num(top, LIMIT_PRICE), num(top, SIZE));
            let priced = price.is_some_and(|p| above_zero(&p) && fits_key(&p) && has_quality(&p, own & TF_SELL != 0));
            if zero(MARKET_ID) || !priced || !size.is_some_and(|s| above_zero(&s)) {
                return MALFORMED;
            }
            if (own & TF_HOW).count_ones() > 1 {
                return Err("temINVALID_FLAG");
            }
            if number(top, OFFER_SEQUENCE) == Some(0) {
                return Err("temBAD_SEQUENCE");
            }
            if number(top, EXPIRATION) == Some(0) {
                return Err("temBAD_EXPIRATION");
            }
            has(&BUILDER) != has(&BUILDER_FEE) || who(top, BUILDER) == Some([0; 20]) || over(BUILDER_FEE, MAX_FEE)
        }
        TT_CANCEL => {
            if number(top, OFFER_SEQUENCE) == Some(0) {
                return Err("temBAD_SEQUENCE");
            }
            who(top, OWNER) == Some([0; 20])
        }
        TT_LIQUIDATE => {
            if (own & (TF_TO_BOOK | TF_TAKEOVER)).count_ones() != 1 {
                return Err("temINVALID_FLAG");
            }
            zero(MARGIN_ACCOUNT_ID) || zero(MARKET_ID) || num(top, SIZE).is_some_and(|s| !above_zero(&s))
        }
        _ => {
            let (market, margin) = (has(&MARKET_ID), has(&MARGIN_ACCOUNT_ID));
            !(market || margin) || zero(MARKET_ID) || zero(MARGIN_ACCOUNT_ID) || (own & TF_SETTLE_STALE != 0 && !market)
        }
    };
    if bad { MALFORMED } else { Ok(()) }
}

/// `perp::fitsQualityKey`: at most sixteen digits.
fn fits_key(price: &Number) -> bool {
    let mut m = price.external().0.unsigned_abs();
    while m != 0 && m % 10 == 0 {
        m /= 10;
    }
    m < 10_000_000_000_000_000
}

/// `perp::orderQuality` is not zero: the price, or its inverse for a buyer, is an amount.
fn has_quality(price: &Number, sell: bool) -> bool {
    let unit = HeldAsset::Iou { currency: [1; 20], issuer: [1; 20] };
    let shows = |n: Number| Amount::from_number(unit, n, ToNearest).is_ok_and(|a| !a.is_zero());
    shows(*price) && (sell || Number::one().div(*price, ToNearest).is_ok_and(shows))
}

fn exchange_preflight(top: &[Field<'_>]) -> Result<(), &'static str> {
    let has = |f: &F| value(top, *f).is_some();
    let over = |f: F, most: u32| number(top, f).is_some_and(|v| v > most);
    let fees = [MAKER_FEE, TAKER_FEE, BUILDER_FEE_MAX].iter().any(|f| over(*f, MAX_FEE));
    let rates = [OWNER_FEE_SHARE, COVER_RATE_MINIMUM, LIQUIDATION_PENALTY].iter().any(|f| over(*f, UNITY));
    if fees || rates || value(top, DATA).is_some_and(|d| d.is_empty() || d.len() > MAX_DATA) {
        return MALFORMED;
    }
    if has(&EXCHANGE_ID) {
        let fixed = [ASSET, SCALE, DOMAIN_ID, LIQUIDATION_REWARD_MIN, LIQUIDATION_CHUNK_MIN].iter().any(has);
        return if fixed || hash(top, EXCHANGE_ID) == Some([0; 32]) { MALFORMED } else { Ok(()) };
    }
    if [ASSET, LIQUIDATION_PENALTY, LIQUIDATION_CHUNK_MIN].iter().any(|f| !has(f)) {
        return MALFORMED;
    }
    let chunk = num(top, LIQUIDATION_CHUNK_MIN).is_some_and(|c| !above_zero(&c));
    let reward = num(top, LIQUIDATION_REWARD_MIN).is_some_and(|r| r < Number::ZERO);
    if chunk || reward || hash(top, DOMAIN_ID) == Some([0; 32]) {
        return MALFORMED;
    }
    if let Some(scale) = value(top, SCALE).and_then(|s| s.first().copied()) {
        let issued = matches!(value(top, ASSET).and_then(asset), Some(HeldAsset::Iou { .. }));
        // `getVaultDefaultVersion`: a vault of fixed precision keeps ten digits, an older one eighteen.
        let on = |f| amendment_enabled(f) != Some(false);
        let most = if on("LendingProtocolV1_1") && on("LendingProtocolV1_2") && on("fixCleanup3_4_0") { 10 } else { 18 };
        // With the amendments not known, only what no version takes.
        let most = if amendment_enabled("LendingProtocolV1_2").is_none() { 18 } else { most };
        if !issued || scale > most {
            return MALFORMED;
        }
    }
    Ok(())
}

/// One tier of margin: up to which notional, and its two rates.
#[derive(Clone, Copy)]
struct Tier {
    most: Number,
    initial: u32,
    maintenance: u32,
}

fn tiers(array: Option<&Field<'_>>) -> Vec<Tier> {
    let entries = array.and_then(inner).unwrap_or_default();
    let read = |e: &Field<'_>| {
        let f = inner(e)?;
        Some(Tier { most: num(&f, NOTIONAL_MAX)?, initial: number(&f, INITIAL_MARGIN_RATE)?, maintenance: number(&f, MAINTENANCE_MARGIN_RATE)? })
    };
    entries.iter().filter_map(read).collect()
}

/// `validTiers`.
fn valid_tiers(t: &[Tier]) -> bool {
    let one = |t: &Tier| above_zero(&t.most) && t.maintenance != 0 && t.initial > t.maintenance && t.initial <= UNITY;
    let rising = |w: &[Tier]| w[1].most > w[0].most && w[1].initial > w[0].initial && w[1].maintenance > w[0].maintenance;
    !t.is_empty() && t.len() <= MAX_TIERS && t.iter().all(one) && t.windows(2).all(rising)
}

/// `validOracles`.
fn valid_oracles(array: Option<&Field<'_>>) -> bool {
    let list = array.and_then(inner).unwrap_or_default();
    let mut seen = Vec::new();
    let new = |e: &Field<'_>| {
        let f = inner(e).unwrap_or_default();
        let id = (who(&f, OWNER), number(&f, ORACLE_DOCUMENT_ID));
        let good = id.0.is_some_and(|o| o != [0; 20]) && !seen.contains(&id);
        seen.push(id);
        good
    };
    !list.is_empty() && list.len() <= MAX_ORACLES && list.iter().all(new)
}

fn market_preflight(top: &[Field<'_>]) -> Result<(), &'static str> {
    let has = |f: &F| value(top, *f).is_some();
    let own = flags(top);
    let fixed = [EXCHANGE_ID, BASE_ASSET, QUOTE_ASSET, INDEX_ORACLES, INDEX_MAX_LEDGERS, PRICE_TICK, LOT_SIZE];
    let bad = if has(&MARKET_ID) {
        fixed.iter().any(has) || hash(top, MARKET_ID) == Some([0; 32]) || own & TF_ISOLATED_ONLY != 0
    } else {
        fixed.iter().chain(&[MARGIN_TIERS, OPEN_INTEREST_MAX, ORDER_PRICE_BAND]).any(|f| !has(f))
            || hash(top, EXCHANGE_ID) == Some([0; 32])
            || value(top, BASE_ASSET) == value(top, QUOTE_ASSET)
            || own & TF_SETTLE != 0
            || number(top, INDEX_MAX_LEDGERS) == Some(0)
            || !valid_oracles(get(top, INDEX_ORACLES.0, INDEX_ORACLES.1))
    };
    let count = |f: F| get(top, f.0, f.1).and_then(inner).map(|l| l.len());
    let listed = tiers(get(top, MARGIN_TIERS.0, MARGIN_TIERS.1));
    let tiers_bad = count(MARGIN_TIERS).is_some_and(|n| n != listed.len() || !valid_tiers(&listed));
    let nothing = [PRICE_TICK, LOT_SIZE, OPEN_INTEREST_MAX].iter().any(|f| num(top, *f).is_some_and(|n| !above_zero(&n)));
    let tick = num(top, PRICE_TICK).is_some_and(|t| !has_quality(&t, false) || !has_quality(&t, true));
    let band = number(top, ORDER_PRICE_BAND).is_some_and(|b| b > UNITY);
    if bad || tiers_bad || nothing || tick || band { MALFORMED } else { Ok(()) }
}

/// None: the amendments are not known here.
type Said = Option<Outcome>;

fn no(code: &'static str, why: &'static str) -> Said {
    Some(Code(code, why))
}

fn denied(why: &'static str) -> Said {
    no("tecNO_PERMISSION", why)
}

fn none(why: &'static str) -> Said {
    no("tecNO_ENTRY", why)
}

fn margin_key(id: &[u8; 20], exchange: &[u8; 32]) -> [u8; 32] {
    index(b'4', &[id, exchange])
}

fn order_key(id: &[u8; 20], sequence: u32) -> [u8; 32] {
    index(b'6', &[id, &sequence.to_be_bytes()])
}

fn id_of(e: &Entry, f: F) -> Option<[u8; 32]> {
    e.value(f)?.try_into().ok()
}

pub(super) fn apply(top: &[Field<'_>], tt: u16, account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    let _scale = number_rules();
    let said = match tt {
        TT_EXCHANGE_SET => exchange_set(top, account, l),
        TT_EXCHANGE_DELETE => exchange_delete(top, account, l),
        TT_MARKET_SET => market_set(top, account, l),
        TT_MARKET_DELETE => market_delete(top, account, l),
        TT_DEPOSIT => deposit(top, account, l),
        TT_WITHDRAW => withdraw(top, account, l),
        TT_ORDER => order(top, account, l),
        TT_CANCEL => cancel(top, account, l),
        TT_LIQUIDATE => liquidate(top, account, l),
        _ => {
            let gone = |f, kind| hash(top, f).is_some_and(|id| l.read(&id, kind).is_none());
            if gone(MARKET_ID, LT_MARKET) || gone(MARGIN_ACCOUNT_ID, LT_MARGIN) {
                none("no such market, or no such margin account")
            } else {
                Some(Unknown("what a refresh comes to is not worked out"))
            }
        }
    };
    said.unwrap_or(NOT_KNOWN)
}

fn exchange_set(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Said {
    if let Some(id) = hash(top, EXCHANGE_ID) {
        let Some(ex) = l.read(&id, LT_EXCHANGE) else { return none("no such exchange") };
        if ex.account(OWNER) != Some(*account) {
            return denied("another account's exchange");
        }
        let was = |f| ex.number(f).unwrap_or(0);
        let raised = [MAKER_FEE, TAKER_FEE, OWNER_FEE_SHARE, BUILDER_FEE_MAX].iter().any(|f| number(top, *f).is_some_and(|v| v > was(*f)));
        let lowered = [COVER_RATE_MINIMUM, LIQUIDATION_PENALTY].iter().any(|f| number(top, *f).is_some_and(|v| v < was(*f)));
        return if raised || lowered { denied("a fee is only lowered, a cover or a penalty only raised") } else { no("tesSUCCESS", "changed") };
    }
    let Some(held) = value(top, ASSET).and_then(asset) else { return Some(Unknown("the exchange's asset is not read")) };
    if let HeldAsset::Mpt(t) = &held {
        let still = l.read(&keylet::mpt_issuance_key(t).0, LT_ISSUANCE).is_some_and(|t| t.flags() & LSF_MPT_CAN_TRANSFER == 0);
        if still {
            return denied("the token is not to be moved");
        }
    }
    if let Some(code) = l.not_added(&held)? {
        return no(code, "the exchange's own account cannot hold it");
    }
    if issuer(&held).and_then(|i| l.root(&i)).is_some_and(|r| r.is_pseudo_account()) {
        return no("tecWRONG_ASSET", "issued by a pseudo-account");
    }
    if l.is_frozen(account, &held)? {
        return no(if matches!(held, HeldAsset::Mpt(_)) { "tecLOCKED" } else { "tecFROZEN" }, "frozen for the owner");
    }
    if hash(top, DOMAIN_ID).is_some_and(|d| l.any(&d).is_none()) {
        return none("no such domain");
    }
    if num(top, LIQUIDATION_REWARD_MIN).is_some_and(|r| !xrpl_ledger::tx::holding::is_representable(&held, r)) {
        return no("tecPRECISION_LOSS", "the reward is no amount of the asset");
    }
    reserved(l.had_reserve_for(top, account, 2), "a new exchange")
}

fn reserved(has: Option<bool>, why: &'static str) -> Said {
    match has {
        Some(true) => no("tesSUCCESS", why),
        Some(false) => no("tecINSUFFICIENT_RESERVE", "less than the reserve for what it makes"),
        None => Some(Unknown("the reserve is not known here")),
    }
}

fn exchange_delete(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Said {
    let Some(ex) = hash(top, EXCHANGE_ID).and_then(|id| l.read(&id, LT_EXCHANGE)) else { return none("no such exchange") };
    if ex.account(OWNER) != Some(*account) {
        return denied("another account's exchange");
    }
    let used = [MARKET_COUNT, MARGIN_ACCOUNT_COUNT].iter().any(|f| ex.number(*f).unwrap_or(0) != 0);
    if used || !ex.decimal(BAD_DEBT).is_some_and(|d| d.is_zero()) {
        return no("tecHAS_OBLIGATIONS", "it has markets, margin accounts or a debt");
    }
    let (Some(held), Some(pool)) = (ex.value(ASSET).and_then(asset), ex.account(ACCOUNT)) else {
        return Some(Unknown("the exchange is not read"));
    };
    if ex.decimal(ASSETS_TOTAL).is_some_and(|t| above_zero(&t)) {
        if let Some(code) = not_paid(l, &pool, account, &held)? {
            return no(code, "the owner may not have what is left");
        }
        if !l.has_place(account, &held) {
            return Some(Unknown("the owner has no line or holding of it yet"));
        }
    }
    no("tesSUCCESS", "deleted")
}

/// The code that stops the exchange's account paying its own customer, or None.
fn not_paid(l: &Ledger<'_>, pool: &[u8; 20], to: &[u8; 20], held: &HeldAsset) -> Option<Option<&'static str>> {
    let refused = l.not_transferable(held, pool, to)?.or(l.not_authorized(to, held, AuthType::WeakAuth)?);
    if refused.is_some() {
        return Some(refused);
    }
    if !l.has_place(to, held) {
        if let Some(code) = l.not_added(held)? {
            return Some(Some(code));
        }
    }
    l.not_withdrawn(pool, to, held)
}

fn market_set(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Said {
    let named = hash(top, MARKET_ID);
    let market = named.and_then(|id| l.read(&id, LT_MARKET));
    if named.is_some() && market.is_none() {
        return none("no such market");
    }
    let exchange = market.as_ref().map_or_else(|| hash(top, EXCHANGE_ID), |m| id_of(m, EXCHANGE_ID));
    let Some((id, ex)) = exchange.and_then(|id| Some((id, l.read(&id, LT_EXCHANGE)?))) else { return none("no such exchange") };
    if ex.account(OWNER) != Some(*account) {
        return denied("another account's exchange");
    }
    if let Some(m) = market {
        let cap = num(top, OPEN_INTEREST_MAX).is_some_and(|c| m.decimal(OPEN_INTEREST_MAX).is_some_and(|was| c > was));
        let band = number(top, ORDER_PRICE_BAND).is_some_and(|b| b > m.number(ORDER_PRICE_BAND).unwrap_or(0));
        let all = fields(m.bytes()).unwrap_or_default();
        let was = tiers(get(&all, MARGIN_TIERS.0, MARGIN_TIERS.1));
        let next = get(top, MARGIN_TIERS.0, MARGIN_TIERS.1).map(|a| tiers(Some(a)));
        // `perp::tiersTighten`.
        let looser = |w: &Tier, n: &Tier| n.initial < w.initial || n.maintenance < w.maintenance || n.most > w.most;
        let tiers = next.is_some_and(|n| n.len() != was.len() || was.iter().zip(&n).any(|(w, n)| looser(w, n)));
        if cap || band || tiers {
            return denied("a market's terms are only tightened");
        }
        if flags(top) & TF_SETTLE != 0 {
            return Some(Unknown("whether the market can be settled turns on its oracles"));
        }
        return no("tesSUCCESS", "changed");
    }
    let (Some(base), Some(quote)) = (value(top, BASE_ASSET), value(top, QUOTE_ASSET)) else {
        return Some(Unknown("the market is not read"));
    };
    if l.read(&index(b'3', &[&id, base, quote]), LT_MARKET).is_some() {
        return no("tecDUPLICATE", "there is such a market");
    }
    if ex.number(MARKET_COUNT).unwrap_or(0) >= MAX_MARKETS {
        return no("tecPERP_MARKET_LIMIT", "the exchange has all the markets it may have");
    }
    Some(Unknown("what its oracles say is not looked up"))
}

fn market_delete(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Said {
    let Some(m) = hash(top, MARKET_ID).and_then(|id| l.read(&id, LT_MARKET)) else { return none("no such market") };
    let Some(ex) = id_of(&m, EXCHANGE_ID).and_then(|id| l.read(&id, LT_EXCHANGE)) else {
        return no("tefINTERNAL", "the market's exchange is not there");
    };
    if ex.account(OWNER) != Some(*account) {
        return denied("another account's exchange");
    }
    let open = OPEN_INTEREST.iter().any(|f| !m.decimal(*f).is_some_and(|n| n.is_zero()));
    if open || m.number(ORDER_COUNT).unwrap_or(0) != 0 {
        return no("tecHAS_OBLIGATIONS", "it has positions or orders");
    }
    no("tesSUCCESS", "deleted")
}

/// `perp::roundCollateral`: to the exchange's own scale.
fn rounded(ex: &Entry, held: &HeldAsset, n: Number, mode: xrpl_ledger::tx::number::Rounding) -> Option<Number> {
    let scale = ex.value(SCALE).and_then(|s| s.first().copied()).unwrap_or(0);
    round_to_asset(*held, n, -i32::from(scale), mode).ok()
}

/// `perp::checkDomain`: why the account may not use the exchange.
fn not_known(ex: &Entry, account: &[u8; 20], l: &Ledger<'_>) -> Said {
    let domain = id_of(ex, DOMAIN_ID)?;
    match l.knows(&domain, account) {
        Some(true) => None,
        Some(false) => no("tecNO_AUTH", "the exchange's domain does not know the account"),
        None => Some(NO_TIME),
    }
}

fn deposit(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Said {
    let Some((id, ex)) = hash(top, EXCHANGE_ID).and_then(|id| Some((id, l.read(&id, LT_EXCHANGE)?))) else {
        return none("no such exchange");
    };
    let read = (value(top, AMOUNT).and_then(amount), ex.value(ASSET).and_then(asset), ex.account(ACCOUNT));
    let (Some(a), Some(held), Some(pool)) = read else { return Some(Unknown("the exchange is not read")) };
    if a.asset != held {
        return no("tecWRONG_ASSET", "not what the exchange holds");
    }
    let cover = flags(top) & TF_COVER != 0;
    if cover {
        if ex.account(OWNER) != Some(*account) {
            return denied("only its owner covers the exchange");
        }
    } else if let Some(refused) = not_known(&ex, account, l) {
        return Some(refused);
    }
    let refused = l.not_transferable(&held, account, &pool)?.or(l.not_deposited(account, &pool, &held)?);
    if let Some(code) = refused.or(l.not_authorized(account, &held, AuthType::StrongAuth)?) {
        return no(code, "the account may not pay it to the exchange");
    }
    let Some(n) = rounded(&ex, &held, a.number(), Downward) else { return Some(Unknown("the amount is not counted")) };
    if !above_zero(&n) {
        return no("tecPRECISION_LOSS", "less than the exchange counts");
    }
    let Some(pays) = Amount::from_number(held, n, ToNearest).ok() else { return Some(Unknown("the amount is not counted")) };
    let short = || no("tecINSUFFICIENT_FUNDS", "less than it pays");
    let xrp = held == HeldAsset::Xrp;
    if if xrp { l.liquid(account)? < pays.mantissa } else { more(&pays, &l.spendable(account, &held)?) } {
        return short();
    }
    if cover {
        return no("tesSUCCESS", "added to its cover");
    }
    let margin = l.read(&margin_key(account, &id), LT_MARGIN);
    if margin.as_ref().is_some_and(|m| m.value(MARKETS).is_some_and(|v| !v.is_empty())) {
        return Some(Unknown("what its positions owe is not worked out"));
    }
    let new = u64::from(margin.is_none());
    if new == 1 {
        match l.had_reserve(top, account) {
            Some(false) => return no("tecINSUFFICIENT_RESERVE", "less than the reserve for one more entry"),
            None => return Some(Unknown("the reserve is not known here")),
            Some(true) => {}
        }
    }
    if xrp {
        // The reserve, a new account's too, must stay once the fee is paid.
        let has = after_fee(top, l.root(account)?.value(BALANCE).and_then(xrp_drops)?);
        if has.saturating_sub(l.reserve(account, new)?) < pays.mantissa {
            return short();
        }
    }
    no("tesSUCCESS", "added to its margin")
}

fn withdraw(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Said {
    let Some((id, ex)) = hash(top, EXCHANGE_ID).and_then(|id| Some((id, l.read(&id, LT_EXCHANGE)?))) else {
        return none("no such exchange");
    };
    let read = (value(top, AMOUNT).and_then(amount), ex.value(ASSET).and_then(asset), ex.account(ACCOUNT));
    let (Some(a), Some(held), Some(pool)) = read else { return Some(Unknown("the exchange is not read")) };
    let to = who(top, DESTINATION).unwrap_or(*account);
    if a.asset != held {
        return no("tecWRONG_ASSET", "not what the exchange holds");
    }
    if l.root(&to).is_some_and(|r| r.is_pseudo_account()) {
        return no("tecPSEUDO_ACCOUNT", "to a pseudo-account");
    }
    let Some(n) = rounded(&ex, &held, a.number(), Downward) else { return Some(Unknown("the amount is not counted")) };
    if !a.is_zero() && !above_zero(&n) {
        return no("tecPRECISION_LOSS", "less than the exchange counts");
    }
    let (cover, fees) = (flags(top) & TF_COVER != 0, flags(top) & TF_OWNER_FEES != 0);
    if cover || fees {
        if ex.account(OWNER) != Some(*account) {
            return denied("only its owner takes its cover or its fees");
        }
        let thin = || no("tecPERP_INSUFFICIENT_COVER", "the exchange needs its cover");
        if ex.decimal(BAD_DEBT).is_some_and(|d| above_zero(&d)) {
            return thin();
        }
        let has = ex.decimal(if cover { COVER_AVAILABLE } else { OWNER_FEES })?;
        if n > has {
            return no("tecINSUFFICIENT_FUNDS", "more than there is");
        }
        // `perp::coverMinimum`.
        let of = |v: u32| Number::new(i64::from(v), 0, ToNearest).ok();
        let rate = of(ex.number(COVER_RATE_MINIMUM).unwrap_or(0))?.div(of(UNITY)?, Upward).ok()?;
        let must = rate.mul(ex.decimal(OPEN_INTEREST_NOTIONAL)?, Upward).ok()?;
        if cover && has.sub(n, ToNearest).ok()? < rounded(&ex, &held, must, Upward)? {
            return thin();
        }
    } else if l.read(&margin_key(account, &id), LT_MARGIN).is_none() {
        return none("the account has no margin there");
    }
    let unknown = Some(Unknown("what its positions leave free is not worked out"));
    if n.is_zero() {
        return if cover || fees { no("tesSUCCESS", "nothing is taken") } else { unknown };
    }
    if to != *account {
        return Some(Unknown("whether another account may be paid is not worked out"));
    }
    if let Some(code) = not_paid(l, &pool, account, &held)? {
        return no(code, "the account may not be paid in it");
    }
    if !(cover || fees) {
        return unknown;
    }
    if l.has_place(account, &held) { no("tesSUCCESS", "paid") } else { Some(Unknown("the owner has no line or holding of it yet")) }
}

fn order(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Said {
    let Some(m) = hash(top, MARKET_ID).and_then(|id| l.read(&id, LT_MARKET)) else { return none("no such market") };
    let Some((id, ex)) = id_of(&m, EXCHANGE_ID).and_then(|id| Some((id, l.read(&id, LT_EXCHANGE)?))) else {
        return no("tefBAD_LEDGER", "the market's exchange is not there");
    };
    let has_margin = |who: &[u8; 20]| l.read(&margin_key(who, &id), LT_MARGIN).is_some();
    if !has_margin(account) {
        return none("the account has no margin there");
    }
    if let Some(builder) = who(top, BUILDER) {
        if number(top, BUILDER_FEE).unwrap_or(0) > ex.number(BUILDER_FEE_MAX).unwrap_or(0) {
            return denied("a builder's fee above the exchange's most");
        }
        if !has_margin(&builder) {
            return none("the builder has no margin there");
        }
    }
    if let Some(refused) = not_known(&ex, account, l) {
        return Some(refused);
    }
    match (number(top, EXPIRATION), l.now) {
        (Some(_), None) => Some(NO_TIME),
        (Some(end), Some(now)) if now >= end => no("tecEXPIRED", "the order has ended"),
        _ => Some(Unknown("whom the order meets is not looked up")),
    }
}

fn cancel(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Said {
    let owner = who(top, OWNER).unwrap_or(*account);
    let order = number(top, OFFER_SEQUENCE).and_then(|n| l.read(&order_key(&owner, n), LT_ORDER));
    let Some(order) = order else { return none("no such order") };
    if owner != *account {
        let settled = || {
            let m = id_of(&order, MARKET_ID).and_then(|id| l.read(&id, LT_MARKET));
            m.is_some_and(|m| m.value(MARKET_STATUS).and_then(|s| s.first().copied()) == Some(SETTLED))
        };
        let ended = match (order.number(EXPIRATION), l.now) {
            (Some(_), None) => return Some(NO_TIME),
            (Some(end), Some(now)) => now >= end,
            _ => false,
        };
        if !ended && !settled() {
            return denied("another account's order, which has not ended");
        }
    }
    no("tesSUCCESS", "cancelled")
}

fn liquidate(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Said {
    let (Some(market), Some(margin)) = (hash(top, MARKET_ID), hash(top, MARGIN_ACCOUNT_ID)) else {
        return Some(Unknown("the position is not read"));
    };
    let Some(m) = l.read(&market, LT_MARKET) else { return none("no such market") };
    let exchange = id_of(&m, EXCHANGE_ID);
    if !l.read(&margin, LT_MARGIN).is_some_and(|t| id_of(&t, EXCHANGE_ID) == exchange) {
        return none("no such margin account on that exchange");
    }
    let Some((id, ex)) = exchange.and_then(|id| Some((id, l.read(&id, LT_EXCHANGE)?))) else {
        return no("tefBAD_LEDGER", "the market's exchange is not there");
    };
    let mine = margin_key(account, &id);
    if l.read(&mine, LT_MARGIN).is_none() {
        return none("the account has no margin there");
    }
    let position = l.read(&index(b'5', &[&margin, &market]), LT_POSITION);
    if !position.is_some_and(|p| p.decimal(SIZE).is_some_and(|s| !s.is_zero())) {
        return none("no such position");
    }
    if flags(top) & TF_TAKEOVER != 0 {
        if mine == margin {
            return denied("its own position");
        }
        if let Some(refused) = not_known(&ex, account, l) {
            return Some(refused);
        }
    }
    Some(Unknown("whether the position may be closed turns on its market's price"))
}

/// What it names or makes: an exchange, a market, a margin account, an order.
pub(super) fn writes(top: &[Field<'_>], tt: u16, account: &[u8; 20]) -> Vec<[u8; 32]> {
    let ids = [EXCHANGE_ID, MARKET_ID, MARGIN_ACCOUNT_ID].iter().filter_map(|f| hash(top, *f));
    let own = sequence(top).to_be_bytes();
    let made = match tt {
        TT_EXCHANGE_SET if value(top, EXCHANGE_ID).is_none() => Some(index(b'2', &[account, &own])),
        TT_MARKET_SET => match (hash(top, EXCHANGE_ID), value(top, BASE_ASSET), value(top, QUOTE_ASSET)) {
            (Some(id), Some(base), Some(quote)) => Some(index(b'3', &[&id, base, quote])),
            _ => None,
        },
        TT_DEPOSIT | TT_WITHDRAW => hash(top, EXCHANGE_ID).map(|id| margin_key(account, &id)),
        TT_ORDER => Some(index(b'6', &[account, &own])),
        TT_CANCEL => number(top, OFFER_SEQUENCE).map(|n| order_key(&who(top, OWNER).unwrap_or(*account), n)),
        _ => None,
    };
    let replaced = number(top, OFFER_SEQUENCE).filter(|_| tt == TT_ORDER).map(|n| order_key(account, n));
    ids.chain(made).chain(replaced).collect()
}
