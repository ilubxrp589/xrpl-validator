//! Tokens (MPT) in the payment engine, amendment `MPTokensV2`: their arithmetic (`STAmount.cpp`, where a token takes part), what an
//! account can spend of one and how it moves (`TokenHelpers.cpp`, `MPTokenHelpers.cpp`), and the step at a strand's end that pays one
//! in or out (`MPTEndpointStep.cpp`). Without the amendment no token gets here.

use serde_json::Value;

use super::amounts::{EitherAmount, Unit};
use super::payment_sandbox::PaymentSandbox;
use super::quality_function::Quality;
use super::st_amount::{StAmount, StError};
use super::steps::{redeems, Asset, DebtDirection, FlowError, OfferCrossing, OffersToRemove, Step, StrandContext, StrandDirection};
use super::view::{AuthHandling, FreezeHandling, StepCheckError, QUALITY_ONE};
use crate::ledger::amendments;
use crate::ledger::keylet;
use crate::ledger::sandbox::Sandbox;
use crate::ledger::transactor::TxResult;
use crate::tx::mpt::{self, dec_field, json_at, AuthType, HeldAsset, MAX_MPT_AMOUNT};
use crate::tx::number::{Number, Rounding};

type Id = [u8; 20];

pub(crate) fn enabled(sb: &Sandbox) -> bool {
    amendments::enabled(sb, amendments::MPTOKENS_V2)
}

// ---- arithmetic ----------------------------------------------------------------------------------------------------------------------

/// `STAmount{asset, number}`, its magnitude rounded `mode`'s way.
pub(crate) fn into_unit(unit: Unit, n: Number, mode: Rounding) -> Result<EitherAmount, StError> {
    if unit == Unit::Mpt {
        let v = i128::from(n.abs().to_drops(mode).map_err(|_| StError::Overflow)?);
        return Ok(EitherAmount::Mpt(if n.negative { -v } else { v }));
    }
    let a = StAmount::from_number(unit == Unit::Xrp, n, mode)?;
    Ok(super::offer_stream::un_st(a))
}

/// `getRate` where a token takes part: by Number, to the nearest.
pub(super) fn rate(input: EitherAmount, out: EitherAmount) -> Option<u64> {
    if input.is_zero() || out.is_zero() {
        return None;
    }
    let r = input.number().div(out.number(), Rounding::ToNearest).ok()?;
    let a = StAmount::from_number(false, r, Rounding::ToNearest).ok().filter(|a| a.mantissa != 0)?;
    Some((((a.exponent + 100) as u64) << 56) | a.mantissa)
}

/// `roundNumberResult`: once more into the asset, and never nothing when it is rounded up.
fn rounded(unit: Unit, n: Number, up: bool) -> Result<EitherAmount, StError> {
    let negative = n.negative && !n.is_zero();
    let r = into_unit(unit, n, way(negative, up))?;
    if up && !negative && r.is_zero() {
        return Ok(EitherAmount::min_positive(unit));
    }
    Ok(r)
}

fn way(negative: bool, up: bool) -> Rounding {
    if up != negative { Rounding::Upward } else { Rounding::Downward }
}

/// `mulRound`, `mulRoundStrict` where a token takes part: `a` at this price, or with this fee.
pub(crate) fn mul(a: EitherAmount, rate: &StAmount, unit: Unit, up: bool) -> Result<EitherAmount, StError> {
    if a.is_zero() || rate.is_zero() {
        return Ok(EitherAmount::zero(unit));
    }
    let r = Number::from_iou(rate.negative, rate.mantissa, rate.exponent);
    rounded(unit, a.number().mul(r, way(a.negative() != rate.negative, up)).map_err(|_| StError::Overflow)?, up)
}

/// `divRound`, `divRoundStrict` where a token takes part.
pub(crate) fn div(a: EitherAmount, rate: &StAmount, unit: Unit, up: bool) -> Result<EitherAmount, StError> {
    if rate.is_zero() {
        return Err(StError::DivideByZero);
    }
    if a.is_zero() {
        return Ok(EitherAmount::zero(unit));
    }
    let r = Number::from_iou(rate.negative, rate.mantissa, rate.exponent);
    rounded(unit, a.number().div(r, way(a.negative() != rate.negative, up)).map_err(|_| StError::Overflow)?, up)
}

