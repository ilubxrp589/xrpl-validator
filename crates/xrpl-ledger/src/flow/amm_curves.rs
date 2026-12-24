//! What AlphaNet's pools with another curve offer a payment or a crossing (`AMMLiquidity.cpp`, `AMMOffer.cpp`, amendment `AMMCurves`).
//! The mathematics is `tx::alphanet::curves`; pools of `x · y = k` are `flow::amm`.

use serde_json::{json, Value};
use xrpl_core::types::Hash256;

use super::amm::{quality_of_me, within_relative_distance_q, AmmContext};
use super::amounts::{EitherAmount, IouAmount};
use super::quality_function::Quality;
use super::steps::Asset;
use crate::ledger::sandbox::Sandbox;
use crate::ledger::transactor::TxResult;
use crate::tx::alphanet::curves::{self, Pool, Room, BINS, RANGES, STABLE};
use crate::tx::alphanet::pools;
use crate::tx::amm_swap::{self, Amm};
use crate::tx::mpt::HeldAsset;
use crate::tx::number::{Number, Rounding};
use crate::tx::offer::{json_at, Me};
use crate::tx::st_number::Amount;

type Pair = (EitherAmount, EitherAmount);

const FIB: [i64; 30] = [
    1, 2, 3, 5, 8, 13, 21, 34, 55, 89, 144, 233, 377, 610, 987, 1597, 2584, 4181, 6765, 10946, 17711, 28657, 46368, 75025, 121393, 196418, 317811, 514229,
    832040, 1346269,
];

pub(super) fn held(asset: &Asset) -> HeldAsset {
    match asset.issuer {
        Some(issuer) if !asset.is_xrp() => HeldAsset::Iou { currency: asset.currency, issuer },
        _ => HeldAsset::Xrp,
    }
}

fn amount(asset: &Asset, a: EitherAmount) -> Amount {
    let (mantissa, exponent) = a.mantissa_exp();
    let whole = Amount { asset: held(asset), negative: a.negative(), mantissa: mantissa as u64, exponent };
    if a.is_zero() { Amount::zero(whole.asset) } else { whole }
}

fn either(a: &Amount) -> EitherAmount {
    match a.asset {
        HeldAsset::Xrp => EitherAmount::Xrp(i128::from(a.mantissa) * if a.negative { -1 } else { 1 }),
        _ => EitherAmount::Iou(IouAmount { negative: a.negative, mantissa: a.mantissa, exponent: a.exponent }),
    }
}

fn of(asset: &Asset, n: Number, mode: Rounding) -> Option<EitherAmount> {
    Amount::from_number(held(asset), n, mode).ok().map(|a| either(&a))
}

/// `toMaxAmount`: what an offer that cannot be filled asks for.
fn most(asset: &Asset) -> EitherAmount {
    if asset.is_xrp() { EitherAmount::Xrp(100_000_000_000_000_000) } else { EitherAmount::Iou(IouAmount { negative: false, mantissa: 9_999_999_999_999_999, exponent: 80 }) }
}

fn n(a: EitherAmount) -> Number {
    match a {
        EitherAmount::Xrp(d) => Number::from_parts(d < 0, d.unsigned_abs(), 0, Rounding::ToNearest).unwrap_or(Number::ZERO),
        EitherAmount::Iou(a) => a.number(),
    }
}

fn quality(into: EitherAmount, out: EitherAmount) -> Quality {
    let (i, o) = (into.mantissa_exp(), out.mantissa_exp());
    quality_of_me(i, o, into.is_xrp(), out.is_xrp()).unwrap_or(Quality(0))
}

fn better(a: Quality, b: Quality) -> bool {
    a.0 < b.0
}

/// A pool with a curve, between two assets.
#[derive(Clone, Copy, Debug)]
pub struct Curved {
    pub kind: u32,
    pub key: Hash256,
}

/// How the pool stood when it made its offer: what a swap is worked out from.
#[derive(Clone, Debug)]
pub struct Stand {
    pub curve: Curved,
    pub entry: Value,
}

/// Every pool with a curve that could sell `output` for `input` (BookStep's constructor).
pub(super) fn all(sb: &Sandbox, input: &Asset, output: &Asset) -> Vec<(Curved, Value)> {
    if !pools::may_be_curved(sb) {
        return Vec::new();
    }
    let (a, b) = (held(input), held(output));
    let mut found = Vec::new();
    for kind in [RANGES, STABLE, BINS] {
        let key = pools::pool_key(&a, &b, kind);
        let Some(entry) = json_at(sb, &key).filter(|e| e["LedgerEntryType"] == "AMM") else { continue };
        let p = Pool { key, entry: &entry, first_in: pools::before(&a, &b), fee: 0 };
        let empty = match kind {
            RANGES => curves::range_room(sb, &p).map_or(true, |r| r.out <= Number::ZERO),
            STABLE => Amount::from_json(&entry["LPTokenBalance"]).is_none_or(|a| a.is_zero()),
            _ => false,
        };
        if !empty {
            found.push((Curved { kind, key }, entry));
        }
    }
    found
}

