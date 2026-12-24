//! Futures without an end (amendment `PerpetualFutures`): `PerpExchangeSet.cpp`, `PerpExchangeDelete.cpp`, `PerpMarketSet.cpp`,
//! `PerpMarketDelete.cpp`, `PerpRefresh.cpp`, `MarginDeposit.cpp`, `MarginWithdraw.cpp`, `PerpOrderCreate.cpp`, `PerpOrderCancel.cpp`,
//! `PerpLiquidate.cpp`, `PerpHelpers.cpp`.
//!
//! An exchange holds everybody's money in one account; a margin account is its owner's share of it, a position what they bet in one
//! market. Every sum is a `Number`, rounded the way xrpld's code rounds it at that step.

use std::collections::BTreeMap;

use super::*;
use crate::ledger::directory::{dir_insert_with, dir_items, dir_remove};
use crate::tx::misc::{create_pseudo_account, PseudoOwner};
use crate::tx::protocol::Soe;
use crate::tx::st_number::{number_field, number_from_json, round_number_to_asset, round_to_asset, set_number_field};

const EXCHANGE: &str = "PerpExchange";
const MARKET: &str = "PerpMarket";
const MARGIN: &str = "MarginAccount";
const POSITION: &str = "MarginPosition";
const ORDER: &str = "PerpOrder";

const LIVE: u32 = 0;
const STALE: u32 = 1;
const SETTLED: u32 = 2;

const MAX_FILLS: usize = 64;
const MAX_POSITIONS: usize = 16;
const MAX_MARKETS: u32 = 64;
const FUNDING_INTERVAL: i64 = 28_800;
const DAY: u64 = 86_400;

const STALE_PRICE: TxResult = TxResult::Own("tecPERP_STALE_PRICE");
const MARKET_SETTLED: TxResult = TxResult::Own("tecPERP_MARKET_SETTLED");
const POSITION_LIMIT: TxResult = TxResult::Own("tecPERP_POSITION_LIMIT");
const SHORT_OF_MARGIN: TxResult = TxResult::Own("tecPERP_INSUFFICIENT_MARGIN");
const SHORT_OF_COVER: TxResult = TxResult::Own("tecPERP_INSUFFICIENT_COVER");

pub(super) const ISOLATED: u32 = 0x0001_0000;
const SELL: u32 = 0x0001_0000;
const REDUCE_ONLY: u32 = 0x0002_0000;

type Id = [u8; 20];

/// `isMultiple`.
pub(super) fn multiple(n: Number, step: Number) -> Said<bool> {
    let steps = NEAR.div(n, step)?;
    Ok(steps == steps.truncate() && NEAR.mul(steps, step)? == n)
}

// ---- keys -----------------------------------------------------------------------------------------------------------

fn exchange_key(owner: &Id, sequence: u32) -> Hash256 {
    index(b'2', &[owner, &sequence.to_be_bytes()])
}

fn market_key(exchange: &Hash256, base: &Id, quote: &Id) -> Hash256 {
    index(b'3', &[&exchange.0, base, quote])
}

fn margin_key(owner: &Id, exchange: &Hash256) -> Hash256 {
    index(b'4', &[owner, &exchange.0])
}

fn position_key(margin: &Hash256, market: &Hash256) -> Hash256 {
    index(b'5', &[&margin.0, &market.0])
}

fn order_key(owner: &Id, sequence: u32) -> Hash256 {
    index(b'6', &[owner, &sequence.to_be_bytes()])
}

fn book_key(market: &Hash256, sell: bool, quality: u64) -> Hash256 {
    let mut key = index(b'7', &[&market.0, &[u8::from(sell)]]);
    key.0[24..].copy_from_slice(&quality.to_be_bytes());
    key
}

fn id(v: &Value, f: &str) -> Said<Hash256> {
    hash(v, f).ok_or(TxResult::TefBadLedger)
}

// ---- the entries in use ---------------------------------------------------------------------------------------------

/// The exchange's entries a transaction works on, each once, as xrpld's shared pointers are; written back at the end.
struct Desk<'a, 's> {
    sb: &'a mut Sandbox<'s>,
    open: BTreeMap<[u8; 32], (Value, Value)>,
    /// Orders taken off the book without a trade: they stay off when the transaction is killed.
    swept: Vec<Hash256>,
}

impl<'a, 's> Desk<'a, 's> {
    fn new(sb: &'a mut Sandbox<'s>) -> Self {
        Desk { sb, open: BTreeMap::new(), swept: Vec::new() }
    }

    fn there(&mut self, k: &Hash256, kind: &str) -> bool {
        if let Some((e, _)) = self.open.get(&k.0) {
            return e["LedgerEntryType"] == kind;
        }
        let Some(e) = read(self.sb, k, kind) else { return false };
        self.open.insert(k.0, (e.clone(), e));
        true
    }

    fn need(&mut self, k: &Hash256, kind: &str) -> Step {
        no(!self.there(k, kind), TxResult::TefBadLedger)
    }

    fn e(&self, k: &Hash256) -> &Value {
        const NOTHING: &Value = &Value::Null;
        self.open.get(&k.0).map_or(NOTHING, |(e, _)| e)
    }

    fn e_mut(&mut self, k: &Hash256) -> Option<&mut Value> {
        self.open.get_mut(&k.0).map(|(e, _)| e)
    }

    fn n(&self, k: &Hash256, f: &str) -> Number {
        number_field(self.e(k), f)
    }

    fn set(&mut self, k: &Hash256, f: &str, n: Number) {
        if let Some(e) = self.e_mut(k) {
            set_number_field(e, f, n, Soe::Default);
        }
    }

    /// `entry[field] = entry[field] + by`.
    fn add(&mut self, k: &Hash256, f: &str, by: Number) -> Step {
        let n = NEAR.add(self.n(k, f), by)?;
        self.set(k, f, n);
        Ok(())
    }

    fn take(&mut self, k: &Hash256, f: &str, by: Number) -> Step {
        let n = NEAR.sub(self.n(k, f), by)?;
        self.set(k, f, n);
        Ok(())
    }

    fn u(&self, k: &Hash256, f: &str) -> u32 {
        u32_of(self.e(k), f).unwrap_or(0)
    }

    fn set_u(&mut self, k: &Hash256, f: &str, n: u32) {
        if let Some(e) = self.e_mut(k) {
            put_u(e, f, n);
        }
    }

    fn count(&mut self, k: &Hash256, f: &str, by: i64) {
        let n = i64::from(self.u(k, f)) + by;
        self.set_u(k, f, n.max(0) as u32);
    }

    fn made(&mut self, k: Hash256, e: Value) {
        self.open.insert(k.0, (e, Value::Null));
    }

    /// Gone, as it last was.
    fn gone(&mut self, k: &Hash256) {
        if let Some((e, _)) = self.open.remove(&k.0) {
            put_json(self.sb, *k, &e);
        }
        self.sb.delete(*k);
    }

    fn done(self) {
        for (k, (now, was)) in self.open {
            if now != was {
                put_json(self.sb, Hash256(k), &now);
            }
        }
    }

    /// `associateAsset`: what is kept in the exchange's asset, as that can be held.
    fn fit(&mut self, k: &Hash256, asset: HeldAsset) -> Step {
        const KEPT: [&str; 10] = [
            "AssetsTotal", "CashTotal", "InsuranceFund", "CoverAvailable", "OwnerFees", "SettlementBalance", "BadDebt", "LiquidationRewardMin",
            "Cash", "WaterfallCredit",
        ];
        for f in KEPT.iter().filter(|f| has(self.e(k), f)).collect::<Vec<_>>() {
            let n = round_number_to_asset(asset, self.n(k, f), Rounding::ToNearest).map_err(|_| TxResult::TefException)?;
            self.set(k, f, n);
        }
        Ok(())
    }

    fn markets_of(&self, margin: &Hash256) -> Vec<Hash256> {
        markets(self.e(margin))
    }
}

pub(super) fn markets(margin: &Value) -> Vec<Hash256> {
    let all = margin["Markets"].as_array().into_iter().flatten();
    all.filter_map(|m| hex::decode(m.as_str()?).ok()?.try_into().ok().map(Hash256)).collect()
}

fn put_u(e: &mut Value, f: &str, n: u32) {
    if n != 0 {
        e[f] = json!(n);
    } else if let Some(all) = e.as_object_mut() {
        all.remove(f);
    }
}

pub(super) fn asset_of(exchange: &Value) -> Said<HeldAsset> {
    crate::tx::mpt::parse_asset(&exchange["Asset"]).ok_or(TxResult::TefBadLedger)
}

/// `roundCollateral`.
fn fitted(exchange: &Value, n: Number, how: Math) -> Said<Number> {
    let scale = u32_of(exchange, "Scale").unwrap_or(0) as i32;
    round_to_asset(asset_of(exchange)?, n, -scale, how.0).map_err(|_| TxResult::TefException)
}

// ---- prices and time ------------------------------------------------------------------------------------------------

/// `refreshTime`: the parent's close, as the world counts it.
fn world_time(sb: &Sandbox) -> u32 {
    now(sb) + 946_684_800
}

fn this_ledger(sb: &Sandbox) -> u32 {
    sb.base().header.sequence + 1
}

/// `freshQuote`.
fn quote(sb: &Sandbox, market: &Value, oracle: &Value) -> Option<Number> {
    let oracle = &oracle["IndexOracle"];
    let entry = read(sb, &keylet::oracle_key(&account(oracle, "Owner")?, u32_of(oracle, "OracleDocumentID")?), "Oracle")?;
    let pair = |v: &Value| Some((code20(&v["BaseAsset"])?, code20(&v["QuoteAsset"])?));
    let ours = pair(market)?;
    let series = entry["PriceDataSeries"].as_array()?.iter().map(|p| &p["PriceData"]);
    let data = series.into_iter().find(|p| pair(p) == Some(ours) && has(p, "AssetPrice"))?;
    let ledgers = i64::from(this_ledger(sb)) - i64::from(u32_of(&entry, "PreviousTxnLgrSeq").unwrap_or(0));
    let age = i64::from(world_time(sb)) - i64::from(u32_of(&entry, "LastUpdateTime")?);
    if ledgers > i64::from(u32_of(market, "IndexMaxLedgers")?) || age > 300 {
        return None;
    }
    let price = u64::from_str_radix(data["AssetPrice"].as_str()?, 16).ok().filter(|p| *p != 0)?;
    let scale = u32_of(data, "Scale").unwrap_or(0) as i32;
    let plain = HeldAsset::Iou { currency: [1; 20], issuer: [1; 20] };
    Amount::new(plain, u128::from(price), -scale, false, Rounding::ToNearest).ok().map(|a| a.number())
}