/// `tryMulRatio(MPTAmount)`: None past int64.
pub(crate) fn try_ratio(v: i128, num: u32, den: u32, up: bool) -> Option<i128> {
    let (m, den) = (v * i128::from(num), i128::from(den));
    let mut r = m / den;
    if m % den != 0 {
        if v >= 0 && up {
            r += 1;
        }
        if v < 0 && !up {
            r -= 1;
        }
    }
    Some(r).filter(|r| *r <= i128::from(i64::MAX))
}

// ---- what the ledger says ------------------------------------------------------------------------------------------------------------

pub(crate) fn issuance(sb: &Sandbox, id: &[u8; 24]) -> Option<Value> {
    json_at(sb, &keylet::mpt_issuance_key(id))
}

/// `maxMPTAmount`, `availableMPTAmount`.
pub(crate) fn most(issuance: &Value) -> i128 {
    i128::from(if issuance.get("MaximumAmount").is_some() { dec_field(issuance, "MaximumAmount") } else { MAX_MPT_AMOUNT })
}

fn left(issuance: &Value) -> i128 {
    most(issuance) - i128::from(dec_field(issuance, "OutstandingAmount"))
}

/// `transferRate(view, mptID)`.
pub(crate) fn fee_rate(sb: &Sandbox, id: &[u8; 24]) -> u32 {
    issuance(sb, id).map_or(QUALITY_ONE, |i| mpt::issuance_transfer_rate(&i) as u32)
}

/// `canTrade`: a share of a vault, only if what it holds may be traded.
pub(crate) fn can_trade(sb: &Sandbox, asset: &HeldAsset) -> TxResult {
    can_trade_at(sb, asset, 0)
}

fn can_trade_at(sb: &Sandbox, asset: &HeldAsset, depth: u8) -> TxResult {
    const CAN_TRADE: u64 = 0x10;
    let HeldAsset::Mpt(id) = asset else { return TxResult::Success };
    let Some(i) = issuance(sb, id) else { return TxResult::ObjectNotFound };
    if i["Flags"].as_u64().unwrap_or(0) & CAN_TRADE == 0 {
        return TxResult::NoPermission;
    }
    if i.get("ReferenceHolding").is_some() && amendments::fix_cleanup_3_2_0(sb) {
        if depth >= mpt::MAX_ASSET_CHECK_DEPTH {
            return TxResult::TecInternal;
        }
        let of = mpt::key_field(&i, "ReferenceHolding").and_then(|k| json_at(sb, &k)).and_then(|h| mpt::asset_of_holding(&i, &h));
        return of.map_or(TxResult::TefInternal, |a| can_trade_at(sb, &a, depth + 1));
    }
    TxResult::Success
}

pub(crate) fn can_transfer(sb: &Sandbox, id: &[u8; 24], from: &Id, to: &Id) -> TxResult {
    issuance(sb, id).map_or(TxResult::ObjectNotFound, |i| mpt::can_transfer_ter(sb, &i, from, to))
}

/// `requireAuth`.
pub(crate) fn may_hold(sb: &Sandbox, id: &[u8; 24], account: &Id, auth: AuthType) -> TxResult {
    mpt::require_auth_id(sb, id, account, auth, 0)
}

/// `isFrozen(view, account, mptIssue)`: locked for all, for this one, or by the vault behind it.
pub(crate) fn locked(sb: &Sandbox, account: &Id, id: &[u8; 24]) -> bool {
    let key = keylet::mpt_issuance_key(id);
    mpt::any_frozen_opt(sb, &key, json_at(sb, &key).as_ref(), &[account])
}

/// What an issuer may still issue of its token.
pub(crate) fn can_issue(sb: &Sandbox, id: &[u8; 24]) -> i128 {
    let Some(i) = issuance(sb, id) else { return 0 };
    let bound = crate::tx::alphanet::tokens::token_headroom(sb, &i).map(i128::from);
    left(&i).min(bound.unwrap_or(i128::MAX))
}

