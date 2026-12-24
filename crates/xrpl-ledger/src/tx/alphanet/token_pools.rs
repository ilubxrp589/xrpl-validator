//! Pools of `x · y = k`, and of two assets of one worth, with a token (MPT) in them: `AMMDeposit.cpp`, `AMMWithdraw.cpp`,
//! `AMMClawback.cpp`, `AMMHelpers.cpp` with `MPTokensV2`. Pools of XRP and issued currencies are `tx::amm`'s; a new pool, and pools of
//! ranges and of bins, are `pools.rs`'s, with or without a token.

use super::curves::{part_of, stable_worth, sum};
use super::pools::{self, asset_of, has_enough, may_trade, named, spare};
use super::*;
use crate::flow::tokens;
use crate::tx::amm_swap::effective_trading_fee;

type Id = [u8; 20];

const FAILED: TxResult = TxResult::AmmFailed;
const INVALID: TxResult = TxResult::AmmInvalidTokens;

// What a deposit and a withdrawal are asked for.
const LP_TOKENS: u32 = 0x0001_0000;
const ALL: u32 = 0x0002_0000;
const ALL_AS_ONE: u32 = 0x0004_0000;
const ONE: u32 = 0x0008_0000;
const TWO: u32 = 0x0010_0000;
const ONE_FOR_LP: u32 = 0x0020_0000;
const AT_PRICE: u32 = 0x0040_0000;
const INTO_EMPTY: u32 = 0x0080_0000;

/// Whether the pool is one of these: one of its two assets is a token, and nobody's money in it is apart from the others'.
pub(crate) fn ours(tx: &TxFields, curve: u32) -> bool {
    matches!(curve, 0 | 2) && ["Asset", "Asset2", "Amount", "Amount2"].iter().any(|f| tx.fields[*f].get("mpt_issuance_id").is_some())
}

struct Pool {
    key: Hash256,
    entry: Value,
    id: Id,
    shares: Amount,
}

fn pool(tx: &TxFields, sb: &Sandbox, curve: u32) -> Said<Pool> {
    let (key, entry) = named(tx, sb, curve)?;
    let id = account(&entry, "Account").ok_or(TxResult::TecInternal)?;
    let shares = amount(&entry, "LPTokenBalance").ok_or(TxResult::TecInternal)?;
    Ok(Pool { key, entry, id, shares })
}

impl Pool {
    /// `ammHolds`: what it has of both, the asset that is named first of all first.
    fn holds(&self, sb: &Sandbox, first: Option<HeldAsset>, second: Option<HeldAsset>, strict: (bool, bool)) -> Said<(Amount, Amount)> {
        let (a, b) = (asset_of(&self.entry, "Asset")?, asset_of(&self.entry, "Asset2")?);
        let pair = |x: HeldAsset| if x == a { Ok((a, b)) } else if x == b { Ok((b, a)) } else { Err(INVALID) };
        let (x, y) = match (first, second) {
            (Some(x), Some(y)) => {
                no(pair(x)? != (x, y), INVALID)?;
                (x, y)
            }
            (Some(x), None) | (None, Some(x)) => pair(x)?,
            (None, None) => (a, b),
        };
        let has = |x: HeldAsset| holding::account_holds(sb, &self.id, &x, strict.0, strict.1);
        Ok((has(x), has(y)))
    }

    /// `ammLPHolds`: how much of the pool's own token an account has, none while the pool's side of its line is frozen.
    fn owned(&self, sb: &Sandbox, who: &Id) -> Amount {
        let asset = crate::flow::steps::Asset::from(&self.shares.asset);
        if crate::flow::view::is_frozen(sb, who, &asset) {
            return Amount::zero(self.shares.asset);
        }
        holding::account_holds(sb, who, &self.shares.asset, false, false)
    }

    fn line(&self, sb: &Sandbox, who: &Id) -> bool {
        matches!(&self.shares.asset, HeldAsset::Iou { currency, issuer } if sb.exists(&keylet::ripple_state_key(who, issuer, currency)))
    }

    /// `checkAMMPrecisionLoss`: whether what the pool has still stands for its own tokens.
    fn covers(&self, sb: &Sandbox, shares: Number) -> Step {
        if shares <= ZERO {
            return Ok(());
        }
        let (a, b) = self.holds(sb, None, None, (false, false))?;
        let mean = match pools::amplification(&self.entry) {
            Some(_) => sum(self.shares.asset, stable_worth(&self.entry, a.number(), b.number())?, NEAR)?.number(),
            None => root2(NEAR.mul(a.number(), b.number())?, NEAR)?,
        };
        let near = || Ok(NEAR.div(NEAR.sub(shares, mean)?, shares)? < Number::new(1, -11, Rounding::ToNearest).map_err(|_| TxResult::TefException)?);
        no(mean < shares && !near()?, TxResult::PrecisionLoss)
    }
}