/// `computeIndex`: the middle one of the prices, if most oracles have a fresh one.
fn index_price(sb: &Sandbox, market: &Value) -> Said<Number> {
    let oracles = market["IndexOracles"].as_array().ok_or(TxResult::TefBadLedger)?;
    let mut all: Vec<Number> = oracles.iter().filter_map(|o| quote(sb, market, o)).collect();
    no(all.len() < oracles.len() / 2 + 1, STALE_PRICE)?;
    all.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = all.len();
    if n % 2 == 1 {
        return Ok(all[(n - 1) / 2]);
    }
    NEAR.div(NEAR.add(all[n / 2 - 1], all[n / 2])?, int(2))
}

/// The first order of the best level of a side of the book.
fn best(sb: &Sandbox, market: &Hash256, sell: bool) -> Option<Hash256> {
    let base = book_key(market, sell, 0);
    let levels = sb.keys_with_prefix(&base.0[..24]).into_iter().filter(|k| *k != base);
    levels.into_iter().find_map(|level| dir_items(sb, &level).into_iter().next())
}

fn best_price(sb: &Sandbox, market: &Hash256, sell: bool) -> Option<Number> {
    read(sb, &best(sb, market, sell)?, ORDER).map(|o| number_field(&o, "LimitPrice"))
}

/// `computeBasisEMA`: how far the book has been from the index, lately.
fn basis(d: &Desk, m: &Hash256, index: Number, elapsed: u32) -> Said<Number> {
    let mut sample = ZERO;
    if let Some((bid, ask)) = best_price(d.sb, m, false).zip(best_price(d.sb, m, true)) {
        let narrow = NEAR.div(NEAR.rate(d.u(m, "OrderPriceBand"))?, int(2))?;
        if index > ZERO && bid < ask && NEAR.div(NEAR.sub(ask, bid)?, index)? <= narrow {
            sample = NEAR.sub(NEAR.div(NEAR.add(bid, ask)?, int(2))?, index)?;
        }
    }
    let window = int(150);
    let alpha = NEAR.div(least(int(i64::from(elapsed)), NEAR.div(window, int(2))?), window)?;
    let was = d.n(m, "BasisEMA");
    NEAR.add(was, NEAR.mul(alpha, NEAR.sub(sample, was)?)?)
}

/// `computeFundingRate`.
fn funding_rate(basis: Number, index: Number) -> Said<Number> {
    if index <= ZERO {
        return Ok(ZERO);
    }
    let within = |n: Number, by: Number| most(by.negated(), least(n, by));
    let premium = NEAR.div(basis, index)?;
    let interest = within(NEAR.sub(NEAR.rate(10)?, premium)?, NEAR.rate(50)?);
    Ok(within(NEAR.add(premium, interest)?, NEAR.rate(4_000)?))
}

/// `refreshMarket`: once a ledger, the funding that ran since, the price now, and the rate from here on.
fn refresh(d: &mut Desk, m: &Hash256, x: &Hash256) -> Step {
    let ledger = this_ledger(d.sb);
    if d.u(m, "RefreshLedger") == ledger {
        return Ok(());
    }
    let t = world_time(d.sb);
    let elapsed = t.saturating_sub(d.u(m, "LastRefreshTime"));
    let status = d.u(m, "MarketStatus");
    if status == LIVE {
        let ran = NEAR.mul(NEAR.mul(d.n(m, "FundingRate"), d.n(m, "IndexPrice"))?, int(i64::from(elapsed).min(FUNDING_INTERVAL)))?;
        d.add(m, "CumulativeFunding", NEAR.div(ran, int(FUNDING_INTERVAL))?)?;
    }
    if status != SETTLED {
        match index_price(d.sb, d.e(m)) {
            Err(TxResult::Own(_)) => {
                if status == LIVE {
                    d.set_u(m, "MarketStatus", STALE);
                    d.set_u(m, "StatusTime", t);
                }
                d.set(m, "FundingRate", ZERO);
            }
            Err(other) => return Err(other),
            Ok(index) => {
                if status == STALE {
                    d.set_u(m, "MarketStatus", LIVE);
                    d.set_u(m, "StatusTime", t);
                }
                let was = d.n(m, "IndexPrice");
                let ema = basis(d, m, index, elapsed)?;
                d.set(m, "IndexPrice", index);
                d.set(m, "BasisEMA", ema);
                d.set(m, "FundingRate", funding_rate(ema, index)?);
                let moved = NEAR.mul(d.n(m, "OpenInterestLong"), NEAR.sub(index, was)?)?;
                d.add(x, "OpenInterestNotional", moved)?;
            }
        }
    }
    d.set_u(m, "LastRefreshTime", t);
    d.set_u(m, "RefreshLedger", ledger);
    Ok(())
}

// ---- margin ---------------------------------------------------------------------------------------------------------

fn tiers(market: &Value) -> Vec<(Number, u32, u32)> {
    let all = market["MarginTiers"].as_array().into_iter().flatten().map(|t| &t["MarginTier"]);
    let rate = |t: &Value, f| u32_of(t, f).unwrap_or(0);
    all.map(|t| (number_field(t, "NotionalMax"), rate(t, "InitialMarginRate"), rate(t, "MaintenanceMarginRate"))).collect()
}

/// `tierRequirement`; None: more than the last tier.
fn tiered(notional: Number, tiers: &[(Number, u32, u32)], initial: bool) -> Said<Option<Number>> {
    let (mut off, mut last_max, mut last_rate) = (ZERO, ZERO, ZERO);
    for (max, first, keep) in tiers {
        let rate = UP.rate(if initial { *first } else { *keep })?;
        off = DOWN.add(off, DOWN.mul(last_max, DOWN.sub(rate, last_rate)?)?)?;
        if notional <= *max {
            return Ok(Some(UP.sub(UP.mul(notional, rate)?, off)?));
        }
        (last_max, last_rate) = (*max, rate);
    }
    Ok(None)
}

/// `marginRequirement`.
fn required(notional: Number, tiers: &[(Number, u32, u32)], initial: bool) -> Said<Number> {
    if let Some(n) = tiered(notional, tiers, initial)? {
        return Ok(n);
    }
    let Some((top, first, keep)) = tiers.last() else { return Ok(ZERO) };
    let rate = UP.rate(if initial { *first } else { *keep })?;
    UP.add(tiered(*top, tiers, initial)?.unwrap_or(ZERO), UP.mul(UP.sub(notional, *top)?, rate)?)
}

/// `settlementCharge`: the funding and the losses a position owes since it was last looked at.
fn owed(exchange: &Value, market: &Value, position: &Value) -> Said<(Number, Number)> {
    let size = number_field(position, "Size");
    if size.is_zero() {
        return Ok((ZERO, ZERO));
    }
    let side = number_field(market, if size > ZERO { "LossIndexLong" } else { "LossIndexShort" });
    let funding = UP.mul(size, UP.sub(number_field(market, "CumulativeFunding"), number_field(position, "FundingIndex"))?)?;
    let loss = UP.mul(size.abs(), UP.sub(side, number_field(position, "LossIndex"))?)?;
    Ok((fitted(exchange, funding, UP)?, fitted(exchange, loss, UP)?))
}

/// `snapshotIndexes`.
fn caught_up(position: &mut Value, market: &Value) {
    set_number_field(position, "FundingIndex", number_field(market, "CumulativeFunding"), Soe::Default);
    let size = number_field(position, "Size");
    if !size.is_zero() {
        let side = if size > ZERO { "LossIndexLong" } else { "LossIndexShort" };
        set_number_field(position, "LossIndex", number_field(market, side), Soe::Default);
    }
}

struct Margin {
    cash: Number,
    unrealized: Number,
    losses: Number,
    initial: Number,
    maintenance: Number,
}

impl Margin {
    fn equity(&self) -> Said<Number> {
        DOWN.add(self.cash, self.unrealized)
    }
}

/// How large a position may become with its orders.
fn worst(size: Number, buys: Number, sells: Number, how: Math) -> Said<Number> {
    Ok(most(how.add(size, buys)?.abs(), how.sub(size, sells)?.abs()))
}

/// `marginState` of an account (`a`, by its key), with one position as it would be.
fn margin(d: &mut Desk, key: &Hash256, a: &Value, instead: Option<(&Hash256, &Value)>, liquidating: bool) -> Said<Margin> {
    let x = id(a, "ExchangeID")?;
    d.need(&x, EXCHANGE)?;
    let mut m = Margin { cash: number_field(a, "Cash"), unrealized: ZERO, losses: ZERO, initial: ZERO, maintenance: ZERO };
    for market in markets(a) {
        d.need(&market, MARKET)?;
        let position = match instead.filter(|(k, _)| **k == market) {
            Some((_, p)) => p.clone(),
            None => {
                let k = position_key(key, &market);
                d.need(&k, POSITION)?;
                d.e(&k).clone()
            }
        };
        let status = d.u(&market, "MarketStatus");
        no(status == STALE && !liquidating, STALE_PRICE)?;
        let (funding, loss) = owed(d.e(&x), d.e(&market), &position)?;
        m.cash = NEAR.sub(NEAR.sub(m.cash, funding)?, loss)?;
        let index = d.n(&market, "IndexPrice");
        let size = number_field(&position, "Size");
        let gain = DOWN.sub(DOWN.mul(size, index)?, number_field(&position, "EntryNotional"))?;
        m.unrealized = DOWN.add(m.unrealized, gain)?;
        m.losses = DOWN.add(m.losses, least(gain, ZERO))?;
        if status == SETTLED {
            continue;
        }
        let tiers = tiers(d.e(&market));
        let worst = worst(size, number_field(&position, "OpenBuy"), number_field(&position, "OpenSell"), UP)?;
        m.initial = UP.add(m.initial, required(UP.mul(worst, index)?, &tiers, true)?)?;
        m.maintenance = UP.add(m.maintenance, required(UP.mul(size.abs(), index)?, &tiers, false)?)?;
    }
    Ok(m)
}

fn margin_of(d: &mut Desk, a: &Hash256, liquidating: bool) -> Said<Margin> {
    d.need(a, MARGIN)?;
    let e = d.e(a).clone();
    margin(d, a, &e, None, liquidating)
}

/// `coverMinimum`.
fn least_cover(x: &Value) -> Said<Number> {
    let n = UP.mul(UP.rate(u32_of(x, "CoverRateMinimum").unwrap_or(0))?, number_field(x, "OpenInterestNotional"))?;
    fitted(x, n, UP)
}