/// `accountFunds` of a token: an issuer has what may still be issued. `original`: by the ledger as the strand found it.
pub(crate) fn funds(ps: &PaymentSandbox, account: &Id, id: &[u8; 24], freeze: FreezeHandling, auth: AuthHandling, original: bool) -> i128 {
    let sb = if original { ps.af_sandbox() } else { ps.sandbox() };
    let v = if id[4..] == account[..] {
        can_issue(sb, id)
    } else {
        let v = mpt::account_holds(sb, id, account, freeze == FreezeHandling::ZeroIfFrozen, auth == AuthHandling::ZeroIfUnauthorized);
        if v > MAX_MPT_AMOUNT && super::exception::in_flow() {
            // What an offer has just paid in can be more than an amount holds, until the issuer takes it again: reading it throws.
            super::exception::throw_overflow();
            return 0;
        }
        i128::from(v)
    };
    ps.balance_hook_mpt(account, id, v, original)
}

/// `accountFundsHelper` of an offer's owner: an issuer's own offers share what may still be issued.
pub(crate) fn offer_funds(ps: &PaymentSandbox, owner: &Id, id: &[u8; 24], original: bool) -> i128 {
    if id[4..] == owner[..] {
        let sb = if original { ps.af_sandbox() } else { ps.sandbox() };
        return issuance(sb, id).map_or(0, |i| ps.self_issue_hook_mpt(id, left(&i), original));
    }
    funds(ps, owner, id, FreezeHandling::ZeroIfFrozen, AuthHandling::ZeroIfUnauthorized, original)
}

/// `issuerSelfDebitHookMPT`.
pub(crate) fn issuer_gave(ps: &mut PaymentSandbox, id: &[u8; 24], amount: i128) {
    let Some(i) = issuance(ps.sandbox(), id) else { return };
    ps.self_debit_hook_mpt(id, amount, left(&i));
}

/// `directSendNoFeeMPT`, and what the sandbox remembers of it.
pub(crate) fn send_no_fee(ps: &mut PaymentSandbox, from: &Id, to: &Id, id: &[u8; 24], amount: i128) -> TxResult {
    let key = keylet::mpt_issuance_key(id);
    let Some(i) = json_at(ps.sandbox(), &key) else { return TxResult::ObjectNotFound };
    let (outstanding, left) = (i128::from(dec_field(&i, "OutstandingAmount")), left(&i));
    let from_issuer = id[4..] == from[..];
    if from_issuer && (amount > most(&i) || outstanding + amount > i128::from(u64::MAX)) {
        return TxResult::PathDry;
    }
    let holder = if from_issuer { to } else { from };
    let had = json_at(ps.sandbox(), &keylet::mptoken_key(&key, holder)).map(|t| i128::from(dec_field(&t, "MPTAmount")));
    let r = mpt::direct_send_no_fee(ps.view(), &key, from, to, amount as u64);
    if let (TxResult::Success, Some(had)) = (r, had) {
        ps.credit_hook_mpt(from, to, id, amount, had, left);
    }
    r
}

/// `accountSendMPT`: between two holders by way of the issuer, who takes the fee unless it is waived.
pub(crate) fn send(ps: &mut PaymentSandbox, from: &Id, to: &Id, id: &[u8; 24], amount: i128, waive_fee: bool, beyond: bool) -> TxResult {
    if amount == 0 || from == to {
        return TxResult::Success;
    }
    let Some(i) = issuance(ps.sandbox(), id) else { return TxResult::ObjectNotFound };
    let mut issuer = [0; 20];
    issuer.copy_from_slice(&id[4..]);
    if *from == issuer || *to == issuer {
        let limit = if beyond { i128::from(u64::MAX) } else { most(&i) };
        if *from == issuer && (amount > most(&i) || i128::from(dec_field(&i, "OutstandingAmount")) + amount > limit) {
            return TxResult::PathDry;
        }
        return send_no_fee(ps, from, to, id, amount);
    }
    let rate = mpt::issuance_transfer_rate(&i);
    let gross = if waive_fee {
        amount
    } else if amendments::fix_cleanup_3_5_0(ps.sandbox()) {
        match try_ratio(amount, rate as u32, QUALITY_ONE, true) {
            Some(g) => g,
            None => {
                super::exception::throw_overflow();
                return TxResult::TecInternal;
            }
        }
    } else {
        match mpt::mpt_multiply_rate(amount as u64, rate) {
            Some(g) => i128::from(g),
            None => {
                super::exception::throw_overflow();
                return TxResult::TecInternal;
            }
        }
    };
    match send_no_fee(ps, &issuer, to, id, amount) {
        TxResult::Success => send_no_fee(ps, from, &issuer, id, gross),
        no => no,
    }
}