fn root2(n: Number, how: Math) -> Said<Number> {
    n.root2(how.0).map_err(|_| TxResult::TefException)
}

// ---- the formulas (`AMMHelpers.cpp`, from fixAMMv1_3 on) -----------------------------------------------------------------------------

/// `getFee`.
fn fee_of(fee: u16) -> Said<Number> {
    NEAR.rate(u32::from(fee))
}

/// `feeMult`, and `feeMultHalf` over it.
fn after(fee: u16) -> Said<(Number, Number)> {
    let f1 = NEAR.sub(int(1), fee_of(fee)?)?;
    let half = NEAR.sub(int(1), NEAR.div(fee_of(fee)?, int(2))?)?;
    Ok((f1, NEAR.div(half, f1)?))
}

/// `solveQuadraticEq`.
fn solve(a: Number, b: Number, c: Number) -> Said<Number> {
    let d = NEAR.sub(NEAR.mul(b, b)?, NEAR.mul(NEAR.mul(int(4), a)?, c)?)?;
    NEAR.div(NEAR.add(b.negated(), root2(d, NEAR)?)?, NEAR.mul(int(2), a)?)
}

/// `lpTokensOut`: the pool's tokens for so much of one asset.
fn shares_for(has: &Amount, a: &Amount, all: &Amount, fee: u16) -> Said<Amount> {
    let (f1, f2) = after(fee)?;
    let r = NEAR.div(a.number(), has.number())?;
    let c = NEAR.sub(root2(NEAR.add(NEAR.mul(f2, f2)?, NEAR.div(r, f1)?)?, NEAR)?, f2)?;
    part_of(all, NEAR.div(NEAR.sub(r, c)?, NEAR.add(int(1), c)?)?, DOWN)
}

/// `ammAssetIn`: what so many of the pool's tokens cost in one asset.
fn cost_of(has: &Amount, all: &Amount, shares: &Amount, fee: u16) -> Said<Amount> {
    let (f1, f2) = after(fee)?;
    let t1 = NEAR.div(shares.number(), all.number())?;
    let t2 = NEAR.add(int(1), t1)?;
    let d = NEAR.sub(f2, NEAR.div(t1, t2)?)?;
    let a = NEAR.div(int(1), NEAR.mul(t2, t2)?)?;
    let b = NEAR.sub(NEAR.div(NEAR.mul(int(2), d)?, t2)?, NEAR.div(int(1), f1)?)?;
    let c = NEAR.sub(NEAR.mul(d, d)?, NEAR.mul(f2, f2)?)?;
    part_of(has, solve(a, b, c)?, UP)
}

/// `lpTokensIn`: the pool's tokens that so much of one asset takes back.
fn shares_back(has: &Amount, a: &Amount, all: &Amount, fee: u16) -> Said<Amount> {
    let part = NEAR.div(a.number(), has.number())?;
    let f1 = fee_of(fee)?;
    let c = NEAR.sub(NEAR.add(NEAR.mul(part, f1)?, int(2))?, f1)?;
    let root = root2(NEAR.sub(NEAR.mul(c, c)?, NEAR.mul(int(4), part)?)?, NEAR)?;
    part_of(all, NEAR.div(NEAR.sub(c, root)?, int(2))?, UP)
}

/// `ammAssetOut`: what so many of the pool's tokens give in one asset.
fn worth_of(has: &Amount, all: &Amount, shares: &Amount, fee: u16) -> Said<Amount> {
    let f = fee_of(fee)?;
    let t1 = NEAR.div(shares.number(), all.number())?;
    let over = NEAR.sub(NEAR.mul(t1, t1)?, NEAR.mul(t1, NEAR.sub(int(2), f)?)?)?;
    part_of(has, NEAR.div(over, NEAR.sub(NEAR.mul(t1, f)?, int(1))?)?, DOWN)
}

/// `adjustLPTokens`: as many as the pool's balance of them can tell apart.
fn told_apart(all: &Amount, shares: &Amount, deposit: bool) -> Said<Amount> {
    let plus = |a: &Amount, b: Amount| a.iou_add(b, Rounding::Downward).map_err(|_| TxResult::TefException);
    if deposit { plus(&plus(all, *shares)?, all.negated()) } else { plus(&plus(shares, all.negated())?, *all) }
}

/// `getRoundedLPTokens`.
fn part_of_shares(all: &Amount, part: Number, deposit: bool) -> Said<Amount> {
    told_apart(all, &part_of(all, part, if deposit { DOWN } else { UP })?, deposit)
}