/// `absorbBadDebt`: what is left of an amount once it has paid what the exchange is short of.
fn past_debt(d: &mut Desk, x: &Hash256, n: Number) -> Said<Number> {
    let debt = d.n(x, "BadDebt");
    let paid = least(debt, n);
    if paid <= ZERO {
        return Ok(n);
    }
    d.set(x, "BadDebt", NEAR.sub(debt, paid)?);
    NEAR.sub(n, paid)
}

// ---- settling -------------------------------------------------------------------------------------------------------

/// `settlePosition`.
fn settle_position(d: &mut Desk, a: &Hash256, p: &Hash256, m: &Hash256, x: &Hash256) -> Step {
    let (funding, loss) = owed(d.e(x), d.e(m), d.e(p))?;
    let total = NEAR.add(funding, loss)?;
    let market = d.e(m).clone();
    if let Some(p) = d.e_mut(p) {
        caught_up(p, &market);
    }
    d.take(a, "Cash", total)?;
    d.take(x, "CashTotal", total)?;
    d.add(x, "SettlementBalance", total)
}

/// `isFlat`: no position open anywhere.
fn flat(d: &mut Desk, a: &Hash256) -> Said<bool> {
    for m in d.markets_of(a) {
        let p = position_key(a, &m);
        d.need(&p, POSITION)?;
        if !d.n(&p, "Size").is_zero() {
            return Ok(false);
        }
    }
    Ok(true)
}

/// `settleAccount`.
fn settle(d: &mut Desk, a: &Hash256, x: &Hash256) -> Step {
    for m in d.markets_of(a) {
        let p = position_key(a, &m);
        d.need(&m, MARKET)?;
        d.need(&p, POSITION)?;
        refresh(d, &m, x)?;
        settle_position(d, a, &p, &m, x)?;
        if d.u(&m, "MarketStatus") == SETTLED {
            close_settled(d, a, &p, &m, x)?;
        }
    }
    if flat(d, a)? {
        repay(d, a, x)?;
    }
    Ok(())
}

/// `settleMarket`.
fn settle_market(d: &mut Desk, m: &Hash256, now: u32) {
    d.set_u(m, "MarketStatus", SETTLED);
    d.set_u(m, "StatusTime", now);
    d.set(m, "FundingRate", ZERO);
}

/// `closeSettledPosition`: at the last price; who won waits a day for who lost.
fn close_settled(d: &mut Desk, a: &Hash256, p: &Hash256, m: &Hash256, x: &Hash256) -> Step {
    let size = d.n(p, "Size");
    if size.is_zero() {
        return Ok(());
    }
    let price = d.n(m, "IndexPrice");
    let gain = fitted(d.e(x), DOWN.sub(DOWN.mul(size, price)?, d.n(p, "EntryNotional"))?, DOWN)?;
    if gain > ZERO && u64::from(world_time(d.sb)) < u64::from(d.u(m, "StatusTime")) + DAY {
        return Ok(());
    }
    fill(d, a, p, m, x, size.negated(), price)?;
    drop_if_empty(d, p)?;
    if !flat(d, a)? || d.n(a, "Cash") >= ZERO {
        return Ok(());
    }
    let short = d.n(a, "Cash").negated();
    waterfall(d, a, x, short, &[Lost { market: *m, weight: int(1), long: size > ZERO }])
}

/// `repayWaterfallCredit`.
fn repay(d: &mut Desk, a: &Hash256, x: &Hash256) -> Step {
    let (credit, cash) = (d.n(a, "WaterfallCredit"), d.n(a, "Cash"));
    if credit <= ZERO || cash <= ZERO {
        return Ok(());
    }
    let paid = least(cash, credit);
    d.set(a, "Cash", NEAR.sub(cash, paid)?);
    d.set(a, "WaterfallCredit", NEAR.sub(credit, paid)?);
    d.take(x, "CashTotal", paid)?;
    let was = d.n(x, "InsuranceFund");
    let rest = past_debt(d, x, paid)?;
    d.set(x, "InsuranceFund", NEAR.add(was, rest)?);
    Ok(())
}

struct Lost {
    market: Hash256,
    weight: Number,
    long: bool,
}

/// `chargeLossIndexes`: what nobody covers is taken from the other side of the markets it was lost in.
fn share_loss(d: &mut Desk, x: &Hash256, rest: Number, lost: &[Lost]) -> Said<Number> {
    let mut all = ZERO;
    let mut heaviest: Option<usize> = None;
    for (i, l) in lost.iter().enumerate().filter(|(_, l)| l.weight > ZERO) {
        all = NEAR.add(all, l.weight)?;
        if heaviest.is_none_or(|h| l.weight > lost[h].weight) {
            heaviest = Some(i);
        }
    }
    let Some(heaviest) = heaviest.filter(|_| all > ZERO) else { return Ok(ZERO) };
    let mut shares = vec![ZERO; lost.len()];
    let mut given = ZERO;
    for (i, l) in lost.iter().enumerate().filter(|(_, l)| l.weight > ZERO) {
        shares[i] = fitted(d.e(x), DOWN.div(DOWN.mul(rest, l.weight)?, all)?, DOWN)?;
        given = DOWN.add(given, shares[i])?;
    }
    shares[heaviest] = NEAR.add(shares[heaviest], NEAR.sub(rest, given)?)?;
    let mut charged = ZERO;
    for (l, share) in lost.iter().zip(shares).filter(|(_, s)| *s > ZERO) {
        let (others, index) = if l.long { ("OpenInterestShort", "LossIndexShort") } else { ("OpenInterestLong", "LossIndexLong") };
        let against = d.n(&l.market, others);
        if against <= ZERO {
            continue;
        }
        let next = UP.add(d.n(&l.market, index), UP.div(share, against)?)?;
        d.set(&l.market, index, next);
        let left = UP.sub(d.n(x, "SettlementBalance"), share)?;
        d.set(x, "SettlementBalance", left);
        charged = UP.add(charged, share)?;
    }
    Ok(charged)
}

/// `runWaterfall`: an account's loss beyond its money: the insurance, the owner's cover, the other side, and then a debt.
fn waterfall(d: &mut Desk, a: &Hash256, x: &Hash256, short: Number, lost: &[Lost]) -> Step {
    if short <= ZERO {
        return Ok(());
    }
    let mut rest = short;
    for f in ["InsuranceFund", "CoverAvailable"] {
        let held = d.n(x, f);
        let taken = least(rest, held);
        if taken > ZERO {
            d.set(x, f, NEAR.sub(held, taken)?);
            rest = NEAR.sub(rest, taken)?;
        }
    }
    if rest > ZERO {
        rest = NEAR.sub(rest, share_loss(d, x, rest, lost)?)?;
    }
    if rest > ZERO {
        d.add(x, "BadDebt", rest)?;
    }
    d.add(a, "Cash", short)?;
    d.add(a, "WaterfallCredit", NEAR.sub(short, rest)?)?;
    d.add(x, "CashTotal", short)?;
    let asset = asset_of(d.e(x))?;
    d.fit(a, asset)?;
    d.fit(x, asset)
}

// ---- positions and trades -------------------------------------------------------------------------------------------

/// `deletePositionIfEmpty`.
fn drop_if_empty(d: &mut Desk, p: &Hash256) -> Step {
    if !d.n(p, "Size").is_zero() || d.u(p, "OrderCount") != 0 {
        return Ok(());
    }
    let (a, m) = (id(d.e(p), "MarginAccountID")?, id(d.e(p), "MarketID")?);
    d.need(&a, MARGIN)?;
    let owner = account(d.e(&a), "Account").ok_or(TxResult::TefBadLedger)?;
    let node = page(d.e(p), "OwnerNode");
    crate::ledger::directory::owner_dir_remove(d.sb, &owner, p, node, false);
    let left: Vec<String> = d.markets_of(&a).iter().filter(|k| **k != m).map(|k| hex::encode_upper(k.0)).collect();
    if let Some(e) = d.e_mut(&a) {
        if left.is_empty() {
            e.as_object_mut().map(|all| all.remove("Markets"));
        } else {
            e["Markets"] = json!(left);
        }
    }
    let gone = d.e(p).clone();
    holding::decrease_owner_count_for_object(d.sb, &owner, &gone, 1);
    d.gone(p);
    Ok(())
}

/// `openPosition`.
fn new_position(d: &mut Desk, a: &Hash256, m: &Hash256) -> Said<Hash256> {
    let others = d.markets_of(a);
    let alone = |d: &Desk, m: &Hash256| flags(d.e(m)) & ISOLATED != 0;
    no(others.len() >= MAX_POSITIONS || (alone(d, m) && !others.is_empty()), POSITION_LIMIT)?;
    for other in &others {
        d.need(other, MARKET)?;
        no(alone(d, other), POSITION_LIMIT)?;
    }
    let owner = account(d.e(a), "Account").ok_or(TxResult::TefBadLedger)?;
    let k = position_key(a, m);
    let node = listed(d.sb, &owner, &k);
    owner_count_add(d.sb, &owner, 1);
    let mut p = json!({"LedgerEntryType": POSITION, "Flags": 0, "MarginAccountID": hex::encode_upper(a.0), "MarketID": hex::encode_upper(m.0),
                       "OwnerNode": node});
    set_number_field(&mut p, "FundingIndex", d.n(m, "CumulativeFunding"), Soe::Default);
    d.made(k, p);
    let mut all: Vec<String> = others.iter().map(|k| hex::encode_upper(k.0)).collect();
    all.push(hex::encode_upper(m.0));
    if let Some(e) = d.e_mut(a) {
        e["Markets"] = json!(all);
    }
    Ok(k)
}

/// `tradeIntoPosition`: what closing a part of it (at the price) makes or loses.
fn trade(p: &mut Value, market: &Value, exchange: &Value, quantity: Number, price: Number) -> Said<Number> {
    let (size, entry) = (number_field(p, "Size"), number_field(p, "EntryNotional"));
    let (mut realized, mut opening) = (ZERO, quantity);
    if !size.is_zero() && (quantity > ZERO) != (size > ZERO) {
        let n = least(quantity.abs(), size.abs());
        let closed = if size > ZERO { n } else { n.negated() };
        let basis = if closed == size { entry } else { NEAR.div(NEAR.mul(entry, closed)?, size)? };
        realized = fitted(exchange, NEAR.sub(NEAR.mul(closed, price)?, basis)?, DOWN)?;
        set_number_field(p, "EntryNotional", NEAR.sub(entry, basis)?, Soe::Default);
        set_number_field(p, "Size", NEAR.sub(size, closed)?, Soe::Default);
        opening = NEAR.add(quantity, closed)?;
    }
    if !opening.is_zero() {
        let held = number_field(p, "Size");
        set_number_field(p, "Size", NEAR.add(held, opening)?, Soe::Default);
        let entry = NEAR.add(number_field(p, "EntryNotional"), NEAR.mul(opening, price)?)?;
        set_number_field(p, "EntryNotional", entry, Soe::Default);
        if held.is_zero() {
            set_number_field(p, "FundingIndex", number_field(market, "CumulativeFunding"), Soe::Default);
            let side = if opening > ZERO { "LossIndexLong" } else { "LossIndexShort" };
            set_number_field(p, "LossIndex", number_field(market, side), Soe::Default);
        }
    }
    Ok(realized)
}