/// `checkCreateMPT`: a place for the token, if the holder has none; the reserve is not asked for.
pub(crate) fn make_place(ps: &mut PaymentSandbox, id: &[u8; 24], holder: &Id) -> TxResult {
    let cur = super::view::owner_counts(ps.sandbox(), holder);
    let r = make_place_in(ps.view(), id, holder);
    let next = super::view::owner_counts(ps.sandbox(), holder);
    if cur != next {
        ps.adjust_owner_count_hook(holder, cur, next);
    }
    r
}

pub(crate) fn make_place_in(sb: &mut Sandbox, id: &[u8; 24], holder: &Id) -> TxResult {
    let key = keylet::mpt_issuance_key(id);
    if id[4..] == holder[..] || sb.exists(&keylet::mptoken_key(&key, holder)) {
        return TxResult::Success;
    }
    if !sb.exists(&keylet::account_root_key(holder)) {
        return TxResult::TecInternal;
    }
    mpt::create_mptoken(sb, &key, id, holder);
    crate::tx::offer::owner_count_add(sb, holder, 1);
    TxResult::Success
}

// ---- the step ------------------------------------------------------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct Cache {
    input: i128,
    moved: i128,
    out: i128,
    dir: DebtDirection,
}

/// What the step asks of the one before it.
#[derive(Clone, Copy, Debug)]
struct Before {
    line_quality_in: u32,
    reverse: DebtDirection,
    forward: DebtDirection,
}

/// `MPTEndpointPaymentStep`, `MPTEndpointOfferCrossingStep`: from the issuer to a holder, or back.
pub struct TokenStep {
    crossing: bool,
    src: Id,
    dst: Id,
    id: [u8; 24],
    is_last: bool,
    prev: Option<Before>,
    cache: Option<Cache>,
}

impl TokenStep {
    /// `makeMptEndpointStep` with its `check`; the loops are the strand builder's.
    pub fn make(
        ctx: &StrandContext,
        sb: &PaymentSandbox,
        prev: Option<&dyn Step>,
        (src, dst): (Id, Id),
        id: [u8; 24],
        loops: &mut dyn FnMut() -> bool,
    ) -> Result<TokenStep, StepCheckError> {
        let before = prev.map(|p| Before {
            line_quality_in: p.line_quality_in(sb),
            reverse: p.debt_direction(sb, StrandDirection::Reverse),
            forward: p.debt_direction(sb, StrandDirection::Forward),
        });
        let step = TokenStep { crossing: ctx.offer_crossing != OfferCrossing::No, src, dst, id, is_last: ctx.is_last, prev: before, cache: None };
        step.check(ctx, sb, prev.is_some_and(|p| p.book_step_book().is_some()), loops)?;
        Ok(step)
    }

    fn issuer(&self) -> Id {
        let mut a = [0; 20];
        a.copy_from_slice(&self.id[4..]);
        a
    }

    fn check(&self, ctx: &StrandContext, ps: &PaymentSandbox, after_book: bool, loops: &mut dyn FnMut() -> bool) -> Result<(), StepCheckError> {
        let sb = ps.sandbox();
        let said = |t: TxResult| if t == TxResult::Success { Ok(()) } else { Err(StepCheckError::Code(t)) };
        if self.src == [0; 20] || self.dst == [0; 20] || self.src == self.dst {
            return Err(StepCheckError::BadPath);
        }
        if !sb.exists(&keylet::account_root_key(&self.src)) {
            return Err(StepCheckError::NoAccount);
        }
        let issuer = self.issuer();
        if !(ctx.is_last && ctx.is_first) {
            // A payment straight from holder to holder looks at its locks below.
            let who = if ctx.is_first { &self.src } else { &self.dst };
            let flag = |k| json_at(sb, &k).is_some_and(|e| e["Flags"].as_u64().unwrap_or(0) & mpt::LSF_MPT_LOCKED != 0);
            let key = keylet::mpt_issuance_key(&self.id);
            if (ctx.is_first && flag(key)) || flag(keylet::mptoken_key(&key, who)) || mpt::vault_pseudo_account_frozen(sb, who, &self.id) {
                return Err(StepCheckError::Code(TxResult::TerLocked));
            }
        }
        if loops() {
            return Err(StepCheckError::BadPathLoop);
        }
        if !ctx.is_last && !ctx.is_first {
            return Err(StepCheckError::BadPath);
        }
        if (self.src != issuer) == (self.dst != issuer) {
            return Err(StepCheckError::BadPath);
        }
        if self.crossing {
            return Ok(());
        }
        for who in [&self.src, &self.dst] {
            if *who != issuer {
                said(may_hold(sb, &self.id, who, AuthType::Legacy))?;
            }
        }
        if ctx.strand_deliver.token_id() == Some(self.id) && (ctx.is_first || !after_book) {
            if ctx.strand_src != issuer && ctx.strand_dst != issuer {
                let holder = if ctx.is_first { &self.src } else { &self.dst };
                if locked(sb, holder, &self.id) {
                    return Err(StepCheckError::Code(TxResult::Locked));
                }
                said(can_transfer(sb, &self.id, holder, &ctx.strand_dst))?;
            }
        } else {
            said(can_trade(sb, &HeldAsset::Mpt(self.id)))?;
        }
        if self.prev.is_none() && self.owned(ps) <= 0 {
            return Err(StepCheckError::PathDry);
        }
        Ok(())
    }