/// One such pool, asked for an offer.
pub(super) struct Asked<'a> {
    pub sb: &'a Sandbox<'a>,
    pub ctx: &'a AmmContext,
    pub amm: &'a Amm,
    pub curve: Curved,
    pub input: Asset,
    pub output: Asset,
    pub initial: (Me, Me),
}

/// What it offers: the amounts, the balances they are worked out from, the price it is filed at.
pub(super) struct Offered {
    pub amounts: Pair,
    pub balances: Pair,
    pub quality: Quality,
    pub stand: Stand,
}

impl Asked<'_> {
    fn sides(&self, m: (Me, Me)) -> Pair {
        let one = |asset: &Asset, m: Me| {
            if asset.is_xrp() { EitherAmount::Xrp(crate::tx::offer::me_rescale(m, 0, false) as i128) } else { EitherAmount::Iou(IouAmount::from_me(false, m)) }
        };
        (one(&self.input, m.0), one(&self.output, m.1))
    }

    fn pool<'b>(&self, entry: &'b Value) -> Pool<'b> {
        Pool { key: self.curve.key, entry, first_in: pools::before(&held(&self.input), &held(&self.output)), fee: u32::from(self.amm.tfee) }
    }

    /// `curveSwapOut` with a view: what so much costs.
    fn cost(&self, entry: &Value, balances: Pair, out: EitherAmount) -> EitherAmount {
        let held = (amount(&self.input, balances.0), amount(&self.output, balances.1));
        let r = curves::swap_out(Some(self.sb), &self.pool(entry), (&held.0, &held.1), n(out), &mut false);
        r.map_or(most(&self.input), |a| either(&a))
    }

    /// `spotQuality`.
    fn spot(&self, entry: &Value, balances: Pair, reserves: Option<Pair>) -> Quality {
        if let Some((i, o)) = reserves {
            return quality(i, o);
        }
        if self.curve.kind == STABLE {
            let held = (amount(&self.input, balances.0), amount(&self.output, balances.1));
            let free = Pool { fee: 0, ..self.pool(entry) };
            let price = curves::spot(&free, (&held.0, &held.1)).ok().filter(|p| *p > Number::ZERO);
            let plain = Asset { currency: [1; 20], issuer: Some([1; 20]) };
            let one = curves::cost_of_fee(u32::from(self.amm.tfee)).ok();
            if let Some((i, o)) = one.zip(price).and_then(|(i, o)| of(&plain, i, Rounding::ToNearest).zip(of(&plain, o, Rounding::ToNearest))) {
                return quality(i, o);
            }
        }
        quality(balances.0, balances.1)
    }

    /// `clRangeReserves`: a range's liquidity as if it were a pool of its own.
    fn reserves(&self, room: &Room) -> Option<Pair> {
        if room.active == 0 {
            return None;
        }
        let l = Number::from_parts(false, u128::from(room.active), 0, Rounding::ToNearest).ok()?;
        let first = l.div(room.price, Rounding::ToNearest).ok()?;
        let second = l.mul(room.price, Rounding::ToNearest).ok()?;
        let (i, o) = if pools::before(&held(&self.input), &held(&self.output)) { (first, second) } else { (second, first) };
        of(&self.input, i, Rounding::Downward).zip(of(&self.output, o, Rounding::Downward))
    }

    /// `maxOut`: all but a hundredth of what the pool has.
    fn nearly_all(&self, out: EitherAmount) -> Option<EitherAmount> {
        let part = Number::new(99, -2, Rounding::ToNearest).ok()?;
        of(&self.output, n(out).mul(part, Rounding::ToNearest).ok()?, Rounding::Downward)
    }

    /// `maxOffer`.
    fn largest(&self, entry: &Value, balances: Pair, room: Option<&Room>, reserves: Option<Pair>) -> Option<Offered> {
        let mut out = self.nearly_all(balances.1)?;
        let mut asks = None;
        match self.curve.kind {
            RANGES => {
                let room = room.filter(|r| r.out > Number::ZERO)?;
                let cap = of(&self.output, room.out, Rounding::Downward)?;
                if cap.lt(&out) {
                    out = cap;
                    let gross = room.takes.div(curves::after_fee(u32::from(self.amm.tfee)).ok()?, Rounding::Upward).ok()?;
                    asks = Some(of(&self.input, gross, Rounding::Upward)?);
                }
            }
            BINS => {
                if let Some(cap) = curves::bin_room(self.sb, &self.pool(entry)).filter(|c| *c > Number::ZERO) {
                    let cap = of(&self.output, cap, Rounding::Downward)?;
                    if cap.lt(&out) {
                        out = cap;
                    }
                }
            }
            _ => {}
        }
        if out.signum() <= 0 || out.ge(&balances.1) {
            return None;
        }
        let asks = asks.unwrap_or_else(|| self.cost(entry, balances, out));
        if asks.ge(&most(&self.input)) {
            return None;
        }
        let q = if self.curve.kind == BINS { quality(asks, out) } else { self.spot(entry, balances, reserves) };
        Some(self.offer((asks, out), balances, q, entry))
    }

    fn offer(&self, amounts: Pair, balances: Pair, quality: Quality, entry: &Value) -> Offered {
        Offered { amounts, balances, quality, stand: Stand { curve: self.curve, entry: entry.clone() } }
    }

    /// `generateFibSeqOffer`: beside other paths, a little at a time.
    fn slice(&self, entry: &Value, balances: Pair) -> Option<Pair> {
        let start = self.sides(self.initial);
        let part = Number::new(25, -5, Rounding::ToNearest).ok()?;
        let into = of(&self.input, part.mul(n(start.0), Rounding::ToNearest).ok()?, Rounding::Upward)?;
        let held = (amount(&self.input, start.0), amount(&self.output, start.1));
        let out = curves::swap_in(Some(self.sb), &self.pool(entry), (&held.0, &held.1), n(into), &mut false);
        let out = out.map_or(EitherAmount::zero(self.output.is_xrp()), |a| either(&a));
        let turn = usize::from(self.ctx.cur_iters());
        if turn == 0 {
            return Some((into, out));
        }
        let times = Number::new(*FIB.get(turn - 1)?, 0, Rounding::ToNearest).ok()?;
        let out = of(&self.output, n(out).mul(times, Rounding::ToNearest).ok()?, Rounding::Downward)?;
        if out.ge(&balances.1) {
            return None;
        }
        Some((self.cost(entry, balances, out), out))
    }

    /// `sizeToQuality`: as much as leaves the price no worse than the book's.
    fn sized(&self, entry: &Value, balances: Pair, book: Quality) -> Option<Pair> {
        let quote = |out: EitherAmount| -> Option<Pair> {
            if out.signum() <= 0 || out.ge(&balances.1) {
                return None;
            }
            let into = self.cost(entry, balances, out);
            if into.ge(&most(&self.input)) { None } else { Some((into, out)) }
        };
        let holds = |p: &Option<Pair>| {
            p.is_some_and(|(i, o)| better(self.spot(entry, (balances.0.add(i), balances.1.sub(o)), None), book))
        };
        let all = self.nearly_all(balances.1)?;
        let top = quote(all);
        if holds(&top) {
            return top;
        }
        let two = Number::new(2, 0, Rounding::ToNearest).ok()?;
        let (mut low, mut high) = (Number::ZERO, n(all));
        for _ in 0..32 {
            let mid = low.add(high, Rounding::ToNearest).ok()?.div(two, Rounding::ToNearest).ok()?;
            if holds(&of(&self.output, mid, Rounding::Downward).and_then(quote)) {
                low = mid;
            } else {
                high = mid;
            }
        }
        quote(of(&self.output, low, Rounding::Downward)?).filter(|(i, o)| !better(book, quality(*i, *o)))
    }

    /// `getOffer`.
    pub(super) fn answer(&self, book: Option<Quality>) -> Option<Offered> {
        if self.ctx.max_iters_reached() {
            return None;
        }
        let legs = (super::amm::leg(&self.output), super::amm::leg(&self.input));
        let balances = self.sides(amm_swap::pool_balances(self.sb, self.amm, &legs.0, &legs.1));
        let one_sided = matches!(self.curve.kind, RANGES | BINS);
        let shut = if one_sided { super::view::is_frozen(self.sb, &self.amm.account, &self.input) } else { balances.0.is_zero() };
        if balances.1.is_zero() || shut {
            return None;
        }
        let mut entry = json_at(self.sb, &self.curve.key)?;
        let mut room = None;
        if self.curve.kind == RANGES {
            let r = curves::range_room(self.sb, &self.pool(&entry)).ok()?;
            entry["CurrentTick"] = json!(r.tick);
            entry["ActiveLiquidity"] = json!(format!("{:x}", r.active));
            entry["SqrtPrice"] = json!(crate::tx::st_number::number_to_string(&r.price));
            room = Some(r);
        }
        let reserves = room.as_ref().and_then(|r| self.reserves(r));
        let worse = |q: Quality, book: Quality| !better(q, book) || within_relative_distance_q(q, book);
        if let Some(book) = book.filter(|_| self.curve.kind != BINS) {
            if worse(self.spot(&entry, balances, reserves), book) {
                return None;
            }
        }
        let offer = self.made(&entry, balances, room.as_ref(), reserves, book);
        offer.filter(|o| o.amounts.0.signum() > 0 && o.amounts.1.signum() > 0)
    }

    fn made(&self, entry: &Value, balances: Pair, room: Option<&Room>, reserves: Option<Pair>, book: Option<Quality>) -> Option<Offered> {
        if self.curve.kind == BINS {
            let o = self.largest(entry, balances, room, reserves)?;
            let worse = |b: Quality| !better(o.quality, b) || within_relative_distance_q(o.quality, b);
            return if book.is_some_and(worse) { None } else { Some(o) };
        }
        if self.ctx.multi_path() {
            let s = self.slice(entry, balances)?;
            let q = quality(s.0, s.1);
            return if book.is_some_and(|b| better(b, q)) { None } else { Some(self.offer(s, balances, q, entry)) };
        }
        let Some(book) = book else { return self.largest(entry, balances, room, reserves) };
        if self.curve.kind == STABLE {
            let s = self.sized(entry, balances, book)?;
            return Some(self.offer(s, balances, self.spot(entry, balances, None), entry));
        }
        let room = room.filter(|r| r.out > Number::ZERO)?;
        if let Some(r) = reserves {
            let (i, o) = (r.0.mantissa_exp(), r.1.mantissa_exp());
            let xrp = (self.input.is_xrp(), self.output.is_xrp());
            if let Some(s) = amm_swap::change_spot_price(i, o, xrp.0, xrp.1, book.0, self.amm.tfee) {
                let s = self.sides(s);
                if n(s.1) <= room.out {
                    return Some(self.offer(s, r, quality(s.0, s.1), entry));
                }
            }
        }
        self.largest(entry, balances, Some(room), reserves).filter(|o| better(quality(o.amounts.0, o.amounts.1), book))
    }
}