/// By how much the long side grows.
fn rise(before: Number, after: Number) -> Said<Number> {
    NEAR.sub(most(after, ZERO), most(before, ZERO))
}

/// `applyFill`.
fn fill(d: &mut Desk, a: &Hash256, p: &Hash256, m: &Hash256, x: &Hash256, quantity: Number, price: Number) -> Step {
    settle_position(d, a, p, m, x)?;
    let before = d.n(p, "Size");
    let (market, exchange) = (d.e(m).clone(), d.e(x).clone());
    let realized = trade(d.e_mut(p).ok_or(TxResult::TefBadLedger)?, &market, &exchange, quantity, price)?;
    let after = d.n(p, "Size");
    d.add(a, "Cash", realized)?;
    d.add(x, "CashTotal", realized)?;
    d.take(x, "SettlementBalance", realized)?;
    let long = rise(before, after)?;
    d.add(m, "OpenInterestLong", long)?;
    d.add(m, "OpenInterestShort", rise(before.negated(), after.negated())?)?;
    let more = NEAR.mul(long, d.n(m, "IndexPrice"))?;
    d.add(x, "OpenInterestNotional", more)?;
    let asset = asset_of(d.e(x))?;
    d.fit(a, asset)
}

/// `feeOf`.
fn fee_of(x: &Value, notional: Number, rate: u32) -> Said<Number> {
    if rate == 0 { Ok(ZERO) } else { fitted(x, UP.mul(notional, UP.rate(rate)?)?, UP) }
}

/// `chargeFees`: of the exchange, a part of it its owner's, and of who brought the order.
fn charge(d: &mut Desk, x: &Hash256, a: &Hash256, notional: Number, rate: u32, builder: Option<(Id, u32)>) -> Step {
    let fee = fee_of(d.e(x), notional, rate)?;
    let theirs = builder.map_or(Ok(ZERO), |(_, rate)| fee_of(d.e(x), notional, rate))?;
    if fee.is_zero() && theirs.is_zero() {
        return Ok(());
    }
    let cash = NEAR.sub(NEAR.sub(d.n(a, "Cash"), fee)?, theirs)?;
    d.set(a, "Cash", cash);
    let mut insurance = ZERO;
    if !fee.is_zero() {
        let part = fitted(d.e(x), DOWN.mul(fee, DOWN.rate(d.u(x, "OwnerFeeShare"))?)?, DOWN)?;
        d.take(x, "CashTotal", fee)?;
        d.add(x, "OwnerFees", part)?;
        insurance = NEAR.sub(fee, part)?;
    }
    if let Some((who, _)) = builder.filter(|_| !theirs.is_zero()) {
        let k = margin_key(&who, x);
        if d.there(&k, MARGIN) {
            d.add(&k, "Cash", theirs)?;
        } else {
            d.take(x, "CashTotal", theirs)?;
            insurance = NEAR.add(insurance, theirs)?;
        }
    }
    if !insurance.is_zero() {
        let was = d.n(x, "InsuranceFund");
        let rest = past_debt(d, x, insurance)?;
        d.set(x, "InsuranceFund", NEAR.add(was, rest)?);
    }
    Ok(())
}

// ---- the book -------------------------------------------------------------------------------------------------------

/// `orderQuality`: a level's place, the best first.
fn quality(price: Number, sell: bool) -> u64 {
    let plain = HeldAsset::Iou { currency: [1; 20], issuer: [1; 20] };
    let Ok(a) = Amount::from_number(plain, price, Rounding::ToNearest) else { return 0 };
    let (one, a) = ((1_000_000_000_000_000u128, -15), (u128::from(a.mantissa), a.exponent));
    if sell { crate::tx::amm_swap::rate_of(a, one) } else { crate::tx::amm_swap::rate_of(one, a) }
}

fn builder_of(e: &Value) -> Option<(Id, u32)> {
    Some((account(e, "Builder")?, u32_of(e, "BuilderFee").unwrap_or(0)))
}

/// `removeOrder`.
fn remove(d: &mut Desk, k: &Hash256) -> Step {
    d.need(k, ORDER)?;
    let o = d.e(k).clone();
    let owner = account(&o, "Account").ok_or(TxResult::TefBadLedger)?;
    let (a, m) = (id(&o, "MarginAccountID")?, id(&o, "MarketID")?);
    let p = position_key(&a, &m);
    d.need(&p, POSITION)?;
    d.need(&m, MARKET)?;
    crate::ledger::directory::owner_dir_remove(d.sb, &owner, k, page(&o, "OwnerNode"), false);
    dir_remove(d.sb, &id(&o, "BookDirectory")?, k, page(&o, "BookNode"), false);
    if flags(&o) & REDUCE_ONLY == 0 {
        let open = if flags(&o) & SELL != 0 { "OpenSell" } else { "OpenBuy" };
        d.take(&p, open, number_field(&o, "Size"))?;
    }
    d.count(&p, "OrderCount", -1);
    d.count(&m, "OrderCount", -1);
    holding::decrease_owner_count_for_object(d.sb, &owner, &o, 1);
    d.gone(k);
    drop_if_empty(d, &p)
}

/// `insertOrder`: what is left of an order rests on the book.
fn rest(d: &mut Desk, tx: &TxFields, a: &Hash256, m: &Hash256, size: Number) -> Step {
    let f = &tx.fields;
    let (sell, reduce) = (flags(f) & SELL != 0, flags(f) & TF_REDUCE_ONLY != 0);
    let p = position_key(a, m);
    let k = order_key(&tx.account, sequence(tx));
    let node = listed(d.sb, &tx.account, &k);
    owner_count_add(d.sb, &tx.account, 1);
    let rate = quality(number_field(f, "LimitPrice"), sell);
    let level = book_key(m, sell, rate);
    let at = dir_insert_with(d.sb, &level, None, &k, Some(&json!({"ExchangeRate": format!("{rate:x}")})), true);
    let marks = if sell { SELL } else { 0 } | if reduce { REDUCE_ONLY } else { 0 };
    let mut o = json!({"LedgerEntryType": ORDER, "Flags": marks, "Account": hex::encode(tx.account), "Sequence": sequence(tx),
                       "MarginAccountID": hex::encode_upper(a.0), "MarketID": hex::encode_upper(m.0), "LimitPrice": f["LimitPrice"],
                       "BookDirectory": hex::encode_upper(level.0), "BookNode": format!("{at:x}"), "OwnerNode": node});
    set_number_field(&mut o, "Size", size, Soe::Required);
    for name in ["Expiration", "Builder", "BuilderFee"].iter().filter(|n| has(f, n)) {
        o[*name] = f[*name].clone();
    }
    d.made(k, o);
    if !reduce {
        d.add(&p, if sell { "OpenSell" } else { "OpenBuy" }, size)?;
    }
    d.count(&p, "OrderCount", 1);
    d.count(m, "OrderCount", 1);
    Ok(())
}

/// Who takes what is on the book.
struct Taker {
    account: Hash256,
    position: Hash256,
    owner: Id,
    limit: Number,
    left: Number,
    sell: bool,
    reduce_only: bool,
    post_only: bool,
    builder: Option<(Id, u32)>,
    free: bool,
}

#[derive(Default)]
struct Matched {
    filled: Option<Number>,
    crossed: bool,
    capped: bool,
    exhausted: bool,
}

/// `makerCanFill`: whether who placed the order could still pay for it.
fn can_fill(d: &mut Desk, m: &Hash256, x: &Hash256, a: &Hash256, p: &Hash256, o: &Value, quantity: Number, price: Number) -> Said<bool> {
    for other in d.markets_of(a).iter().filter(|k| *k != m) {
        d.need(other, MARKET)?;
        refresh(d, other, x)?;
    }
    let (mut then, mut place) = (d.e(a).clone(), d.e(p).clone());
    let (market, exchange) = (d.e(m).clone(), d.e(x).clone());
    let (funding, loss) = owed(&exchange, &market, &place)?;
    caught_up(&mut place, &market);
    let sells = flags(o) & SELL != 0;
    let before = number_field(&place, "Size").abs();
    let realized = trade(&mut place, &market, &exchange, if sells { quantity.negated() } else { quantity }, price)?;
    let notional = NEAR.mul(quantity, price)?;
    let mut fees = fee_of(&exchange, notional, u32_of(&exchange, "MakerFee").unwrap_or(0))?;
    if let Some((_, rate)) = builder_of(o) {
        fees = NEAR.add(fees, fee_of(&exchange, notional, rate)?)?;
    }
    let cash = NEAR.sub(NEAR.sub(number_field(&then, "Cash"), funding)?, loss)?;
    set_number_field(&mut then, "Cash", NEAR.sub(NEAR.add(cash, realized)?, fees)?, Soe::Default);
    if flags(o) & REDUCE_ONLY == 0 {
        let open = if sells { "OpenSell" } else { "OpenBuy" };
        let left = NEAR.sub(number_field(&place, open), quantity)?;
        set_number_field(&mut place, open, left, Soe::Default);
    }
    let state = match margin(d, a, &then, Some((m, &place)), false) {
        Ok(state) => state,
        Err(TxResult::TefBadLedger) => return Err(TxResult::TefBadLedger),
        Err(_) => return Ok(false),
    };
    let equity = state.equity()?;
    Ok(equity >= ZERO && (number_field(&place, "Size").abs() <= before || equity >= state.initial))
}