    fn owned(&self, ps: &PaymentSandbox) -> i128 {
        funds(ps, &self.src, &self.id, FreezeHandling::IgnoreFreeze, AuthHandling::IgnoreAuth, false)
    }

    /// `maxPaymentFlow`: an issuer in the middle of a strand gives on what it was given.
    fn most_to_move(&self, ps: &PaymentSandbox) -> (i128, DebtDirection) {
        if self.src != self.issuer() {
            return (self.owned(ps), DebtDirection::Redeems);
        }
        let v = match issuance(ps.sandbox(), &self.id) {
            Some(_) if self.prev.is_none() => self.owned(ps),
            Some(i) => most(&i),
            None => 0,
        };
        (v, DebtDirection::Issues)
    }

    /// `qualities`: only what is asked for beside what goes over; nothing is taken from what arrives.
    fn asks(&self, sb: &PaymentSandbox, dir: DebtDirection, before: DebtDirection) -> u32 {
        if redeems(dir) {
            return self.prev.map_or(QUALITY_ONE, |p| p.line_quality_in.max(QUALITY_ONE));
        }
        if redeems(before) { fee_rate(sb.sandbox(), &self.id) } else { QUALITY_ONE }
    }

    fn before(&self, pass: StrandDirection) -> DebtDirection {
        match (self.prev, pass) {
            (Some(p), StrandDirection::Reverse) => p.reverse,
            (Some(p), StrandDirection::Forward) => p.forward,
            (None, _) => DebtDirection::Issues,
        }
    }

    /// `sendWithMPTCreate`: who crosses an offer gets a place for what it buys.
    fn move_over(&self, ps: &mut PaymentSandbox, amount: i128) -> bool {
        if self.crossing && self.is_last && make_place(ps, &self.id, &self.dst) != TxResult::Success {
            return false;
        }
        send_no_fee(ps, &self.src, &self.dst, &self.id, amount) == TxResult::Success
    }

    fn nothing(&mut self, dir: DebtDirection) -> (i128, i128) {
        self.cache = Some(Cache { input: 0, moved: 0, out: 0, dir });
        (0, 0)
    }

    fn back(&mut self, ps: &mut PaymentSandbox, out: i128) -> (i128, i128) {
        self.cache = None;
        let (most, dir) = self.most_to_move(ps);
        let asks = self.asks(ps, dir, self.before(StrandDirection::Reverse));
        if most <= 0 {
            return self.nothing(dir);
        }
        let fits = try_ratio(i128::from(MAX_MPT_AMOUNT), QUALITY_ONE, asks, false).unwrap_or(0);
        let moved = out.min(most).min(fits);
        let Some(input) = try_ratio(moved, asks, QUALITY_ONE, true) else {
            super::exception::throw_overflow();
            return self.nothing(dir);
        };
        self.cache = Some(Cache { input, moved, out: moved, dir });
        if !self.move_over(ps, moved) {
            return self.nothing(dir);
        }
        (input, moved)
    }

    /// `setCacheLimiting`.
    fn limit_cache(&mut self, now: Cache) {
        let Some(mut c) = self.cache else {
            self.cache = Some(now);
            return;
        };
        if c.input < now.input && now.input - c.input > 1 {
            let n = |v: i128| EitherAmount::Mpt(v).number();
            let far = |part: Number| Number::new(101, -2, Rounding::ToNearest).is_ok_and(|most| part > most);
            if c.input == 0 || n(now.input).div(n(c.input), Rounding::ToNearest).is_ok_and(far) {
                self.cache = Some(now);
                return;
            }
        }
        c.input = now.input;
        c.moved = c.moved.min(now.moved);
        c.out = c.out.min(now.out);
        c.dir = now.dir;
        self.cache = Some(c);
    }