/// `divide(shares, all)`, of amounts.
fn share_of(shares: &Amount, all: &Amount) -> Number {
    let me = |a: &Amount| (u128::from(a.mantissa), a.exponent);
    let (m, e) = crate::tx::offer::st_divide_legacy(me(shares), me(all));
    Number::from_parts(false, m, e, Rounding::ToNearest).unwrap_or(ZERO)
}

/// `amount - (adjusted - amount)`.
fn less_the_excess(a: &Amount, adjusted: &Amount) -> Said<Amount> {
    less(a, &less(adjusted, a)?)
}

/// `adjustAssetInByTokens`.
fn fitted_in(has: &Amount, a: &Amount, all: &Amount, shares: Amount, fee: u16) -> Said<(Amount, Amount)> {
    let (mut shares, mut cost) = (shares, cost_of(has, all, &shares, fee)?);
    if cost.number() > a.number() {
        shares = told_apart(all, &shares_for(has, &less_the_excess(a, &cost)?, all, fee)?, true)?;
        cost = cost_of(has, all, &shares, fee)?;
    }
    Ok((shares, if cost.number() < a.number() { cost } else { *a }))
}

/// `adjustAssetOutByTokens`.
fn fitted_out(has: &Amount, a: &Amount, all: &Amount, shares: Amount, fee: u16) -> Said<(Amount, Amount)> {
    let (mut shares, mut gives) = (shares, worth_of(has, all, &shares, fee)?);
    if gives.number() > a.number() {
        shares = told_apart(all, &shares_back(has, &less_the_excess(a, &gives)?, all, fee)?, false)?;
        gives = worth_of(has, all, &shares, fee)?;
    }
    Ok((shares, if gives.number() < a.number() { gives } else { *a }))
}

fn some(a: Amount) -> Said<Amount> {
    no(a.is_zero(), INVALID).map(|()| a)
}

/// What could not be worked out: `tecAMM_FAILED`, from fixCleanup3_4_0 on.
fn worked<T>(r: Said<T>, instead: TxResult) -> Said<T> {
    r.map_err(|e| if e == TxResult::TefException { instead } else { e })
}

// ---- into a pool ---------------------------------------------------------------------------------------------------------------------

pub(crate) fn deposit_preclaim(tx: &TxFields, sb: &Sandbox, curve: u32) -> TxResult {
    told(may_deposit(tx, sb, curve))
}

fn may_deposit(tx: &TxFields, sb: &Sandbox, curve: u32) -> Step {
    let (f, me) = (&tx.fields, tx.account);
    let p = pool(tx, sb, curve)?;
    let (a, b) = p.holds(sb, None, None, (false, false))?;
    if flags(f) & INTO_EMPTY != 0 {
        no(!p.shares.is_zero(), TxResult::AmmNotEmpty)?;
        no(!a.is_zero() || !b.is_zero(), TxResult::TecInternal)?;
    } else {
        no(p.shares.is_zero(), TxResult::AmmEmpty)?;
        no(a.number() <= ZERO || b.number() <= ZERO, TxResult::TecInternal)?;
    }
    let assets = [asset_of(f, "Asset")?, asset_of(f, "Asset2")?];
    for x in &assets {
        step(holding::require_auth(sb, x, &me, AuthType::WeakAuth))?;
        step(holding::check_deposit_freeze(sb, &me, &p.id, x))?;
    }
    let line = p.line(sb, &me);
    if flags(f) & LP_TOKENS != 0 {
        for x in [&a, &b] {
            step(holding::require_auth(sb, &x.asset, &me, AuthType::Legacy))?;
        }
    } else {
        for x in ["Amount", "Amount2"].iter().filter_map(|n| amount(f, n)) {
            step(holding::require_auth(sb, &x.asset, &me, AuthType::Legacy))?;
            if x.asset == HeldAsset::Xrp {
                no(spare(sb, &me, u64::from(!line)) < x.mantissa, if line { TxResult::UnfundedAmm } else { TxResult::InsufReserveLine })?;
            } else {
                no(!has_enough(sb, &me, &x, true), TxResult::UnfundedAmm)?;
            }
        }
    }
    no(p.owned(sb, &me).is_zero() && spare(sb, &me, 1) == 0, TxResult::InsufReserveLine)?;
    assets.iter().try_for_each(|x| may_trade(sb, x, &me))
}

pub(crate) fn deposit(tx: &TxFields, sb: &mut Sandbox, curve: u32) -> TxResult {
    told(worked(put_in(tx, sb, curve), FAILED))
}