/// `matchOrder`.
fn meet(d: &mut Desk, m: &Hash256, x: &Hash256, t: &mut Taker) -> Said<Matched> {
    let mut r = Matched::default();
    let mut filled = ZERO;
    let mut seen = 0;
    while t.left > ZERO {
        if seen == MAX_FILLS {
            r.exhausted = true;
            break;
        }
        let Some(k) = best(d.sb, m, !t.sell) else { break };
        d.need(&k, ORDER)?;
        let o = d.e(&k).clone();
        let price = number_field(&o, "LimitPrice");
        if if t.sell { price < t.limit } else { price > t.limit } {
            break;
        }
        seen += 1;
        if expired(d.sb, u32_of(&o, "Expiration")) || account(&o, "Account") == Some(t.owner) {
            d.swept.push(k);
            remove(d, &k)?;
            continue;
        }
        let a = id(&o, "MarginAccountID")?;
        let p = position_key(&a, m);
        d.need(&a, MARGIN)?;
        d.need(&p, POSITION)?;
        let reduces = flags(&o) & REDUCE_ONLY != 0;
        let mut n = least(t.left, number_field(&o, "Size"));
        if reduces {
            let size = d.n(&p, "Size");
            n = least(n, most(if t.sell { size.negated() } else { size }, ZERO));
        }
        if n <= ZERO || !can_fill(d, m, x, &a, &p, &o, n, price)? {
            d.swept.push(k);
            remove(d, &k)?;
            continue;
        }
        let ours = if t.sell { n.negated() } else { n };
        let (mine, theirs) = (d.n(&t.position, "Size"), d.n(&p, "Size"));
        if t.post_only {
            r.crossed = true;
            break;
        }
        let up = NEAR.add(rise(mine, NEAR.add(mine, ours)?)?, rise(theirs, NEAR.sub(theirs, ours)?)?)?;
        if up > ZERO && NEAR.add(d.n(m, "OpenInterestLong"), up)? > d.n(m, "OpenInterestMax") {
            r.capped = true;
            break;
        }
        fill(d, &t.account.clone(), &t.position.clone(), m, x, ours, price)?;
        fill(d, &a, &p, m, x, ours.negated(), price)?;
        let notional = NEAR.mul(n, price)?;
        let (takes, makes) = (if t.free { 0 } else { d.u(x, "TakerFee") }, d.u(x, "MakerFee"));
        charge(d, x, &t.account.clone(), notional, takes, t.builder)?;
        charge(d, x, &a, notional, makes, builder_of(&o))?;
        if !t.reduce_only {
            d.take(&t.position.clone(), if t.sell { "OpenSell" } else { "OpenBuy" }, n)?;
        }
        if !reduces {
            d.take(&p, if t.sell { "OpenBuy" } else { "OpenSell" }, n)?;
        }
        let rest = NEAR.sub(number_field(&o, "Size"), n)?;
        if let Some(o) = d.e_mut(&k) {
            set_number_field(o, "Size", rest, Soe::Required);
        }
        t.left = NEAR.sub(t.left, n)?;
        filled = NEAR.add(filled, n)?;
        if rest.is_zero() || (reduces && d.n(&p, "Size").is_zero()) {
            remove(d, &k)?;
        }
    }
    let asset = asset_of(d.e(x))?;
    d.fit(x, asset)?;
    r.filled = Some(filled).filter(|n| !n.is_zero());
    Ok(r)
}

// ---- who may take part ----------------------------------------------------------------------------------------------

/// `checkDomain`: a credential that has just run out is dealt with when the transaction is applied.
fn may_enter(sb: &Sandbox, x: &Value, who: &Id) -> Step {
    let Some(domain) = hash(x, "DomainID") else { return Ok(()) };
    let owner = crate::tx::misc::domain_owner(sb, &domain).ok_or(TxResult::NoAuth)?;
    let ok = owner == *who || matches!(crate::tx::misc::valid_domain(sb, &domain, who), TxResult::Success | TxResult::Expired);
    no(!ok, TxResult::NoAuth)
}

/// `verifyDomain`.
fn enters(sb: &mut Sandbox, x: &Value, who: &Id) -> Step {
    let Some(domain) = hash(x, "DomainID") else { return Ok(()) };
    let owner = crate::tx::misc::domain_owner(sb, &domain).ok_or(TxResult::NoAuth)?;
    if owner == *who {
        return Ok(());
    }
    match crate::tx::misc::verify_valid_domain(sb, who, &domain) {
        TxResult::Success => Ok(()),
        TxResult::Expired => Err(TxResult::Expired),
        _ => Err(TxResult::NoAuth),
    }
}

// ---- the exchange ---------------------------------------------------------------------------------------------------

const DOWN_ONLY: [&str; 4] = ["MakerFee", "TakerFee", "OwnerFeeShare", "BuilderFeeMax"];
const UP_ONLY: [&str; 2] = ["CoverRateMinimum", "LiquidationPenalty"];

pub(super) fn exchange_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    const CAN_TRANSFER: u32 = 0x20;
    let f = &tx.fields;
    if let Some(k) = hash(f, "ExchangeID") {
        let x = read(sb, &k, EXCHANGE).ok_or(TxResult::NoEntry)?;
        no(account(&x, "Owner") != Some(tx.account), TxResult::NoPermission)?;
        let is = |n: &str| u32_of(&x, n).unwrap_or(0);
        no(DOWN_ONLY.iter().any(|n| u32_of(f, n).is_some_and(|v| v > is(n))), TxResult::NoPermission)?;
        return no(UP_ONLY.iter().any(|n| u32_of(f, n).is_some_and(|v| v < is(n))), TxResult::NoPermission);
    }
    let asset = asset_of(f).map_err(|_| TxResult::Malformed)?;
    if let HeldAsset::Mpt(token) = &asset {
        let issuance = json_at(sb, &keylet::mpt_issuance_key(token));
        no(issuance.is_some_and(|i| flags(&i) & CAN_TRANSFER == 0), TxResult::NoPermission)?;
    }
    step(holding::can_add_holding(sb, &asset))?;
    let by = issuer(&asset);
    no(asset != HeldAsset::Xrp && crate::tx::misc::is_pseudo_account(sb, &by), TxResult::WrongAsset)?;
    let frozen = if matches!(asset, HeldAsset::Mpt(_)) { TxResult::Locked } else { TxResult::Frozen };
    no(holding::is_frozen(sb, &tx.account, &asset), frozen)?;
    no(hash(f, "DomainID").is_some_and(|k| read(sb, &k, "PermissionedDomain").is_none()), TxResult::NoEntry)?;
    let least = f.get("LiquidationRewardMin").and_then(number_from_json);
    no(least.is_some_and(|n| !holding::is_representable(&asset, n)), TxResult::PrecisionLoss)
}

pub(super) fn exchange(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let me = tx.account;
    if let Some(k) = hash(f, "ExchangeID") {
        let mut x = read(sb, &k, EXCHANGE).ok_or(TxResult::TecInternal)?;
        for n in DOWN_ONLY.iter().chain(&UP_ONLY) {
            if let Some(v) = u32_of(f, n) {
                put_u(&mut x, n, v);
            }
        }
        if has(f, "Data") {
            x["Data"] = f["Data"].clone();
        }
        put_json(sb, k, &x);
        return Ok(());
    }
    let n = sequence(tx);
    let k = exchange_key(&me, n);
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    let node = listed(sb, &me, &k);
    owner_count_add(sb, &me, 2);
    no(prior < reserve(sb, &me, 0), TxResult::InsufficientReserve)?;
    let pool = create_pseudo_account(sb, &k, PseudoOwner::Own("PerpExchangeID"))?;
    let asset = asset_of(f)?;
    step(holding::add_empty_holding(sb, &pool, prior, &asset))?;
    let mut x = json!({"LedgerEntryType": EXCHANGE, "Flags": 0, "Owner": hex::encode(me), "Sequence": n, "Account": hex::encode(pool),
                       "Asset": f["Asset"], "OwnerNode": node, "LiquidationPenalty": f["LiquidationPenalty"],
                       "LiquidationChunkMin": f["LiquidationChunkMin"]});
    if let HeldAsset::Iou { .. } = asset {
        put_u(&mut x, "Scale", u32_of(f, "Scale").unwrap_or(6));
    }
    if has(f, "DomainID") {
        x["DomainID"] = f["DomainID"].clone();
    }
    for name in DOWN_ONLY.iter().chain(&["CoverRateMinimum"]) {
        put_u(&mut x, name, u32_of(f, name).unwrap_or(0));
    }
    if let Some(least) = f.get("LiquidationRewardMin").and_then(number_from_json) {
        let least = fitted(&x, least, DOWN)?;
        set_number_field(&mut x, "LiquidationRewardMin", least, Soe::Default);
    }
    if f["Data"].as_str().is_some_and(|d| !d.is_empty()) {
        x["Data"] = f["Data"].clone();
    }
    put_json(sb, k, &x);
    Ok(())
}

fn all_of(x: &Value) -> Said<Amount> {
    Amount::from_number(asset_of(x)?, number_field(x, "AssetsTotal"), Rounding::ToNearest).map_err(|_| TxResult::TefException)
}

pub(super) fn close_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let x = hash(&tx.fields, "ExchangeID").and_then(|k| read(sb, &k, EXCHANGE)).ok_or(TxResult::NoEntry)?;
    let me = tx.account;
    no(account(&x, "Owner") != Some(me), TxResult::NoPermission)?;
    let busy = ["MarketCount", "MarginAccountCount"].iter().any(|f| u32_of(&x, f).unwrap_or(0) != 0);
    no(busy || !number_field(&x, "BadDebt").is_zero(), TxResult::HasObligations)?;
    let all = all_of(&x)?;
    if all.is_zero() || all.negative {
        return Ok(());
    }
    let pool = account(&x, "Account").ok_or(TxResult::TefBadLedger)?;
    step(holding::can_transfer(sb, &all.asset, &pool, &me))?;
    step(holding::require_auth(sb, &all.asset, &me, AuthType::WeakAuth))?;
    if !holding::holding_exists(sb, &me, &all.asset) {
        step(holding::can_add_holding(sb, &all.asset))?;
    }
    step(holding::check_withdraw_freeze(sb, &pool, &me, &me, &all.asset))
}

pub(super) fn close(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let k = hash(&tx.fields, "ExchangeID").ok_or(TxResult::TecInternal)?;
    let x = read(sb, &k, EXCHANGE).ok_or(TxResult::TecInternal)?;
    let me = tx.account;
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    let pool = account(&x, "Account").ok_or(TxResult::TefBadLedger)?;
    crate::ledger::directory::owner_dir_remove(sb, &me, &k, page(&x, "OwnerNode"), false);
    holding::decrease_owner_count_for_object(sb, &me, &x, 2);
    let all = all_of(&x)?;
    if !all.is_zero() && !all.negative {
        step(holding::do_withdraw(sb, tx, &me, &me, &pool, prior, &all))?;
    }
    step(holding::remove_empty_holding(sb, &pool, &all.asset))?;
    sb.delete(keylet::account_root_key(&pool));
    sb.delete(k);
    Ok(())
}

// ---- its markets ----------------------------------------------------------------------------------------------------

const TF_SETTLE: u32 = 0x0001_0000;
const TF_ISOLATED: u32 = 0x0002_0000;