impl Stand {
    fn pool(&self, input: &Asset, output: &Asset, fee: u16) -> Pool<'_> {
        Pool { key: self.curve.key, entry: &self.entry, first_in: pools::before(&held(input), &held(output)), fee: u32::from(fee) }
    }

    /// `limitOut`, `limitIn` of a single path: the curve again, as if its price range went on.
    pub(super) fn limited(&self, sides: (&Asset, &Asset), balances: Pair, fee: u16, limit: EitherAmount, of_out: bool) -> EitherAmount {
        let held = (amount(sides.0, balances.0), amount(sides.1, balances.1));
        let p = self.pool(sides.0, sides.1, fee);
        if of_out {
            curves::swap_out(None, &p, (&held.0, &held.1), n(limit), &mut false).map_or(most(sides.0), |a| either(&a))
        } else {
            curves::swap_in(None, &p, (&held.0, &held.1), n(limit), &mut false).map_or(EitherAmount::zero(sides.1.is_xrp()), |a| either(&a))
        }
    }

    /// `checkInvariant` of the curve.
    pub(super) fn holds(&self, amounts: Pair, balances: Pair, consumed: Pair) -> bool {
        if self.curve.kind == BINS {
            let (used, offered) = (quality(consumed.0, consumed.1), quality(amounts.0, amounts.1));
            return !better(used, offered) || within_relative_distance_q(used, offered);
        }
        let then = (balances.0.add(consumed.0), balances.1.sub(consumed.1));
        if self.curve.kind == RANGES {
            let same = (consumed.0.is_zero(), consumed.1.is_zero());
            return same.0 == same.1 && !consumed.0.negative() && !consumed.1.negative();
        }
        let sum = |p: Pair| curves::stable_worth(&self.entry, n(p.0), n(p.1));
        match (sum(balances), sum(then)) {
            (Ok(was), Ok(now)) => {
                let near = || {
                    let off = was.sub(now, Rounding::ToNearest).ok()?.div(was, Rounding::ToNearest).ok()?;
                    Some(off < Number::new(1, -7, Rounding::ToNearest).ok()?)
                };
                now >= was || near().unwrap_or(false)
            }
            _ => false,
        }
    }

    /// `applySwap`: the pool's entry, its ticks or its bins after a fill.
    pub(super) fn consumed(&self, sb: &mut Sandbox, sides: (&Asset, &Asset), fee: u16, consumed: Pair) -> Result<(), TxResult> {
        let first_in = pools::before(&held(sides.0), &held(sides.1));
        curves::swapped(sb, &self.curve.key, u32::from(fee), &amount(sides.0, consumed.0), &amount(sides.1, consumed.1), first_in)
    }
}