/// What a deposit comes to: of the first asset, of the second, the pool's tokens; and the least of each.
struct Deal {
    a: Amount,
    b: Option<Amount>,
    shares: Amount,
    least: [Option<Amount>; 3],
}

fn put_in(tx: &TxFields, sb: &mut Sandbox, curve: u32) -> Step {
    let (f, me) = (&tx.fields, tx.account);
    let mut p = pool(tx, sb, curve)?;
    let (a, b, shares) = (amount(f, "Amount"), amount(f, "Amount2"), amount(f, "LPTokenOut"));
    let has = p.holds(sb, a.map(|a| a.asset), b.map(|b| b.asset), (true, true))?;
    let empty = p.shares.is_zero();
    let fee = if empty { u32_of(f, "TradingFee").unwrap_or(0) as u16 } else { effective_trading_fee(sb, &p.entry, &me) };
    let all = p.shares;
    let want = |x: Option<Amount>| x.ok_or(TxResult::Malformed);
    let lone = |a: Amount, shares: Amount, least: Option<Amount>| Deal { a, b: None, shares, least: [None, None, least] };
    let deal = match flags(f) {
        x if x & TWO != 0 => two_in(&has, &all, want(a)?, want(b)?, shares)?,
        x if x & ONE_FOR_LP != 0 => {
            let n = some(told_apart(&all, &want(shares)?, true)?)?;
            let cost = cost_of(&has.0, &all, &n, fee)?;
            no(cost.number() > want(a)?.number(), FAILED)?;
            lone(cost, n, None)
        }
        x if x & AT_PRICE != 0 => {
            let (n, a) = at_price(&has.0, &all, want(a)?, want(amount(f, "EPrice"))?.number(), fee)?;
            lone(a, n, None)
        }
        x if x & ONE != 0 => {
            let n = some(told_apart(&all, &shares_for(&has.0, &want(a)?, &all, fee)?, true)?)?;
            let (n, a) = fitted_in(&has.0, &want(a)?, &all, n, fee)?;
            lone(a, some(n)?, shares)
        }
        x if x & LP_TOKENS != 0 => {
            let n = some(told_apart(&all, &want(shares)?, true)?)?;
            let part = share_of(&n, &all);
            let of = |x: &Amount| worked(part_of(x, part, UP), TxResult::TecInternal);
            Deal { a: of(&has.0)?, b: Some(of(&has.1)?), shares: n, least: [a, b, None] }
        }
        x if x & INTO_EMPTY != 0 => {
            let (a, b) = (want(a)?, want(b)?);
            let n = root2(DOWN.mul(a.number(), b.number())?, DOWN)?;
            Deal { a, b: Some(b), shares: sum(all.asset, n, DOWN)?, least: [None; 3] }
        }
        _ => return Err(TxResult::TecInternal),
    };
    no(deal.shares.number() <= ZERO, INVALID)?;
    let less_than = |x: Option<Amount>, least: Option<Amount>| x.zip(least).is_some_and(|(x, l)| x.number() < l.number());
    let short = less_than(Some(deal.a), deal.least[0]) || less_than(deal.b, deal.least[1]) || less_than(Some(deal.shares), deal.least[2]);
    no(short, FAILED)?;
    for x in [Some(deal.a), deal.b].into_iter().flatten() {
        no(x.number() <= ZERO, TxResult::BadAmount)?;
        let enough = if x.asset == HeldAsset::Xrp { spare(sb, &me, u64::from(!p.line(sb, &me))) >= x.mantissa } else { has_enough(sb, &me, &x, true) };
        no(!enough, TxResult::UnfundedAmm)?;
        step(holding::account_send(sb, &me, &p.id, &x, true))?;
    }
    step(holding::account_send(sb, &p.id, &me, &deal.shares, false))?;
    let now = all.iou_add(deal.shares, Rounding::ToNearest).map_err(|_| TxResult::TefException)?;
    p.covers(sb, now.number())?;
    p.entry["LPTokenBalance"] = now.to_json();
    put_json(sb, p.key, &p.entry);
    if empty {
        if let HeldAsset::Iou { currency, issuer } = all.asset {
            let leg = crate::tx::offer::Leg { xrp: false, cur: currency, issuer };
            crate::tx::amm::initialize_fee_auction_vote(sb, &p.key, &me, fee, &leg);
        }
    }
    Ok(())
}