fn pair(f: &Value) -> Said<(Id, Id)> {
    code20(&f["BaseAsset"]).zip(code20(&f["QuoteAsset"])).ok_or(TxResult::Malformed)
}

pub(super) fn market_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let f = &tx.fields;
    let market = match hash(f, "MarketID") {
        Some(k) => Some(read(sb, &k, MARKET).ok_or(TxResult::NoEntry)?),
        None => None,
    };
    let k = hash(market.as_ref().unwrap_or(f), "ExchangeID").ok_or(TxResult::NoEntry)?;
    let x = read(sb, &k, EXCHANGE).ok_or(TxResult::NoEntry)?;
    no(account(&x, "Owner") != Some(tx.account), TxResult::NoPermission)?;
    if let Some(m) = market {
        let cap = f.get("OpenInterestMax").and_then(number_from_json);
        no(cap.is_some_and(|c| c > number_field(&m, "OpenInterestMax")), TxResult::NoPermission)?;
        no(u32_of(f, "OrderPriceBand") > u32_of(&m, "OrderPriceBand"), TxResult::NoPermission)?;
        let (was, new) = (tiers(&m), tiers(f));
        let looser = |((m0, i0, k0), (m1, i1, k1)): (&(Number, u32, u32), &(Number, u32, u32))| i1 < i0 || k1 < k0 || m1 > m0;
        let bad = has(f, "MarginTiers") && (was.len() != new.len() || was.iter().zip(&new).any(looser));
        return no(bad, TxResult::NoPermission);
    }
    let (base, quote) = pair(f)?;
    no(sb.exists(&market_key(&k, &base, &quote)), TxResult::Duplicate)?;
    no(u32_of(&x, "MarketCount").unwrap_or(0) >= MAX_MARKETS, TxResult::Own("tecPERP_MARKET_LIMIT"))
}

pub(super) fn market(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let me = tx.account;
    if let Some(m) = hash(f, "MarketID") {
        let mut d = Desk::new(sb);
        d.need(&m, MARKET)?;
        let x = id(d.e(&m), "ExchangeID")?;
        d.need(&x, EXCHANGE)?;
        refresh(&mut d, &m, &x)?;
        if let Some(e) = d.e_mut(&m) {
            for name in ["OpenInterestMax", "OrderPriceBand", "MarginTiers"].iter().filter(|n| has(f, n)) {
                e[*name] = f[*name].clone();
            }
        }
        if flags(f) & TF_SETTLE != 0 {
            match d.u(&m, "MarketStatus") {
                SETTLED => return Err(MARKET_SETTLED),
                LIVE => {}
                _ => return Err(STALE_PRICE),
            }
            let t = world_time(d.sb);
            settle_market(&mut d, &m, t);
        }
        d.done();
        return Ok(());
    }
    let x = hash(f, "ExchangeID").ok_or(TxResult::TecInternal)?;
    let mut exchange = read(sb, &x, EXCHANGE).ok_or(TxResult::TecInternal)?;
    let (base, quote) = pair(f)?;
    let k = market_key(&x, &base, &quote);
    let marks = if flags(f) & TF_ISOLATED != 0 { ISOLATED } else { 0 };
    let mut m = json!({"LedgerEntryType": MARKET, "Flags": marks});
    for name in ["ExchangeID", "BaseAsset", "QuoteAsset", "IndexOracles", "MarginTiers", "IndexMaxLedgers", "OrderPriceBand", "PriceTick", "LotSize",
                 "OpenInterestMax"] {
        m[name] = f[name].clone();
    }
    let index = index_price(sb, &m)?;
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    m["OwnerNode"] = listed(sb, &me, &k);
    owner_count_add(sb, &me, 1);
    no(prior < reserve(sb, &me, 0), TxResult::InsufficientReserve)?;
    let t = world_time(sb);
    set_number_field(&mut m, "IndexPrice", index, Soe::Default);
    set_number_field(&mut m, "FundingRate", funding_rate(ZERO, index)?, Soe::Default);
    for (name, n) in [("StatusTime", t), ("LastRefreshTime", t), ("RefreshLedger", this_ledger(sb))] {
        put_u(&mut m, name, n);
    }
    let count = u32_of(&exchange, "MarketCount").unwrap_or(0) + 1;
    put_u(&mut exchange, "MarketCount", count);
    put_json(sb, x, &exchange);
    put_json(sb, k, &m);
    Ok(())
}

pub(super) fn end_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let m = hash(&tx.fields, "MarketID").and_then(|k| read(sb, &k, MARKET)).ok_or(TxResult::NoEntry)?;
    let x = hash(&m, "ExchangeID").and_then(|k| read(sb, &k, EXCHANGE)).ok_or(TxResult::TefBadLedger)?;
    no(account(&x, "Owner") != Some(tx.account), TxResult::NoPermission)?;
    let open = ["OpenInterestLong", "OpenInterestShort"].iter().any(|f| !number_field(&m, f).is_zero());
    no(open || u32_of(&m, "OrderCount").unwrap_or(0) != 0, TxResult::HasObligations)
}

pub(super) fn end(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let k = hash(&tx.fields, "MarketID").ok_or(TxResult::TecInternal)?;
    let mut d = Desk::new(sb);
    d.need(&k, MARKET)?;
    let m = d.e(&k).clone();
    let x = id(&m, "ExchangeID")?;
    d.need(&x, EXCHANGE)?;
    crate::ledger::directory::owner_dir_remove(d.sb, &tx.account, &k, page(&m, "OwnerNode"), false);
    holding::decrease_owner_count_for_object(d.sb, &tx.account, &m, 1);
    d.count(&x, "MarketCount", -1);
    d.gone(&k);
    d.done();
    Ok(())
}

pub(super) fn refresh_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let missing = |f, kind| hash(&tx.fields, f).is_some_and(|k| read(sb, &k, kind).is_none());
    no(missing("MarketID", MARKET) || missing("MarginAccountID", MARGIN), TxResult::NoEntry)
}

pub(super) fn refreshed(tx: &TxFields, sb: &mut Sandbox) -> Step {
    const SETTLE_STALE: u32 = 0x0001_0000;
    let f = &tx.fields;
    let mut d = Desk::new(sb);
    if let Some(m) = hash(f, "MarketID") {
        d.need(&m, MARKET)?;
        let x = id(d.e(&m), "ExchangeID")?;
        d.need(&x, EXCHANGE)?;
        refresh(&mut d, &m, &x)?;
        if flags(f) & SETTLE_STALE != 0 {
            match d.u(&m, "MarketStatus") {
                SETTLED => return Err(MARKET_SETTLED),
                STALE => {}
                _ => return Err(TxResult::NoPermission),
            }
            let t = world_time(d.sb);
            no(u64::from(t) < u64::from(d.u(&m, "StatusTime")) + DAY, TxResult::TooSoon)?;
            settle_market(&mut d, &m, t);
        }
    }
    if let Some(a) = hash(f, "MarginAccountID") {
        d.need(&a, MARGIN)?;
        let x = id(d.e(&a), "ExchangeID")?;
        d.need(&x, EXCHANGE)?;
        settle(&mut d, &a, &x)?;
    }
    d.done();
    Ok(())
}

// ---- money in and out -----------------------------------------------------------------------------------------------

const COVER: u32 = 0x0001_0000;
const OWNER_FEES: u32 = 0x0002_0000;
const DELETE: u32 = 0x0004_0000;

fn named(tx: &TxFields, sb: &Sandbox) -> Said<(Hash256, Value, Amount)> {
    let (k, x) = hash(&tx.fields, "ExchangeID").and_then(|k| Some((k, read(sb, &k, EXCHANGE)?))).ok_or(TxResult::NoEntry)?;
    Ok((k, x, amount(&tx.fields, "Amount").ok_or(TxResult::Malformed)?))
}

fn paid(asset: HeldAsset, n: Number) -> Said<Amount> {
    Amount::from_number(asset, n, Rounding::ToNearest).map_err(|_| TxResult::TefException)
}

/// `holdsExactly`.
fn exact(asset: &HeldAsset, total: Number) -> bool {
    holding::is_representable(asset, total) && paid(*asset, total).is_ok_and(|a| a.number() == total)
}

pub(super) fn deposit_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let me = tx.account;
    let (_, x, a) = named(tx, sb)?;
    let asset = asset_of(&x)?;
    no(a.asset != asset, TxResult::WrongAsset)?;
    if flags(&tx.fields) & COVER != 0 {
        no(account(&x, "Owner") != Some(me), TxResult::NoPermission)?;
    } else {
        may_enter(sb, &x, &me)?;
    }
    let pool = account(&x, "Account").ok_or(TxResult::TefBadLedger)?;
    step(holding::can_transfer(sb, &asset, &me, &pool))?;
    step(holding::check_deposit_freeze(sb, &me, &pool, &asset))?;
    step(holding::require_auth(sb, &asset, &me, AuthType::StrongAuth))?;
    let n = fitted(&x, a.number(), DOWN)?;
    no(n <= ZERO, TxResult::PrecisionLoss)?;
    no(holding::account_holds(sb, &me, &asset, true, true).number() < paid(asset, n)?.number(), TxResult::InsufficientFunds)
}

pub(super) fn deposit(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let me = tx.account;
    let (x, exchange, a) = named(tx, sb)?;
    let asset = asset_of(&exchange)?;
    let pool = account(&exchange, "Account").ok_or(TxResult::TefBadLedger)?;
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    let n = fitted(&exchange, a.number(), DOWN)?;
    let sum = paid(asset, n)?;
    let total = NEAR.add(number_field(&exchange, "AssetsTotal"), n)?;
    no(!exact(&asset, total), TxResult::PrecisionLoss)?;
    if flags(&tx.fields) & COVER != 0 {
        step(holding::account_send(sb, &me, &pool, &sum, true))?;
        let mut d = Desk::new(sb);
        d.need(&x, EXCHANGE)?;
        let was = d.n(&x, "CoverAvailable");
        let rest = past_debt(&mut d, &x, n)?;
        d.set(&x, "CoverAvailable", NEAR.add(was, rest)?);
        d.set(&x, "AssetsTotal", total);
        d.fit(&x, asset)?;
        d.done();
        return Ok(());
    }
    enters(sb, &exchange, &me)?;
    let k = margin_key(&me, &x);
    let mut d = Desk::new(sb);
    d.need(&x, EXCHANGE)?;
    if d.there(&k, MARGIN) {
        settle(&mut d, &k, &x)?;
    } else {
        let node = listed(d.sb, &me, &k);
        owner_count_add(d.sb, &me, 1);
        no(prior < reserve(d.sb, &me, 0), TxResult::InsufficientReserve)?;
        d.made(k, json!({"LedgerEntryType": MARGIN, "Flags": 0, "Account": hex::encode(me), "ExchangeID": hex::encode_upper(x.0), "OwnerNode": node}));
        d.count(&x, "MarginAccountCount", 1);
    }
    let held = |sb: &Sandbox| holding::account_holds(sb, &me, &asset, true, true).number();
    no(asset == HeldAsset::Xrp && held(d.sb) < sum.number(), TxResult::InsufficientFunds)?;
    step(holding::account_send(d.sb, &me, &pool, &sum, true))?;
    d.add(&k, "Cash", n)?;
    d.add(&x, "CashTotal", n)?;
    d.set(&x, "AssetsTotal", total);
    d.fit(&k, asset)?;
    d.fit(&x, asset)?;
    d.done();
    Ok(())
}

