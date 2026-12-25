//! The mathematics of a pool that is not `x · y = k` (amendment `AMMCurves`): `AMMCurve.cpp`, `AMMTickMath.cpp`. Curve 1 keeps each
//! provider's money between two prices (ticks), curve 2 is for two assets worth the same (`Amplification`), curve 3 sells at fixed
//! prices, bin by bin. Curve 0, `x · y = k`, is here only for pools with a token in them (`MPTokensV2`); the others are `tx::amm_swap`.

use super::*;
use crate::tx::number::Rounding;
use crate::tx::protocol::Soe;
use crate::tx::st_number::{number_field, set_number_field};

pub(crate) const PRODUCT: u32 = 0;
pub(crate) const RANGES: u32 = 1;
pub(crate) const STABLE: u32 = 2;
pub(crate) const BINS: u32 = 3;

pub(super) const LAST_TICK: i32 = 887_272;
pub(super) const LAST_BIN: i32 = 221_818;
/// How many ticks one swap may pass, and how many bins it may look at.
const MOST_STEPS: u32 = 1_000;

pub(super) fn ten(mantissa: i64, exponent: i32) -> Number {
    Number::new(mantissa, exponent, Rounding::ToNearest).unwrap_or(ZERO)
}

pub(super) fn whole(n: u64) -> Number {
    Number::from_parts(false, u128::from(n), 0, Rounding::ToNearest).unwrap_or(ZERO)
}

pub(super) fn square_root(n: Number) -> Said<Number> {
    n.root2(Rounding::ToNearest).map_err(|_| TxResult::TefException)
}

/// `toSTAmount(asset, n, mode)`.
pub(super) fn sum(asset: HeldAsset, n: Number, how: Math) -> Said<Amount> {
    Amount::from_number(asset, n, how.0).map_err(|_| TxResult::TefException)
}

/// `getRoundedAsset(rules, balance, part, deposit)`.
pub(super) fn part_of(a: &Amount, part: Number, how: Math) -> Said<Amount> {
    sum(a.asset, how.mul(a.number(), part)?, how)
}

/// `floorToInt64`, above zero.
pub(super) fn floor(n: Number) -> Option<u64> {
    n.to_drops(Rounding::Downward).ok().and_then(|n| u64::try_from(n).ok())
}

/// `feeMult`: what is left of one after the fee, in hundred-thousandths.
pub(crate) fn after_fee(fee: u32) -> Said<Number> {
    NEAR.sub(int(1), NEAR.div(int(i64::from(fee)), int(UNITY))?)
}

/// `1 / feeMult`.
pub(crate) fn cost_of_fee(fee: u32) -> Said<Number> {
    NEAR.div(int(1), after_fee(fee)?)
}

/// An unsigned number of 64 bits as an entry keeps it (hexadecimal).
pub(super) fn long(v: &Value, f: &str) -> u64 {
    v[f].as_str().and_then(|s| u64::from_str_radix(s, 16).ok()).unwrap_or(0)
}

pub(super) fn put_long(v: &mut Value, f: &str, n: u64) {
    v[f] = json!(format!("{n:x}"));
}

pub(super) fn signed(v: &Value, f: &str) -> Option<i32> {
    v[f].as_i64().and_then(|n| i32::try_from(n).ok())
}

pub(super) fn put_number(v: &mut Value, f: &str, n: Number) {
    set_number_field(v, f, n, Soe::Required);
}

// ---- keys: the pool's, its last eight bytes the place, from 1 ---------------------------------------------------------

fn placed(space: u8, pool: &Hash256, place: u64) -> Hash256 {
    let mut key = index(space, &[&pool.0]);
    key.0[24..].copy_from_slice(&place.to_be_bytes());
    key
}

pub(super) fn tick_key(pool: &Hash256, tick: i32) -> Hash256 {
    placed(b'w', pool, (i64::from(tick) + i64::from(LAST_TICK)) as u64 + 1)
}

pub(super) fn word_key(pool: &Hash256, word: u16) -> Hash256 {
    placed(b'z', pool, u64::from(word) + 1)
}

pub(super) fn bin_key(pool: &Hash256, bin: i32) -> Hash256 {
    placed(b'0', pool, (i64::from(bin) + i64::from(LAST_BIN)) as u64 + 1)
}

/// The bin whose shares are the pool's token of this sequence.
pub(crate) fn bin_of_token(pool: &Hash256, sequence: i64) -> Option<Hash256> {
    let bin = sequence - i64::from(LAST_BIN) - 1;
    i32::try_from(bin).ok().filter(|b| b.abs() <= LAST_BIN).map(|b| bin_key(pool, b))
}

fn bin_of(key: &Hash256) -> i32 {
    let mut place = [0; 8];
    place.copy_from_slice(&key.0[24..]);
    (u64::from_be_bytes(place) as i64 - 1 - i64::from(LAST_BIN)) as i32
}

/// The pool's bins there are, by price.
pub(super) fn bins(sb: &Sandbox, pool: &Hash256) -> Vec<i32> {
    sb.keys_with_prefix(&placed(b'0', pool, 0).0[..24]).iter().map(bin_of).collect()
}

// ---- ticks ----------------------------------------------------------------------------------------------------------