/// `equalDepositLimit`: both, as the pool has them, up to one or the other.
fn two_in(has: &(Amount, Amount), all: &Amount, a: Amount, b: Amount, least: Option<Amount>) -> Said<Deal> {
    let least = [None, None, least];
    let n = some(part_of_shares(all, NEAR.div(a.number(), has.0.number())?, true)?)?;
    let other = part_of(&has.1, NEAR.div(n.number(), all.number())?, UP)?;
    if other.number() <= b.number() {
        return Ok(Deal { a, b: Some(other), shares: n, least });
    }
    let n = some(part_of_shares(all, NEAR.div(b.number(), has.1.number())?, true)?)?;
    let first = part_of(&has.0, NEAR.div(n.number(), all.number())?, UP)?;
    no(first.number() > a.number(), FAILED)?;
    Ok(Deal { a: first, b: Some(b), shares: n, least })
}

/// `singleDepositEPrice`.
fn at_price(has: &Amount, all: &Amount, a: Amount, price: Number, fee: u16) -> Said<(Amount, Amount)> {
    if !a.is_zero() {
        let n = some(told_apart(all, &shares_for(has, &a, all, fee)?, true)?)?;
        let (n, a) = fitted_in(has, &a, all, n, fee)?;
        let n = some(n)?;
        if NEAR.div(a.number(), n.number())? <= price {
            return Ok((n, a));
        }
    }
    let (f1, f2) = after(fee)?;
    let two = int(2);
    let c = NEAR.div(NEAR.mul(f1, has.number())?, NEAR.mul(price, all.number())?)?;
    let d = NEAR.sub(NEAR.add(f1, NEAR.mul(c, f2)?)?, c)?;
    let a1 = NEAR.mul(c, c)?;
    let b1 = NEAR.sub(NEAR.add(NEAR.mul(NEAR.mul(NEAR.mul(c, c)?, f2)?, f2)?, NEAR.mul(two, c)?)?, NEAR.mul(d, d)?)?;
    let c1 = NEAR.sub(NEAR.add(NEAR.mul(NEAR.mul(NEAR.mul(two, c)?, f2)?, f2)?, int(1))?, NEAR.mul(NEAR.mul(two, d)?, f2)?)?;
    let a = part_of(has, NEAR.mul(f1, solve(a1, b1, c1)?)?, UP)?;
    no(a.number() <= ZERO, FAILED)?;
    let n = told_apart(all, &sum(all.asset, DOWN.div(a.number(), price)?, DOWN)?, true)?;
    let (n, a) = fitted_in(has, &a, all, n, fee)?;
    Ok((some(n)?, a))
}

// ---- out of it -----------------------------------------------------------------------------------------------------------------------

pub(crate) fn withdraw_preclaim(tx: &TxFields, sb: &Sandbox, curve: u32) -> TxResult {
    told(may_withdraw(tx, sb, curve))
}

fn may_withdraw(tx: &TxFields, sb: &Sandbox, curve: u32) -> Step {
    let (f, me) = (&tx.fields, tx.account);
    let p = pool(tx, sb, curve)?;
    let (a, b) = (amount(f, "Amount"), amount(f, "Amount2"));
    let has = p.holds(sb, a.map(|a| a.asset), b.map(|b| b.asset), (false, false))?;
    no(p.shares.is_zero(), TxResult::AmmEmpty)?;
    no(has.0.number() <= ZERO || has.1.number() <= ZERO, TxResult::TecInternal)?;
    let fits = |x: &Amount, has: &Amount| {
        no(x.number() > has.number(), TxResult::AmmBalance)?;
        step(holding::require_auth(sb, &x.asset, &me, AuthType::WeakAuth))?;
        step(holding::check_withdraw_freeze(sb, &p.id, &me, &me, &x.asset))
    };
    for (x, has) in [(a, &has.0), (b, &has.1)] {
        x.map_or(Ok(()), |x| fits(&x, has))?;
    }
    let mine = p.owned(sb, &me);
    no(mine.number() <= ZERO, TxResult::AmmBalance)?;
    let asked = if flags(f) & (ALL | ALL_AS_ONE) != 0 { Some(mine) } else { amount(f, "LPTokenIn") };
    no(asked.is_some_and(|n| n.number() > mine.number()), INVALID)?;
    if flags(f) & (LP_TOKENS | ALL) != 0 {
        fits(&has.0, &has.0)?;
        fits(&has.1, &has.1)?;
    }
    Ok(())
}

pub(crate) fn withdraw(tx: &TxFields, sb: &mut Sandbox, curve: u32) -> TxResult {
    told(worked(take(tx, sb, curve), FAILED))
}

/// How strictly somebody is paid out, and what they had before the fee.
struct Terms {
    /// Nothing of what is frozen, or not permitted.
    strict: (bool, bool),
    /// Whether a new line or holding needs the reserve for it.
    reserve: bool,
    /// Whether everything goes.
    all: bool,
    prior: u64,
    /// The issuer that takes it back.
    claw: Option<Id>,
}