    fn forth(&mut self, ps: &mut PaymentSandbox, input: i128) -> (i128, i128) {
        let (most, dir) = self.most_to_move(ps);
        let asks = self.asks(ps, dir, self.before(StrandDirection::Forward));
        let Some(moved) = try_ratio(input, QUALITY_ONE, asks, false).filter(|_| most > 0) else { return self.nothing(dir) };
        if moved <= most {
            self.limit_cache(Cache { input, moved, out: moved, dir });
        } else {
            let Some(taken) = try_ratio(most, asks, QUALITY_ONE, true) else { return self.nothing(dir) };
            self.limit_cache(Cache { input: taken, moved: most, out: most, dir });
        }
        let c = self.cache.expect("just set");
        if !self.move_over(ps, c.moved) {
            return self.nothing(dir);
        }
        (c.input, c.out)
    }
}

impl Step for TokenStep {
    fn rev(&mut self, sb: &mut PaymentSandbox, _: &mut OffersToRemove, out: &EitherAmount) -> Result<(EitherAmount, EitherAmount), FlowError> {
        let (i, o) = self.back(sb, out.mpt());
        Ok((EitherAmount::Mpt(i), EitherAmount::Mpt(o)))
    }

    fn fwd(&mut self, sb: &mut PaymentSandbox, _: &mut OffersToRemove, input: &EitherAmount) -> Result<(EitherAmount, EitherAmount), FlowError> {
        let (i, o) = self.forth(sb, input.mpt());
        Ok((EitherAmount::Mpt(i), EitherAmount::Mpt(o)))
    }

    fn cached_in(&self) -> Option<EitherAmount> {
        self.cache.map(|c| EitherAmount::Mpt(c.input))
    }
    fn cached_out(&self) -> Option<EitherAmount> {
        self.cache.map(|c| EitherAmount::Mpt(c.out))
    }

    fn direct_step_src_acct(&self) -> Option<Id> {
        Some(self.src)
    }
    fn direct_step_accts(&self) -> Option<(Id, Id)> {
        Some((self.src, self.dst))
    }
    fn token(&self) -> Option<[u8; 24]> {
        Some(self.id)
    }

    fn debt_direction(&self, _: &PaymentSandbox, dir: StrandDirection) -> DebtDirection {
        match self.cache {
            Some(c) if dir == StrandDirection::Forward => c.dir,
            _ if self.src == self.issuer() => DebtDirection::Issues,
            _ => DebtDirection::Redeems,
        }
    }

    fn quality_upper_bound(&self, sb: &PaymentSandbox, prev_step_dir: DebtDirection) -> (Option<Quality>, DebtDirection) {
        let dir = self.debt_direction(sb, StrandDirection::Forward);
        let asks = self.asks(sb, dir, prev_step_dir);
        let q = rate(EitherAmount::Mpt(i128::from(asks)), EitherAmount::Mpt(i128::from(QUALITY_ONE)));
        (q.map(Quality), dir)
    }

    fn valid_fwd(&mut self, sb: &mut PaymentSandbox, input: &EitherAmount) -> Result<(bool, EitherAmount), FlowError> {
        let Some(was) = self.cache else { return Ok((false, EitherAmount::Mpt(0))) };
        let (most, _) = self.most_to_move(sb);
        self.forth(sb, input.mpt());
        let c = self.cache.expect("just set");
        Ok((most >= c.moved && was.input == c.input && was.out == c.out, EitherAmount::Mpt(c.out)))
    }

    fn equal(&self, other: &dyn Step) -> bool {
        other.token() == Some(self.id) && other.direct_step_accts() == Some((self.src, self.dst))
    }

    fn log_string(&self) -> String {
        format!("TokenStep: {} -> {} of {}", hex::encode(self.src), hex::encode(self.dst), hex::encode(self.id))
    }
}

/// Whether two assets are the same token.
pub(crate) fn same(a: &Asset, id: &[u8; 24]) -> bool {
    a.token_id().as_ref() == Some(id)
}