pub(super) fn withdraw_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let me = tx.account;
    let f = &tx.fields;
    let to = account(f, "Destination").unwrap_or(me);
    let (k, x, a) = named(tx, sb)?;
    let asset = asset_of(&x)?;
    no(a.asset != asset, TxResult::WrongAsset)?;
    no(crate::tx::misc::is_pseudo_account(sb, &to), TxResult::TecPseudoAccount)?;
    let n = fitted(&x, a.number(), DOWN)?;
    no(!a.is_zero() && n <= ZERO, TxResult::PrecisionLoss)?;
    let cover = flags(f) & COVER != 0;
    if cover || flags(f) & OWNER_FEES != 0 {
        no(account(&x, "Owner") != Some(me), TxResult::NoPermission)?;
        no(number_field(&x, "BadDebt") > ZERO, SHORT_OF_COVER)?;
        let there = number_field(&x, if cover { "CoverAvailable" } else { "OwnerFees" });
        no(n > there, TxResult::InsufficientFunds)?;
        no(cover && NEAR.sub(there, n)? < least_cover(&x)?, SHORT_OF_COVER)?;
    } else {
        no(!sb.exists(&margin_key(&me, &k)), TxResult::NoEntry)?;
    }
    if n.is_zero() {
        return Ok(());
    }
    let sum = paid(asset, n)?;
    let pool = account(&x, "Account").ok_or(TxResult::TefBadLedger)?;
    step(holding::can_transfer(sb, &asset, &pool, &to))?;
    let mut auth = AuthType::WeakAuth;
    if me != to {
        step(holding::can_withdraw(sb, &me, &to, &sum, false, None))?;
        auth = AuthType::StrongAuth;
    }
    step(holding::require_auth(sb, &asset, &to, auth))?;
    if me == to && !holding::holding_exists(sb, &to, &asset) {
        step(holding::can_add_holding(sb, &asset))?;
    }
    step(holding::check_withdraw_freeze(sb, &pool, &me, &to, &asset))
}

/// `withdrawMargin`: what is paid out, less the account's part of what the exchange is short of.
fn from_margin(d: &mut Desk, tx: &TxFields, x: &Hash256, n: Number) -> Said<Number> {
    let me = tx.account;
    let a = margin_key(&me, x);
    d.need(&a, MARGIN)?;
    settle(d, &a, x)?;
    no(d.n(&a, "WaterfallCredit") > ZERO, TxResult::Own("tecPERP_WATERFALL_CREDIT"))?;
    let m = margin_of(d, &a, false)?;
    let most = least(m.cash, DOWN.sub(DOWN.add(m.cash, m.losses)?, m.initial)?);
    no(n > fitted(d.e(x), most, DOWN)?, SHORT_OF_MARGIN)?;
    // `withdrawalHaircut`.
    let debt = d.n(x, "BadDebt");
    let mut cut = ZERO;
    if n > ZERO && debt > ZERO {
        let all = d.n(x, "CashTotal");
        no(all <= ZERO, SHORT_OF_COVER)?;
        let rate = least(int(1), UP.div(debt, all)?);
        cut = least(least(fitted(d.e(x), UP.mul(n, rate)?, UP)?, debt), n);
    }
    d.take(&a, "Cash", n)?;
    d.take(x, "CashTotal", n)?;
    d.take(x, "BadDebt", cut)?;
    if flags(&tx.fields) & DELETE == 0 {
        let asset = asset_of(d.e(x))?;
        d.fit(&a, asset)?;
    } else {
        no(!d.n(&a, "Cash").is_zero() || !d.markets_of(&a).is_empty(), TxResult::HasObligations)?;
        let e = d.e(&a).clone();
        crate::ledger::directory::owner_dir_remove(d.sb, &me, &a, page(&e, "OwnerNode"), false);
        holding::decrease_owner_count_for_object(d.sb, &me, &e, 1);
        d.count(x, "MarginAccountCount", -1);
        d.gone(&a);
    }
    NEAR.sub(n, cut)
}

pub(super) fn withdraw(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let (x, exchange, a) = named(tx, sb)?;
    let asset = asset_of(&exchange)?;
    let prior = balance(sb, &tx.account).saturating_add(tx.account_fee());
    let n = fitted(&exchange, a.number(), DOWN)?;
    let mut out = n;
    let mut d = Desk::new(sb);
    d.need(&x, EXCHANGE)?;
    if flags(f) & COVER != 0 {
        d.take(&x, "CoverAvailable", n)?;
    } else if flags(f) & OWNER_FEES != 0 {
        d.take(&x, "OwnerFees", n)?;
    } else {
        out = from_margin(&mut d, tx, &x, n)?;
    }
    let total = NEAR.sub(d.n(&x, "AssetsTotal"), out)?;
    no(!exact(&asset, total), TxResult::PrecisionLoss)?;
    d.set(&x, "AssetsTotal", total);
    d.fit(&x, asset)?;
    d.done();
    if out.is_zero() {
        return Ok(());
    }
    let pool = account(&exchange, "Account").ok_or(TxResult::TefBadLedger)?;
    let to = account(f, "Destination").unwrap_or(tx.account);
    step(holding::do_withdraw(sb, tx, &tx.account, &to, &pool, prior, &paid(asset, out)?))
}

// ---- orders ---------------------------------------------------------------------------------------------------------

const TF_IMMEDIATE: u32 = 0x0002_0000;
const TF_ALL: u32 = 0x0004_0000;
const TF_REDUCE_ONLY: u32 = 0x0008_0000;
const TF_POST_ONLY: u32 = 0x0010_0000;

pub(super) fn order_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let f = &tx.fields;
    let m = hash(f, "MarketID").and_then(|k| read(sb, &k, MARKET)).ok_or(TxResult::NoEntry)?;
    let x = id(&m, "ExchangeID")?;
    let exchange = read(sb, &x, EXCHANGE).ok_or(TxResult::TefBadLedger)?;
    no(!sb.exists(&margin_key(&tx.account, &x)), TxResult::NoEntry)?;
    if let Some((who, fee)) = builder_of(f) {
        no(fee > u32_of(&exchange, "BuilderFeeMax").unwrap_or(0), TxResult::NoPermission)?;
        no(!sb.exists(&margin_key(&who, &x)), TxResult::NoEntry)?;
    }
    may_enter(sb, &exchange, &tx.account)?;
    no(expired(sb, u32_of(f, "Expiration")), TxResult::Expired)
}

pub(super) fn order(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let before = sb.snapshot();
    let mut d = Desk::new(sb);
    let done = ordered(tx, &mut d);
    if done == Err(TxResult::Killed) {
        // `processPersistentChanges`: only what was taken off the book without a trade stays so.
        let swept = std::mem::take(&mut d.swept);
        sb.restore_snapshot(before);
        let mut d = Desk::new(sb);
        for k in swept {
            if d.there(&k, ORDER) {
                remove(&mut d, &k)?;
            }
        }
        d.done();
        return done;
    }
    done?;
    d.done();
    Ok(())
}

fn ordered(tx: &TxFields, d: &mut Desk) -> Step {
    let f = &tx.fields;
    let me = tx.account;
    let (sell, reduce) = (flags(f) & SELL != 0, flags(f) & TF_REDUCE_ONLY != 0);
    let (price, size) = (number_field(f, "LimitPrice"), number_field(f, "Size"));
    let prior = balance(d.sb, &me).saturating_add(tx.account_fee());
    if let Some(n) = u32_of(f, "OfferSequence") {
        let k = order_key(&me, n);
        if d.there(&k, ORDER) {
            d.swept.push(k);
            remove(d, &k)?;
        }
    }
    let m = hash(f, "MarketID").ok_or(TxResult::TecInternal)?;
    d.need(&m, MARKET)?;
    let x = id(d.e(&m), "ExchangeID")?;
    d.need(&x, EXCHANGE)?;
    let a = margin_key(&me, &x);
    d.need(&a, MARGIN)?;
    let owns = |d: &Desk| root(d.sb, &me).and_then(|r| u32_of(&r, "OwnerCount")).unwrap_or(0);
    let owned = owns(d);
    refresh(d, &m, &x)?;
    match d.u(&m, "MarketStatus") {
        LIVE => {}
        SETTLED => return Err(MARKET_SETTLED),
        _ => return Err(STALE_PRICE),
    }
    settle(d, &a, &x)?;
    no(!multiple(price, d.n(&m, "PriceTick"))? || !multiple(size, d.n(&m, "LotSize"))?, TxResult::PrecisionLoss)?;
    let index = d.n(&m, "IndexPrice");
    let band = NEAR.div(NEAR.mul(index, int(i64::from(d.u(&m, "OrderPriceBand"))))?, int(UNITY))?;
    let far = if sell { price < NEAR.sub(index, band)? } else { price > NEAR.add(index, band)? };
    no(far, TxResult::Own("tecPERP_PRICE_BAND"))?;
    let exchange = d.e(&x).clone();
    enters(d.sb, &exchange, &me)?;
    let mut p = position_key(&a, &m);
    let there = d.there(&p, POSITION);
    if reduce {
        let held = if there { d.n(&p, "Size") } else { ZERO };
        no(held.is_zero() || (held > ZERO) != sell || size > held.abs(), TxResult::NoPermission)?;
    }
    if !there {
        p = new_position(d, &a, &m)?;
    }
    let open = if sell { "OpenSell" } else { "OpenBuy" };
    if !reduce {
        d.add(&p, open, size)?;
    }
    d.count(&p, "OrderCount", 1);
    if !reduce {
        let worst = worst(d.n(&p, "Size"), d.n(&p, "OpenBuy"), d.n(&p, "OpenSell"), NEAR)?;
        let top = tiers(d.e(&m)).last().map(|t| t.0);
        no(top.is_none_or(|top| NEAR.mul(worst, index).is_ok_and(|n| n > top)), POSITION_LIMIT)?;
    }
    let enough = |d: &mut Desk| -> Step {
        let state = margin_of(d, &a, false)?;
        let equity = state.equity()?;
        no(equity < ZERO || (!reduce && equity < state.initial), SHORT_OF_MARGIN)
    };
    enough(d)?;
    let open_before = d.n(&m, "OpenInterestLong");
    let mut taker = Taker {
        account: a, position: p, owner: me, limit: price, left: size, sell, reduce_only: reduce, post_only: flags(f) & TF_POST_ONLY != 0,
        builder: builder_of(f), free: false,
    };
    let r = meet(d, &m, &x, &mut taker)?;
    no(r.crossed || (flags(f) & TF_ALL != 0 && taker.left > ZERO), TxResult::Killed)?;
    no(r.capped && r.filled.is_none(), TxResult::Own("tecPERP_OI_CAP"))?;
    if !reduce {
        d.take(&p, open, taker.left)?;
    }
    d.count(&p, "OrderCount", -1);
    if taker.left > ZERO && flags(f) & TF_IMMEDIATE == 0 && !r.capped && !r.exhausted {
        rest(d, tx, &a, &m, taker.left)?;
    }
    enough(d)?;
    if d.n(&m, "OpenInterestLong") > open_before {
        no(d.n(&x, "CoverAvailable") < least_cover(d.e(&x))?, SHORT_OF_COVER)?;
    }
    drop_if_empty(d, &p)?;
    no(owns(d) > owned && prior < reserve(d.sb, &me, 0), TxResult::InsufficientReserve)?;
    let asset = asset_of(d.e(&x))?;
    d.fit(&a, asset)?;
    d.fit(&x, asset)
}