/// What a withdrawal comes to.
struct Out {
    a: Amount,
    b: Option<Amount>,
    shares: Amount,
    all: bool,
}

fn take(tx: &TxFields, sb: &mut Sandbox, curve: u32) -> Step {
    let (f, me) = (&tx.fields, tx.account);
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    let mut p = pool(tx, sb, curve)?;
    let mine = p.owned(sb, &me);
    alone(sb, &mut p, &me, &mine)?;
    let fee = effective_trading_fee(sb, &p.entry, &me);
    // An issuer takes its money out whatever is frozen.
    let own = |f: &str| asset_of(&tx.fields, f).is_ok_and(|x| x != HeldAsset::Xrp && issuer(&x) == me);
    let strict = (!own("Asset") && !own("Asset2"), true);
    let (a, b) = (amount(f, "Amount"), amount(f, "Amount2"));
    let has = p.holds(sb, a.map(|a| a.asset), b.map(|b| b.asset), strict)?;
    let every = flags(f) & (ALL | ALL_AS_ONE) != 0;
    let asked = if every { Some(mine) } else { amount(f, "LPTokenIn") };
    let all = p.shares;
    let want = |x: Option<Amount>| x.ok_or(TxResult::Malformed);
    let back = |n: Amount| if every { Ok(n) } else { told_apart(&all, &n, false) };
    let out = match flags(f) {
        x if x & TWO != 0 => two_out(&has, &all, want(a)?, want(b)?)?,
        x if x & (ONE_FOR_LP | ALL_AS_ONE) != 0 => {
            let n = some(back(want(asked)?)?)?;
            let gives = worth_of(&has.0, &all, &n, fee)?;
            let least = want(a)?;
            no(!least.is_zero() && gives.number() < least.number(), FAILED)?;
            Out { a: gives, b: None, shares: n, all: every }
        }
        x if x & AT_PRICE != 0 => {
            let (n, gives) = out_at_price(&has.0, &all, &want(a)?, want(amount(f, "EPrice"))?.number(), fee)?;
            Out { a: gives, b: None, shares: n, all: every }
        }
        x if x & ONE != 0 => {
            let n = some(back(shares_back(&has.0, &want(a)?, &all, fee)?)?)?;
            let (n, a) = fitted_out(&has.0, &want(a)?, &all, n, fee)?;
            Out { a, b: None, shares: some(n)?, all: every }
        }
        x if x & (LP_TOKENS | ALL) != 0 => equally(&has, &all, want(asked)?, every)?,
        _ => return Err(TxResult::TecInternal),
    };
    let t = Terms { strict, reserve: true, all: every, prior, claw: None };
    let now = pay_back(sb, &p, &me, &out, &t)?;
    p.covers(sb, now.number())?;
    left_with(sb, &mut p, now)
}

/// `verifyAndAdjustLPTokenBalance`: who is alone in a pool has all of its tokens.
fn alone(sb: &mut Sandbox, p: &mut Pool, who: &Id, mine: &Amount) -> Step {
    let HeldAsset::Iou { currency, issuer } = p.shares.asset else { return Err(TxResult::TecInternal) };
    let leg = crate::tx::offer::Leg { xrp: false, cur: currency, issuer };
    crate::tx::amm::verify_and_adjust_lp_token_balance(sb, &p.key, &p.id, who, &leg, (u128::from(mine.mantissa), mine.exponent))?;
    p.entry = json_at(sb, &p.key).ok_or(TxResult::TecInternal)?;
    p.shares = amount(&p.entry, "LPTokenBalance").ok_or(TxResult::TecInternal)?;
    Ok(())
}

/// `equalWithdrawTokens`: of both, for so many of the pool's tokens.
fn equally(has: &(Amount, Amount), all: &Amount, asked: Amount, every: bool) -> Said<Out> {
    if asked.number() == all.number() {
        return Ok(Out { a: has.0, b: Some(has.1), shares: asked, all: true });
    }
    let r = || {
        let n = some(if every { asked } else { told_apart(all, &asked, false)? })?;
        let part = share_of(&n, all);
        let (a, b) = (part_of(&has.0, part, DOWN)?, part_of(&has.1, part, DOWN)?);
        no(a.is_zero() || b.is_zero(), FAILED)?;
        Ok(Out { a, b: Some(b), shares: n, all: every })
    };
    worked(r(), TxResult::TecInternal)
}