/// `tickToSqrtPrice`: 1.0001 to the half of the tick.
pub(super) fn price_root(tick: i32) -> Said<Number> {
    let base = ten(10_001, -4);
    let steps = tick.unsigned_abs();
    let odd = |_| TxResult::TefException;
    let mut n = if steps / 2 > 0 { base.power(steps / 2, Rounding::ToNearest).map_err(odd)? } else { int(1) };
    if steps % 2 != 0 {
        n = NEAR.mul(n, square_root(base)?)?;
    }
    if tick < 0 { NEAR.div(int(1), n) } else { Ok(n) }
}

/// `sqrtPriceToTick`: the last tick at or under a price.
fn tick_of(price: Number) -> Said<i32> {
    let (mut low, mut high) = (-LAST_TICK, LAST_TICK);
    while low < high {
        let mid = low + (high - low + 1) / 2;
        if price_root(mid)? <= price {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    Ok(low)
}

fn place(tick: i32) -> (u16, u8) {
    let n = (tick + LAST_TICK) as u32;
    ((n >> 8) as u16, (n & 0xFF) as u8)
}

fn tick_at(word: u16, bit: u8) -> i32 {
    ((u32::from(word) << 8) | u32::from(bit)) as i32 - LAST_TICK
}

fn bits(word: &Value) -> [u8; 32] {
    hash(word, "BitmapBits").map_or([0; 32], |h| h.0)
}

fn is_set(bits: &[u8; 32], at: u8) -> bool {
    bits[usize::from(at / 8)] >> (at % 8) & 1 != 0
}

/// The ticks from `low` to `high` that somebody's range ends at.
pub(super) fn marked(read: &dyn Fn(&Hash256) -> Option<Value>, pool: &Hash256, low: i32, high: i32) -> Vec<i32> {
    let words = place(low).0..=place(high).0;
    let ticks = words.filter_map(|w| read(&word_key(pool, w)).map(|e| (w, bits(&e))));
    ticks.flat_map(|(w, all)| (0..=255).filter(move |b| is_set(&all, *b)).map(move |b| tick_at(w, b))).filter(|t| (low..=high).contains(t)).collect()
}

/// `setTickBitmap`, `clearTickBitmap`: which ticks somebody's range ends at.
pub(super) fn mark(sb: &mut Sandbox, pool: &Hash256, tick: i32, there: bool) {
    let (word, at) = place(tick);
    let key = word_key(pool, word);
    let was = read(sb, &key, "AMMTickBitmap");
    let mut all = was.as_ref().map_or([0; 32], bits);
    if is_set(&all, at) == there {
        return;
    }
    all[usize::from(at / 8)] ^= 1 << (at % 8);
    if all == [0; 32] {
        sb.delete(key);
        return;
    }
    let mut e = was.unwrap_or_else(|| {
        json!({"LedgerEntryType": "AMMTickBitmap", "Flags": 0, "AMMID": hex::encode_upper(pool.0), "BitmapWordIndex": word, "OwnerNode": "0"})
    });
    e["BitmapBits"] = json!(hex::encode_upper(all));
    put_json(sb, key, &e);
}

/// `findNextTick`: the next tick a range ends at on the way, or the end of the word it looked in.
fn next_tick(sb: &Sandbox, pool: &Hash256, tick: i32, down: bool) -> (i32, Option<Value>) {
    let start = (if down { tick } else { tick + 1 }).clamp(-LAST_TICK, LAST_TICK);
    let (word, bit) = place(start);
    if let Some(e) = read(sb, &word_key(pool, word), "AMMTickBitmap") {
        let all = bits(&e);
        let found = if down { (0..=bit).rev().find(|b| is_set(&all, *b)) } else { (bit..=255).find(|b| is_set(&all, *b)) };
        if let Some(b) = found {
            let tick = tick_at(word, b);
            return (tick, read(sb, &tick_key(pool, tick), "AMMTick"));
        }
    }
    (tick_at(word, if down { 0 } else { 255 }).clamp(-LAST_TICK, LAST_TICK), None)
}

/// `applyLiquidityNet`; None: more than there can be, or less than nothing.
fn crossed(active: u64, tick: Option<&Value>, down: bool) -> Option<u64> {
    let net = tick.map_or(0, |t| long(t, "LiquidityNet")) as i64;
    let by = if down { net.wrapping_neg() } else { net };
    i64::try_from(active).ok()?.checked_add(by).and_then(|n| u64::try_from(n).ok())
}

fn past(tick: i32, down: bool) -> i32 {
    if down { (tick - 1).max(-LAST_TICK) } else { tick }
}

/// `priceLimit`.
fn end(down: bool) -> Said<Number> {
    price_root(if down { -LAST_TICK } else { LAST_TICK })
}

fn at_end(price: Number, down: bool) -> Said<bool> {
    let end = end(down)?;
    Ok(if down { price <= end } else { price >= end })
}

/// `clSqrtPrice`.
pub(super) fn price_now(pool: &Value) -> Said<Number> {
    if has(pool, "SqrtPrice") { Ok(number_field(pool, "SqrtPrice")) } else { price_root(signed(pool, "CurrentTick").unwrap_or(0)) }
}

/// `clFeeGrowthInside`: what one unit of liquidity has earned between two ticks, of both assets.
pub(super) fn earned_inside(sb: &Sandbox, key: &Hash256, pool: &Value, low: i32, high: i32) -> Option<Said<(Number, Number)>> {
    let (l, h) = read(sb, &tick_key(key, low), "AMMTick").zip(read(sb, &tick_key(key, high), "AMMTick"))?;
    let now = signed(pool, "CurrentTick").unwrap_or(0);
    let inside = |all: &str, outside: &str| -> Said<Number> {
        let all = number_field(pool, all);
        let (l, h) = (number_field(&l, outside), number_field(&h, outside));
        let below = if now >= low { l } else { NEAR.sub(all, l)? };
        let above = if now < high { h } else { NEAR.sub(all, h)? };
        NEAR.sub(NEAR.sub(all, below)?, above)
    };
    Some(inside("FeeGrowthGlobal0", "FeeGrowthOutside0").and_then(|a| Ok((a, inside("FeeGrowthGlobal1", "FeeGrowthOutside1")?))))
}

/// `inputToTickBoundary`, `outputAtTickBoundary`: what goes in and comes out from one price to another.
fn to_price(l: Number, from: Number, to: Number, down: bool) -> Said<(Number, Number)> {
    let first = |a: Number, b: Number| NEAR.div(NEAR.mul(l, NEAR.sub(a, b)?)?, NEAR.mul(from, to)?);
    let second = |a: Number, b: Number| NEAR.mul(l, NEAR.sub(a, b)?);
    if down { Ok((first(from, to)?, second(from, to)?)) } else { Ok((second(to, from)?, first(to, from)?)) }
}

/// `singleRangeSwapIn`: the price after so much went in, no further than `bound`, and what came out.
fn in_one(l: Number, from: Number, n: Number, down: bool, bound: Number) -> Said<(Number, Number)> {
    if down {
        let to = most(NEAR.div(NEAR.mul(l, from)?, NEAR.add(l, NEAR.mul(n, from)?)?)?, bound);
        Ok((to, NEAR.mul(l, NEAR.sub(from, to)?)?))
    } else {
        let to = least(NEAR.add(from, NEAR.div(n, l)?)?, bound);
        Ok((to, NEAR.div(NEAR.mul(l, NEAR.sub(to, from)?)?, NEAR.mul(from, to)?)?))
    }
}

/// `singleRangeSwapOut`; None: that much cannot come out.
fn out_one(l: Number, from: Number, n: Number, down: bool, bound: Number) -> Said<Option<Number>> {
    if down {
        let to = NEAR.sub(from, NEAR.div(n, l)?)?;
        if to <= ZERO {
            return Ok(None);
        }
        let to = most(to, bound);
        Ok(Some(NEAR.div(NEAR.mul(l, NEAR.sub(from, to)?)?, NEAR.mul(from, to)?)?))
    } else {
        let left = NEAR.sub(l, NEAR.mul(n, from)?)?;
        if left <= ZERO {
            return Ok(None);
        }
        let to = least(NEAR.div(NEAR.mul(l, from)?, left)?, bound);
        Ok(Some(NEAR.mul(l, NEAR.sub(to, from)?)?))
    }
}

// ---- two assets of one worth ----------------------------------------------------------------------------------------

/// `computeD`: what the pool holds, as if both sides were equal.
pub(super) fn stable_sum(x: Number, y: Number, a: Number) -> Said<Number> {
    let s = NEAR.add(x, y)?;
    if s.is_zero() || a <= ZERO {
        return Ok(ZERO);
    }
    let ann = NEAR.mul(a, int(4))?;
    let mut d = s;
    for _ in 0..256 {
        let p = NEAR.div(NEAR.mul(NEAR.mul(d, d)?, d)?, NEAR.mul(NEAR.mul(int(4), x)?, y)?)?;
        let was = d;
        let up = NEAR.mul(NEAR.add(NEAR.mul(ann, s)?, NEAR.mul(int(2), p)?)?, d)?;
        d = NEAR.div(up, NEAR.add(NEAR.mul(NEAR.sub(ann, int(1))?, d)?, NEAR.mul(int(3), p)?)?)?;
        if NEAR.sub(most(d, was), least(d, was))? <= ten(1, -15) {
            break;
        }
    }
    Ok(d)
}

/// `computeD` by a pool's own `Amplification`.
pub(crate) fn stable_worth(pool: &Value, x: Number, y: Number) -> Said<Number> {
    stable_sum(x, y, int(i64::from(u32_of(pool, "Amplification").unwrap_or(0))))
}

/// `ammPoolMean` of a pool of two assets of one worth, for the check of what its LP tokens stand for.
pub(crate) fn stable_mean(pool: &Value, a: (u128, i32), b: (u128, i32)) -> (u128, i32) {
    let n = |m: (u128, i32)| Number::from_parts(false, m.0, m.1, Rounding::ToNearest).unwrap_or(ZERO);
    let much = int(i64::from(u32_of(pool, "Amplification").unwrap_or(0)));
    let plain = HeldAsset::Iou { currency: [1; 20], issuer: [1; 20] };
    let mean = stable_sum(n(a), n(b), much).and_then(|d| sum(plain, d, NEAR));
    mean.map_or((0, 0), |a| (u128::from(a.mantissa), a.exponent))
}

/// `computeY`, and a little more (`stableSwapPad`): the other side, when one side is `x`.
fn stable_other(x: Number, d: Number, a: Number) -> Said<Number> {
    if a <= ZERO {
        return Ok(ZERO);
    }
    let ann = NEAR.mul(a, int(4))?;
    let c = NEAR.div(NEAR.mul(NEAR.mul(d, d)?, d)?, NEAR.mul(NEAR.mul(int(4), ann)?, x)?)?;
    let b = NEAR.sub(NEAR.add(x, NEAR.div(d, ann)?)?, d)?;
    let mut y = d;
    for _ in 0..256 {
        let was = y;
        y = NEAR.div(NEAR.add(NEAR.mul(y, y)?, c)?, NEAR.add(NEAR.mul(int(2), y)?, b)?)?;
        if NEAR.sub(most(y, was), least(y, was))? <= ten(1, -15) {
            break;
        }
    }
    NEAR.add(NEAR.add(y, NEAR.mul(y, ten(1, -15))?)?, ten(1, -15))
}

// ---- bins -----------------------------------------------------------------------------------------------------------

/// `binPrice`: the second asset for one of the first.
fn bin_price(step: u32, bin: i32) -> Said<Number> {
    let mut base = NEAR.add(int(1), NEAR.div(int(i64::from(step)), int(10_000))?)?;
    let mut n = bin.unsigned_abs();
    let mut all = int(1);
    while n > 0 {
        if n & 1 != 0 {
            all = NEAR.mul(all, base)?;
        }
        base = NEAR.mul(base, base)?;
        n >>= 1;
    }
    if bin < 0 { NEAR.div(int(1), all) } else { Ok(all) }
}

struct Walk {
    taken: Number,
    given: Number,
    steps: Vec<(i32, Number, Number)>,
    ends_at: i32,
}

/// The bin at or after `bin` on the way that has something to sell (`seekPopulatedBin`).
fn next_bin(sb: &Sandbox, pool: &Hash256, all: &[i32], bin: i32, first_in: bool, left: &mut u32) -> Option<(i32, Value)> {
    let mut bin = bin;
    while bin.abs() <= LAST_BIN && *left > 0 {
        *left -= 1;
        if let Some(e) = read(sb, &bin_key(pool, bin), "AMMBin") {
            if amount(&e, if first_in { "Reserve1" } else { "Reserve0" }).is_some_and(|a| a.number() > ZERO) {
                return Some((bin, e));
            }
        }
        bin = if first_in { *all.iter().find(|b| **b > bin)? } else { *all.iter().rev().find(|b| **b < bin)? };
    }
    None
}

/// `walkBins` (so much in) and `walkBinsForOut` (so much out).
fn walk(sb: &Sandbox, key: &Hash256, pool: &Value, first_in: bool, much: Number, out: bool) -> Said<Walk> {
    let step = u32_of(pool, "BinStep").unwrap_or(0);
    let mut bin = signed(pool, "ActiveBinID").unwrap_or(0);
    let mut w = Walk { taken: ZERO, given: ZERO, steps: Vec::new(), ends_at: bin };
    let all = bins(sb, key);
    let (mut left, mut looks) = (much, MOST_STEPS);
    while left > ZERO {
        let Some((at, e)) = next_bin(sb, key, &all, bin, first_in, &mut looks) else { break };
        bin = at;
        let price = bin_price(step, bin)?;
        let there = amount(&e, if first_in { "Reserve1" } else { "Reserve0" }).map_or(ZERO, |a| a.number());
        // For so much of the one, so much of the other.
        let gives = |n| if first_in { NEAR.mul(n, price) } else { NEAR.div(n, price) };
        let costs = |n| if first_in { NEAR.div(n, price) } else { NEAR.mul(n, price) };
        let wanted = if out { left } else { gives(left)? };
        let ends = wanted <= there;
        let (taken, given) = if ends { (if out { costs(left)? } else { left }, wanted) } else { (costs(there)?, there) };
        w.steps.push((bin, taken, given));
        w.taken = NEAR.add(w.taken, taken)?;
        w.given = NEAR.add(w.given, given)?;
        w.ends_at = bin;
        if ends {
            break;
        }
        left = NEAR.sub(left, if out { given } else { taken })?;
        bin += if first_in { 1 } else { -1 };
        w.ends_at = bin;
    }
    Ok(w)
}

// ---- a swap ---------------------------------------------------------------------------------------------------------

/// A pool, as a swap sees it: `first_in`, its first asset goes in.
pub(crate) struct Pool<'a> {
    pub key: Hash256,
    pub entry: &'a Value,
    pub first_in: bool,
    pub fee: u32,
}

const FAILED: TxResult = TxResult::AmmFailed;

/// `getFee`.
fn product_fee(fee: u32, how: Math) -> Said<Number> {
    how.div(int(i64::from(fee)), int(UNITY))
}

/// `swapAssetIn`, every step rounded the pool's way.
fn product_in(fee: u32, held: (&Amount, &Amount), n: Number) -> Said<Amount> {
    let (x, y) = (held.0.number(), held.1.number());
    let product = UP.mul(x, y)?;
    let fee = product_fee(fee, UP)?;
    let then = DOWN.add(x, DOWN.mul(n, DOWN.sub(int(1), fee)?)?)?;
    no(then <= ZERO, FAILED)?;
    let out = DOWN.sub(y, UP.div(product, then)?)?;
    no(out < ZERO, FAILED)?;
    sum(held.1.asset, out, DOWN)
}

/// `swapAssetOut`.
fn product_out(fee: u32, held: (&Amount, &Amount), n: Number) -> Said<Amount> {
    let (x, y) = (held.0.number(), held.1.number());
    let product = UP.mul(x, y)?;
    let mut then = DOWN.sub(y, n)?;
    if !held.1.integral() {
        // One amount less another is an amount: sixteen digits, and nothing below 1e-81.
        then = sum(held.1.asset, then, DOWN)?.number();
    }
    no(then <= ZERO, FAILED)?;
    let gross = UP.sub(UP.div(product, then)?, x)?;
    let keep = DOWN.sub(int(1), product_fee(fee, UP)?)?;
    let into = UP.div(gross, keep)?;
    if into < ZERO {
        return Ok(Amount::zero(held.0.asset));
    }
    sum(held.0.asset, into, UP)
}

/// `solveQuadraticEqSmallest`.
fn smallest_root(a: Number, b: Number, c: Number) -> Said<Option<Number>> {
    let d = NEAR.sub(NEAR.mul(b, b)?, NEAR.mul(NEAR.mul(int(4), a)?, c)?)?;
    if d < ZERO {
        return Ok(None);
    }
    let (minus, root) = (b.negated(), square_root(d)?);
    let under = if b > ZERO { NEAR.sub(minus, root)? } else { NEAR.add(minus, root)? };
    NEAR.div(NEAR.mul(int(2), c)?, under).map(Some)
}

/// The first of the two amounts of an offer that leaves the pool's price at `target` (`getAMMOfferStartWithTakerGets`,
/// `getAMMOfferStartWithTakerPays`), before it is rounded: what the pool gives, or what it takes.
pub(crate) fn to_target(held: (Number, Number), target: Number, fee: u32, gives: bool) -> Said<Option<Number>> {
    if target.is_zero() {
        return Ok(None);
    }
    let (x, y) = held;
    let f = after_fee(fee)?;
    let (root, cap) = if gives {
        let b = NEAR.sub(NEAR.div(NEAR.mul(x, NEAR.sub(int(1), NEAR.div(int(1), f)?)?)?, target)?, NEAR.mul(int(2), y)?)?;
        let c = NEAR.sub(NEAR.mul(y, y)?, NEAR.div(NEAR.mul(x, y)?, target)?)?;
        (smallest_root(int(1), b, c)?, NEAR.sub(y, NEAR.div(x, NEAR.mul(target, f)?)?)?)
    } else {
        let b = NEAR.mul(x, NEAR.add(int(1), f)?)?;
        let c = NEAR.sub(NEAR.mul(x, x)?, NEAR.mul(NEAR.mul(x, y)?, target)?)?;
        (smallest_root(f, b, c)?, NEAR.sub(NEAR.mul(y, target)?, NEAR.div(x, f)?)?)
    };
    Ok(root.filter(|n| *n > ZERO && cap > ZERO).map(|n| least(n, cap)))
}

/// `swapIn`: what comes out for so much. `held`: the pool's own two balances, in and out. Without a ledger to look at, at the price
/// range the pool is in, as if it had no end.
pub(crate) fn swap_in(sb: Option<&Sandbox>, p: &Pool, held: (&Amount, &Amount), n: Number, capped: &mut bool) -> Said<Amount> {
    if u32_of(p.entry, "CurveType").unwrap_or(PRODUCT) == PRODUCT {
        return product_in(p.fee, held, n);
    }
    let net = NEAR.mul(n, after_fee(p.fee)?)?;
    let down = p.first_in;
    let out = match (u32_of(p.entry, "CurveType"), sb) {
        (Some(RANGES), None) => {
            let active = long(p.entry, "ActiveLiquidity");
            no(active == 0, FAILED)?;
            in_one(whole(active), price_now(p.entry)?, net, down, end(down)?)?.1
        }
        (Some(BINS), None) => {
            let price = bin_price(u32_of(p.entry, "BinStep").unwrap_or(0), signed(p.entry, "ActiveBinID").unwrap_or(0))?;
            least(if down { NEAR.mul(net, price)? } else { NEAR.div(net, price)? }, held.1.number())
        }
        (Some(RANGES), Some(sb)) => {
            let (mut active, mut tick, mut at) = (long(p.entry, "ActiveLiquidity"), signed(p.entry, "CurrentTick").unwrap_or(0), price_now(p.entry)?);
            let (mut left, mut out, mut steps) = (net, ZERO, MOST_STEPS);
            while left > ZERO {
                if steps == 0 {
                    *capped = true;
                    break;
                }
                steps -= 1;
                if at_end(at, down)? {
                    break;
                }
                let l = whole(active);
                let (next, entry) = next_tick(sb, &p.key, tick, down);
                let to = price_root(next)?;
                let (takes, gives) = to_price(l, at, to, down)?;
                if takes < ZERO || left < takes {
                    out = NEAR.add(out, in_one(l, at, left, down, to)?.1)?;
                    break;
                }
                out = NEAR.add(out, gives)?;
                left = NEAR.sub(left, takes)?;
                at = to;
                let Some(after) = crossed(active, entry.as_ref(), down) else { break };
                (active, tick) = (after, past(next, down));
                if active == 0 && left <= NEAR.mul(net, ten(1, -14))? {
                    break;
                }
            }
            out
        }
        (Some(STABLE), _) => {
            let a = int(i64::from(u32_of(p.entry, "Amplification").unwrap_or(0)));
            let (x, y) = (held.0.number(), held.1.number());
            let then = stable_other(NEAR.add(x, net)?, stable_sum(x, y, a)?, a)?;
            let out = DOWN.sub(y, then)?;
            no(out >= y, FAILED)?;
            out
        }
        (Some(BINS), Some(sb)) => walk(sb, &p.key, p.entry, p.first_in, net, false)?.given,
        _ => return Err(TxResult::TecInternal),
    };
    no(out <= ZERO, FAILED)?;
    sum(held.1.asset, out, DOWN)
}

/// `swapOut`: what must go in for so much.
pub(crate) fn swap_out(sb: Option<&Sandbox>, p: &Pool, held: (&Amount, &Amount), n: Number, capped: &mut bool) -> Said<Amount> {
    if u32_of(p.entry, "CurveType").unwrap_or(PRODUCT) == PRODUCT {
        return product_out(p.fee, held, n);
    }
    let keep = after_fee(p.fee)?;
    let down = p.first_in;
    let into = match (u32_of(p.entry, "CurveType"), sb) {
        (Some(RANGES), None) => {
            let active = long(p.entry, "ActiveLiquidity");
            no(active == 0, FAILED)?;
            let n = out_one(whole(active), price_now(p.entry)?, n, down, end(down)?)?.filter(|n| *n > ZERO).ok_or(FAILED)?;
            // The fee under the same upward rounding as what it becomes.
            UP.div(n, keep)?
        }
        (Some(BINS), None) => {
            no(n > held.1.number(), FAILED)?;
            let price = bin_price(u32_of(p.entry, "BinStep").unwrap_or(0), signed(p.entry, "ActiveBinID").unwrap_or(0))?;
            NEAR.div(if down { NEAR.div(n, price)? } else { NEAR.mul(n, price)? }, keep)?
        }
        (Some(RANGES), Some(sb)) => {
            let (mut active, mut tick, mut at) = (long(p.entry, "ActiveLiquidity"), signed(p.entry, "CurrentTick").unwrap_or(0), price_now(p.entry)?);
            let (mut left, mut into, mut steps) = (n, ZERO, MOST_STEPS);
            while left > ZERO {
                if steps == 0 {
                    *capped = true;
                    break;
                }
                steps -= 1;
                if at_end(at, down)? {
                    break;
                }
                let l = whole(active);
                let (next, entry) = next_tick(sb, &p.key, tick, down);
                let to = price_root(next)?;
                let (takes, gives) = to_price(l, at, to, down)?;
                if gives < ZERO || left < gives {
                    let n = out_one(l, at, left, down, to)?.filter(|n| *n > ZERO).ok_or(FAILED)?;
                    into = NEAR.add(into, n)?;
                    left = ZERO;
                    break;
                }
                into = NEAR.add(into, takes)?;
                left = NEAR.sub(left, gives)?;
                at = to;
                let Some(after) = crossed(active, entry.as_ref(), down) else { break };
                (active, tick) = (after, past(next, down));
            }
            no(left > ZERO || into <= ZERO, FAILED)?;
            NEAR.div(into, keep)?
        }
        (Some(STABLE), _) => {
            let a = int(i64::from(u32_of(p.entry, "Amplification").unwrap_or(0)));
            let (x, y) = (held.0.number(), held.1.number());
            let rest = NEAR.sub(y, n)?;
            no(n <= ZERO || rest <= ZERO, FAILED)?;
            let then = stable_other(rest, stable_sum(x, y, a)?, a)?;
            UP.div(UP.sub(then, x)?, keep)?
        }
        (Some(BINS), Some(sb)) => {
            no(n > held.1.number(), FAILED)?;
            let w = walk(sb, &p.key, p.entry, p.first_in, n, true)?;
            no(w.given < n, FAILED)?;
            NEAR.div(w.taken, keep)?
        }
        _ => return Err(TxResult::TecInternal),
    };
    no(into <= ZERO, FAILED)?;
    sum(held.0.asset, into, UP)
}

/// `spotPrice`: what comes out for one, at the start.
pub(crate) fn spot(p: &Pool, held: (&Amount, &Amount)) -> Said<Number> {
    let keep = after_fee(p.fee)?;
    let one_way = |n: Number| if p.first_in { Ok(n) } else { NEAR.div(int(1), n) };
    let price = match u32_of(p.entry, "CurveType") {
        Some(RANGES) => {
            let at = price_now(p.entry)?;
            one_way(NEAR.mul(at, at)?)?
        }
        Some(STABLE) => {
            let a = int(i64::from(u32_of(p.entry, "Amplification").unwrap_or(0)));
            let (x, y) = (held.0.number(), held.1.number());
            let d = stable_sum(x, y, a)?;
            let ann = NEAR.mul(a, int(4))?;
            let d3 = NEAR.mul(NEAR.mul(d, d)?, d)?;
            let part = |p: Number, q: Number, r: Number| {
                NEAR.add(ann, NEAR.div(d3, NEAR.mul(NEAR.mul(NEAR.mul(int(4), p)?, q)?, r)?)?)
            };
            NEAR.div(part(x, x, y)?, part(x, y, y)?)?
        }
        Some(BINS) => one_way(bin_price(u32_of(p.entry, "BinStep").unwrap_or(0), signed(p.entry, "ActiveBinID").unwrap_or(0))?)?,
        _ => return Err(TxResult::TecInternal),
    };
    NEAR.mul(price, keep)
}

/// `clCurrentRangeCapacity`, `maxBinnedOutputAtActiveBin`: what the pool can take and give before its price jumps. None: no such limit.
pub(crate) struct Room {
    pub out: Number,
    pub takes: Number,
    pub price: Number,
    pub active: u64,
    pub tick: i32,
}

pub(crate) fn range_room(sb: &Sandbox, p: &Pool) -> Said<Room> {
    let down = p.first_in;
    let (mut active, mut tick, mut at) = (long(p.entry, "ActiveLiquidity"), signed(p.entry, "CurrentTick").unwrap_or(0), price_now(p.entry)?);
    for _ in 0..MOST_STEPS {
        if at_end(at, down)? {
            break;
        }
        let (next, entry) = next_tick(sb, &p.key, tick, down);
        let to = price_root(next)?;
        let on_it = if down { to >= at } else { to <= at };
        if active > 0 && !on_it {
            let l = whole(active);
            let second = NEAR.mul(l, if down { NEAR.sub(at, to)? } else { NEAR.sub(to, at)? })?;
            let first = NEAR.div(second, NEAR.mul(at, to)?)?;
            let (takes, out) = if down { (first, second) } else { (second, first) };
            return Ok(Room { out, takes, price: at, active, tick });
        }
        let Some(after) = crossed(active, entry.as_ref(), down) else { break };
        (active, at, tick) = (after, to, past(next, down));
    }
    Ok(Room { out: ZERO, takes: ZERO, price: at, active, tick })
}

pub(crate) fn bin_room(sb: &Sandbox, p: &Pool) -> Option<Number> {
    let mut looks = MOST_STEPS;
    let (_, e) = next_bin(sb, &p.key, &bins(sb, &p.key), signed(p.entry, "ActiveBinID")?, p.first_in, &mut looks)?;
    amount(&e, if p.first_in { "Reserve1" } else { "Reserve0" }).map(|a| a.number())
}

/// `applySwap`: the pool after a swap whose money has moved. Of a pool of equal worths, nothing is kept.
pub(crate) fn swapped(sb: &mut Sandbox, key: &Hash256, fee: u32, taken: &Amount, given: &Amount, first_in: bool) -> Step {
    let mut pool = read(sb, key, "AMM").ok_or(TxResult::TecInternal)?;
    match u32_of(&pool, "CurveType") {
        Some(RANGES) => ranges_swapped(sb, key, &mut pool, fee, taken.number(), first_in),
        Some(BINS) => bins_swapped(sb, key, &mut pool, taken, given, first_in),
        _ => Ok(()),
    }
}

fn ranges_swapped(sb: &mut Sandbox, key: &Hash256, pool: &mut Value, fee: u32, gross: Number, down: bool) -> Step {
    let (mut active, mut tick, mut at) = (long(pool, "ActiveLiquidity"), signed(pool, "CurrentTick").unwrap_or(0), price_now(pool)?);
    let mut grown = [number_field(pool, "FeeGrowthGlobal0"), number_field(pool, "FeeGrowthGlobal1")];
    let side = usize::from(!down);
    let net = NEAR.mul(gross, after_fee(fee)?)?;
    let fees = NEAR.sub(gross, net)?;
    no(net <= ZERO, TxResult::TecInternal)?;
    let (mut left, mut steps, mut capped) = (net, MOST_STEPS, false);
    while left > ZERO {
        if steps == 0 {
            capped = true;
            break;
        }
        steps -= 1;
        if at_end(at, down)? {
            break;
        }
        let l = whole(active);
        let (next, entry) = next_tick(sb, key, tick, down);
        let to = price_root(next)?;
        let (takes, _) = to_price(l, at, to, down)?;
        let part = |n: Number| NEAR.mul(NEAR.div(n, net)?, fees);
        if takes < ZERO || left < takes {
            grown[side] = NEAR.add(grown[side], NEAR.div(part(left)?, l)?)?;
            at = in_one(l, at, left, down, to)?.0;
            tick = tick_of(at)?;
            if !down && tick >= next {
                tick = next - 1;
            }
            left = ZERO;
            break;
        }
        if active > 0 {
            grown[side] = NEAR.add(grown[side], NEAR.div(part(takes)?, l)?)?;
        }
        left = NEAR.sub(left, takes)?;
        at = to;
        let Some(after) = crossed(active, entry.as_ref(), down) else { break };
        if let Some(mut t) = entry {
            for (f, all) in ["FeeGrowthOutside0", "FeeGrowthOutside1"].iter().zip(grown) {
                let was = number_field(&t, f);
                put_number(&mut t, f, NEAR.sub(all, was)?);
            }
            put_json(sb, tick_key(key, next), &t);
        }
        (active, tick) = (after, past(next, down));
        if active == 0 && left <= NEAR.mul(net, ten(1, -14))? {
            break;
        }
    }
    no(left == net, TxResult::TecInternal)?;
    pool["CurrentTick"] = json!(tick);
    put_number(pool, "SqrtPrice", at);
    put_long(pool, "ActiveLiquidity", active);
    put_number(pool, "FeeGrowthGlobal0", grown[0]);
    put_number(pool, "FeeGrowthGlobal1", grown[1]);
    put_json(sb, *key, pool);
    no(capped, TxResult::Own("tecAMM_TICK_CAP_HIT"))
}

fn added(a: &Amount, b: &Amount, how: Math) -> Said<Amount> {
    match a.asset {
        HeldAsset::Iou { .. } => a.iou_add(*b, how.0).map_err(|_| TxResult::TefException),
        _ => sum(a.asset, how.add(a.number(), b.number())?, how),
    }
}

fn bins_swapped(sb: &mut Sandbox, key: &Hash256, pool: &mut Value, taken: &Amount, given: &Amount, first_in: bool) -> Step {
    let w = walk(sb, key, pool, first_in, given.number(), true)?;
    let (into, from, owed, growth) =
        if first_in { ("Reserve0", "Reserve1", "TokensOwed0", "FeeGrowthBin0") } else { ("Reserve1", "Reserve0", "TokensOwed1", "FeeGrowthBin1") };
    let active = signed(pool, "ActiveBinID").unwrap_or(0);
    let there = |e: &Value, f: &str, of: &Amount| amount(e, f).unwrap_or(Amount::zero(of.asset));
    if w.steps.is_empty() {
        let k = bin_key(key, active);
        let mut e = read(sb, &k, "AMMBin").ok_or(TxResult::TecInternal)?;
        e[into] = added(&there(&e, into, taken), taken, NEAR)?.to_json();
        e[from] = added(&there(&e, from, given), &given.negated(), NEAR)?.to_json();
        put_json(sb, k, &e);
        return Ok(());
    }
    let scale = if w.taken > ZERO { NEAR.div(taken.number(), w.taken)? } else { int(1) };
    for (bin, takes, gives) in w.steps {
        let k = bin_key(key, bin);
        let mut e = read(sb, &k, "AMMBin").ok_or(TxResult::TecInternal)?;
        let all = NEAR.mul(takes, scale)?;
        let (all_in, out) = (sum(taken.asset, all, DOWN)?, sum(given.asset, gives, UP)?);
        let shares = dec_field(&e, "OutstandingAmount");
        let part = NEAR.sub(all, takes)?;
        let mut fee = Amount::zero(taken.asset);
        if shares > 0 && part > ZERO {
            fee = sum(taken.asset, part, DOWN)?;
            if all_in.number() < fee.number() {
                fee = all_in;
            }
        }
        // `reserve + (dx - fee)`: the difference first.
        let kept = added(&all_in, &fee.negated(), DOWN)?;
        e[into] = added(&there(&e, into, taken), &kept, DOWN)?.to_json();
        e[from] = added(&there(&e, from, given), &out.negated(), DOWN)?.to_json();
        if fee.number() > ZERO {
            e[owed] = added(&there(&e, owed, taken), &fee, DOWN)?.to_json();
            let n = NEAR.add(number_field(&e, growth), NEAR.div(fee.number(), whole(shares))?)?;
            put_number(&mut e, growth, n);
        }
        put_json(sb, k, &e);
    }
    if w.ends_at != active {
        pool["ActiveBinID"] = json!(w.ends_at);
        put_json(sb, *key, pool);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tx::number::{MantissaScale, ScaleGuard};

    /// Finding 510: what stays in the pool is an amount, and below 1e-81 that is nothing: a pool with 2.35e-81 dollars left gives no offer for
    /// ninety-nine hundredths of them (`swapAssetOut`: the most there can be, which `maxOffer` does not take). The numbers are a recording's.
    #[test]
    fn a_pool_of_dust_sells_nothing() {
        let usd = HeldAsset::Iou { currency: [1; 20], issuer: [2; 20] };
        for scale in [MantissaScale::Small, MantissaScale::Large330] {
            let _g = ScaleGuard::new(scale);
            let held = |m: u128| Amount::new(usd, m, -96, false, Rounding::ToNearest).unwrap();
            let tokens = Amount::new(HeldAsset::Mpt([3; 24]), 20_000_000_000_000_000, 0, false, Rounding::ToNearest).unwrap();
            let sold = product_out(30, (&tokens, &held(2_354_225_966_388_934)), held(2_330_683_706_725_045).number());
            assert!(sold.is_err(), "{scale:?}: {sold:?}");
            // With as much left as an amount can be, it sells.
            let sold = product_out(30, (&tokens, &held(4_000_000_000_000_000)), held(2_000_000_000_000_000).number());
            assert!(sold.is_ok(), "{scale:?}: {sold:?}");
        }
    }
}