fn cancelled(tx: &TxFields) -> Said<Hash256> {
    let owner = account(&tx.fields, "Owner").unwrap_or(tx.account);
    u32_of(&tx.fields, "OfferSequence").map(|n| order_key(&owner, n)).ok_or(TxResult::Malformed)
}

pub(super) fn cancel_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let o = read(sb, &cancelled(tx)?, ORDER).ok_or(TxResult::NoEntry)?;
    if account(&tx.fields, "Owner").is_none_or(|o| o == tx.account) || expired(sb, u32_of(&o, "Expiration")) {
        return Ok(());
    }
    let m = hash(&o, "MarketID").and_then(|k| read(sb, &k, MARKET));
    no(m.is_none_or(|m| u32_of(&m, "MarketStatus") != Some(SETTLED)), TxResult::NoPermission)
}

pub(super) fn cancel(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let mut d = Desk::new(sb);
    remove(&mut d, &cancelled(tx)?)?;
    d.done();
    Ok(())
}

// ---- who can no longer pay ------------------------------------------------------------------------------------------

const TAKEOVER: u32 = 0x0002_0000;

pub(super) fn liquidate_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let f = &tx.fields;
    let (m, market) = hash(f, "MarketID").and_then(|k| Some((k, read(sb, &k, MARKET)?))).ok_or(TxResult::NoEntry)?;
    let (a, target) = hash(f, "MarginAccountID").and_then(|k| Some((k, read(sb, &k, MARGIN)?))).ok_or(TxResult::NoEntry)?;
    let x = id(&market, "ExchangeID")?;
    no(hash(&target, "ExchangeID") != Some(x), TxResult::NoEntry)?;
    let exchange = read(sb, &x, EXCHANGE).ok_or(TxResult::TefBadLedger)?;
    let mine = margin_key(&tx.account, &x);
    no(!sb.exists(&mine), TxResult::NoEntry)?;
    let p = read(sb, &position_key(&a, &m), POSITION);
    no(p.is_none_or(|p| number_field(&p, "Size").is_zero()), TxResult::NoEntry)?;
    if flags(f) & TAKEOVER != 0 {
        no(mine == a, TxResult::NoPermission)?;
        may_enter(sb, &exchange, &tx.account)?;
    }
    Ok(())
}

/// `liquidationSize`: a fifth of a large position at a time, all of it when little is left.
fn part(d: &Desk, m: &Hash256, x: &Hash256, held: Number, state: &Margin) -> Said<Number> {
    let all = held.abs();
    let worth = NEAR.mul(all, d.n(m, "IndexPrice"))?;
    let low = NEAR.mul(int(3), state.equity()?)? < NEAR.mul(int(2), state.maintenance)?;
    if low || worth <= d.n(x, "LiquidationChunkMin") {
        return Ok(all);
    }
    let lot = d.n(m, "LotSize");
    let lots = UP.div(UP.mul(all, UP.rate(20_000)?)?, lot)?;
    let cut = lots.truncate();
    let whole = if cut < lots { UP.add(cut, int(1))? } else { cut };
    Ok(least(all, UP.mul(whole, lot)?))
}

pub(super) fn liquidate(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let me = tx.account;
    let takeover = flags(f) & TAKEOVER != 0;
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    let mut desk = Desk::new(sb);
    let d = &mut desk;
    let (m, a) = hash(f, "MarketID").zip(hash(f, "MarginAccountID")).ok_or(TxResult::TecInternal)?;
    d.need(&m, MARKET)?;
    d.need(&a, MARGIN)?;
    let x = id(d.e(&m), "ExchangeID")?;
    d.need(&x, EXCHANGE)?;
    let mine = margin_key(&me, &x);
    let p = position_key(&a, &m);
    d.need(&mine, MARGIN)?;
    d.need(&p, POSITION)?;
    let owns = |d: &Desk| root(d.sb, &me).and_then(|r| u32_of(&r, "OwnerCount")).unwrap_or(0);
    let owned = owns(d);
    refresh(d, &m, &x)?;
    no(d.u(&m, "MarketStatus") != LIVE, STALE_PRICE)?;
    settle(d, &a, &x)?;
    if mine != a {
        settle(d, &mine, &x)?;
    }
    let before = margin_of(d, &a, true)?;
    let equity = before.equity()?;
    no(equity >= before.maintenance, TxResult::Own("tecPERP_HEALTHY"))?;
    let (held, index) = (d.n(&p, "Size"), d.n(&m, "IndexPrice"));
    let mut size = part(d, &m, &x, held, &before)?;
    if let Some(asked) = f.get("Size").and_then(number_from_json) {
        no(!multiple(asked, d.n(&m, "LotSize"))?, TxResult::PrecisionLoss)?;
        size = least(size, asked);
    }
    let long = held > ZERO;
    let done = if !takeover {
        let band = NEAR.rate(d.u(&m, "OrderPriceBand"))?;
        let limit = NEAR.mul(index, if long { NEAR.sub(int(1), band)? } else { NEAR.add(int(1), band)? })?;
        let owner = account(d.e(&a), "Account").ok_or(TxResult::TefBadLedger)?;
        let mut taker = Taker {
            account: a, position: p, owner, limit, left: size, sell: long, reduce_only: true, post_only: false, builder: None, free: true,
        };
        meet(d, &m, &x, &mut taker)?.filled.ok_or(TxResult::Own("tecPERP_NO_LIQUIDITY"))?
    } else {
        let exchange = d.e(&x).clone();
        enters(d.sb, &exchange, &me)?;
        if equity < ZERO {
            let mut lost = Vec::new();
            for market in d.markets_of(&a) {
                let p = position_key(&a, &market);
                d.need(&market, MARKET)?;
                d.need(&p, POSITION)?;
                let size = d.n(&p, "Size");
                if !size.is_zero() {
                    let weight = NEAR.mul(size.abs(), d.n(&market, "IndexPrice"))?;
                    lost.push(Lost { market, weight, long: size > ZERO });
                }
            }
            let short = fitted(d.e(&x), equity.negated(), UP)?;
            waterfall(d, &a, &x, short, &lost)?;
        }
        let closing = if long { size.negated() } else { size };
        fill(d, &a, &p, &m, &x, closing, index)?;
        let mut taken = position_key(&mine, &m);
        if !d.there(&taken, POSITION) {
            taken = new_position(d, &mine, &m)?;
        }
        fill(d, &mine, &taken, &m, &x, closing.negated(), index)?;
        let worst = worst(d.n(&taken, "Size"), d.n(&taken, "OpenBuy"), d.n(&taken, "OpenSell"), NEAR)?;
        let top = tiers(d.e(&m)).last().map(|t| t.0);
        no(top.is_none_or(|top| NEAR.mul(worst, index).is_ok_and(|n| n > top)), POSITION_LIMIT)?;
        drop_if_empty(d, &taken)?;
        size
    };
    let after = margin_of(d, &a, true)?;
    let worth = UP.mul(UP.mul(done, index)?, UP.rate(d.u(&x, "LiquidationPenalty"))?)?;
    let mut penalty = fitted(d.e(&x), worth, UP)?;
    penalty = least(penalty, fitted(d.e(&x), most(after.equity()?, ZERO), DOWN)?);
    let same = account(d.e(&mine), "Account") == account(d.e(&a), "Account");
    let mut reward = ZERO;
    if penalty > ZERO {
        if !same {
            reward = fitted(d.e(&x), DOWN.mul(penalty, DOWN.rate(50_000)?)?, DOWN)?;
        }
        d.take(&a, "Cash", penalty)?;
        d.take(&x, "CashTotal", penalty)?;
        let was = d.n(&x, "InsuranceFund");
        let rest = past_debt(d, &x, NEAR.sub(penalty, reward)?)?;
        d.set(&x, "InsuranceFund", NEAR.add(was, rest)?);
    } else if !same {
        reward = least(d.n(&x, "LiquidationRewardMin"), d.n(&x, "InsuranceFund"));
        d.take(&x, "InsuranceFund", reward)?;
    }
    if reward > ZERO {
        d.add(&mine, "Cash", reward)?;
        d.add(&x, "CashTotal", reward)?;
    }
    if d.there(&p, POSITION) {
        drop_if_empty(d, &p)?;
    }
    let is_flat = flat(d, &a)?;
    if is_flat && d.n(&a, "Cash") < ZERO {
        let short = d.n(&a, "Cash").negated();
        waterfall(d, &a, &x, short, &[Lost { market: m, weight: int(1), long }])?;
    }
    if is_flat {
        repay(d, &a, &x)?;
    }
    if takeover {
        let state = margin_of(d, &mine, false)?;
        no(state.equity()? < state.initial, SHORT_OF_MARGIN)?;
        no(owns(d) > owned && prior < reserve(d.sb, &me, 0), TxResult::InsufficientReserve)?;
    }
    let asset = asset_of(d.e(&x))?;
    for k in [&a, &mine, &x] {
        d.fit(k, asset)?;
    }
    desk.done();
    Ok(())
}