/// `equalWithdrawLimit`.
fn two_out(has: &(Amount, Amount), all: &Amount, a: Amount, b: Amount) -> Said<Out> {
    let n = some(part_of_shares(all, NEAR.div(a.number(), has.0.number())?, false)?)?;
    let other = part_of(&has.1, NEAR.div(n.number(), all.number())?, DOWN)?;
    if other.number() <= b.number() {
        return Ok(Out { a, b: Some(other), shares: n, all: false });
    }
    let n = some(part_of_shares(all, NEAR.div(b.number(), has.1.number())?, false)?)?;
    let first = part_of(&has.0, NEAR.div(n.number(), all.number())?, DOWN)?;
    no(first.number() > a.number(), FAILED)?;
    Ok(Out { a: first, b: Some(b), shares: n, all: false })
}

/// `singleWithdrawEPrice`.
fn out_at_price(has: &Amount, all: &Amount, least: &Amount, price: Number, fee: u16) -> Said<(Amount, Amount)> {
    let ae = NEAR.mul(has.number(), price)?;
    let f = fee_of(fee)?;
    let under = NEAR.sub(NEAR.mul(all.number(), f)?, ae)?;
    no(under.is_zero(), FAILED)?;
    let part = NEAR.div(NEAR.add(all.number(), NEAR.mul(ae, NEAR.sub(f, int(2))?)?)?, under)?;
    let n = part_of_shares(all, part, false)?;
    no(n.number() <= ZERO, INVALID)?;
    let gives = sum(has.asset, DOWN.div(n.number(), price)?, DOWN)?;
    no(!least.is_zero() && gives.number() < least.number(), FAILED)?;
    Ok((n, gives))
}

/// `AMMWithdraw::withdraw`: the money out and the pool's tokens back; how many of them are left.
fn pay_back(sb: &mut Sandbox, p: &Pool, who: &Id, out: &Out, t: &Terms) -> Said<Amount> {
    const BALANCE: TxResult = TxResult::AmmBalance;
    let (all, n) = (p.shares, &out.shares);
    let has = p.holds(sb, Some(out.a.asset), None, t.strict)?;
    no(n.number() <= ZERO || n.number() > p.owned(sb, who).number(), INVALID)?;
    no(n.number() > all.number(), TxResult::TecInternal)?;
    let empties = (out.a.number() == has.0.number(), out.b.is_some_and(|b| b.number() == has.1.number()));
    // One side goes only with the other, and both only with the last of the pool's tokens.
    no(empties.0 != empties.1, BALANCE)?;
    no(n.number() == all.number() && empties != (true, true), BALANCE)?;
    no(out.a.number() > has.0.number() || out.b.is_some_and(|b| b.number() > has.1.number()), BALANCE)?;
    let gone = |x: &Amount, y: &Amount| less(x, y).map(|r| r.is_zero());
    let last = gone(&all, n)?;
    let nothing_left = match &out.b {
        None => gone(&has.0, &out.a)? == last,
        Some(b) => gone(&has.0, &out.a)? == gone(&has.1, b)? && gone(&has.1, b)? == last,
    };
    no(!nothing_left, BALANCE)?;
    for x in [Some(out.a), out.b].into_iter().flatten() {
        a_place(sb, who, &x.asset, t)?;
        step(holding::account_send(sb, &p.id, who, &x, true))?;
    }
    step(holding::account_send(sb, who, &p.id, n, true))?;
    less(&all, n)
}

/// `sufficientReserve`, `createMPToken`: a line or a holding for what comes out.
fn a_place(sb: &mut Sandbox, who: &Id, asset: &HeldAsset, t: &Terms) -> Step {
    let there = match asset {
        HeldAsset::Xrp => return Ok(()),
        HeldAsset::Iou { currency, issuer } => sb.exists(&keylet::ripple_state_key(who, issuer, currency)),
        HeldAsset::Mpt(id) => sb.exists(&keylet::mptoken_key(&keylet::mpt_issuance_key(id), who)),
    };
    if there {
        return Ok(());
    }
    if t.reserve {
        let few = root(sb, who).and_then(|r| u32_of(&r, "OwnerCount")).unwrap_or(0) < 2;
        no(!few && t.prior.max(balance(sb, who)) < reserve(sb, who, 1), TxResult::InsufficientReserve)?;
    }
    let HeldAsset::Mpt(id) = asset else { return Ok(()) };
    if issuer(asset) == *who {
        return Ok(());
    }
    let mut permitted = false;
    match tokens::may_hold(sb, id, who, AuthType::WeakAuth) {
        TxResult::Success => {}
        // What an issuer takes back passes through hands it need not have permitted.
        TxResult::NoAuth if t.claw.is_some() => permitted = t.claw == Some(issuer(asset)),
        no => return Err(no),
    }
    new_holding(sb, who, id);
    if permitted {
        let key = keylet::mptoken_key(&keylet::mpt_issuance_key(id), who);
        if let Some(mut held) = json_at(sb, &key) {
            held["Flags"] = json!(crate::tx::mpt::LSF_MPT_AUTHORIZED);
            put_json(sb, key, &held);
        }
    }
    Ok(())
}

/// `deleteAMMAccountIfEmpty`.
fn left_with(sb: &mut Sandbox, p: &mut Pool, shares: Amount) -> Step {
    // A pool with too many lines stays, empty (`tecINCOMPLETE`; finding 476).
    if shares.is_zero() && crate::tx::amm::delete_amm(sb, &p.key, &p.id)? {
        return Ok(());
    }
    p.entry["LPTokenBalance"] = shares.to_json();
    put_json(sb, p.key, &p.entry);
    Ok(())
}

// ---- taken back ----------------------------------------------------------------------------------------------------------------------

pub(crate) fn claw_back(tx: &TxFields, sb: &mut Sandbox, curve: u32) -> TxResult {
    told(may_claw(tx, sb).and_then(|()| clawed(tx, sb, curve)))
}

const BOTH: u32 = 1;

fn may_claw(tx: &TxFields, sb: &Sandbox) -> Step {
    const CLAWS: u32 = 0x8000_0000;
    const NEVER_FREEZES: u32 = 0x0020_0000;
    let mine = |x: &HeldAsset| match x {
        HeldAsset::Xrp => false,
        HeldAsset::Iou { .. } => root(sb, &tx.account).is_some_and(|r| flags(&r) & CLAWS != 0 && flags(&r) & NEVER_FREEZES == 0),
        HeldAsset::Mpt(id) => {
            let e = json_at(sb, &keylet::mpt_issuance_key(id));
            issuer(x) == tx.account && e.is_some_and(|e| u64::from(flags(&e)) & crate::tx::mpt::LSF_MPT_CAN_CLAWBACK != 0)
        }
    };
    let holder = account(&tx.fields, "Holder").ok_or(TxResult::Malformed)?;
    no(root(sb, &holder).is_none(), TxResult::NoAccount)?;
    let curve = u32_of(&tx.fields, "CurveType").unwrap_or(0);
    named(tx, sb, curve)?;
    no(!mine(&asset_of(&tx.fields, "Asset")?), TxResult::NoPermission)?;
    no(flags(&tx.fields) & BOTH != 0 && !mine(&asset_of(&tx.fields, "Asset2")?), TxResult::NoPermission)
}

/// Whether an issuer may take back from this pool at all: the same for every curve.
pub(crate) fn claw_preclaim(tx: &TxFields, sb: &Sandbox) -> TxResult {
    told(may_claw(tx, sb))
}

fn clawed(tx: &TxFields, sb: &mut Sandbox, curve: u32) -> Step {
    let (f, me) = (&tx.fields, tx.account);
    let lender = account(f, "Holder").ok_or(TxResult::Malformed)?;
    let mut p = pool(tx, sb, curve)?;
    let mine = p.owned(sb, &lender);
    no(mine.is_zero(), TxResult::AmmBalance)?;
    alone(sb, &mut p, &lender, &mine)?;
    let has = p.holds(sb, Some(asset_of(f, "Asset")?), Some(asset_of(f, "Asset2")?), (false, false))?;
    let all = p.shares;
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    let everything = || equally(&has, &all, mine, true);
    let out = match amount(f, "Amount") {
        None => everything()?,
        Some(a) => {
            let part = NEAR.div(a.number(), has.0.number())?;
            if part_of(&all, part, NEAR)?.number() >= mine.number() {
                everything()?
            } else {
                let n = some(part_of_shares(&all, part, false)?)?;
                let part = NEAR.div(n.number(), all.number())?;
                let (a, b) = (part_of(&has.0, part, DOWN)?, part_of(&has.1, part, DOWN)?);
                no(a.is_zero() || b.is_zero(), FAILED)?;
                Out { a, b: Some(b), shares: n, all: false }
            }
        }
    };
    let t = Terms { strict: (false, false), reserve: false, all: out.all, prior, claw: Some(me) };
    let now = pay_back(sb, &p, &lender, &out, &t)?;
    p.covers(sb, now.number())?;
    left_with(sb, &mut p, now)?;
    step(holding::account_send(sb, &lender, &me, &out.a, true))?;
    let b = out.b.ok_or(TxResult::TecInternal)?;
    if flags(f) & BOTH != 0 { step(holding::account_send(sb, &lender, &me, &b, true)) } else { Ok(()) }
}
