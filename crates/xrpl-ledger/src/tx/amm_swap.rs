//! AMM swap engine — faithful port of rippled's AMMHelpers under the
//! fixAMMv1_1/fixAMMv1_2 amendments.
//!
//! The arithmetic core mirrors rippled's `Number`: a 16-significant-digit
//! decimal float where every operation is correctly rounded under an explicit
//! rounding mode. `swapAssetIn`/`swapAssetOut` use the amendment's directed
//! per-step rounding (always favoring the AMM); the book-anchored offer
//! sizing (`changeSpotPriceQuality`) runs in to-nearest like rippled's
//! `NumberRoundModeGuard mg(Number::to_nearest)`.
//!
//! Single-path consumption semantics (AMMOffer::limitIn/limitOut): the
//! generated offer only decides *whether* and *at what anchor* the AMM
//! participates; the amounts actually consumed are a direct swap of the
//! binding limit against the live pool balances.

use super::offer::{self as ox, Leg, Me};
use crate::ledger::keylet;
use crate::ledger::sandbox::Sandbox;
use crate::tx::number::{Number, NumberError, Rounding};
use std::cmp::Ordering;

// ─── AMMContext (rippled AMMContext.h): ONE iteration counter for a whole
// flow. `AMMOffer::consume` sets `ammUsed_` in EITHER offer mode (fib or
// single-path), `flow()` calls `ammContext.update()` once per winning
// iteration (`if (ammUsed_) ++ammIters_`), clears the flag before every
// strand execution, and `AMMLiquidity::getOffer` answers nullopt for the
// rest of the flow once `ammIters_ >= kMaxIterations` (30). The counter is
// per flow, not per pool: every pool the flow touches reads the same one.
//
// Finding 107 (#106723025 62498920E4FE): a tfPartialPayment SendMax
// 910,314,466.5 TIME → [FUZZY, XRP] → 263.0198 RLUSD (DeliverMin 261.517)
// whose TIME→FUZZY hop is a POOL with no book behind it. rippled's trace
// runs exactly 30 "Best path" iterations — every one identical to ours to
// the last digit — then "All strands dry": the pools have gone silent and
// the strand has no other liquidity. 101.4 RLUSD delivered, tecPATH_PARTIAL,
// fee only. We kept iterating past 30, reached DeliverMin and wrote 127
// nodes.
pub(crate) const MAX_AMM_ITERS: u32 = 30;
// (iterations, used-in-this-pass, a flow driver owns the count). The
// payment driver counts one iteration per WINNING round itself; the offer
// walks count one per consumed pool slice, which is what an iteration is for
// offer crossing — but those same walks run the payment's book hops, so
// they must not count while a driver owns the flow.
// Finding 131 (#106734485 83E5899A): a pool turn's OVERSHOOT — the output
// beyond the hop's want when the fill was input-clamped. rippled's forward
// pass hands a step's whole product to the next step (`BookStep::fwdImp`
// consumes by input; the reverse cache reinstates the reverse amounts only
// when `limitStepOut(cache.out)` lands exactly on the forward input, which
// a curve never does), so the excess rides the carry into the next hop's
// pool. The driver reads it after each walk; the sender's line cannot be
// differenced for it when the intermediate rides through in flight.
thread_local! {
    static FWD_EXCESS: std::cell::Cell<Me> = const { std::cell::Cell::new((0, 0)) };
}
pub(crate) fn add_fwd_excess(x: Me) {
    if x.0 == 0 {
        return;
    }
    FWD_EXCESS.with(|c| c.set(n_add(c.get(), x, Rnd::Near)));
}
pub(crate) fn take_fwd_excess() -> Me {
    FWD_EXCESS.with(|c| c.replace((0, 0)))
}
// Finding 218: whether a fill clamped its input to the budget — rippled's
// strand is "limiting" when the reverse pass asks more input than the strand
// has, and only then does `flow()` run a forward pass from that step. The
// driver reads it after hop 0's walk.
thread_local! {
    static IN_LIMITED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
pub(crate) fn mark_in_limited() {
    IN_LIMITED.with(|c| c.set(true));
}
// Finding 339: the pool WON this iteration's turn (its anchored offer was
// the tip) and the sized slice was then "Path rejected by limitQuality"
// (StrandFlow.h:721-732). rippled's iteration yields no best path and the
// flow BREAKS — the CLOB offer behind the pool is never reached, this
// iteration or later. The walker reads this after a declined turn and ends.
thread_local! {
    static TURN_REJECTED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
pub(crate) fn mark_turn_rejected() {
    TURN_REJECTED.with(|c| c.set(true));
}
pub(crate) fn take_turn_rejected() -> bool {
    TURN_REJECTED.with(|c| c.replace(false))
}
pub(crate) fn take_in_limited() -> bool {
    IN_LIMITED.with(|c| c.replace(false))
}
// Whether the strand driver already trimmed this pass's remaining OUT to the
// limit-quality solve (`adjustedRemOut`, StrandFlow.h:664-672) — set per
// strand try by the payment driver, read by the pool judge so a request it
// finds ALREADY at the solve's size still counts as adjusted. Finding 223.
thread_local! {
    static REM_OUT_TRIMMED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
pub(crate) fn set_rem_out_trimmed(v: bool) {
    REM_OUT_TRIMMED.with(|c| c.set(v));
}
fn rem_out_trimmed() -> bool {
    REM_OUT_TRIMMED.with(|c| c.get())
}
// The GROSS input the driver carried into the current hop (before the
// in-side transfer rate netted it) — `remainingIn` as `BookStep::fwdImp`
// sees it. `None` for a hop fed by the payment's own spend.
thread_local! {
    static FWD_GROSS_IN: std::cell::Cell<Option<Me>> = const { std::cell::Cell::new(None) };
}
pub(crate) fn set_fwd_gross_in(g: Option<Me>) {
    FWD_GROSS_IN.with(|c| c.set(g));
}
thread_local! {
    // Finding 147: whether the pool being consumed is the strand's FIRST book
    // step — fed by the sender's own spend. The tiny-sliver sweep below models
    // `BookStep::fwdImp` consuming the WHOLE product a previous step handed
    // it; the first step's forward input is not a product but the reverse
    // pass's own answer (`limitStepOut` → `swapAssetOut(want)`, already the
    // exact in), so nothing is swept and the unspent sliver stays with the
    // sender.
    static FWD_FIRST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
thread_local! {
    // The walk is sizing the payment SENDER's own SendMax hop (hop 0): the
    // only payment hop whose taker line rippled's DirectStep bounds
    // (finding 169b). Later hops spend a carry the hop chain parks on the
    // sender's line (finding 98), which rippled never touches.
    static SENDER_HOP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
thread_local! {
    /// Finding 285/287: does the strand's input cap come from the sender's
    /// FUNDS (so rippled's flow iterates again — SendMax not yet spent — and
    /// the next rev pass steps the book) or from SendMax itself (the flow
    /// ends)? Set by the payment driver per strand pass.
    static FLOW_FUNDS_BOUND: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
thread_local! {
    /// Finding 290: whether the LAST pool offer `consume` generated was
    /// `changeSpotPriceQuality`'s — priced at the CLOB tip's quality
    /// (`execOffer`'s `*ofrQ != offer.quality()` then admits the tip) —
    /// as opposed to the spot-priced maxOffer / limit-anchored offer.
    static POOL_OFFER_AT_TIP: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
/// Finding 290 (second half): would the pool hand `getOffer` an offer on
/// its CURRENT balances against the CLOB quality `clob`? This decides what
/// the NEXT flow iteration's rev pass does at this level: with an AMM
/// offer, `tryAMM` executes it and `execOffer(tip)` then fails the
/// same-quality test — the pass ends at the pool and the stream never
/// steps; with none ("changeSpotPrice calc failed", or a maxOffer no
/// better than the tip), the CLOB tip is consumed by the want and the
/// stream steps past it, reaping what it finds (finding 285's specimen).
pub(crate) fn pool_would_offer_again(sandbox: &Sandbox, amm: &Amm, pays_leg: &Leg, gets_leg: &Leg, clob: u64) -> bool {
    if amm_ctx_exhausted() {
        return false;
    }
    let spot = spot_upper_bound(sandbox, amm, pays_leg, gets_leg);
    if spot == 0 || spot >= clob {
        return false; // "higher clob quality"
    }
    // `withinRelativeDistance(spotPriceQ, clobQuality, Number(1, -7))`:
    // (worse.rate − better.rate) / worse.rate < 1e-7 — the spot (better,
    // smaller rate) against the tip.
    {
        let (rs, rb) = (decode_rate(spot), decode_rate(clob));
        let diff = n_sub(rb, rs, Rnd::Near);
        let rel = n_div(diff, rb, Rnd::Near);
        if n_cmp(rel, (1_000_000_000_000_000, -22)) == Ordering::Less {
            return false;
        }
    }
    // `anchored_slice` carries the fixAMMv1_2 maxOffer fallback itself, and
    // withholds it when the anchored offer came out empty.
    anchored_slice(sandbox, amm, pays_leg, gets_leg, clob).is_some()
}

pub(crate) fn set_pool_offer_at_tip(t: bool) {
    POOL_OFFER_AT_TIP.with(|c| c.set(t));
}
pub(crate) fn pool_offer_at_tip() -> bool {
    POOL_OFFER_AT_TIP.with(|c| c.get())
}
pub(crate) fn set_flow_funds_bound(t: bool) {
    FLOW_FUNDS_BOUND.with(|c| c.set(t));
}
pub(crate) fn flow_funds_bound() -> bool {
    FLOW_FUNDS_BOUND.with(|c| c.get())
}
pub(crate) fn set_sender_hop(t: bool) {
    SENDER_HOP.with(|c| c.set(t));
}
pub(crate) fn sender_hop() -> bool {
    SENDER_HOP.with(|c| c.get())
}
pub(crate) fn set_fwd_first(t: bool) {
    FWD_FIRST.with(|c| c.set(t));
}
fn fwd_first() -> bool {
    FWD_FIRST.with(|c| c.get())
}
fn fwd_gross_in() -> Option<Me> {
    FWD_GROSS_IN.with(|c| c.get())
}
thread_local! {
    static AMM_CTX: std::cell::Cell<(u32, bool, bool)> =
        const { std::cell::Cell::new((0, false, false)) };
}
pub(crate) fn amm_ctx_reset() {
    AMM_CTX.with(|c| c.set((0, false, false)));
    // Finding 134: the remembered owner counts live only inside a flow.
    ox::owner_count_epoch_start();
}

/// Every thread-local of the pool walk, cleared (see `offer::thread_state_reset`).
pub(crate) fn thread_state_reset() {
    TURN_REJECTED.with(|c| c.set(false));
    FWD_EXCESS.with(|c| c.set((0, 0)));
    IN_LIMITED.with(|c| c.set(false));
    REM_OUT_TRIMMED.with(|c| c.set(false));
    FWD_GROSS_IN.with(|c| c.set(None));
    FWD_FIRST.with(|c| c.set(false));
    SENDER_HOP.with(|c| c.set(false));
    FLOW_FUNDS_BOUND.with(|c| c.set(false));
    POOL_OFFER_AT_TIP.with(|c| c.set(false));
    AMM_USE_SEQ.with(|c| c.set(0));
    amm_ctx_reset();
}
pub(crate) fn amm_ctx_iters() -> u32 {
    AMM_CTX.with(|c| c.get().0)
}
pub(crate) fn amm_ctx_exhausted() -> bool {
    amm_ctx_iters() >= MAX_AMM_ITERS
}
/// A strand driver (the payment round loop) owns the iteration count.
pub(crate) fn amm_ctx_driver_owned(owned: bool) {
    AMM_CTX.with(|c| {
        let (i, u, _) = c.get();
        c.set((i, u, owned));
    });
}
/// `ammContext.clear()` — before each strand execution.
pub(crate) fn amm_ctx_clear_used() {
    AMM_CTX.with(|c| {
        let (i, _, o) = c.get();
        c.set((i, false, o));
    });
}
/// `setAMMUsed()` — a pool moved value in the current pass.
pub(crate) fn amm_ctx_mark_used() {
    AMM_CTX.with(|c| {
        let (i, _, o) = c.get();
        c.set((i, true, o));
    });
    AMM_USE_SEQ.with(|c| c.set(c.get().wrapping_add(1)));
}

thread_local! {
    /// Counts every pool consumption on this thread. The `used` flag above
    /// is strand-wide; a hop that needs to know whether ITS OWN walk took
    /// the pool compares this before and after (finding 311).
    static AMM_USE_SEQ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}
pub(crate) fn amm_use_seq() -> u64 {
    AMM_USE_SEQ.with(|c| c.get())
}
/// `ammContext.update()` — once per winning driver iteration.
pub(crate) fn amm_ctx_update() {
    AMM_CTX.with(|c| {
        let (i, u, o) = c.get();
        c.set((if u { i + 1 } else { i }, false, o));
    });
}
/// An offer walk consumed a pool slice: that IS an iteration when the walk
/// is the flow (offer crossing); under a strand driver it is only "used".
pub(crate) fn amm_ctx_walk_iteration() {
    amm_ctx_mark_used();
    if !AMM_CTX.with(|c| c.get().2) {
        amm_ctx_update();
    }
}
/// Scopes the counter to one transaction: fresh on entry, cleared on exit.
pub(crate) struct AmmCtxGuard;
impl AmmCtxGuard {
    pub(crate) fn new() -> Self {
        amm_ctx_reset();
        AmmCtxGuard
    }
}
impl Drop for AmmCtxGuard {
    fn drop(&mut self) {
        amm_ctx_reset();
    }
}

const LO: u128 = 1_000_000_000_000_000; // 1e15
const HI: u128 = 10_000_000_000_000_000; // 1e16
const N_ONE: Me = (LO, -15);
const N_TWO: Me = (2 * LO, -15);
const N_FOUR: Me = (4 * LO, -15);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Rnd {
    Down,
    Up,
    Near,
}

/// Correctly round an unnormalized positive (mantissa, exponent) to 16
/// significant digits. `sticky` marks value already shifted off (the true
/// value lies strictly between the mantissa and its successor).
pub(crate) fn round16(m: u128, e: i32, sticky: bool, rnd: Rnd) -> Me {
    if m == 0 {
        return (0, 0);
    }
    let mut shift = 0u32;
    let mut t = m;
    while t >= HI {
        t /= 10;
        shift += 1;
    }
    let (mut q, mut e) = if shift > 0 {
        let d = 10u128.pow(shift);
        let q0 = m / d;
        let r = m % d;
        let up = match rnd {
            Rnd::Down => false,
            Rnd::Up => r > 0 || sticky,
            Rnd::Near => {
                let twice = r.saturating_mul(2);
                twice > d || (twice == d && (sticky || q0 & 1 == 1))
            }
        };
        (q0 + up as u128, e + shift as i32)
    } else if sticky && rnd == Rnd::Up {
        (m + 1, e)
    } else {
        (m, e)
    };
    if q >= HI {
        q /= 10;
        e += 1;
    }
    while q < LO {
        q *= 10;
        e -= 1;
    }
    (q, e)
}

/// A value as an IOU amount's sixteen digits, at nearest: `n_norm` at the
/// Small scale, and the same sixteen digits at Large330, where `n_norm`
/// keeps a Number's nineteen.
pub(crate) fn n_norm_pub(x: Me) -> Me {
    round16(x.0, x.1, false, Rnd::Near)
}

fn n_norm(x: Me) -> Me {
    if large_scale() {
        return number_me(Number::from_parts(false, x.0, x.1, Rounding::ToNearest));
    }
    round16(x.0, x.1, false, Rnd::Near)
}

/// Whether `Number` runs at the 19-digit Large330 scale on this thread
/// (`tx::number::mantissa_scale`; SingleAssetVault or LendingProtocol
/// enabled, Rules.cpp:35-74).
///
/// The `n_*` helpers below are rippled's `Number` operations on unsigned
/// `Me` pairs. At the Small scale they are the hand-written 16-digit
/// arithmetic this file has always had, untouched. At Large330 each one goes
/// through `tx::number` and hands back the Number's own mantissa and
/// exponent, so a chain of `n_*` calls carries nineteen digits from one
/// operation to the next exactly as a rippled formula carries its `Number`
/// intermediates — and the value becomes a 16-digit amount only where
/// rippled builds an STAmount: [`to_amount`].
fn large_scale() -> bool {
    crate::tx::number::mantissa_scale() != crate::tx::number::MantissaScale::Small
}

/// A `Me` as a non-negative `Number` at the thread's scale, built under `mode`.
fn me_number(x: Me, mode: Rounding) -> Result<Number, NumberError> {
    Number::from_parts(false, x.0, x.1, mode)
}

/// A non-negative `Number` result as a `Me` holding its internal mantissa
/// and exponent; zero for a negative value, a zero or a throw (the unsigned
/// helpers clamp, their callers carrying the signs).
fn number_me(r: Result<Number, NumberError>) -> Me {
    match r {
        Ok(n) if !n.negative && !n.is_zero() => (n.mantissa as u128, n.exponent),
        _ => (0, 0),
    }
}

pub(crate) fn n_cmp(a: Me, b: Me) -> Ordering {
    let a = n_norm(a);
    let b = n_norm(b);
    if a.0 == 0 || b.0 == 0 {
        return a.0.cmp(&b.0);
    }
    match a.1.cmp(&b.1) {
        Ordering::Equal => a.0.cmp(&b.0),
        o => o,
    }
}

pub(crate) fn n_mul(a: Me, b: Me, rnd: Rnd) -> Me {
    if a.0 == 0 || b.0 == 0 {
        return (0, 0);
    }
    if large_scale() {
        let mode = rounding(rnd);
        return number_me(me_number(a, mode).and_then(|x| me_number(b, mode).and_then(|y| x.mul(y, mode))));
    }
    let a = n_norm(a);
    let b = n_norm(b);
    round16(a.0 * b.0, a.1 + b.1, false, rnd)
}

/// rippled `power(Number const& f, unsigned n)` — recursive square-and-
/// multiply, one Number rounding per multiplication, in ITS operation
/// order (the sequence decides the 16th digit; AMMBid's slot pricing runs
/// power(fractionUsed, 60)).
pub(crate) fn n_pow(f: Me, n: u32) -> Me {
    if n == 0 {
        return (1, 0);
    }
    if n == 1 {
        return f;
    }
    let mut r = n_pow(f, n / 2);
    r = n_mul(r, r, Rnd::Near);
    if n % 2 != 0 {
        r = n_mul(r, f, Rnd::Near);
    }
    r
}

pub(crate) fn n_div(a: Me, b: Me, rnd: Rnd) -> Me {
    if a.0 == 0 || b.0 == 0 {
        return (0, 0);
    }
    if large_scale() {
        // `Number::operator/=` with its Large stages 2 and 3 (Number.cpp:1292-1354).
        let mode = rounding(rnd);
        return number_me(me_number(a, mode).and_then(|x| me_number(b, mode).and_then(|y| x.div(y, mode))));
    }
    let a = n_norm(a);
    let b = n_norm(b);
    let num = a.0 * 100_000_000_000_000_000u128; // ×1e17 ≤ 1e33, fits u128
    let q = num / b.0;
    // ⚠ The division REMAINDER IS DISCARDED, not carried as a sticky bit.
    // `Number::operator/=` scales by 10^17 and integer-divides exactly as this
    // does, but for the SMALL (16-digit) mantissa scale — the one mainnet runs,
    // see the amendment check in [the resume memo] — it takes `zm = numerator /
    // dm` and leaves `dropped = false`. Stages 2 and 3, which would recover the
    // remainder and feed it to the Guard, are gated on
    // `range.scale != MantissaScale::Small` and never execute. Only the digits
    // dropped while normalising into range reach the rounding.
    //
    // Feeding the remainder in instead rounds UP on quotients rippled leaves
    // alone. Caught by instrumenting `swapAssetOut` in the FFI shim on
    // #105916476 5F89F8E5: identical inputs, and rippled reports
    //   numerator=502924504664754.8 denom=5960396041 ratio=84377.69926784548
    // where the exact quotient is 84377.699267845480404… — its 17-digit
    // quotient is 84377699267845480, normalising drops one '0' with NO sticky,
    // so Upward does not increment. We produced …549 and the whole swap came
    // out 1.0045e-11 high.
    round16(q, a.1 - b.1 - 17, false, rnd)
}

/// STAmount::divide — the getRate recipe, which is what every ENCODED rate
/// (BookDirectory qualities, `Quality::rate()`, the synthetic AMM offer's
/// pricing rate) is built from: 17-digit integer quotient, +5, truncate to
/// 16 — i.e. round-HALF-UP at the 16th digit. This is NOT Number division
/// (`n_div`, remainder-discarding) and NOT a ceiling.
///
/// Finding 47 (#106674439 iter 12) is the arbitration: exact rate
/// 1.0038726967802571916…e-7 — half-up gives …257 (rippled: mulRoundStrict
/// of it lands in=24.36214613632559), a ceiling gives …258 (ours landed
/// …61, +2e-14 on the sender's line). The earlier #106455151 calibration
/// could not distinguish the two: half-up equals ceil whenever the dropped
/// tail is at or above half, which it was there.
pub(crate) fn n_div_rate(a: Me, b: Me) -> Me {
    if a.0 == 0 || b.0 == 0 {
        return (0, 0);
    }
    // STAmount operands: sixteen digits whatever Number's scale.
    let a = round16(a.0, a.1, false, Rnd::Near);
    let b = round16(b.0, b.1, false, Rnd::Near);
    let num = a.0 * 100_000_000_000_000_000u128; // ×1e17 ≤ 1e33, fits u128
    let q = num / b.0 + 5;
    // Finding 129 (#106736593 3D845265, #106734110 790B4EA7 — r9Vf7UMf's
    // MXR→PLX pool payments): `divide` hands the constructor
    // `muldiv(num, 1e17, den) + 5` at offset −17 — the +5 is the legacy
    // half-up at the EIGHTEENTH digit — and `STAmount::canonicalize` is
    // `*this = iou()` since fixUniversalNumber: an IOUAmount, i.e. Number,
    // which normalizes the 17-/18-digit mantissa to sixteen at to_nearest.
    // The fib slice 0.499490147013714 / 3931.92254433 divides to
    // 127034584578478051|29…: +5 → …8056, nearest → …781; the old
    // /10-then-truncate said …780, and the SendMax-limited fill priced at
    // …780 delivered 2202.269692049335 where mainnet's is …333.
    round16(q, a.1 - b.1 - 17, false, Rnd::Near)
}

fn rounding(rnd: Rnd) -> crate::tx::number::Rounding {
    use crate::tx::number::Rounding;
    match rnd {
        Rnd::Near => Rounding::ToNearest,
        Rnd::Down => Rounding::Downward,
        Rnd::Up => Rounding::Upward,
    }
}

/// `Number + Number` under `rnd` — `tx::number`, rippled's operator ported
/// line for line (the guard alignment, not exact-then-round: the two agree
/// on every one of 20,000 fuzzed additions per mode, and differ on 6% of
/// subtractions rounding down — see `n_sub`).
pub(crate) fn n_add(a: Me, b: Me, rnd: Rnd) -> Me {
    use crate::tx::number::Number;
    let mode = rounding(rnd);
    let (Ok(x), Ok(y)) = (Number::from_parts(false, a.0, a.1, mode), Number::from_parts(false, b.0, b.1, mode)) else {
        return (0, 0);
    };
    // The Number's own mantissa and exponent: sixteen digits at the Small
    // scale, nineteen at Large330 (see `large_scale`).
    match x.add(y, mode) {
        Ok(r) => (r.mantissa as u128, r.exponent),
        Err(_) => (0, 0),
    }
}

/// a − b through `Number`, clamped to zero when b ≥ a (callers treat zero as
/// "nothing left"). rippled's subtraction borrows the dropped digits back
/// one at a time and never re-rounds across the 1e15 cusp: `1e15 − ε`
/// rounding down is `9999999999999990e-1`, and a subtrahend more than sixteen
/// digits below the minuend cannot borrow at all. The track-1 fuzz
/// (2026-09-14) found the exact model 1,277 / 115 / 91 cases out of 20,000
/// from libxrpl under down / nearest / up; the port is identical.
pub(crate) fn n_sub(a: Me, b: Me, rnd: Rnd) -> Me {
    use crate::tx::number::Number;
    let mode = rounding(rnd);
    let (Ok(x), Ok(y)) = (Number::from_parts(false, a.0, a.1, mode), Number::from_parts(false, b.0, b.1, mode)) else {
        return (0, 0);
    };
    match x.sub(y, mode) {
        Ok(r) if r.negative || r.is_zero() => (0, 0),
        Ok(r) => (r.mantissa as u128, r.exponent),
        Err(_) => (0, 0),
    }
}

fn isqrt(n: u128) -> u128 {
    if n == 0 {
        return 0;
    }
    let mut x = (n as f64).sqrt() as u128 + 2;
    loop {
        let y = (x + n / x) / 2;
        if y >= x {
            break;
        }
        x = y;
    }
    while x * x > n {
        x -= 1;
    }
    while (x + 1) * (x + 1) <= n {
        x += 1;
    }
    x
}

/// Correctly rounded (to nearest) square root.
pub(crate) fn n_sqrt(x: Me) -> Me {
    n_sqrt_rnd(x, Rnd::Near)
}

/// rippled `ammLPTokens` (AMMHelpers.cpp): what a pool of (`a`, `b`) is worth
/// in LP tokens — `root2(a * b)`, upholding the AMM invariant
/// `sqrt(asset1 * asset2) >= LPTokensBalance`. fixAMMv1_3 runs the WHOLE
/// computation under `RoundingMode::Downward` (a `NumberRoundModeGuard` over
/// both the product and the root), so the invariant can never be broken by a
/// rounding-up.
///
/// ⚠ **XRP counts in DROPS here.** #105666951 `07DC0E81` pairs 100 XRC with
/// `"10000000"` drops and mainnet mints `sqrt(100 * 10000000) = sqrt(1e9) =
/// 31622.77660168379` — reading that side as 10 XRP gives 31.6, off by 1000x.
pub(crate) fn amm_lp_tokens(a: Me, b: Me) -> Me {
    // `toSTAmount(lptIssue, tokens)` inside the Downward guard
    // (AMMHelpers.cpp:43-52): at Large330 the root's nineteen digits round
    // down to the LP token amount's sixteen.
    st_iou(n_sqrt_rnd(n_mul(a, b, Rnd::Down), Rnd::Down), Rnd::Down)
}

/// rippled `kLPTokenFloorDivisor` (AMMCore.h:27-29 at 3.5.0; 291be0270): "A bid can't leave the LPToken balance
/// below sqrt(amount * amount2) / this divisor. At AMM creation the LPToken balance equals sqrt(amount * amount2)."
pub(crate) const LP_TOKEN_FLOOR_DIVISOR: u128 = 10_000;

/// fixCleanup3_5_0's `checkLPTokenFloor` comparison (AMMHelpers.cpp:444-467 at 3.5.0; 291be0270), on the pool's
/// holdings `amount`/`amount2` (`ammPoolHolds`, freeze and auth ignored): "newLPTokenBalance >= sqrt(amount *
/// amount2) / kLPTokenFloorDivisor, compared squared to avoid the square root". Three `Number` products at the
/// ambient nearest rounding (STAmount converts to `Number` implicitly; no STAmount operator*), at the ledger's
/// mantissa scale — `floorScaled = Number{newLPTokenBalance} * 10000`, then `amount * amount2` against
/// `floorScaled * floorScaled` — and a STRICT greater-than: true (tecAMM_FAILED) when the pool's product exceeds
/// the scaled floor squared. XRP counts in drops, as in [`amm_lp_tokens`].
///
/// The one helper both callers of rippled's share: AMMBid's burn check (P10, `tx::amm`) and ValidAMM's AMMBid arm
/// (P11, `ledger::invariants::amm_nft`, on the post-transaction view).
pub(crate) fn lp_token_floor_breached(amount: Me, amount2: Me, new_lpt: Me) -> bool {
    let floor_scaled = n_mul(new_lpt, (LP_TOKEN_FLOOR_DIVISOR, 0), Rnd::Near);
    n_cmp(n_mul(amount, amount2, Rnd::Near), n_mul(floor_scaled, floor_scaled, Rnd::Near)) == Ordering::Greater
}

fn n_sqrt_rnd(x: Me, rnd: Rnd) -> Me {
    // rippled's `root2` is a NEWTON ITERATION CARRIED OUT IN 16-DIGIT `Number`
    // ARITHMETIC (Number.cpp), not a correctly-rounded square root:
    //
    //   e = exponent + mantissaLog + 1, forced EVEN;  f = x / 10^e  (in [0.01,1))
    //   r = ((-60*f + 144)*f + 18) / 105            <- quadratic curve fit
    //   do { rm2 = rm1; rm1 = r; r = (r + f/r)/2; }
    //   while (r != rm1 && r != rm2);               <- fixed point OR 2-cycle
    //   return r * 10^(e/2)
    //
    // Every step rounds to 16 digits, so the fixed point sits a few ulps off
    // the true root. Computing an exact integer sqrt instead is MORE accurate
    // and therefore wrong for parity — the same "mirror it, do not improve it"
    // as the division remainder in `n_div`.
    //
    // ⚠ The iteration runs at the AMBIENT rounding mode, which the caller's
    // guard sets — `ammLPTokens` wraps root2 in Downward, `changeSpotPriceQuality`
    // in ToNearest — so `rnd` is threaded through every internal op, not just
    // applied at the end.
    //
    // Found by instrumenting `ammAssetIn` in the FFI shim on #105828322: every
    // input matched rippled to the digit (a, b, c all identical) and only
    // `frac` diverged — 0.002958463466754434 against 0.002958463466754935 —
    // which localised it to `solveQuadraticEq`'s root2.
    if x.0 == 0 {
        return (0, 0);
    }
    if large_scale() {
        // `root2` itself (Number.cpp:1610-1653), at nineteen digits under the ambient mode.
        let mode = rounding(rnd);
        return number_me(me_number(x, mode).and_then(|f| f.root2(mode)));
    }
    let f0 = n_norm(x);
    let mut e = f0.1 + 16; // exponent + mantissaLog(15) + 1
    if e % 2 != 0 {
        e += 1;
    }
    let f: Me = (f0.0, f0.1 - e);
    // ((-60 f + 144) f + 18) / 105
    let u = n_sub((144, 0), n_mul((60, 0), f, rnd), rnd);
    let v = n_add(n_mul(u, f, rnd), (18, 0), rnd);
    let mut r = n_div(v, (105, 0), rnd);
    if r.0 == 0 {
        return (0, 0);
    }
    let mut rm1: Me = (0, 0);
    let mut rm2: Me;
    // The C++ loop is do/while, and its guard is `r != rm1 && r != rm2` — it
    // halts on a fixed point OR on a two-cycle (the "bouncing" its comment
    // names). The bound is a safety net; it converges in a handful of steps.
    for _ in 0..64 {
        rm2 = rm1;
        rm1 = r;
        r = n_div(n_add(r, n_div(f, r, rnd), rnd), N_TWO, rnd);
        if r.0 == 0 {
            return (0, 0);
        }
        if n_cmp(r, rm1) == Ordering::Equal || n_cmp(r, rm2) == Ordering::Equal {
            break;
        }
    }
    (r.0, r.1 + e / 2)
}

/// tfee basis points → fee fraction (exact in decimal, mode-independent).
pub(crate) fn fee_n(tfee: u16) -> Me {
    if tfee == 0 {
        return (0, 0);
    }
    n_norm((tfee as u128, -5))
}

/// `feeMultHalf` — half the trading fee is charged on a single-asset deposit,
/// because only the half that crosses the pool pays it.
fn fee_half_n(tfee: u16) -> Me {
    n_div(fee_n(tfee), N_TWO, Rnd::Near)
}

/// rippled `lpTokensOut` (AMMHelpers.cpp, "Equation 3") — the LP tokens minted
/// by a SINGLE-ASSET deposit of `deposit` into a pool holding `balance` of that
/// asset, against `lpt` outstanding:
///
/// ```text
/// f1 = 1 - tfee/100000
/// f2 = (1 - tfee/200000) / f1
/// r  = deposit / balance
/// c  = sqrt(f2^2 + r/f1) - f2
/// t  = lpt * (r - c) / (1 + c)
/// ```
///
/// Only the final multiply is directed — fixAMMv1_3 does it Downward, commented
/// "minimize tokens out"; every intermediate runs at the ambient ToNearest.
/// ⚠ The doc comment ABOVE the function in rippled writes the root as
/// `sqrt(f2**2 - b/(B*f1))`; the CODE adds. Trust the code — with a minus the
/// root goes imaginary for any real deposit.
///
/// Pinned to mainnet #105719563 `98A6B1C4`: 4435 PLX into a 1793413.846406219
/// pool at fee 250 against 152935.7034799657 LPT mints 188.7469143481687.
pub(crate) fn lp_tokens_out(balance: Me, deposit: Me, lpt: Me, tfee: u16) -> Me {
    if balance.0 == 0 || deposit.0 == 0 || lpt.0 == 0 {
        return (0, 0);
    }
    let f1 = n_sub(N_ONE, fee_n(tfee), Rnd::Near);
    if f1.0 == 0 {
        return (0, 0);
    }
    let f2 = n_div(n_sub(N_ONE, fee_half_n(tfee), Rnd::Near), f1, Rnd::Near);
    let r = n_div(deposit, balance, Rnd::Near);
    let under = n_add(n_mul(f2, f2, Rnd::Near), n_div(r, f1, Rnd::Near), Rnd::Near);
    let c = n_sub(n_sqrt(under), f2, Rnd::Near);
    let num = n_sub(r, c, Rnd::Near);
    if num.0 == 0 {
        return (0, 0);
    }
    // `multiply(lptAMMBalance, frac, Downward)` (AMMHelpers.cpp:78, 292-298):
    // the product and its `toSTAmount` under one Downward guard.
    st_iou(n_mul(lpt, n_div(num, n_add(N_ONE, c, Rnd::Near), Rnd::Near), Rnd::Down), Rnd::Down)
}

/// rippled `ammAssetIn` (AMMHelpers.cpp, "Equation 4") — the single-asset
/// deposit that mints exactly `lp_tokens`, i.e. Equation 3 solved for the
/// asset:
///
/// ```text
/// f1 = 1 - tfee/100000,  f2 = (1 - tfee/200000)/f1
/// t1 = lp_tokens/lpt,  t2 = 1 + t1,  d = f2 - t1/t2
/// a  = 1/t2^2,  b = 2d/t2 - 1/f1,  c = d^2 - f2^2
/// frac = (-b + sqrt(b^2 - 4ac)) / (2a)          (solveQuadraticEq)
/// in   = multiply(balance, frac, UPWARD)        ("maximize deposit")
/// ```
///
/// ⚠ `c` is NEGATIVE in every real regime (d < f2), so `-4ac` ADDS to the
/// discriminant; `b` is positive, so the root is `sqrt(D) - b` — a cancellation
/// of two ~1.0 values down to ~3e-4. rippled cancels identically, so mirroring
/// it is the point; do not "improve" it algebraically.
/// Signs are tracked explicitly because `Me` is unsigned.
pub(crate) fn amm_asset_in(balance: Me, lpt: Me, lp_tokens: Me, tfee: u16, xrp: bool) -> Option<Me> {
    if balance.0 == 0 || lpt.0 == 0 || lp_tokens.0 == 0 {
        return None;
    }
    let f1 = n_sub(N_ONE, fee_n(tfee), Rnd::Near);
    if f1.0 == 0 {
        return None;
    }
    let f2 = n_div(n_sub(N_ONE, fee_half_n(tfee), Rnd::Near), f1, Rnd::Near);
    let t1 = n_div(lp_tokens, lpt, Rnd::Near);
    let t2 = n_add(N_ONE, t1, Rnd::Near);
    let t1t2 = n_div(t1, t2, Rnd::Near);
    let (d, d_neg) = match n_cmp(f2, t1t2) {
        Ordering::Less => (n_sub(t1t2, f2, Rnd::Near), true),
        _ => (n_sub(f2, t1t2, Rnd::Near), false),
    };
    let a = n_div(N_ONE, n_mul(t2, t2, Rnd::Near), Rnd::Near);
    if a.0 == 0 {
        return None;
    }
    // b = 2d/t2 - 1/f1
    let lhs = n_div(n_mul(N_TWO, d, Rnd::Near), t2, Rnd::Near);
    let rhs = n_div(N_ONE, f1, Rnd::Near);
    let (b, b_neg) = if d_neg {
        (n_add(lhs, rhs, Rnd::Near), true)
    } else {
        match n_cmp(lhs, rhs) {
            Ordering::Less => (n_sub(rhs, lhs, Rnd::Near), true),
            _ => (n_sub(lhs, rhs, Rnd::Near), false),
        }
    };
    // c = d^2 - f2^2
    let (d2, f22) = (n_mul(d, d, Rnd::Near), n_mul(f2, f2, Rnd::Near));
    let (c, c_neg) = match n_cmp(d2, f22) {
        Ordering::Less => (n_sub(f22, d2, Rnd::Near), true),
        _ => (n_sub(d2, f22, Rnd::Near), false),
    };
    // D = b^2 - 4ac
    let b2 = n_mul(b, b, Rnd::Near);
    let four_ac = n_mul(n_mul(N_FOUR, a, Rnd::Near), c, Rnd::Near);
    let disc = if c_neg {
        n_add(b2, four_ac, Rnd::Near)
    } else if n_cmp(b2, four_ac) == Ordering::Less {
        return None;
    } else {
        n_sub(b2, four_ac, Rnd::Near)
    };
    let root = n_sqrt(disc);
    let num = if b_neg {
        n_add(root, b, Rnd::Near)
    } else if n_cmp(root, b) != Ordering::Greater {
        return None;
    } else {
        n_sub(root, b, Rnd::Near)
    };
    let frac = n_div(num, n_mul(N_TWO, a, Rnd::Near), Rnd::Near);
    if frac.0 == 0 {
        return None;
    }
    Some(to_amount(n_mul(balance, frac, Rnd::Up), xrp, Rnd::Up))
}

/// rippled `adjustAssetInByTokens` (AMMHelpers.cpp) — a single-asset deposit
/// pays what the ADJUSTED tokens are actually worth, not what was asked for.
///
/// `ammAssetIn` rounds the asset UP, so it can land ABOVE the requested amount;
/// rippled's comment is literally "Rounding didn't work the right way". It then
/// pulls the request down by the overshoot, re-derives the tokens from that
/// smaller amount, and re-prices — returning `min(amount, assetAdj)`.
///
/// #105813899 `2C8C37F9` is the specimen: 396118 drops requested, mainnet
/// deposits **396117** and mints for that, which is why its LP credit is
/// 0.0651047 lower than a mint priced on the full 396118.
pub(crate) fn adjust_asset_in_by_tokens(
    balance: Me,
    amount: Me,
    lpt: Me,
    tokens: Me,
    tfee: u16,
    xrp: bool,
) -> (Me, Me) {
    let Some(mut asset_adj) = amm_asset_in(balance, lpt, tokens, tfee, xrp) else {
        return (tokens, amount);
    };
    let mut tokens_adj = tokens;
    if n_cmp(asset_adj, amount) == Ordering::Greater {
        // rippled (AMMHelpers.cpp adjustAssetInByTokens, fixAMMv1_3):
        //     adjAmount = amount - (assetAdj - amount);
        //     t         = lpTokensOut(balance, adjAmount, lptAMMBalance, tfee);
        //     tokensAdj = adjustLPTokens(lptAMMBalance, t, IsDeposit::Yes);
        // and the caller refuses `tokensAdj == 0` with tecAMM_INVALID_TOKENS
        // (a negative one dies the same way in deposit(): "adjusted tokens
        // zero"). So a deposit whose rounded-up asset-in overshoots by as much
        // as it is worth — the adjusted amount reaching zero, or the tokens
        // it buys rounding to zero — yields NO tokens: the answer is the
        // refusal, not the unadjusted grant.
        //
        // Finding 108 (#106724081 8DC704493796): a tfSingleAsset deposit of
        // ONE drop into the XRP/SPY pool (23,896,311.69 LP tokens). The drop
        // is worth 0.00117353 LP tokens, ammAssetIn for those rounds up to
        // 2 drops, the adjusted amount is 0, and mainnet answers
        // tecAMM_INVALID_TOKENS, fee only. We bailed out with the original
        // tokens and minted them.
        // `amount - (assetAdj - amount)` on STAmounts (AMMHelpers.cpp:381).
        let over = st_amount(n_sub(asset_adj, amount, Rnd::Near), xrp, Rnd::Near);
        let adj_amount = st_amount(n_sub(amount, over, Rnd::Near), xrp, Rnd::Near);
        if adj_amount.0 == 0 {
            return ((0, 0), amount);
        }
        let t = adjust_lp_tokens(lpt, lp_tokens_out(balance, adj_amount, lpt, tfee), true);
        if t.0 == 0 {
            return ((0, 0), amount);
        }
        tokens_adj = t;
        match amm_asset_in(balance, lpt, tokens_adj, tfee, xrp) {
            Some(v) => asset_adj = v,
            None => return ((0, 0), amount),
        }
    }
    let deposited = match n_cmp(amount, asset_adj) {
        Ordering::Less => amount,
        _ => asset_adj,
    };
    (tokens_adj, deposited)
}

/// rippled `adjustAssetOutByTokens` (AMMHelpers.cpp) — the withdraw mirror of
/// `adjust_asset_in_by_tokens`. A single-asset withdrawal pays what the
/// ADJUSTED tokens are worth, not what was asked for.
///
/// `ammAssetOut` rounds the asset DOWN, but the retry still exists for the case
/// where it lands ABOVE the request: pull the request down by the overshoot,
/// re-derive the tokens from that smaller amount, re-price, and return
/// `min(amount, assetAdj)`.
pub(crate) fn adjust_asset_out_by_tokens(
    balance: Me,
    amount: Me,
    lpt: Me,
    tokens: Me,
    tfee: u16,
    xrp: bool,
) -> (Me, Me) {
    let Some(mut asset_adj) = amm_asset_out(balance, lpt, tokens, tfee, xrp) else {
        return (tokens, amount);
    };
    let mut tokens_adj = tokens;
    if n_cmp(asset_adj, amount) == Ordering::Greater {
        // `amount - (assetAdj - amount)` on STAmounts (AMMHelpers.cpp:405).
        let over = st_amount(n_sub(asset_adj, amount, Rnd::Near), xrp, Rnd::Near);
        let adj_amount = st_amount(n_sub(amount, over, Rnd::Near), xrp, Rnd::Near);
        if adj_amount.0 == 0 {
            return (tokens, amount);
        }
        let Some(t) = lp_tokens_in(balance, adj_amount, lpt, tfee) else {
            return (tokens, amount);
        };
        let t = adjust_lp_tokens(lpt, t, false);
        if t.0 == 0 {
            return (tokens, amount);
        }
        tokens_adj = t;
        match amm_asset_out(balance, lpt, tokens_adj, tfee, xrp) {
            Some(v) => asset_adj = v,
            None => return (tokens, amount),
        }
    }
    let out = match n_cmp(amount, asset_adj) {
        Ordering::Less => amount,
        _ => asset_adj,
    };
    (tokens_adj, out)
}

/// rippled `adjustLPTokens` (AMMHelpers.cpp), reached from `adjustLPTokensOut`
/// (AMMDeposit.cpp:623) on EVERY deposit path once fixAMMv1_3 is enabled:
///
/// ```text
/// (lptAMMBalance + tokens) - lptAMMBalance      both ops Downward
/// ```
///
/// "Force rounding downward to ensure adjusted tokens are less or equal to
/// requested tokens." The round trip quantizes the mint to the POOL BALANCE's
/// ulp, which is coarser than the token amount's own precision whenever the
/// pool is large.
///
/// ⚠ Do not go looking for this in `adjustAmountsByLPTokens` — that one RETURNS
/// EARLY under fixAMMv1_3, because the adjustment moved out to each call site.
///
/// #105666725 `4FAE75AC` is the specimen: Equation 3 yields 32.98772104121774
/// against a pool of 22752296.08014551 whose 16-digit ulp is 1e-8, so mainnet
/// credits exactly **32.98772104** and the LP trust line it creates stores that
/// — not the raw root.
pub(crate) fn adjust_lp_tokens(lpt: Me, tokens: Me, deposit: bool) -> Me {
    if lpt.0 == 0 || tokens.0 == 0 {
        return tokens;
    }
    // STAmount arithmetic under Downward (AMMHelpers.cpp:181-190): each sum
    // and difference is an LP token amount again (`st_iou`).
    if deposit {
        return st_iou(n_sub(st_iou(n_add(lpt, tokens, Rnd::Down), Rnd::Down), lpt, Rnd::Down), Rnd::Down);
    }
    // Withdraw is `(tokens - lptAMMBalance) + lptAMMBalance`, and that
    // intermediate is NEGATIVE. Downward means toward -inf, so it rounds the
    // intermediate's MAGNITUDE UP and the positive result back DOWN — which is
    // not what feeding both steps through an unsigned `n_sub` would do.
    match n_cmp(tokens, lpt) {
        Ordering::Less => st_iou(n_sub(lpt, st_iou(n_sub(lpt, tokens, Rnd::Up), Rnd::Up), Rnd::Down), Rnd::Down),
        _ => tokens,
    }
}

/// Deposit-direction shorthand.
pub(crate) fn adjust_lp_tokens_out(lpt: Me, tokens: Me) -> Me {
    adjust_lp_tokens(lpt, tokens, true)
}

pub(crate) fn to_amount(x: Me, xrp: bool, rnd: Rnd) -> Me {
    to_amount_ambient(x, xrp, rnd, rnd)
}

/// A non-zero IOU `Number` as rippled stores it in an `STAmount` /
/// `IOUAmount` under the ambient rounding mode `rnd` — the result of
/// `toSTAmount`, of `STAmount ± STAmount`, of `IOUAmount ± IOUAmount`. At the
/// Small scale the pair already is that amount and comes back as it is; at
/// Large330 its nineteen digits are rounded to sixteen.
pub(crate) fn st_iou(x: Me, rnd: Rnd) -> Me {
    if large_scale() {
        to_amount_ambient(x, false, rnd, rnd)
    } else {
        x
    }
}

/// [`st_iou`] for an amount that may be XRP: whole drops are left alone
/// (integer arithmetic on both sides).
pub(crate) fn st_amount(x: Me, xrp: bool, rnd: Rnd) -> Me {
    if xrp {
        x
    } else {
        st_iou(x, rnd)
    }
}

/// `toAmount<T>(asset, n, mode)` (AmountConversions.h:152-183) where the
/// caller's ambient rounding mode differs from `mode`: `toAmount` installs
/// `mode` for integral assets only (:155-157), so XRP converts under `rnd`
/// (`operator rep()`) and an IOU under `ambient` (`IOUAmount{Number}`). The
/// ambient mode only matters at Large330, where the IOU conversion rounds
/// nineteen digits to sixteen; at Small an IOU Number already has sixteen.
pub(crate) fn to_amount_ambient(x: Me, xrp: bool, rnd: Rnd, ambient: Rnd) -> Me {
    if x.0 == 0 {
        return (0, 0);
    }
    if !xrp {
        if large_scale() {
            // `IOUAmount{Number}` / `STAmount(asset, Number)`: nineteen digits
            // to an amount's sixteen (IOUAmount.cpp:28-37, STAmount.h:567-583).
            let mode = rounding(ambient);
            return match me_number(x, mode).and_then(|n| n.iou_parts(mode)) {
                Ok((false, m, e)) => (m as u128, e),
                _ => (0, 0),
            };
        }
        return n_norm(x);
    }
    // `XRPAmount{Number}` is `Number::operator rep()` (tx::number `to_drops`):
    // the fraction's digits go through the guard and the mode decides the
    // drop — above half up, an exact half to even under ToNearest (F74:
    // 2.5 drops is 2, not 3), Upward any remainder, Downward none. #105843839
    // C1F9FB1F: `limitOut` solves to 261170.9076568765 drops at nearest and
    // mainnet takes 261171 — very slightly worse than the taker's limit,
    // kept because `limitOut` did reduce the output, which arms the
    // `adjustedRemOut` 1e-7 forgiveness (one mechanism, not two).
    use crate::tx::number::Number;
    let mode = rounding(rnd);
    match Number::from_parts(false, x.0, x.1, mode).and_then(|n| n.to_drops(mode)) {
        Ok(d) => (d.unsigned_abs() as u128, 0),
        Err(_) => (0, 0),
    }
}

fn decode_rate(q: u64) -> Me {
    let m = q & 0x00FF_FFFF_FFFF_FFFF;
    let e = ((q >> 56) as i32) - 100;
    n_norm((m as u128, e))
}

/// rippled getRate (STAmount divide): truncating muldiv @1e17, +5, then one
/// banker's-rounding pass over the excess tail — identical to
/// `keylet::offer_quality` but on Me inputs. rate = pays/gets = in/out.
/// The fill's rate (in per out) as a Number — rippled Quality{out, in}.
fn rate_of_me_pair(inp: Me, out: Me) -> Me {
    n_div(inp, out, Rnd::Near)
}

/// [`rate_of`] for tests outside this module: rippled's `getRate` of `pays` over `gets`.
#[cfg(test)]
pub(crate) fn get_rate_pub(pays: Me, gets: Me) -> u64 {
    rate_of(pays, gets)
}

/// rippled `getRate(gets, pays)` (STAmount.cpp:425-446 at 3.5.0): the quotient is an STAmount, its exponent in
/// [-96, 80]; below that `divide` canonicalizes to zero ("offer is too good") and above it throws, and getRate answers
/// 0 either way: Quality(0), the best quality there is. Encoding such an exponent wrapped it instead (an AMM pool of
/// 1e-81 FOO against 1e20 BAR prices at 1e-101).
///
/// Both operands are taken as IOU amounts: sixteen digits at any scale ([`n_norm_pub`]). [`rate_of_legs`] with
/// neither side XRP, which is `keylet::rate_encode_native`'s computation on those sixteen digits.
pub(crate) fn rate_of(pays: Me, gets: Me) -> u64 {
    rate_of_legs(pays, gets, false, false)
}

/// rippled's `Quality{TAmounts<TIn, TOut>}`: `getRate(out, in)` on the STAmounts `toSTAmount` makes of the two sides
/// (Quality.h; getRate at STAmount.cpp:422-443 at 3.4.1, :425-446 at 3.5.0), `pays` the in side, `gets` the out side,
/// each flagged XRP or not. `keylet::rate_encode_native` is getRate's `divide` (STAmount.cpp:1220-1285 at 3.5.0, the
/// same as 3.4.1's while MPTokensV2 is off): an integral (XRP) operand is never scaled down, so drops at or past 1e16
/// keep all their digits, and a quotient at or past 2^63 wraps as the STAmount constructor reads it. An IOU side is
/// first an amount's sixteen digits ([`n_norm_pub`], a no-op on a ledger amount). 0 for a zero side, or where getRate
/// answers 0.
fn rate_of_legs(pays: Me, gets: Me, pays_xrp: bool, gets_xrp: bool) -> u64 {
    if pays.0 == 0 || gets.0 == 0 {
        return 0;
    }
    let side = |x: Me, xrp: bool| if xrp { x } else { n_norm_pub(x) };
    let (p, g) = (side(pays, pays_xrp), side(gets, gets_xrp));
    keylet::rate_encode_native(p.0, p.1, pays_xrp, g.0, g.1, gets_xrp).unwrap_or(0)
}

/// swapAssetIn (fixAMMv1_1): `out` released for `asset_in` paid into the pool.
pub(crate) fn swap_asset_in(pool_in: Me, pool_out: Me, asset_in: Me, tfee: u16, out_xrp: bool) -> Me {
    let num = n_mul(pool_in, pool_out, Rnd::Up);
    let omf = n_sub(N_ONE, fee_n(tfee), Rnd::Down);
    let eff = n_mul(asset_in, omf, Rnd::Down);
    let den = n_add(pool_in, eff, Rnd::Down);
    if den.0 == 0 {
        return (0, 0);
    }
    let ratio = n_div(num, den, Rnd::Up);
    let out = n_sub(pool_out, ratio, Rnd::Down);
    to_amount(out, out_xrp, Rnd::Down)
}

/// swapAssetOut (fixAMMv1_1): `in` required to take `asset_out` from the
/// pool. None when the request would drain the pool.
///
/// `pool.out - assetOut` is a difference of two AMOUNTS (`TOut - TOut`,
/// AMMHelpers.h:555-556), not of two Numbers: for an IOU it is
/// `IOUAmount::operator-=`, which is `IOUAmount{Number{a} + Number{-b}}`
/// (IOUAmount.cpp:70-84, :127-131) — the difference rounded to an amount's
/// sixteen digits under the Downward mode in force. At the Small scale the
/// Number already has sixteen; at Large330 its nineteen are cut here, before
/// the division. (`ratio - pool.in` and the other steps mix a Number in and
/// stay Numbers.) XRP amounts subtract as integers.
pub(crate) fn swap_asset_out(pool_in: Me, pool_out: Me, asset_out: Me, tfee: u16, in_xrp: bool, out_xrp: bool) -> Option<Me> {
    let num = n_mul(pool_in, pool_out, Rnd::Up);
    let den = n_sub(pool_out, asset_out, Rnd::Down);
    let den = if out_xrp { den } else { to_amount_ambient(den, false, Rnd::Down, Rnd::Down) };
    if den.0 == 0 {
        return None;
    }
    let ratio = n_div(num, den, Rnd::Up);
    let num2 = n_sub(ratio, pool_in, Rnd::Up);
    let omf = n_sub(N_ONE, fee_n(tfee), Rnd::Down);
    let swap_in = n_div(num2, omf, Rnd::Up);
    Some(to_amount(swap_in, in_xrp, Rnd::Up))
}

/// changeSpotPriceQuality (post-fixAMMv1_1): the offer (in, out) that moves
/// the pool spot quality down to `target` (getRate in/out). None when the
/// fee makes it ungeneratable.
/// LP tokens burned by a SINGLE-ASSET withdrawal of `withdraw` from a pool
/// holding `balance` of that asset, against `total_lp` outstanding.
///
/// rippled `lpTokensIn` (AMMHelpers.cpp), documented at
/// `AMMWithdraw::singleWithdraw` as `t = T*(c - sqrt(c^2 - 4R))/2`:
///     fr   = withdraw / balance
///     f1   = fee fraction
///     c    = fr*f1 + 2 - f1
///     frac = (c - sqrt(c^2 - 4*fr)) / 2
///     t    = lptAMMBalance * frac        — rounded UP under fixAMMv1_3
///                                          ("maximize tokens in")
/// Asset paid out when `lp_tokens` are redeemed against a single side of the
/// pool — rippled `ammAssetOut` (AMMHelpers.cpp), equation 8:
///     t1   = lpTokens / lptAMMBalance
///     frac = (t1^2 - t1*(2 - f)) / (t1*f - 1)
///     out  = assetBalance * frac      — rounded DOWN ("minimize withdraw")
///
/// Both numerator and denominator are NEGATIVE for t1 < 1 (t1^2 < t1*(2-f), and
/// t1*f < 1), so we work with magnitudes: our Me is unsigned and n_sub would
/// underflow on the signed form.
pub(crate) fn amm_asset_out(
    asset_balance: Me,
    total_lp: Me,
    lp_tokens: Me,
    tfee: u16,
    xrp: bool,
) -> Option<Me> {
    if total_lp.0 == 0 || asset_balance.0 == 0 || lp_tokens.0 == 0 {
        return None;
    }
    let f = fee_n(tfee);
    let t1 = n_div(lp_tokens, total_lp, Rnd::Near);
    // |numerator| = t1*(2 - f) - t1^2
    let num = n_sub(
        n_mul(t1, n_sub(N_TWO, f, Rnd::Near), Rnd::Near),
        n_mul(t1, t1, Rnd::Near),
        Rnd::Near,
    );
    // |denominator| = 1 - t1*f
    let den = n_sub(N_ONE, n_mul(t1, f, Rnd::Near), Rnd::Near);
    if den.0 == 0 || num.0 == 0 {
        return None;
    }
    let frac = n_div(num, den, Rnd::Near);
    let out = n_mul(asset_balance, frac, Rnd::Down);
    Some(to_amount(out, xrp, Rnd::Down))
}

pub(crate) fn lp_tokens_in(balance: Me, withdraw: Me, total_lp: Me, tfee: u16) -> Option<Me> {
    let frac = lp_tokens_in_frac(balance, withdraw, total_lp, tfee)?;
    if frac.0 == 0 {
        return None;
    }
    // `multiply(lptAMMBalance, frac, Upward)` (AMMHelpers.cpp:136).
    Some(st_iou(n_mul(total_lp, frac, Rnd::Up), Rnd::Up))
}

/// `lpTokensIn` as rippled returns it: a withdrawal too small for the
/// fraction to register is ZERO tokens, which `singleWithdraw` then refuses
/// (finding 414: 1e-15 USD from a 63950-LP pool is tecAMM_INVALID_TOKENS),
/// not "no answer".
pub(crate) fn lp_tokens_in_or_zero(balance: Me, withdraw: Me, total_lp: Me, tfee: u16) -> Option<Me> {
    let frac = lp_tokens_in_frac(balance, withdraw, total_lp, tfee)?;
    if frac.0 == 0 {
        return Some((0, 0));
    }
    // `multiply(lptAMMBalance, frac, Upward)` (AMMHelpers.cpp:136).
    Some(st_iou(n_mul(total_lp, frac, Rnd::Up), Rnd::Up))
}

fn lp_tokens_in_frac(balance: Me, withdraw: Me, total_lp: Me, tfee: u16) -> Option<Me> {
    if balance.0 == 0 || total_lp.0 == 0 || withdraw.0 == 0 {
        return None;
    }
    let fr = n_div(withdraw, balance, Rnd::Near);
    let f1 = fee_n(tfee);
    let c = n_sub(n_add(n_mul(fr, f1, Rnd::Near), N_TWO, Rnd::Near), f1, Rnd::Near);
    let c2 = n_mul(c, c, Rnd::Near);
    let four_fr = n_mul(N_FOUR, fr, Rnd::Near);
    if n_cmp(c2, four_fr) == Ordering::Less {
        return None;
    }
    Some(n_div(n_sub(c, n_sqrt(n_sub(c2, four_fr, Rnd::Near)), Rnd::Near), N_TWO, Rnd::Near))
}

/// `changeSpotPriceQuality` — the generated offer, or None when it cannot
/// actually reach `target`.
///
/// The generators below mirror rippled's two `getAMMOfferStart*` helpers,
/// including their single `reduceOffer` retry. What rippled then does, and we
/// did not, is CHECK the retry (AMMHelpers.h:385): an offer that still misses
/// the target quality is rejected outright — strictly, with no round-off
/// tolerance and no smaller fallback slice. The book tip that produced it is
/// simply skipped and the next one anchors the pool instead.
///
/// #106143011 4607B92B is the case that pins it. Against the RLUSD/XRP pool
/// rippled's 4th turn logs `changeSpotPriceQuality failed: ... 2.364604055435306
/// 2151512` and moves on to the next tip for a single 112.4170315686629 slice;
/// we took the rejected 2.3646 crumb AND a reduced 107.6832 after it, then
/// overshot again on a 6th turn rippled never reaches. The offer is worse than
/// its target by 3.3e-10 — the check has to be exact to see that, which is why
/// it only became reachable once IOU addition stopped truncating
/// (`stamount_signed_add`); a one-ulp-low pool balance had been putting the
/// same offer just INSIDE the target.
#[cfg(test)]
fn anchored_offer(
    pool_in: Me,
    pool_out: Me,
    in_xrp: bool,
    out_xrp: bool,
    target: u64,
    tfee: u16,
) -> Option<(Me, Me)> {
    match anchored(pool_in, pool_out, in_xrp, out_xrp, target, tfee) {
        Anchored::Offer(i, o) => Some((i, o)),
        Anchored::Empty | Anchored::Failed => None,
    }
}

/// `changeSpotPriceQuality(pool, quality, tfee)` of any two balances.
pub(crate) fn change_spot_price(pool_in: Me, pool_out: Me, in_xrp: bool, out_xrp: bool, target: u64, tfee: u16) -> Option<(Me, Me)> {
    match anchored(pool_in, pool_out, in_xrp, out_xrp, target, tfee) {
        Anchored::Offer(i, o) => Some((i, o)),
        Anchored::Empty => Some(((0, 0), (0, 0))),
        Anchored::Failed => None,
    }
}

/// What `changeSpotPriceQuality` came back with.
///
/// `Empty` is the case that matters: rippled's generators round the proposed
/// amount DOWN and return it even when that leaves nothing (a 2-drop pool
/// whose root is 0.66 of a drop). `changeSpotPriceQuality` passes such
/// amounts on — `Quality` of a zero amount is 0, never "worse" — so
/// `AMMLiquidity::getOffer` builds the offer, finds it not positive, and
/// answers "no valid offer". It does NOT go on to the fixAMMv1_2 `maxOffer`
/// fallback: that is reached only when `changeSpotPriceQuality` itself
/// returns nullopt (`Failed`).
///
/// #108328631 7EFCDA7C861F: the xOracleGG/XRP pool held 2 drops; rippled left
/// them and took one drop from the book tip D82C0E84, we sold one of the two
/// through the 99% `maxOffer`.
enum Anchored {
    Offer(Me, Me),
    Empty,
    Failed,
}

fn anchored(pool_in: Me, pool_out: Me, in_xrp: bool, out_xrp: bool, target: u64, tfee: u16) -> Anchored {
    match anchored_offer_generate(pool_in, pool_out, in_xrp, out_xrp, target, tfee) {
        Anchored::Offer(i, o) if rate_of(i, o) > target => Anchored::Failed,
        other => other,
    }
}

/// The anchored offer, else — only when `changeSpotPriceQuality` failed, not
/// when it produced an empty offer — the fixAMMv1_2 fallback.
fn anchored_or(
    pool_in: Me,
    pool_out: Me,
    in_xrp: bool,
    out_xrp: bool,
    target: u64,
    tfee: u16,
    fallback: impl FnOnce() -> Option<(Me, Me)>,
) -> Option<(Me, Me)> {
    match anchored(pool_in, pool_out, in_xrp, out_xrp, target, tfee) {
        Anchored::Offer(i, o) => Some((i, o)),
        Anchored::Empty => None,
        Anchored::Failed => fallback(),
    }
}

fn anchored_offer_generate(
    pool_in: Me,
    pool_out: Me,
    in_xrp: bool,
    out_xrp: bool,
    target: u64,
    tfee: u16,
) -> Anchored {
    let r = decode_rate(target);
    if r.0 == 0 {
        return Anchored::Failed;
    }
    let f = n_sub(N_ONE, fee_n(tfee), Rnd::Near);
    if out_xrp {
        // getAMMOfferStartWithTakerGets: a=1, b = I(1−1/f)/r − 2O (< 0),
        // c = O² − IO/r (> 0 required for a positive root)
        let inv_f = n_div(N_ONE, f, Rnd::Near);
        let fm1 = n_sub(inv_f, N_ONE, Rnd::Near); // (1/f − 1) ≥ 0
        let term = n_div(n_mul(pool_in, fm1, Rnd::Near), r, Rnd::Near);
        let b_mag = n_add(term, n_mul(N_TWO, pool_out, Rnd::Near), Rnd::Near);
        let o2 = n_mul(pool_out, pool_out, Rnd::Near);
        let io_r = n_div(n_mul(pool_in, pool_out, Rnd::Near), r, Rnd::Near);
        if n_cmp(o2, io_r) != Ordering::Greater {
            return Anchored::Failed;
        }
        let c_mag = n_sub(o2, io_r, Rnd::Near);
        let b2 = n_mul(b_mag, b_mag, Rnd::Near);
        let fourc = n_mul(N_FOUR, c_mag, Rnd::Near);
        // solveQuadraticEqSmallest refuses only d < 0. d == 0 is a root: a
        // pool so lopsided that I·O/r vanishes beside O² gives b² = 4c
        // exactly, and the root is the whole pool (#108321579).
        if n_cmp(b2, fourc) == Ordering::Less {
            return Anchored::Failed;
        }
        let d = n_sub(b2, fourc, Rnd::Near);
        // citardauq, b<0 c>0: root = 2c/(−b + √d) = 2c/(|b| + √d)
        let root = n_div(
            n_mul(N_TWO, c_mag, Rnd::Near),
            n_add(b_mag, n_sqrt(d), Rnd::Near),
            Rnd::Near,
        );
        let ocon = n_sub(pool_out, n_div(pool_in, n_mul(r, f, Rnd::Near), Rnd::Near), Rnd::Near);
        if ocon.0 == 0 {
            return Anchored::Failed;
        }
        let pick = if n_cmp(ocon, root) == Ordering::Less { ocon } else { root };
        // getAmounts: the proposal rounded down, and what that costs. A
        // take of nothing (or one that costs nothing) is an empty offer.
        let make = |o_prop: Me| -> Anchored {
            let o = to_amount(o_prop, true, Rnd::Down);
            if o.0 == 0 || n_cmp(o, pool_out) != Ordering::Less {
                return Anchored::Empty;
            }
            match swap_asset_out(pool_in, pool_out, o, tfee, in_xrp, out_xrp) {
                Some(i) if i.0 != 0 => Anchored::Offer(i, o),
                _ => Anchored::Empty,
            }
        };
        // reduceOffer: shave 0.01% (truncating) and retry once
        let reduced = |o: Me| n_mul(o, (9_999_000_000_000_000, -16), Rnd::Down);
        let o_first = to_amount(pick, true, Rnd::Down);
        if o_first.0 != 0 && n_cmp(o_first, pool_out) != Ordering::Less {
            // The proposed take is the whole pool: `swapAssetOut` answers
            // that (denom <= 0) with the maximum amount, an offer no target
            // quality accepts, so rippled goes on to the reduced retry.
            return make(reduced(o_first));
        }
        match make(pick) {
            Anchored::Offer(i, o) if rate_of(i, o) > target => make(reduced(o)),
            other => other,
        }
    } else {
        // getAMMOfferStartWithTakerPays: a=f, b=I(1+f) (>0), c=I²−IOr (<0)
        let b = n_mul(pool_in, n_add(N_ONE, f, Rnd::Near), Rnd::Near);
        let i2 = n_mul(pool_in, pool_in, Rnd::Near);
        let ior = n_mul(n_mul(pool_in, pool_out, Rnd::Near), r, Rnd::Near);
        if n_cmp(ior, i2) != Ordering::Greater {
            return Anchored::Failed;
        }
        let c_mag = n_sub(ior, i2, Rnd::Near);
        let d = n_add(
            n_mul(b, b, Rnd::Near),
            n_mul(n_mul(N_FOUR, f, Rnd::Near), c_mag, Rnd::Near),
            Rnd::Near,
        );
        // citardauq, b>0 c<0: root = 2c/(−b − √d) = 2|c|/(b + √d)
        let root = n_div(
            n_mul(N_TWO, c_mag, Rnd::Near),
            n_add(b, n_sqrt(d), Rnd::Near),
            Rnd::Near,
        );
        let icon = n_sub(n_mul(pool_out, r, Rnd::Near), n_div(pool_in, f, Rnd::Near), Rnd::Near);
        if icon.0 == 0 {
            return Anchored::Failed;
        }
        let pick = if n_cmp(icon, root) == Ordering::Less { icon } else { root };
        let make = |i_prop: Me| -> Anchored {
            // `toAmount<TIn>(…, Downward)` under the function's ToNearest
            // guard (AMMHelpers.h:210, 233-234).
            let i = to_amount_ambient(i_prop, in_xrp, Rnd::Down, Rnd::Near);
            if i.0 == 0 {
                return Anchored::Empty;
            }
            let o = swap_asset_in(pool_in, pool_out, i, tfee, out_xrp);
            if o.0 == 0 {
                return Anchored::Empty;
            }
            Anchored::Offer(i, o)
        };
        match make(pick) {
            Anchored::Offer(i, o) if rate_of(i, o) > target => make(n_mul(i, (9_999_000_000_000_000, -16), Rnd::Down)),
            other => other,
        }
    }
}

/// AMM discovered for a currency pair, with the taker's effective fee.
pub(crate) struct Amm {
    pub account: [u8; 20],
    pub tfee: u16,
}

fn hex20(s: &str) -> Option<[u8; 20]> {
    let b = hex::decode(s).ok()?;
    <[u8; 20]>::try_from(b.as_slice()).ok()
}

/// Find the AMM for (spend, want), resolving the taker's effective trading
/// fee (auction-slot discount when the taker holds or is authorized on an
/// unexpired slot).
pub(crate) fn discover(sandbox: &Sandbox, spend: &Leg, want: &Leg, taker: &[u8; 20]) -> Option<Amm> {
    // `getOffer`: `if (ammContext_.maxItersReached()) return std::nullopt;` —
    // past the cap a pool is simply not liquidity any more (finding 107).
    if amm_ctx_exhausted() {
        if std::env::var("DX_DISC").is_ok() {
            eprintln!("DX_DISC amm iterations exhausted ({}) — pool ignored", amm_ctx_iters());
        }
        return None;
    }
    let key = keylet::amm_key(&spend.cur, &spend.issuer, &want.cur, &want.issuer);
    if std::env::var("DX_DISC").is_ok() {
        eprintln!(
            "DX_DISC key={} present={} spend_xrp={} want_xrp={}",
            hex::encode_upper(key.0),
            ox::json_at(sandbox, &key).is_some(),
            spend.xrp,
            want.xrp
        );
    }
    let obj = ox::json_at(sandbox, &key)?;
    if obj.get("LedgerEntryType").and_then(|v| v.as_str()) != Some("AMM") {
        return None;
    }
    let account = obj.get("Account").and_then(|v| v.as_str()).and_then(hex20)?;
    // BookStep.cpp:755 applies `requireAuth(book.in, owner)` to the POOL
    // account like any other offer owner: a pool unauthorized for the asset
    // flowing INTO it yields no synthetic at any size — the strand it anchors
    // prices and executes as if the AMM were not there (#106588526, "Strand
    // found dry in rev" with the synthetic built and never yielded).
    let auth = ox::require_auth_known(sandbox, spend, &account);
    if std::env::var("DX_DISC").is_ok() {
        eprintln!("DX_DISC pool={} require_auth_known={auth:?}", hex::encode(account));
    }
    if auth == Some(false) {
        return None;
    }
    let tfee = effective_trading_fee(sandbox, &obj, taker);
    Some(Amm { account, tfee })
}

/// rippled `getTradingFee(view, ammSle, account)` (AMMUtils.cpp:179-205):
/// the pool's TradingFee, or the AuctionSlot's DiscountedFee while the
/// slot is unexpired (`parentCloseTime < Expiration`) and `account` holds
/// it or is one of its AuthAccounts. Every AMM transactor that sizes by
/// fee reads THIS — BookStep's swap (via `discover`), AMMDeposit
/// (AMMDeposit.cpp:393) and AMMWithdraw (AMMWithdraw.cpp:322) alike.
/// #106698295 337D655A (finding 66): the slot holder's single-asset deposit
/// of 970,200,000 Gta6 into a 9,800,000 pool at fee 810 minted
/// 198,490,216 here against mainnet's 199,218,449 — Equation 3 at the
/// discounted 81, to all sixteen digits.
pub(crate) fn effective_trading_fee(sandbox: &Sandbox, obj: &serde_json::Value, account: &[u8; 20]) -> u16 {
    let mut tfee = obj.get("TradingFee").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
    if let Some(slot) = obj.get("AuctionSlot") {
        let expires = slot.get("Expiration").and_then(|v| v.as_u64()).unwrap_or(0);
        let close = sandbox.base().header.close_time as u64;
        if expires > close {
            let account_hex = hex::encode(account);
            let mut in_slot = slot
                .get("Account")
                .and_then(|v| v.as_str())
                .map(|a| a.eq_ignore_ascii_case(&account_hex))
                .unwrap_or(false);
            if let Some(auth) = slot.get("AuthAccounts").and_then(|v| v.as_array()) {
                for a in auth {
                    if a["AuthAccount"]["Account"]
                        .as_str()
                        .map(|x| x.eq_ignore_ascii_case(&account_hex))
                        .unwrap_or(false)
                    {
                        in_slot = true;
                    }
                }
            }
            if in_slot {
                tfee = slot.get("DiscountedFee").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
            }
        }
    }
    tfee
}

/// Pool balance of `leg` held by the AMM account (rippled ammAccountHolds:
/// full XRP balance with NO reserve subtraction; signed line balance toward
/// the account for IOU).
pub(crate) fn holds(sandbox: &Sandbox, acct: &[u8; 20], leg: &Leg) -> Me {
    if leg.xrp {
        let key = keylet::account_root_key(acct);
        let Some(a) = ox::json_at(sandbox, &key) else { return (0, 0) };
        let bal: u128 = a["Balance"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
        (bal, 0)
    } else {
        let lkey = keylet::ripple_state_key(acct, &leg.issuer, &leg.cur);
        let Some(line) = ox::json_at(sandbox, &lkey) else { return (0, 0) };
        let (neg, bal) = ox::signed_value(&line["Balance"]);
        let party_low = acct < &leg.issuer;
        let party_holds = if party_low { !neg } else { neg };
        if party_holds && bal.0 > 0 {
            bal
        } else {
            (0, 0)
        }
    }
}

/// The pool balance as OFFER GENERATION sees it — rippled's
/// `AMMLiquidity::fetchBalances` reads through `ammHolds(...,
/// FreezeHandling::fhZERO_IF_FROZEN)`, so a frozen side reports ZERO and
/// `getOffer`'s "frozen accounts" guard (AMMLiquidity.cpp:165-170) emits no
/// offer at all. Frozen = the issuer's lsfGlobalFreeze, or the ISSUER's side
/// of the POOL's own trust line carrying its freeze bit. (DeepFreeze bits are
/// not modeled — no specimen.) The scout's 2026-08-20 restock family
/// (F3BD86FA et al., four ledgers of one arb bot) is exactly this: the
/// BITx/REGARD leg's pool has a frozen side, rippled's book step goes dry
/// (`TRYAMM lob=none ammOffer=0` after "frozen accounts"), tecPATH_DRY —
/// while our unfrozen read synthesized the liquidity and delivered.
///
/// AMMDeposit/Withdraw keep using raw `holds`: rippled fetches those with
/// their own FreezeHandling (withdraw ignores freeze by design).
/// The pool's spot-price quality for taking `gets_leg` and paying `pays_leg`,
/// fee included — rippled's `Quality{poolOut × (1 − fee), poolIn}` — in the
/// walk's rate encoding (lower is better), 0 when a side is empty. This is
/// the quality `AMMLiquidity::getOffer` compares against the LOB tip to
/// decide which one IS the tip (BookStep.cpp `tip()`); the consume gate
/// computes the same value inline.
pub(crate) fn spot_quality(sandbox: &Sandbox, amm: &Amm, pays_leg: &Leg, gets_leg: &Leg) -> u64 {
    let pool_in = holds_for_offer(sandbox, &amm.account, gets_leg);
    let pool_out = holds_for_offer(sandbox, &amm.account, pays_leg);
    if pool_in.0 == 0 || pool_out.0 == 0 {
        return 0;
    }
    let omf = n_sub(N_ONE, fee_n(amm.tfee), Rnd::Near);
    rate_of(pool_in, n_mul(pool_out, omf, Rnd::Near))
}

/// The quality of the offer `AMMLiquidity::getOffer` generates against the
/// LOB tip `clob` (AMMLiquidity.cpp:184-222): None when the pool cannot beat
/// the tip — RAW spot (no fee) not strictly better, or within 1e-7 of it —
/// else `changeSpotPriceQuality`'s offer (fixAMMv1_2: maxOffer when that
/// fails and still beats the book), as `rate_of(in, out)` in the walk's
/// encoding (lower is better). This is the quality `tip()` hands
/// `qualityUpperBound` with the transfer fee WAIVED, so strand admission
/// judges it against the taker's limit as is.
///
/// Finding 99, revised on #106715477 01019A7D3E59 / #106715482 52CFB1FDE091:
/// the pool's spot beating the tip is NOT the admission test. Same account,
/// same book as #106714102: spot better than the tip in all three, yet
/// mainnet fills only the first — its anchored offer (15.362 USD /
/// 11382615 XRP, 1.34962e-6) beats the net limit 1.35048e-6, while the
/// later two (11.153 USD / 8272983 XRP, 1.34815e-6) miss theirs
/// (1.34781e-6): "All strands dry", the offer rests. The anchored offer's
/// average quality sits between the spot and the tip, and only IT is
/// compared with the limit.
pub(crate) fn anchored_offer_quality(
    sandbox: &Sandbox,
    amm: &Amm,
    pays_leg: &Leg,
    gets_leg: &Leg,
    clob: u64,
) -> Option<u64> {
    let pool_in = holds_for_offer(sandbox, &amm.account, gets_leg);
    let pool_out = holds_for_offer(sandbox, &amm.account, pays_leg);
    if pool_in.0 == 0 || pool_out.0 == 0 || clob == 0 {
        return None;
    }
    // Finding 297: the stand-aside test is on `Quality{balances}` — the
    // RAW pool quality, no trading fee (AMMLiquidity.cpp:181-183); the fee
    // enters only in the offer `changeSpotPriceQuality` then generates.
    let spot = rate_of(pool_in, pool_out);
    if spot == 0 || spot >= clob {
        return None;
    }
    let (rs, rb) = (decode_rate(spot), decode_rate(clob));
    let dist = n_div(n_sub(rb, rs, Rnd::Near), rb, Rnd::Near);
    if n_cmp(dist, (LO, -22)) == Ordering::Less {
        return None; // within 1e-7
    }
    let offer = anchored_or(pool_in, pool_out, gets_leg.xrp, pays_leg.xrp, clob, amm.tfee, || {
        let out = to_amount(n_mul(pool_out, (9_900_000_000_000_000, -16), Rnd::Near), pays_leg.xrp, Rnd::Down);
        if out.0 == 0 || n_cmp(out, pool_out) != Ordering::Less {
            return None;
        }
        swap_asset_out(pool_in, pool_out, out, amm.tfee, gets_leg.xrp, pays_leg.xrp)
            .map(|i| (i, out))
            .filter(|(i, o)| rate_of(*i, *o) < clob)
    })?;
    let q = rate_of(offer.0, offer.1);
    if std::env::var("DX_AMM").is_ok() {
        eprintln!("DX_AMM anchored-offer in={:?} out={:?} q={q:x} clob={clob:x} spot={spot:x}", offer.0, offer.1);
    }
    (q != 0).then_some(q)
}

pub(crate) fn holds_for_offer(sandbox: &Sandbox, acct: &[u8; 20], leg: &Leg) -> Me {
    if !leg.xrp {
        let gf = ox::json_at(sandbox, &keylet::account_root_key(&leg.issuer))
            .and_then(|a| a["Flags"].as_u64())
            .map(|f| f & 0x0040_0000 != 0)
            .unwrap_or(false);
        if gf {
            return (0, 0);
        }
        let issuer_side_bit =
            if &leg.issuer > acct { 0x0080_0000u64 } else { 0x0040_0000u64 };
        let frozen = ox::json_at(sandbox, &keylet::ripple_state_key(acct, &leg.issuer, &leg.cur))
            .and_then(|l| l["Flags"].as_u64())
            .map(|f| f & issuer_side_bit != 0)
            .unwrap_or(false);
        if frozen {
            return (0, 0);
        }
    }
    holds(sandbox, acct, leg)
}

/// Finding 298's first gate on its own: `AMMLiquidity::getOffer` answers
/// "higher clob quality" when the pool's RAW spot (no fee) is not strictly
/// better than its own book's tip, or sits within 1e-7 of it
/// (AMMLiquidity.cpp:181-196). An empty pool side stands aside too.
pub(crate) fn fib_spot_stands_aside(
    sandbox: &Sandbox,
    amm: &Amm,
    clob_tip: Option<Me>,
    pays_leg: &Leg,
    gets_leg: &Leg,
    iters: u32,
) -> bool {
    let Some(tip) = clob_tip else { return false };
    let pool_in = holds_for_offer(sandbox, &amm.account, gets_leg);
    let pool_out = holds_for_offer(sandbox, &amm.account, pays_leg);
    if pool_in.0 == 0 || pool_out.0 == 0 {
        return true;
    }
    let raw = rate_of_me_pair(pool_in, pool_out);
    let stands_aside = n_cmp(raw, tip) != Ordering::Less
        || n_cmp(n_div(n_sub(tip, raw, Rnd::Near), tip, Rnd::Near), (LO, -22)) == Ordering::Less;
    if std::env::var("DX_AMM").is_ok() {
        eprintln!("DX_AMM fib gate iter={iters} raw_spot={raw:?} tip={tip:?} stands_aside={stands_aside}");
    }
    stands_aside
}

/// Finding 306: would the pool's Fibonacci offer be refused by ITS OWN tip,
/// whatever any rival strand's bound says? Both of finding 298's gates —
/// the raw spot against the tip, and the slice itself against the tip
/// (`Quality{amounts} < clobQuality` → nullopt). A strand whose pool is
/// refused this way ran and produced nothing on its own account, and rippled
/// drops it from the next iteration (StrandFlow.h: only a strand that flowed
/// is pushed back) — it is NOT the "refused only by a rival's bound" case
/// that finding 211 re-runs and finding 215 spares.
pub(crate) fn fib_refused_by_own_tip(
    sandbox: &Sandbox,
    amm: &Amm,
    clob_tip: Option<Me>,
    slice: (Me, Me),
    pays_leg: &Leg,
    gets_leg: &Leg,
    iters: u32,
) -> bool {
    let Some(tip) = clob_tip else { return false };
    if fib_spot_stands_aside(sandbox, amm, clob_tip, pays_leg, gets_leg, iters) {
        return true;
    }
    n_cmp(rate_of_me_pair(slice.0, slice.1), tip) == Ordering::Greater
}

/// One MULTI-PATH AMM turn (rippled generateFibSeqOffer): with more than one
/// strand (every IOU↔IOU crossing bridges), the pool competes as a CLOB-like
/// offer sized by the Fibonacci sequence off the pool balances at the START
/// of the crossing. The slice's AVERAGE quality (spot + slippage + fee) is
/// what competes with the books — the razor margin that decides
/// pool-vs-bridge (#105666830 A8830CA4). Fills proportionally, capped by the
/// taker's remainders.
#[allow(clippy::too_many_arguments)]
pub(crate) fn consume_fib(
    sandbox: &mut Sandbox,
    amm: &Amm,
    taker: &[u8; 20],
    beneficiary: &[u8; 20],
    // See `settle_slice`: Some ⇒ the beneficiary is the strand destination
    // of a rate-bearing want leg and receives NET per the rev-cache rule.
    benef_net: Option<(u64, Me, Me)>,
    // Remaining GROSS in-cap (the walk's `gets_gross_cap` minus what it has
    // already debited): a slice that exhausts rem_gets debits this VERBATIM
    // — rippled's in-limited gross-primary rule (#106455039 A08513AF).
    in_gross_cap: Option<Me>,
    rem_pays: Me,
    rem_gets: Me,
    pays_leg: &Leg,
    gets_leg: &Leg,
    threshold: u64,
    sell: bool,
    init: (Me, Me),
    iters: u32,
    best_book: Option<Me>,
    // PAYMENT-mode IN-side transfer rate (rippled rdrIn: the previous step
    // redeems, so the strand pays the in-issuer's rate ON TOP of the pool's
    // input — BookStep stpIn = mulRatio(ofrIn, rdrIn, QUALITY_ONE, UP)).
    // 6BC6ACF9's trace, exact: the strand parts with 9.931638943875375 FLR
    // (= 9.901933144442048 × 1.003 gross) while hop-1's pool receives the
    // 9.901933 net. The gross debit is what reverse_requirements MEASURES,
    // so the hop before is sized to produce it. CROSSING passes None ("An
    // AMM offer pays no such fee" — BookStep.cpp:737-739, the discount
    // calibration).
    in_gross_rate: Option<u64>,
    clob_tip: Option<Me>,
) -> (Me, Me, bool) {
    if amm_ctx_exhausted() {
        return (rem_pays, rem_gets, false);
    }
    // tfSell: the pays side is only a MINIMUM — once met it saturates to
    // zero while the sell keeps spending rem_gets. rippled's sell flow keeps
    // taking pool liquidity for the remaining IN; #106250947 46FC6146
    // (tfSell|IoC, 500 XRP): iter 3 is a pure anchored pool slice
    // (7434953 → 809868.177 PHNIX) taken AFTER the filed TakerPays was
    // covered — bailing here made the walk consume the 2044FBA6/9D836CDD
    // CLOB offers mainnet never touches.
    if ox::me_is_zero(rem_gets) || (!sell && ox::me_is_zero(rem_pays)) {
        return (rem_pays, rem_gets, false);
    }
    // Finding 298 (#107060755 F43C3C4DA037, rsdsSA7's ASC→PLR tfSell offer
    // over a direct pool and a two-pool XRP bridge): `AMMLiquidity::getOffer`
    // is gated by ITS OWN book's tip whatever the ranking says
    // (AMMLiquidity.cpp:181-196) — the RAW pool quality (no fee) must beat
    // the tip and not sit within 1e-7 of it, and the Fibonacci offer itself
    // must not be worse than the tip. The tip is the stream's, the taker's
    // own offer included: 4CF7660E at 1.401935 priced the direct book while
    // the pool's raw spot slid from 1.3939 to 1.40353 over five slices, so
    // rippled's sixth call answered "higher clob quality", the direct strand
    // ran dry on the self-offer and the bridge took the iteration (4590.39
    // ASC through both pools). We kept slicing the direct pool (seven
    // slices, 70.9 ASC) and never flowed the bridge.
    if fib_spot_stands_aside(sandbox, amm, clob_tip, pays_leg, gets_leg, iters) {
        return (rem_pays, rem_gets, false);
    }
    let Some((s_in, s_out)) = fib_slice(sandbox, amm, init, iters, pays_leg, gets_leg) else {
        return (rem_pays, rem_gets, false);
    };
    let q = rate_of_me_pair(s_in, s_out);
    if let Some(tip) = clob_tip {
        if n_cmp(q, tip) == Ordering::Greater {
            return (rem_pays, rem_gets, false); // `Quality{amounts} < clobQuality` → nullopt
        }
    }
    if std::env::var("DX_AMM").is_ok() {
        eprintln!("DX_AMM fib iter={iters} q={q:?} best_book={best_book:?} thr={threshold:x} slice=({s_in:?},{s_out:?})");
    }
    // Strictly better than the best book offer, and within the taker limit.
    if let Some(bb) = best_book {
        if n_cmp(q, bb) != Ordering::Less {
            return (rem_pays, rem_gets, false);
        }
    }
    if threshold != u64::MAX && n_cmp(q, decode_rate(threshold)) == Ordering::Greater {
        return (rem_pays, rem_gets, false);
    }
    // CLOB-like proportional consumption against the remainders. `rem_gets`
    // is the walk's NET input budget (the strand's sizing already reserved
    // the in-fee — `avail = carry / rate`); the taker's DEBIT is the gross,
    // exactly as the book fill does it (offer.rs move_leg_gross site).
    let mut take_in = s_in;
    let mut take_out = s_out;
    // A PARTIAL take of a fib slice prices through the slice's ENCODED
    // 16-digit quality, exactly like any other offer (BookStep limitStepOut
    // ceil_in = mulRound(out, quality.rate(), up); limitStepIn divides the
    // same rate down) — NOT through the raw s_in/s_out ratio. The E7399DA3
    // lesson, on the AMM's synthetic offer: the two differ in the last
    // digits. #106455151 52F632B8 iters 3-4 (multipath fib, PHNIX pools):
    // the raw ratio priced …563024/…214407 where rippled's encoded-rate
    // ceiling says …563027/…214409 — 5e-9 of PHNIX across the two partial
    // slices, the sender's line remainder the only visible key (rippled's
    // shim shows NO SWAPOUT for the partial: it never re-curves, it prices
    // the generated offer linearly).
    // The ENCODED quality is getRate's half-up-at-16 division (see
    // `n_div_rate`): #106674439 iter 12 (finding 47) splits half-up from the
    // ceiling this line used to take — rippled's Quality::rate() there is
    // …257 (half-up) where the ceil is …258, and only the half-up rate's
    // strict ceiling lands rippled's in=24.36214613632559. The #106455151
    // iter-3 calibration ("only the CEIL-16 rate's ceiling lands …409") was
    // DEGENERATE between the two: its dropped tail sat at/above half, where
    // half-up and ceil coincide.
    let q_px = n_div_rate(s_in, s_out);
    if !sell && n_cmp(take_out, rem_pays) == Ordering::Greater {
        take_in = to_amount(ox::mul_round16_up(rem_pays, q_px), gets_leg.xrp, Rnd::Up);
        take_out = rem_pays;
    }
    if n_cmp(take_in, rem_gets) == Ordering::Greater {
        mark_in_limited();
        // Finding 186: the in-limited slice is `limitStepIn` →
        // `AMMOffer::limitIn(…, roundUp=false)` → multi-path
        // `Quality::ceilInStrict` → `divRoundStrict(limit, rate, false)`:
        // the 17-digit integer quotient TRUNCATED to 16 digits
        // (STAmount.cpp divRoundImpl, roundUp=false ⇒ muldivRound with no
        // bump, canonicalizeRound down). `me_muldiv` floored a ~17-digit
        // quotient and then re-normalised to 16 digits at NEAREST, one ulp
        // high whenever the dropped digit was ≥ 5. #106796893 A65B72F14BFF
        // (tfSell|tfIoC, 39.648 coreum7c8… into the coreum1ae… pool, four
        // fib slices): the last slice is capped by the 16.13435662111176
        // left to spend; rippled prices it 1.015492104670499 through the
        // slice's rate 15.88821473540351 (exact …49989…), we said …500 and
        // the pool's line rested at −1484.969386679854 for mainnet's …855.
        take_out = to_amount(n_div(rem_gets, q_px, Rnd::Down), pays_leg.xrp, Rnd::Down);
        take_in = rem_gets;
    }
    if take_in.0 == 0 || take_out.0 == 0 {
        return (rem_pays, rem_gets, false);
    }
    // Finding 204: in SELL mode (an input-driven intermediate payment hop) the
    // slice runs past the want too, and that surplus is the next hop's carry.
    if n_cmp(take_out, rem_pays) == Ordering::Greater {
        add_fwd_excess(n_sub(take_out, rem_pays, Rnd::Near));
    }
    if std::env::var("DX_AMM").is_ok() {
        let exhaust = n_cmp(take_in, rem_gets) != Ordering::Less;
        let g = match in_gross_cap {
            Some(cap) if exhaust => cap,
            _ => ox::gross_in(in_gross_rate, take_in),
        };
        eprintln!(
            "DX_AMM fib settle iter={iters} take_in={take_in:?} take_out={take_out:?} gross={g:?} exhaust={exhaust} in_gross_cap={in_gross_cap:?} rem_gets={rem_gets:?} taker_avail={:?}",
            ox::available(sandbox, taker, gets_leg)
        );
    }
    settle_slice(
        sandbox,
        taker,
        beneficiary,
        &amm.account,
        pays_leg,
        gets_leg,
        take_in,
        match in_gross_cap {
            // The slice that exhausts the walk's net avail is gross-primary:
            // the remaining cap verbatim (see the param note).
            Some(cap) if n_cmp(take_in, rem_gets) != Ordering::Less => cap,
            _ => ox::gross_in(in_gross_rate, take_in),
        },
        take_out,
        take_out,
        benef_net,
    );
    (
        ox::me_sub(rem_pays, take_out),
        ox::me_sub(rem_gets, take_in),
        true,
    )
}

/// The pool's FEELESS spot quality — rippled's OPTIMISTIC strand
/// `qualityUpperBound`, which decides only whether a strand is worth
/// activating at all (StrandFlow.h:717-722 `qualityUpperBound(sb, *strand) <
/// *limitQuality => continue`). Execution uses the fee-inclusive spot in
/// `consume`; this is the best the pool could conceivably do, and being an
/// upper bound it must NOT charge the fee.
///
/// The distinction has teeth: it is the difference between a strand that runs
/// and reaps dead offers on its way down the book, and one rippled never
/// builds at all.
pub(crate) fn spot_upper_bound(sandbox: &Sandbox, amm: &Amm, pays_leg: &Leg, gets_leg: &Leg) -> u64 {
    let (pool_in, pool_out) = pool_balances(sandbox, amm, pays_leg, gets_leg);
    if pool_in.0 == 0 || pool_out.0 == 0 {
        return u64::MAX;
    }
    match rate_of(pool_in, pool_out) {
        0 => u64::MAX,
        r => r,
    }
}

/// Pool balances (in = what the taker pays in, out = what they receive) for
/// the fib base — captured at crossing start.
pub(crate) fn pool_balances(sandbox: &Sandbox, amm: &Amm, pays_leg: &Leg, gets_leg: &Leg) -> (Me, Me) {
    (
        holds_for_offer(sandbox, &amm.account, gets_leg),
        holds_for_offer(sandbox, &amm.account, pays_leg),
    )
}

/// The out of the n-th Fibonacci slice: `toAmount<TOut>(asset, cur.out * kFib[n - 1], Downward)`
/// (AMMLiquidity.cpp:83-86). `cur.out * kFib[…]` is evaluated before `toAmount` is entered, a Number product
/// (`IOUAmount` has no `operator*`; both operands convert) under the AMBIENT mode, and the path engine installs no
/// rounding guard: ToNearest, at either scale. `toAmount`'s Downward then applies to an XRP conversion only
/// (AmountConversions.h:155-157). Until the Large330 campaign the Small arm rounded the product down, which no
/// recorded transaction could tell from nearest (see `a_fibonacci_slice_multiplies_at_nearest`).
fn fib_slice_out(out0: Me, fib: u32, out_xrp: bool) -> Me {
    to_amount_ambient(n_mul(out0, ((fib as u128) * LO, -15), Rnd::Near), out_xrp, Rnd::Down, Rnd::Near)
}

/// The current fib-sequence slice (in, out) for a pool, without applying it.
pub(crate) fn fib_slice(
    sandbox: &Sandbox,
    amm: &Amm,
    init: (Me, Me),
    iters: u32,
    pays_leg: &Leg,
    gets_leg: &Leg,
) -> Option<(Me, Me)> {
    let pool_in = holds_for_offer(sandbox, &amm.account, gets_leg);
    let pool_out = holds_for_offer(sandbox, &amm.account, pays_leg);
    if pool_in.0 == 0 || pool_out.0 == 0 || init.0.0 == 0 || init.1.0 == 0 {
        return None;
    }
    // rippled's kFib[AMMContext::kMaxIterations]: the slice grows for the
    // whole 30-iteration life of the flow (finding 107 — the table used to
    // stop at 16 entries and clamp).
    const FIB: [u32; 30] = [
        1, 2, 3, 5, 8, 13, 21, 34, 55, 89, 144, 233, 377, 610, 987, 1597, 2584, 4181, 6765, 10946,
        17711, 28657, 46368, 75025, 121393, 196418, 317811, 514229, 832040, 1346269,
    ];
    if iters >= MAX_AMM_ITERS {
        return None;
    }
    let pct: Me = (2_500_000_000_000_000, -19); // kInitialFibSeqPct = 5/20000
    // Finding 130 (#106734110 790B4EA7, r9Vf7UMf's MXR→PLX pool): rippled's
    // `generateFibSeqOffer` is `toAmount(kInitialFibSeqPct * initialBalances.in,
    // Upward)` — the MULTIPLY runs under Number's default nearest, and Upward
    // governs only the conversion to the amount type (a no-op on a
    // sixteen-digit IOU, a ceiling to drops for XRP). 0.00025 ×
    // 1994.997505611309 is 0.49874937640282725, a tie: nearest-even lands
    // …272, the product rounded up landed …273 — and one ulp of the seed
    // moved the slice's encoded rate from …277 to …278 and the
    // SendMax-limited fill from mainnet's 1115.89833868976 to …759.
    // `toAmount<TIn>(…, Upward)`, no guard: the path engine's ambient mode
    // is ToNearest (AMMLiquidity.cpp:65-69).
    let base_in = to_amount_ambient(n_mul(init.0, pct, Rnd::Near), gets_leg.xrp, Rnd::Up, Rnd::Near);
    if base_in.0 == 0 {
        return None;
    }
    let (s_in, s_out);
    if iters == 0 {
        s_in = base_in;
        s_out = swap_asset_in(init.0, init.1, s_in, amm.tfee, pays_leg.xrp);
    } else {
        let out0 = swap_asset_in(init.0, init.1, base_in, amm.tfee, pays_leg.xrp);
        let idx = iters as usize - 1;
        s_out = fib_slice_out(out0, FIB[idx], pays_leg.xrp);
        if s_out.0 == 0 || n_cmp(s_out, pool_out) != Ordering::Less {
            return None;
        }
        match swap_asset_out(pool_in, pool_out, s_out, amm.tfee, gets_leg.xrp, pays_leg.xrp) {
            Some(i) => s_in = i,
            None => return None,
        }
    }
    (s_in.0 > 0 && s_out.0 > 0).then_some((s_in, s_out))
}

/// rippled's `AMMLiquidity::maxOffer` — the SINGLE-PATH slice.
///
/// `getOffer` picks the shape by `ammContext_.multiPath()`:
///   * multi-path  -> `generateFibSeqOffer` (our `fib_slice`)
///   * single path, no clobQuality -> `maxOffer`
///   * single path, with clobQuality -> `changeSpotPriceQuality`
///
/// `maxOffer` takes 99% of the pool's OUT side and asks `swapAssetOut` what
/// that costs, so its AMOUNTS are enormous while its comparison `quality()`
/// stays the pool SPOT (`Quality{balances}`). rippled then lets BookStep clamp
/// the actual fill; the point is that ONE pass is priced and judged, not a
/// sequence of small slices each judged on its own.
///
/// ```text
/// out = floor(balances.out * 0.99)          (maxOut, RoundingMode::Downward)
/// in  = swapAssetOut(balances, out, fee)
/// ```
///
/// Verified against the FFI trace on 2026-08-07. #106137477, pool 21 830 175
/// drops / 115.121893423695 BBRL at fee 1000:
///     `getOffer, created 2183017500/XRP 113.970674489458/BBRL`
/// and 115.121893423695 * 0.99 = 113.970674489458 exactly, swapAssetOut of
/// which is 2 183 017 500. #106134431's BTC pool matches the same way
/// (1.692470077908021 * 0.99 = 1.675545377128941).
/// rippled's `QualityFunction` — a strand's AVERAGE quality as a function of
/// its output: `1/q(out) = m*out + b`, where `q` is expressed as OUT PER IN.
///
/// A CLOB step is constant (`m = 0`); an AMM step degrades linearly as more is
/// taken, which is the whole point — it lets `limitOut` solve for the output
/// that lands the strand exactly ON the taker's quality limit instead of
/// taking the maximum and then discarding the pass (StrandFlow.h:357,
/// QualityFunction.cpp).
///
/// ⚠ `m` is NEVER positive in any shape rippled builds — 0 for a CLOB,
/// `-cfee/in` for an AMM, and `combine` preserves that — so the MAGNITUDE is
/// tracked here. `Me`'s mantissa is unsigned.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct QualityFn {
    /// `b`: the value at `out = 0` — the strand's best (spot) quality, out per in.
    pub(crate) b: Me,
    /// `|m|`: how fast that quality decays per unit of output.
    pub(crate) mneg: Me,
}

impl QualityFn {
    /// `QualityFunction(quality, CLOBLikeTag)` — `m = 0`, `b = 1/rate`.
    pub(crate) fn clob(rate: Me) -> Option<Self> {
        (rate.0 != 0).then(|| Self { b: n_div(N_ONE, rate, Rnd::Near), mneg: (0, 0) })
    }

    /// `QualityFunction(amounts, tfee, AMMTag)` — `m = -cfee/in`,
    /// `b = out * cfee / in`, with `cfee = feeMult(tfee) = 1 - tfee/100000`.
    pub(crate) fn amm(pool_in: Me, pool_out: Me, tfee: u16) -> Option<Self> {
        if pool_in.0 == 0 || pool_out.0 == 0 {
            return None;
        }
        let cfee = n_sub(N_ONE, fee_n(tfee), Rnd::Near);
        Some(Self {
            b: n_div(n_mul(pool_out, cfee, Rnd::Near), pool_in, Rnd::Near),
            mneg: n_div(cfee, pool_in, Rnd::Near),
        })
    }

    /// `combine`: `m_ += b_ * qf.m_;  b_ *= qf.b_;` — steps in strand order,
    /// source first.
    pub(crate) fn combine(&mut self, next: &QualityFn) {
        self.mneg = n_add(self.mneg, n_mul(self.b, next.mneg, Rnd::Near), Rnd::Near);
        self.b = n_mul(self.b, next.b, Rnd::Near);
    }

    /// `outFromAvgQ`: solve `m*out + b = 1/limit` for `out`, i.e.
    /// `out = (1/limit - b) / m`. Both sides are negated here so the unsigned
    /// form is `(b - 1/limit) / |m|`.
    ///
    /// `None` when the function is CONSTANT (no AMM in the strand — nothing to
    /// solve) or when `out <= 0` (the strand's best quality already misses the
    /// limit, so no output size can rescue it). rippled returns `remainingOut`
    /// unchanged in both cases, which also leaves `adjustedRemOut` false.
    ///
    /// rippled evaluates the whole expression under
    /// `Number::RoundingMode::Upward`.
    pub(crate) fn out_from_avg_q(&self, limit_rate: Me) -> Option<Me> {
        if self.mneg.0 == 0 || limit_rate.0 == 0 {
            return None;
        }
        let inv = n_div(N_ONE, limit_rate, Rnd::Up);
        if n_cmp(self.b, inv) != Ordering::Greater {
            return None;
        }
        let out = n_div(n_sub(self.b, inv, Rnd::Up), self.mneg, Rnd::Up);
        (out.0 != 0).then_some(out)
    }
}

/// ⚠ NOT WIRED IN YET, deliberately — see the note on `max_offer_amounts`.
#[allow(dead_code)]
pub(crate) fn max_offer(
    sandbox: &Sandbox,
    amm: &Amm,
    pays_leg: &Leg,
    gets_leg: &Leg,
) -> Option<(Me, Me)> {
    let pool_in = holds_for_offer(sandbox, &amm.account, gets_leg);
    let pool_out = holds_for_offer(sandbox, &amm.account, pays_leg);
    max_offer_amounts(pool_in, pool_out, amm.tfee, pays_leg.xrp, gets_leg.xrp)
}

/// The pure arithmetic of `max_offer`, split out so it can be pinned directly
/// against the traced `getOffer, created …` amounts without a sandbox.
///
/// ⚠ **Verified but NOT WIRED IN.** Substituting this for the fib slice in
/// `cross_bridged`'s single-path fill is correct for #106137477 (rippled
/// prices ONE maxOffer-shaped pass and rejects it whole, where our four small
/// slices each squeak inside the limit) but it REGRESSES #105940336
/// `CA2C624ED031`, a live case where mainnet crosses: the bigger pass lands
/// outside the limit and our judge kills it, so we rest where mainnet fills.
/// `a_single_path_leg_is_priced_by_its_pools_spot_quality` catches it.
///
/// The missing half is how BookStep CLAMPS the pass — rippled's maxOffer is
/// enormous and the actual fill is bounded by the request and the quality
/// threshold, then RE-PRICED through `swapAssetIn`/`swapAssetOut` at the size
/// actually taken. Sizing alone, without that clamp, moves the number the
/// wrong way on a calibrated case — exactly the "needs both halves" this
/// area's history warns about. Left here because the arithmetic is settled and
/// trace-exact; the clamp is the next piece.
#[allow(dead_code)]
pub(crate) fn max_offer_amounts(
    pool_in: Me,
    pool_out: Me,
    tfee: u16,
    out_xrp: bool,
    in_xrp: bool,
) -> Option<(Me, Me)> {
    if pool_in.0 == 0 || pool_out.0 == 0 {
        return None;
    }
    // maxOut: `Number const res = out * Number{99,-2};` then
    // `toAmount<T>(asset, res, RoundingMode::Downward)`.
    //
    // ⚠ The two roundings are NOT the same one. The MULTIPLY happens in
    // Number's own precision under its default nearest mode; `Downward`
    // governs only the later conversion to the amount type. Doing the multiply
    // downward too costs one ulp — #106134431's BTC pool
    // (1.692470077908021 * 0.99) truncates to …128940 where rippled traces
    // …128941. #106137477's BBRL pool is insensitive (its tail is an exact
    // half), so ONE specimen alone would not have caught this.
    // `maxOut`: `toAmount<T>(asset, out * 0.99, Downward)`, ambient ToNearest
    // (AMMLiquidity.cpp:118-123).
    let out = to_amount_ambient(n_mul(pool_out, (9_900_000_000_000_000, -16), Rnd::Near), out_xrp, Rnd::Down, Rnd::Near);
    if out.0 == 0 || n_cmp(out, pool_out) != Ordering::Less {
        return None;
    }
    let inp = swap_asset_out(pool_in, pool_out, out, tfee, in_xrp, out_xrp)?;
    (inp.0 > 0).then_some((inp, out))
}

/// Average rate (in per out) of a fill — public face of the Quality compare.
pub(crate) fn slice_rate(inp: Me, out: Me) -> Me {
    // Finding 206 (#106815773 AB52A93710BF and #106818089/113/224/228/233/234
    // — rphatRpwXc's USDM → BONSAI crossings, seven bridged fib iterations
    // each): the fib offer's quality is rippled's `Quality{amounts}` =
    // `getRate(out, in)` = `divide(in, out)`: floor(in·10^17/out) + 5, then
    // canonicalised to sixteen digits under Number's default ToNearest.
    // 1280 drops for 3.8405119856 BONSAI is 333.28889606369153…: getRate
    // lands …916, a nearest division …915. The leg-B fill limited by leg
    // A's 830 drops is `ceilInStrict` — 830 divided by that rate, floored —
    // and the rate's last digit decides it: 2.490331990662499 (…916, the
    // ledger) against 2.4903319906625 (…915, ours); iteration 2 the same
    // way (…549 vs …551). Two ulps across seven credits moved the taker's
    // BONSAI line one unit at its 947633.1651243573 scale, on every trade
    // this bot makes.
    let q = rate_of(inp, out);
    if q == 0 { (0, 0) } else { crate::tx::offer::rate_me(q) }
}

/// `AMMLiquidity::getOffer` for a SINGLE-PATH leg that still has a live CLOB
/// tip (the anchored case — #106093637 BDB95F8A): the pool participates only
/// when its fee-adjusted SPOT is strictly better than the tip and beyond the
/// 1e-7 relative distance, and the offer it emits is ANCHORED at the tip
/// (`changeSpotPriceQuality`), falling back to maxOffer under fixAMMv1_2 when
/// the anchored form fails but maxOffer still beats the tip. The gates are
/// the same three `consume` applies before its own anchored turn — this is
/// that logic with the mutation left out, for the bridged walk's leg fills.
pub(crate) fn anchored_slice(
    sandbox: &Sandbox,
    amm: &Amm,
    pays_leg: &Leg,
    gets_leg: &Leg,
    clob: u64,
) -> Option<(Me, Me)> {
    anchored_slice_kind(sandbox, amm, pays_leg, gets_leg, clob).map(ClobSlice::amounts)
}

/// Which offer `AMMLiquidity::getOffer` answers a single-path CLOB tip with ([`anchored_slice_kind`]). rippled files
/// the two at different qualities: the anchored `changeSpotPriceQuality` offer at its amounts' quality,
/// `Quality{*amounts}` (AMMLiquidity.cpp:202-206 at 3.4.1, :179-183 at 3.5.0), fixAMMv1_2's fallback at the pool's
/// SPOT quality, `Quality{balances}`, because `maxOffer` builds every offer that way (:141-142 at 3.4.1, :118-119
/// at 3.5.0; the fallback returns it at :207-212 / :184-189).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClobSlice {
    /// `changeSpotPriceQuality`'s offer.
    Anchored(Me, Me),
    /// fixAMMv1_2: `maxOffer`, after `changeSpotPriceQuality` failed, its amounts' quality better than the tip's.
    MaxOffer(Me, Me),
}

impl ClobSlice {
    pub(crate) fn amounts(self) -> (Me, Me) {
        match self {
            ClobSlice::Anchored(i, o) | ClobSlice::MaxOffer(i, o) => (i, o),
        }
    }
}

/// [`anchored_slice`], saying which of the two offers it is.
pub(crate) fn anchored_slice_kind(
    sandbox: &Sandbox,
    amm: &Amm,
    pays_leg: &Leg,
    gets_leg: &Leg,
    clob: u64,
) -> Option<ClobSlice> {
    let pool_in = holds_for_offer(sandbox, &amm.account, gets_leg);
    let pool_out = holds_for_offer(sandbox, &amm.account, pays_leg);
    if pool_in.0 == 0 || pool_out.0 == 0 {
        return None;
    }
    // Finding 297 (#107056200 BD9C7473B84F): the stand-aside test is on
    // `Quality{balances}` — the RAW pool quality, no trading fee
    // (AMMLiquidity.cpp:181-183). rhTsmUJ's 6 XRP partial self-payment
    // met a 0.506% pool whose fee-inclusive spot sat 5.5e-8 inside the
    // tip, and the gate here let the tip take all 6 XRP; mainnet's raw
    // spot is 0.5% better, the pool generates its 52-drop anchored slice,
    // and the tip fills the other 5999948.
    //
    // The spot is getRate's: 0 — Quality(0), the best quality there is — when the pool's price cannot be
    // represented (1e-81 FOO against 1e20 BAR). rippled's `spotPriceQ <= clobQuality` and `withinRelativeDistance`
    // are then both false (AMMLiquidity.cpp:150-158 at 3.5.0) and the offer is generated, changeSpotPriceQuality first
    // and fixAMMv1_2's maxOffer when that fails. This used to stand aside on a spot of 0 as well.
    //
    // `Quality{balances}` and `Quality{maxAMMOffer->amount()}` (:152, :186-187) are getRate on the TAmounts' STAmounts,
    // an XRP side whole ([`rate_of_legs`]), as get_offer's own spot test reads it (flow/amm.rs `quality_of_me`).
    let spot = rate_of_legs(pool_in, pool_out, gets_leg.xrp, pays_leg.xrp);
    if spot >= clob {
        return None;
    }
    let (rs, rb) = (decode_rate(spot), decode_rate(clob));
    let dist = n_div(n_sub(rb, rs, Rnd::Near), rb, Rnd::Near);
    if n_cmp(dist, (LO, -22)) == Ordering::Less {
        return None; // within 1e-7 of the book — the pool stands aside
    }
    // `anchored_or`, keeping which offer it is.
    match anchored(pool_in, pool_out, gets_leg.xrp, pays_leg.xrp, clob, amm.tfee) {
        Anchored::Offer(i, o) => Some(ClobSlice::Anchored(i, o)),
        Anchored::Empty => None,
        Anchored::Failed => max_offer_amounts(pool_in, pool_out, amm.tfee, pays_leg.xrp, gets_leg.xrp)
            .filter(|(i, o)| rate_of_legs(*i, *o, gets_leg.xrp, pays_leg.xrp) < clob)
            .map(|(i, o)| ClobSlice::MaxOffer(i, o)),
    }
}

/// Settle one pool slice: the pool AND the taker, immediately. A slice is
/// its own flow iteration — "at any payment engine iteration, AMM offer can
/// only be consumed once" (BookStep.cpp:818) — so unlike the CLOB fills of
/// a level (offer.rs `cross_engine_to`'s per-level accumulator) its taker
/// debit never merges with neighbours. #106455038 136FE701 and #106455036
/// 1D61A047 calibrate that boundary from both sides.
fn settle_slice(
    sandbox: &mut Sandbox,
    taker: &[u8; 20],
    beneficiary: &[u8; 20],
    amm_account: &[u8; 20],
    pays_leg: &Leg,
    gets_leg: &Leg,
    take_in: Me,
    take_in_gross: Me,
    take_out: Me,
    // What the beneficiary is credited (≤ take_out): the pool parts with
    // `take_out`; a forward-swept turn's excess stays with the issuer
    // (finding 131).
    deliver: Me,
    // (want rate, rev-sized net ask, the walk's gross ask): a strand-tail
    // slice credits the DESTINATION NET, per the fwd rev-cache rule — the
    // pool still parts with the gross and the issuer destroys the
    // difference (`move_leg_gross`, the same shape as the input fee). See
    // `benef_net` on `cross_engine_to_net`; #106455063 69530872 and
    // #106455100 0E7D8887 are the specimens — single-slice full deliveries
    // whose destination lines carried the whole ×rate gross.
    benef_net: Option<(u64, Me, Me)>,
) {
    ox::move_leg_gross(sandbox, taker, amm_account, gets_leg, take_in, take_in_gross);
    match benef_net {
        Some((rate, net_ask, ask0)) => {
            // Finding 170 (see the walk's settle_taker!): a forward surplus
            // over the rev ask keeps the rev cache — setCacheLimiting.
            let net = if ox::me_cmp(deliver, ask0).is_ge() {
                net_ask
            } else {
                ox::mul_ratio(deliver, 1_000_000_000, rate as u128, false)
            };
            ox::move_leg_gross(sandbox, amm_account, beneficiary, pays_leg, net, take_out);
        }
        None => ox::move_leg_gross(sandbox, amm_account, beneficiary, pays_leg, deliver, take_out),
    }
}

/// Move a slice through the pool: taker pays `take_in` of gets, receives
/// `take_out` of pays.
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_slice(
    sandbox: &mut Sandbox,
    amm: &Amm,
    taker: &[u8; 20],
    beneficiary: &[u8; 20],
    pays_leg: &Leg,
    gets_leg: &Leg,
    take_in: Me,
    // What the taker parts with for `take_in` — the pool receives the net and
    // the input issuer destroys the difference. See `ox::move_leg_gross`.
    take_in_gross: Me,
    take_out: Me,
) {
    ox::move_leg_gross(sandbox, taker, &amm.account, gets_leg, take_in, take_in_gross);
    ox::move_leg(sandbox, &amm.account, beneficiary, pays_leg, take_out);
}

/// One AMM turn inside the crossing walk. `clob` is the next book
/// directory's getRate quality (None once the book is exhausted);
/// `threshold` is the taker's limit rate (u64::MAX = unlimited). Consumes
/// AMM liquidity when the pool's spot quality strictly beats the book
/// (beyond 1e-7 relative distance), moving balances in the sandbox.
/// Returns updated (rem_pays, rem_gets, used).
#[allow(clippy::too_many_arguments)]
/// `StrandFlow::limitOut` for a strand whose only non-constant step is this
/// pool: the output at which the strand's average quality equals the limit.
///
/// `BookStep::getQualityFunc` builds the pool's QualityFunction (AMMTag:
/// m = −f/poolIn, b = poolOut·f/poolIn, both at Nearest) and, when the taker
/// pays an in-side transfer rate, COMBINES it behind
/// `QualityFunction{Quality{trIn}, CLOBLikeTag}` (b₀ = 1/trIn at Nearest):
/// m ← b₀·m, b ← b₀·b. `outFromAvgQ` then evaluates (1/limit − b)/m under
/// Upward rounding per op — 1/limit rounds up, the negative difference
/// rounds toward zero (magnitude down), the positive quotient rounds up —
/// where `limit` is the crossing's INFLATED limitQuality (Quality{out,
/// sendMax}, OfferCreate.cpp flowCross), the walk's `threshold_self`.
///
/// Solving the net form (raw threshold, unscaled m/b) is the same algebra
/// but not the same roundings: #106703173 AE6C73F9 (FLR/BTC pool, fee 969,
/// FLR rate 1.003) — rippled out 5.509588100528479e-8, net form
/// 5.509588100530126e-8, and the two pool lines land two ulps off. With no
/// in-side rate (b₀ = 1, limit = threshold) this is the previous computation
/// verbatim. (finding 90)
fn qf_limit_out(
    pool_in: Me,
    pool_out: Me,
    tfee: u16,
    in_gross_rate: Option<u64>,
    threshold: u64,
    threshold_gross: u64,
) -> Option<Me> {
    let cfee = n_sub(N_ONE, fee_n(tfee), Rnd::Near);
    let mut m = n_div(cfee, pool_in, Rnd::Near);
    let mut b = n_div(n_mul(pool_out, cfee, Rnd::Near), pool_in, Rnd::Near);
    let lim = match in_gross_rate {
        Some(r) if r != 1_000_000_000 && threshold_gross != u64::MAX => {
            let b0 = n_div(N_ONE, n_norm((r as u128, -9)), Rnd::Near);
            m = n_mul(b0, m, Rnd::Near);
            b = n_mul(b0, b, Rnd::Near);
            decode_rate(threshold_gross)
        }
        _ => decode_rate(threshold),
    };
    if lim.0 == 0 || m.0 == 0 {
        return None;
    }
    let r1 = n_div(N_ONE, lim, Rnd::Up);
    let num = n_sub(b, r1, Rnd::Down);
    if num.0 == 0 {
        return None;
    }
    Some(n_div(num, m, Rnd::Up))
}

pub(crate) fn consume(
    sandbox: &mut Sandbox,
    amm: &Amm,
    taker: &[u8; 20],
    beneficiary: &[u8; 20],
    // See `settle_slice`: Some ⇒ the beneficiary is the strand destination
    // of a rate-bearing want leg and receives NET per the rev-cache rule.
    benef_net: Option<(u64, Me, Me)>,
    // Remaining GROSS in-cap (the walk's `gets_gross_cap` minus what it has
    // already debited): a slice that exhausts rem_gets debits this VERBATIM
    // — rippled's in-limited gross-primary rule (#106455039 A08513AF).
    in_gross_cap: Option<Me>,
    rem_pays: Me,
    rem_gets: Me,
    pays_leg: &Leg,
    gets_leg: &Leg,
    threshold: u64,
    // The crossing's limitQuality as rippled's flow() sees it: `Quality{out,
    // sendMax}` with sendMax = TakerGets × trIn rounded up (OfferCreate.cpp
    // flowCross), i.e. the walk's `threshold_self`. Equals `threshold` when
    // no in-side transfer rate applies. Only the QualityFunction limit solve
    // reads it (finding 90).
    threshold_gross: u64,
    sell: bool,
    clob: Option<u64>,
    // Payment-mode IN-side transfer rate (BookStep.cpp:770 rdrIn), exactly
    // as consume_fib charges it. The single-path tail consume was moving the
    // NET — #106455036 9D7FB3B1's 3-pool chain lost rcEGRE's 1.003 between
    // pool1 and pool2 (found by the full-ledger replay).
    in_gross_rate: Option<u64>,
    // rippled single-path LIMIT anchoring: when one strand remains and the
    // taker's limitQuality is better than the LOB tip, `qualityThreshold`
    // returns nullopt (BookStep.cpp:474-481), getOffer falls to maxOffer,
    // and the strand's `limitOut` sizes the fill by the AMM's LINEARISED
    // average-quality function (StrandFlow.h:680, QualityFunction AMMTag +
    // outFromAvgQ): 1/q(out) = b + m·out with m = −f/poolIn and
    // b = poolOut·f/poolIn, so out = (1/thr − b)/m, re-swapped through the
    // real curve for the in (AMMOffer::limitOut). #106455041 098271FA: the
    // CNY/XLM pool fills 29.9838423467 → 22.3648193416 at EXACTLY the
    // taker's 1.34067 limit; the exact-curve anchored slice lands 1e-4
    // small.
    limit_anchor: bool,
    // The book's RAW first directory entry, dead or alive — what
    // `BookStep::tip()` sees (BookTip::step walks the directory with no
    // funding, expiry or ownership check). It decides WHICH QualityFunction
    // sized this pass's `limitOut`; None = the AMM's (finding 166b).
    raw_tip: Option<u64>,
) -> (Me, Me, bool) {
    if amm_ctx_exhausted() {
        return (rem_pays, rem_gets, false);
    }
    // tfSell: the pays side is only a MINIMUM — once met it saturates to
    // zero while the sell keeps spending rem_gets. rippled's sell flow keeps
    // taking pool liquidity for the remaining IN; #106250947 46FC6146
    // (tfSell|IoC, 500 XRP): iter 3 is a pure anchored pool slice
    // (7434953 → 809868.177 PHNIX) taken AFTER the filed TakerPays was
    // covered — bailing here made the walk consume the 2044FBA6/9D836CDD
    // CLOB offers mainnet never touches.
    if ox::me_is_zero(rem_gets) || (!sell && ox::me_is_zero(rem_pays)) {
        return (rem_pays, rem_gets, false);
    }
    // pool.in = what the taker pays into the pool (spend = gets_leg);
    // pool.out = what the taker receives (want = pays_leg)
    let pool_in = holds_for_offer(sandbox, &amm.account, gets_leg);
    let pool_out = holds_for_offer(sandbox, &amm.account, pays_leg);
    if pool_in.0 == 0 || pool_out.0 == 0 {
        return (rem_pays, rem_gets, false);
    }
    // Spot-price quality embeds the trading fee: paying dIn yields
    // dOut = dIn·(1−f)·out/in, so rate = in / (out·(1−f)) — the feeless
    // ratio admitted fills rippled rejects at the boundary (#105035381
    // DDFDD49B killed vs 2C4DF181 filled, same pool).
    let omf_spot = n_sub(N_ONE, fee_n(amm.tfee), Rnd::Near);
    let spot = rate_of(pool_in, n_mul(pool_out, omf_spot, Rnd::Near));
    if std::env::var("DX_AMM").is_ok() {
        eprintln!("DX_AMM spot={spot:x} thr={threshold:x} clob={clob:?} tfee={} pool_in={pool_in:?} pool_out={pool_out:?}", amm.tfee);
    }
    if spot == 0 || spot > threshold {
        return (rem_pays, rem_gets, false);
    }
    // AMM participates only when strictly better than the CLOB and not
    // within 1e-7 relative distance of it (AMMLiquidity::getOffer).
    if let Some(qb) = clob {
        // Finding 297: judged on the RAW pool quality (no fee) — see
        // `anchored_slice`.
        let spot_raw = rate_of(pool_in, pool_out);
        if spot_raw == 0 || spot_raw >= qb {
            return (rem_pays, rem_gets, false);
        }
        let (rs, rb) = (decode_rate(spot_raw), decode_rate(qb));
        let dist = n_div(n_sub(rb, rs, Rnd::Near), rb, Rnd::Near);
        if n_cmp(dist, (LO, -22)) == Ordering::Less {
            return (rem_pays, rem_gets, false); // within 1e-7
        }
    }
    // Generated offer: anchored to the book when present (with the maxOffer
    // fallback of fixAMMv1_2), else maxOffer = 99% of pool.out.
    let max_offer = || -> Option<(Me, Me)> {
        // maxOut: `out * Number{99,-2}` is a Number multiply in its default
        // NEAREST mode; only the toAmount conversion is Downward. Rounding the
        // product down too costs one ulp whenever the 99% cap binds — a
        // pool-draining payment (#106704888 16B59A8C: 17.93069198232003 *
        // 0.99 = 17.7513850624968297 → rippled …83, ours …82), which the
        // rapido bot does to the LOVE/BONSAI pool every ledger. Same rule
        // `max_offer_amounts` pinned on 2026-08-07. (finding 88)
        let out = to_amount(
            n_mul(pool_out, (9_900_000_000_000_000, -16), Rnd::Near),
            pays_leg.xrp,
            Rnd::Down,
        );
        if out.0 == 0 || n_cmp(out, pool_out) != Ordering::Less {
            return None;
        }
        swap_asset_out(pool_in, pool_out, out, amm.tfee, gets_leg.xrp, pays_leg.xrp).map(|i| (i, out))
    };
    set_pool_offer_at_tip(false);
    let offer = if limit_anchor && threshold != u64::MAX {
        // StrandFlow::limitOut: out from the strand's QualityFunction at the
        // limit, then AMMOffer::limitOut re-swaps it for the in. The
        // closed form poolOut − poolIn/(f·thr) is the same algebra with
        // different roundings — #106703173 AE6C73F9 lands 3e-13 off it.
        (|| {
            let out_n = qf_limit_out(pool_in, pool_out, amm.tfee, in_gross_rate, threshold, threshold_gross)?;
            let out = to_amount(out_n, pays_leg.xrp, Rnd::Near);
            if out.0 == 0 || n_cmp(out, pool_out) != Ordering::Less {
                return None;
            }
            swap_asset_out(pool_in, pool_out, out, amm.tfee, gets_leg.xrp, pays_leg.xrp).map(|i| (i, out))
        })()
    } else if let Some(qb) = clob {
        anchored_or(pool_in, pool_out, gets_leg.xrp, pays_leg.xrp, qb, amm.tfee, || {
            // fixAMMv1_2: fall back to maxOffer when it still beats the book
            max_offer().filter(|(i, o)| rate_of(*i, *o) < qb)
        })
    } else {
        max_offer()
    };
    let Some((mut take_in, mut take_out)) = offer else {
        return (rem_pays, rem_gets, false);
    };
    // Finding 290: `forEachOffer` sets `ofrQ` to the AMM offer's OWN
    // `Quality{amounts}` and then runs `execOffer` on the CLOB tip, whose
    // first test is `*ofrQ != offer.quality() → return false`. The stream
    // goes on into the book after a pool offer only when that offer's
    // quality — of the amounts as GENERATED, before any clamp — equals the
    // tip's encoded quality. changeSpotPriceQuality's offer is priced
    // BETWEEN the spot and the tip (#106992486: 459164192.94 ATM for
    // 2395603301 drops = 0.19166 against a 0.19909 tip), so it usually
    // does not; finding 285's did.
    set_pool_offer_at_tip(clob.is_some_and(|qb| rate_of(take_in, take_out) == qb));
    // Single-path limit semantics: the binding limit is re-swapped directly
    // against the pool (AMMOffer::limitOut / limitIn). For a tfSell offer the
    // pays side (rem_pays) is only a minimum, not a cap — the taker takes the
    // surplus — so only rem_gets bounds the fill.
    // The delivery the beneficiary is credited; the pool parts with
    // `take_out`. Equal except in the forward-swept case below.
    let mut deliver_cap: Option<Me> = None;
    if !sell && n_cmp(take_out, rem_pays) == Ordering::Greater {
        take_out = rem_pays;
        match swap_asset_out(pool_in, pool_out, take_out, amm.tfee, gets_leg.xrp, pays_leg.xrp) {
            Some(i) => take_in = i,
            None => {
                // Finding 341: the pool took the iteration (getOffer created
                // its offer) and the re-swap for the want yields nothing —
                // rippled's strand is dry and flow() ends; the CLOB behind
                // the pool is never reached.
                mark_turn_rejected();
                return (rem_pays, rem_gets, false);
            }
        }
        // Finding 131 (#106734485 83E5899A): rippled's forward pass drives a
        // BookStep by its INPUT — `fwdImp` hands `limitStepIn` the whole
        // remaining input and a single-path pool re-swaps it in ONE
        // `swapAssetIn`; the reverse cache reinstates the reverse amounts only
        // when `limitStepOut(cache.out)` lands exactly on that input, which a
        // curve never does. When the carried input exceeds the reverse-sized
        // input by a rounding sliver (an upstream pool's rounded-up product —
        // 60.6931897 X against 60.69318969933 here), the pool takes the whole
        // input in one swap (3979.3788540239 Sketch, not the reverse
        // 3979.37885397957 plus a crumb swap of the sliver, …0231) and the
        // beneficiary is credited the request; the terminal DirectStep keeps
        // its cache within 1e-9 and the issuer holds the difference. An XRP
        // delivery has no issuer to hold it and receives the whole output.
        if n_cmp(rem_gets, take_in) == Ordering::Greater {
            let sliver = n_sub(rem_gets, take_in, Rnd::Near);
            let tiny = n_cmp(n_mul(sliver, (1_000_000_000, 0), Rnd::Near), rem_gets) == Ordering::Less;
            // `fwdImp`'s reconciliation: when the forward output exceeds the
            // reverse cache, `limitStepOut(cache.out)` re-sizes the offer to
            // the reverse amounts, and if THAT step input — the reverse net
            // re-grossed by the in-side rate — equals the forward input as
            // carried, the reverse amounts stand and the whole gross is
            // consumed (the fee absorbs the sliver). #106674483 8A50B39E:
            // the USD→XDX pool's reverse net 0.07005040855643557 re-grosses
            // over 1.002 to exactly the carried 0.07019050937354845, so the
            // pool moves the reverse pair and the chain stays exact; the
            // single swap of the sliver put the XDX and PLX lines one unit
            // off and broke the window's state hash. #106734485 (no rate):
            // 60.69318969933 ≠ the carried 60.6931897 — the sweep stands.
            let reconciles = match fwd_gross_in() {
                Some(g) => n_cmp(ox::gross_in(in_gross_rate, take_in), g) == Ordering::Equal,
                None => false,
            };
            if reconciles {
                let _ = sliver;
                settle_slice(
                    sandbox,
                    taker,
                    beneficiary,
                    &amm.account,
                    pays_leg,
                    gets_leg,
                    take_in,
                    fwd_gross_in().unwrap_or_else(|| ox::gross_in(in_gross_rate, take_in)),
                    take_out,
                    take_out,
                    benef_net,
                );
                return (ox::me_sub(rem_pays, take_out), (0, 0), true);
            }
            // Finding 147 (#106743109 8D712D436C1D, rGEEkK5: 544.290782 XRP
            // for up to 100,000 ARMY through the ARMY/XRP pool, one hop):
            // mainnet's reverse pass sizes the in from the want —
            // 99999.99992362 ARMY — and 7.638e-5 stays with the sender; the
            // sweep spent all 100,000 and the pool took the sliver. A
            // DOWNSTREAM pool fed by a previous step's product (#106734485,
            // finding 131) is still swept.
            if tiny && !fwd_first() {
                let whole = swap_asset_in(pool_in, pool_out, rem_gets, amm.tfee, pays_leg.xrp);
                if n_cmp(whole, rem_pays) != Ordering::Less {
                    take_in = rem_gets;
                    take_out = whole;
                    if !pays_leg.xrp {
                        deliver_cap = Some(rem_pays);
                    }
                }
            }
        }
    }
    if n_cmp(take_in, rem_gets) == Ordering::Greater {
        mark_in_limited();
        take_in = rem_gets;
        take_out = swap_asset_in(pool_in, pool_out, take_in, amm.tfee, pays_leg.xrp);
        // Finding 210 (#106823210 813F674F2C38, rapido5rxP, XRP → WETH →
        // LAWAS → LTC): rippled's `BookStep::fwdImp` — "the step produced
        // more output in the forward pass than the reverse pass while
        // consuming the same input (or less)" — re-prices the offer for the
        // CACHED out (`limitStepOut(cache_->out)`; single-path
        // `AMMOffer::limitOut` = `swapAssetOut`), and when the input that
        // requires equals the input provided it consumes that input and
        // produces the output the reverse pass requested. The surplus stays
        // in the pool. Only when the required input differs does the whole
        // forward swap go through and its surplus become the next hop's
        // carry (finding 204). The forward swap of the exact reverse input
        // 0.0001165445495622757 WETH yields 14360.3597828 LAWAS against the
        // reverse's 14360.35978279596 — Number's cancellation in
        // `swapAssetIn` keeps twelve digits — and the 4e-9 we carried
        // moved both pools' lines.
        // Finding 216 (#106644289 2F44ECDC153B, rwzNV6JacZWX tfSell|tfFillOrKill
        // 27.035411 XRP for 100594608.947363 FERAL through the FERAL/XRP pool;
        // the whole HIST60 window cascaded from it): a SELL crossing has no
        // cached out to re-anchor to. `CreateOffer::flowCross` replaces the
        // deliver amount of a sell with the largest representable one — "we
        // are selling, so we will accept *more* than the offer specified"
        // (OfferCreate.cpp:416-441) — so the reverse pass's `cache_->out` is
        // unbounded and `fwdImp`'s branch never fires: the pool parts with
        // the whole swap, 100594612.198335 FERAL. The bot sizes its offers
        // from the pool, so `swapAssetOut(TakerPays)` equalled the input
        // exactly and we re-anchored to the TakerPays, leaving 3.25 FERAL in
        // the pool. A payment's sell-mode hop keeps the re-anchor: its
        // `rem_pays` is the downstream reverse need, rippled's cached out.
        let sell_crossing = sell && threshold != u64::MAX;
        if n_cmp(take_out, rem_pays) == Ordering::Greater && !sell_crossing {
            if let Some(in_req) = swap_asset_out(pool_in, pool_out, rem_pays, amm.tfee, gets_leg.xrp, pays_leg.xrp) {
                if n_cmp(ox::gross_in(in_gross_rate, in_req), ox::gross_in(in_gross_rate, take_in)) == Ordering::Equal {
                    if std::env::var("DX_AMM").is_ok() {
                        eprintln!("DX_AMM F210 fwd re-anchored to the cached out {rem_pays:?} (swap gave {take_out:?})");
                    }
                    take_out = rem_pays;
                }
            }
        }
        // Finding 200: the in-limited re-swap can land ABOVE the remaining
        // want, and rippled's forward pass never delivers that surplus —
        // the strand's last DirectStep keeps its REVERSE cache whenever the
        // forward input exceeds it (`setCacheLimiting`, finding 170), so
        // the beneficiary is credited the reverse out — the want — while
        // the pool parts with the whole swap (the difference is redeemed
        // against the issuer). Finding 131's sliver branch already did this;
        // the plain in-limit did not. #106807323 9D5AD40FD56E (rw6khHVtjd,
        // tfPartialPayment 1400 XRP → 33567640.000661 FUZZY, third round
        // through the XRP/FUZZY pool): swapAssetOut(21496358.22437994) asks
        // 897232553 drops, one over the 897232552 left, so the pass is
        // in-limited and swapAssetIn yields 21496358.22438000 — 6e-8 over
        // the want. Mainnet's line lands on …9397072 (the want credited);
        // ours on …073.
        if !sell && !pays_leg.xrp && n_cmp(take_out, rem_pays) == Ordering::Greater {
            deliver_cap = Some(rem_pays);
        }
    }
    // Taker limit handling (rippled StrandFlow limitOut + post-check): the
    // requested OUT is trimmed via the pool's QualityFunction so the fill's
    // average quality equals the limit — outFromAvgQ computed under global
    // Upward rounding with m/b built at Near — then the achieved quality is
    // re-checked, forgiving only a 1e-7 relative round-off on trimmed
    // requests. Directed roundings decide the boundary (#105035381:
    // DDFDD49B killed at 6 ppm over, 2C4DF181 filled inside).
    if threshold != u64::MAX && n_cmp(rate_of_me_pair(take_in, take_out), decode_rate(threshold)) == Ordering::Greater {
        let thr_me = decode_rate(threshold);
        // Which QualityFunction sized this pass's `limitOut` (StrandFlow.h
        // :664-672 → BookStep::getQualityFunc → tip()): the AMM's curve only
        // when `tip()` hands back the AMM offer — generated against the
        // qualityThreshold of the RAW directory tip and strictly better than
        // it (BookStep.cpp:921-953). A LOB tip the pool cannot beat, live or
        // dead, makes the QF the CLOB's constant: no solve, remainingOut
        // untouched, adjustedRemOut=false, and a fill worse than the limit
        // is "Path rejected by limitQuality" outright. Finding 166b
        // (#106774713 5AC0BDFA, tfSell): the tip 795D3CE4 sat 0.006% inside
        // the pool's fee-inclusive spot and was UNFUNDED — rippled anchored
        // to it, could not, reaped it in forEachOffer and rejected the
        // in-capped max offer (49.6k out for 160 XRP, 0.8% under the limit);
        // we reaped it first, solved the limit and filled 25.475268 XRP.
        let qf_is_amm = match raw_tip {
            None => true,
            // LOB beyond the crossing's limit: qualityThreshold → nullopt →
            // maxOffer, whose quality is the feeless spot (AMMLiquidity.cpp
            // :136-144, Quality{balances}); the AMM wins when that beats
            // the LOB.
            Some(rq) if rq > threshold_gross => spot_upper_bound(sandbox, amm, pays_leg, gets_leg) < rq,
            Some(rq) => anchored_offer_quality(sandbox, amm, pays_leg, gets_leg, rq).is_some_and(|aq| aq < rq),
        };
        if !qf_is_amm {
            if std::env::var("DX_AMM").is_ok() {
                eprintln!("DX_AMM limit reject (CLOB quality function, no solve) raw_tip={raw_tip:?} thr={thr_me:?}");
            }
            return (rem_pays, rem_gets, false);
        }
        let Some(mut out_req) = qf_limit_out(pool_in, pool_out, amm.tfee, in_gross_rate, threshold, threshold_gross) else {
            return (rem_pays, rem_gets, false);
        };
        let mut adjusted = true;
        if !sell && n_cmp(out_req, rem_pays) != Ordering::Less {
            out_req = rem_pays;
            // `adjustedRemOut` belongs to the STRAND: when the driver already
            // trimmed remainingOut to this very solve, the request arrives
            // equal to it and the forgiveness must survive. Finding 223
            // (#106831931 202239C6B762, tfPartialPayment+tfLimitQuality
            // 1106798 XRPS → 1984.11 CNY): the ask trimmed to
            // 0.09999996787867368 CNY, the fill 1.3e-9 over the limit —
            // mainnet delivers exactly that, we answered tecPATH_DRY.
            adjusted = rem_out_trimmed();
        }
        let out_amt = to_amount(out_req, pays_leg.xrp, Rnd::Near);
        if out_amt.0 == 0 {
            return (rem_pays, rem_gets, false);
        }
        let Some(in_req) = swap_asset_out(pool_in, pool_out, out_amt, amm.tfee, gets_leg.xrp, pays_leg.xrp) else {
            return (rem_pays, rem_gets, false);
        };
        take_in = in_req;
        take_out = out_amt;
        if n_cmp(take_in, rem_gets) == Ordering::Greater {
            mark_in_limited();
            // `adjustedRemOut` is settled by limitOut ALONE, before the
            // passes cap the input (StrandFlow.h:664-672): an in-clamped
            // fill whose OUT the limit solve trimmed keeps the 1e-7
            // forgiveness. Finding 166 (#106759265 7556BE4A, IoC sell): the
            // clamped fill landed 1.4e-14 over the limit — rippled fills it,
            // the reset here killed it (tecKILLED vs tesSUCCESS).
            take_in = rem_gets;
            take_out = swap_asset_in(pool_in, pool_out, take_in, amm.tfee, pays_leg.xrp);
        }
        if take_in.0 == 0 || take_out.0 == 0 {
            return (rem_pays, rem_gets, false);
        }
        let q = rate_of_me_pair(take_in, take_out);
        if n_cmp(q, thr_me) == Ordering::Greater {
            // Achieved quality below the limit: tolerate only trimmed
            // requests within 1e-7 relative distance.
            let dist = n_div(n_sub(q, thr_me, Rnd::Near), thr_me, Rnd::Near);
            if !adjusted || n_cmp(dist, (LO, -22)) != Ordering::Less {
                if std::env::var("DX_AMM").is_ok() {
                    eprintln!("DX_AMM limit reject q={q:?} thr={thr_me:?} adjusted={adjusted}");
                }
                // Finding 339 (#107080701 8EB3E8F0B045, rPztkopz IoC buying
                // 436 drops for 0.000619 RLUSD): iteration 1 took 435 drops
                // off the tip; iteration 2's tryAMM anchored the pool on the
                // next tip (quality tie → the AMM offer is the source), the
                // one-drop slice cost 1.4209e-6 against a 1.4197e-6 limit,
                // "Path rejected by limitQuality", "Total flow: out 435".
                // We stepped onto that tip and filled the drop (10 muts v 7).
                mark_turn_rejected();
                return (rem_pays, rem_gets, false);
            }
        }
    }
    if take_in.0 == 0 || take_out.0 == 0 {
        // Finding 341 (#107093372 BE1B5D257244, rogue5Hn 12.814 XAH →
        // 0.19223 RLUSD, tfPartialPayment): iteration 2's tryAMM anchored the
        // pool on the next tip (150 XAH/RLUSD; the pool's 68 beats it) and
        // the forward pass swapped the 1.55e-12 XAH remainder for NOTHING
        // — "Non-limiting step found dry", "All strands dry", Total flow =
        // iteration 1. We declined the zero slice and filled the remainder
        // from the tip behind the pool, crediting a line mainnet never
        // touched (10 muts v 9). The pool took the iteration: the walk ends.
        mark_turn_rejected();
        return (rem_pays, rem_gets, false);
    }
    // Finding 131: an input-clamped fill's output beyond the want is the
    // forward pass's whole product; report it for the carry.
    // Finding 204: in SELL mode (an input-driven intermediate payment hop) the
    // slice runs past the want too, and that surplus is the next hop's carry.
    if n_cmp(take_out, rem_pays) == Ordering::Greater {
        add_fwd_excess(n_sub(take_out, rem_pays, Rnd::Near));
    }
    let deliver = deliver_cap.unwrap_or(take_out);
    if std::env::var("DX_AMM").is_ok() {
        eprintln!("DX_AMM CONSUMED acct={} take_in={take_in:?} take_out={take_out:?} spot={spot:x} thr={threshold:x} clob={clob:?}",
            hex::encode(amm.account));
    }
    settle_slice(
        sandbox,
        taker,
        beneficiary,
        &amm.account,
        pays_leg,
        gets_leg,
        take_in,
        match in_gross_cap {
            // The slice that exhausts the walk's net avail is gross-primary:
            // the remaining cap verbatim (see the param note).
            Some(cap) if n_cmp(take_in, rem_gets) != Ordering::Less => cap,
            _ => ox::gross_in(in_gross_rate, take_in),
        },
        take_out,
        deliver,
        benef_net,
    );
    (
        ox::me_sub(rem_pays, deliver),
        ox::me_sub(rem_gets, take_in),
        true,
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn xrp_nearest_rounds_exact_ties_to_even() {
        // F74: Number::operator rep() semantics for drops.
        let d = |m: u128, e: i32| to_amount((m, e), true, Rnd::Near).0;
        assert_eq!(d(25, -1), 2); // 2.5 → 2 (tie, even)
        assert_eq!(d(35, -1), 4); // 3.5 → 4 (tie, odd)
        assert_eq!(d(251, -2), 3); // 2.51 → 3
        assert_eq!(d(249, -2), 2); // 2.49 → 2
        assert_eq!(d(2611709076568765, -10), 261171); // #105843839 limitOut drop
        assert_eq!(d(7, 0), 7);
        assert_eq!(d(0, 0), 0);
    }

    use super::*;

    /// getRate's half-up division, pinned to finding 47's arbitration
    /// (#106674439 iter 12): rate(25.46390555628346 / 253656720 drops) —
    /// exact 1.0038726967802571916…e-7 — must land …257 (half-up), where a
    /// ceiling lands …258 and costs the taker +2e-14 on the partial fill.
    #[test]
    fn n_div_rate_is_half_up_at_16() {
        assert_eq!(n_div_rate((2546390555628346, -14), (253656720, 0)), (1003872696780257, -22));
        // The old ceiling disagrees on exactly this class.
        assert_eq!(n_div((2546390555628346, -14), (253656720, 0), Rnd::Up), (1003872696780258, -22));
        // A tail at/above half rounds up in both worlds (the degenerate
        // class every earlier calibration specimen happened to sit in).
        assert_eq!(n_div_rate((15, 0), (8, 0)), (1875000000000000, -15));
        // Finding 129: the +5 lands on the SEVENTEENTH digit when num < den
        // (a 17-digit quotient), and Number's nearest then carries it — 1/3
        // is 33333333333333333 + 5 → …338 → …334. Only an exact tail of zero
        // stays (15/8 above: …0005 is a tie, and 16 digits of …000 are even).
        assert_eq!(n_div_rate((1, 0), (3, 0)), (3333333333333334, -16));
        assert_eq!(n_div_rate((2, 0), (3, 0)), (6666666666666667, -16));
    }

    /// `ammLPTokens` = sqrt(a*b), rounded DOWNWARD, with XRP in DROPS.
    ///
    /// Pinned to mainnet #105666951 `07DC0E81`: 100 XRC against "10000000"
    /// drops mints exactly 31622.77660168379. Reading the XRP side as 10 gives
    /// 31.6 — a 1000x error the placeholder was hiding.
    #[test]
    fn amm_lp_tokens_matches_mainnets_initial_mint() {
        let minted = amm_lp_tokens((100, 0), (10_000_000, 0));
        assert_eq!(crate::tx::offer::me_to_value_string(minted), "31622.77660168379");

        // Downward, never up: sqrt(2) must truncate at 16 digits, and a perfect
        // square must not drift off its exact root.
        assert_eq!(
            crate::tx::offer::me_to_value_string(amm_lp_tokens((2, 0), (1, 0))),
            "1.414213562373095"
        );
        assert_eq!(crate::tx::offer::me_to_value_string(amm_lp_tokens((4, 0), (4, 0))), "4");
        assert_eq!(amm_lp_tokens((0, 0), (10, 0)), (0, 0));
    }

    /// Equation 3 against #105719563 `98A6B1C4`'s pool: 4435 PLX into
    /// 1793413.846406219 at fee 250, against 152935.7034799657 LPT.
    ///
    /// ⚠ Asserted with a TOLERANCE, deliberately. `c = sqrt(f2^2 + r/f1) - f2`
    /// subtracts two ~1.0012 values to get ~0.00124, so ~3 digits die in the
    /// cancellation and the last few digits of the result depend on the
    /// mantissa width — and rippled's `Number` has three configurable scales
    /// (Small 16-digit, LargeLegacy/Large 19-digit) where our `Me` only ever
    /// models 16. Pinning an exact string here would assert our own rounding,
    /// not rippled's. Exactness is judged where it is observable: DX_VALCHECK
    /// on the stored LPTokenBalance and LP trust line.
    #[test]
    fn single_asset_deposit_mints_mainnets_lp_tokens() {
        let minted = lp_tokens_out(
            me("1793413.846406219"),
            me("4435"),
            me("152935.7034799657"),
            250,
        );
        let got: f64 = crate::tx::offer::me_to_value_string(minted).parse().unwrap();
        let exact = 188.746914348168_72_f64; // 50-digit reference of Equation 3
        assert!(
            ((got - exact) / exact).abs() < 1e-11,
            "Equation 3 gave {got}, expected ≈{exact}"
        );

        // Shape guards: a fee-free pool still mints, and nothing is minted for
        // a zero deposit or against a pool with no tokens outstanding.
        assert!(lp_tokens_out(me("1000"), me("100"), me("500"), 0).0 > 0);
        assert_eq!(lp_tokens_out(me("1000"), (0, 0), me("500"), 250), (0, 0));
        assert_eq!(lp_tokens_out(me("1000"), me("100"), (0, 0), 250), (0, 0));
        // fixAMMv1_3 then quantizes the mint to the POOL's ulp: #105666725
        // 4FAE75AC's pool is 22752296.08014551 (ulp 1e-8), so Equation 3's
        // 32.98772104121774 is credited as exactly 32.98772104.
        assert_eq!(
            crate::tx::offer::me_to_value_string(adjust_lp_tokens_out(
                me("22752296.08014551"),
                me("32.98772104121774")
            )),
            "32.98772104"
        );
        // A pool small enough to represent the whole amount leaves it alone.
        assert_eq!(adjust_lp_tokens_out(me("10"), me("1.5")), me("1.5"));

        // Charging a fee mints strictly fewer tokens for the same deposit.
        let free = lp_tokens_out(me("1000"), me("100"), me("500"), 0);
        let charged = lp_tokens_out(me("1000"), me("100"), me("500"), 1000);
        assert!(n_cmp(charged, free) == Ordering::Less);
    }

    fn me(s: &str) -> Me {
        let (int, frac) = match s.split_once('.') {
            Some((a, b)) => (a, b),
            None => (s, ""),
        };
        let digits = format!("{int}{frac}");
        let m: u128 = digits.trim_start_matches('0').parse().unwrap();
        n_norm((m, -(frac.len() as i32)))
    }

    /// `QualityFn` must reproduce rippled's `QualityFunction` algebra, and the
    /// solved output must ROUND-TRIP: feeding it back through `m*out + b` has
    /// to land on `1/limit`. That check needs no external number and catches a
    /// sign or unit error immediately.
    #[test]
    fn a_solved_output_lands_exactly_on_the_limit() {
        // #106134431's leg B pool: 107 107 916 717 drops / 1.692470077908021
        // BTC, trading fee 0.
        let pool_in = (107_107_916_717u128, 0i32);
        let pool_out = me("1.692470077908021");
        let amm = QualityFn::amm(pool_in, pool_out, 0).expect("pool is live");
        assert_eq!(amm.b, n_div(pool_out, pool_in, Rnd::Near), "b = out/in at fee 0");
        assert_eq!(amm.mneg, n_div(N_ONE, pool_in, Rnd::Near), "|m| = 1/in at fee 0");

        // Leg A is a CLOB at 0.00000102695147247967 RLUSD per drop.
        let clob = QualityFn::clob(me("0.00000102695147247967")).expect("live book");
        assert_eq!(clob.mneg, (0, 0), "a CLOB step is constant");

        // Strand order: source first (leg A), then leg B.
        let mut qf = clob;
        qf.combine(&amm);
        assert!(qf.mneg.0 != 0, "the composed function is NOT constant");

        let limit = me("65044.98739782016");
        let out = qf.out_from_avg_q(limit).expect("spot beats the limit, so a cap exists");

        // ROUND TRIP: 1/q(out) = b - |m|*out must equal 1/limit.
        let back = n_sub(qf.b, n_mul(qf.mneg, out, Rnd::Near), Rnd::Near);
        let inv = n_div(N_ONE, limit, Rnd::Near);
        let (bm, be) = (n_norm(back), n_norm(inv));
        let rel = if bm.1 == be.1 {
            (bm.0 as i128 - be.0 as i128).unsigned_abs()
        } else {
            u128::MAX
        };
        assert!(rel <= 4, "round-trip lands on 1/limit (within {rel} ulp)");

        // And against an independent reference (40-digit Decimal, same algebra):
        // (b - 1/limit)/|m| = 0.001415360439672 BTC.
        let want = me("0.001415360439672");
        let ratio = n_div(out, want, Rnd::Near);
        assert!(
            n_cmp(ratio, me("0.999999")) == Ordering::Greater
                && n_cmp(ratio, me("1.000001")) == Ordering::Less,
            "cap {out:?} must match the reference 0.001415360439672 BTC",
        );
    }

    /// A strand with no AMM has a CONSTANT quality function, so there is
    /// nothing to solve — rippled returns `remainingOut` unchanged, leaving
    /// `adjustedRemOut` false. Getting this wrong would silently enable the
    /// 1e-7 judge tolerance on pure-CLOB strands.
    #[test]
    fn a_pure_clob_strand_has_no_solution() {
        let mut qf = QualityFn::clob(me("0.5")).expect("live");
        qf.combine(&QualityFn::clob(me("2")).expect("live"));
        assert_eq!(qf.mneg, (0, 0), "still constant after combining two CLOBs");
        assert_eq!(qf.out_from_avg_q(me("1")), None, "nothing to solve");
    }

    /// When the strand's BEST quality already misses the limit, no output size
    /// rescues it: `out <= 0` -> None.
    #[test]
    fn a_strand_whose_spot_misses_the_limit_has_no_positive_solution() {
        let amm = QualityFn::amm((1_000_000u128, 0i32), me("1"), 0).expect("live");
        // spot = 1e-6 out per in; a limit demanding 1e-3 out per in is
        // unreachable (rate = 1000 in per out).
        assert_eq!(amm.out_from_avg_q(me("1000")), None);
    }

    /// A quality-anchored offer whose proposed take rounds to the WHOLE pool
    /// is shaved by `reduceOffer` and retried, not abandoned.
    ///
    /// rippled `getAMMOfferStartWithTakerGets` (AMMHelpers.h): `swapAssetOut`
    /// answers a request for all of `pool.out` (denom <= 0) with the maximum
    /// amount, no target quality accepts that, so `getAmounts(reduceOffer(out))`
    /// follows. We returned no anchored offer at all and fell back to the 99%
    /// `maxOffer`.
    ///
    /// #108321579 A32085229A09 (a Batch inner Payment draining the
    /// xOracleGG/XRP pool against a book tip of 0.001 xOracleGG per drop):
    /// pool 9201636610000000e-29 xOracleGG / 1 623 197 drops, fee 1000. The
    /// ledger's own numbers fix the two turns: 1 623 197 -> 163 -> 1 drop, the
    /// pool's xOracleGG ending at 1523838140949577e-22 (we walked
    /// 1 623 197 -> 16 232 -> 1 and ended at 1523779831658831e-22).
    #[test]
    fn an_anchored_take_of_the_whole_pool_is_reduced_not_dropped() {
        let target = 0x5203_8d7e_a4c6_8000u64;
        let pool_in: Me = (9_201_636_610_000_000u128, -29i32);
        let pool_out: Me = (1_623_197u128, 0i32);
        let (in1, out1) = anchored_offer(pool_in, pool_out, false, true, target, 1000)
            .expect("the reduced offer stands");
        assert_eq!(out1, (1_623_034u128, 0i32), "1 623 197 x 0.9999, truncated");

        let pool_in2 = n_add(pool_in, in1, Rnd::Near);
        let (in2, out2) = anchored_offer(pool_in2, (163u128, 0i32), false, true, target, 1000)
            .expect("the second turn needs no reduction");
        assert_eq!(out2, (162u128, 0i32), "leaves the pool its last drop");
        assert_eq!(
            n_norm(n_add(pool_in2, in2, Rnd::Near)),
            n_norm((1_523_838_140_949_577u128, -22i32)),
            "the pool's xOracleGG balance in ledger #108321579"
        );
    }

    /// An anchored offer that rounds down to nothing is "no valid offer":
    /// the fixAMMv1_2 `maxOffer` fallback is NOT tried (see [`Anchored`]).
    ///
    /// #108328631 7EFCDA7C861F, second turn: the pool is down to
    /// 8961960769624399e-19 xOracleGG / 2 drops against the same 0.001 tip.
    /// The quadratic's root is 0.66 of a drop, so takerGets is 0; rippled left
    /// the two drops (AccountRoot E4E40C5A FinalFields.Balance "2") and took
    /// its next drop from the book. We sold one through the 99% maxOffer.
    #[test]
    fn an_empty_anchored_offer_does_not_fall_back_to_max_offer() {
        let target = 0x5203_8d7e_a4c6_8000u64;
        let pool_in: Me = (8_961_960_769_624_399u128, -19i32);
        let pool_out: Me = (2u128, 0i32);
        assert!(matches!(anchored(pool_in, pool_out, false, true, target, 1000), Anchored::Empty));
        let fell_back = std::cell::Cell::new(false);
        let offer = anchored_or(pool_in, pool_out, false, true, target, 1000, || {
            fell_back.set(true);
            max_offer_amounts(pool_in, pool_out, 1000, true, false)
        });
        assert_eq!(offer, None);
        assert!(!fell_back.get(), "the fallback is for a FAILED anchored offer only");
    }

    /// `max_offer` must reproduce rippled's `AMMLiquidity::maxOffer` exactly.
    ///
    /// Both amounts come from the FFI trace of 2026-08-07, not from working the
    /// formula backwards:
    ///   #106137477 pool 21 830 175 drops / 115.121893423695 BBRL, fee 1000 ->
    ///     `getOffer, created 2183017500/XRP 113.970674489458/BBRL`
    ///   #106134431 pool 107 107 916 717 drops / 1.692470077908021 BTC, fee 0 ->
    ///     `getOffer, created 10605698837763/XRP 1.675545377128941/BTC`
    /// In both the pool's IN side is XRP and the OUT side an IOU.
    #[test]
    fn max_offer_matches_rippleds_traced_amounts() {
        // #106137477 — BBRL pool, 1% trading fee.
        let (inp, out) = max_offer_amounts(
            (21_830_175u128, 0i32),
            me("115.121893423695"),
            1000,
            /*out_xrp=*/ false,
            /*in_xrp=*/ true,
        )
        .expect("maxOffer exists");
        assert_eq!(out, me("113.970674489458"), "maxOut is 99% of the out side");
        assert_eq!(inp, (2_183_017_500u128, 0i32), "in is swapAssetOut of that");

        // #106134431 — BTC pool, no trading fee.
        let (inp2, out2) = max_offer_amounts(
            (107_107_916_717u128, 0i32),
            me("1.692470077908021"),
            0,
            false,
            true,
        )
        .expect("maxOffer exists");
        assert_eq!(out2, me("1.675545377128941"), "99% of the BTC side");
    }

    /// The strand-activation bound must NOT charge the trading fee. rippled
    /// filters strands on an OPTIMISTIC `qualityUpperBound` — the best the
    /// strand could conceivably do — and only then does execution apply the
    /// fee. Charging it in the bound makes a strand look unusable that rippled
    /// still builds, and a strand that is never built reaps nothing.
    ///
    /// #105922825 851508DADF49 lives entirely in that gap: pool
    /// 2005007.508042841 RLUSD / 1869858318641 drops at TradingFee 208, against
    /// a limit of 1.0723 RLUSD per 1e6 drops. Feeless the pool is INSIDE the
    /// limit; with the 0.208% fee applied it is outside it. Mainnet builds the
    /// strand and reaps the expired book tip; charging the fee here would not.
    #[test]
    fn the_strand_activation_bound_does_not_charge_the_fee() {
        let pool_in = me("2005007.508042841");
        let pool_out = (1_869_858_318_641u128, 0i32);
        let limit = rate_of(me("1.0723"), (1_000_000, 0));

        let feeless = rate_of(pool_in, pool_out);
        let with_fee = rate_of(
            pool_in,
            n_mul(pool_out, n_sub(N_ONE, fee_n(208), Rnd::Near), Rnd::Near),
        );

        assert!(feeless < with_fee, "the fee can only make the pool look worse");
        assert!(
            feeless <= limit,
            "feeless {feeless:x} is inside the limit {limit:x} — rippled builds the strand",
        );
        assert!(
            with_fee > limit,
            "fee-inclusive {with_fee:x} is outside it — which is why nothing crosses",
        );
    }

    /// Mainnet tx 4ED3F03D… (ledger 105035380): LEDGEND→XRP self-arb,
    /// TradingFee 0. Pool 1071.86732039761 LEDGEND / 241,780,980 drops.
    #[test]
    fn swap_in_matches_mainnet_ledgend_fill() {
        let out = swap_asset_in(me("1071.86732039761"), (241_780_980, 0), me("27.1356091373919"), 0, true);
        assert_eq!(out, (5_969_842, 0));
    }

    /// Mainnet tx 9E5C67FE… (ledger 105666725): aura→XRP, TradingFee 254.
    #[test]
    fn swap_in_matches_mainnet_aura_fill() {
        let out = swap_asset_in(me("5948941191.77095"), (7_604_882_252, 0), me("200000"), 254, true);
        assert_eq!(out, (255_013, 0));
    }

    /// Mainnet tx D8A3244B… (ledger 105035381): XRP→Mars OfferCreate fill,
    /// TradingFee 1000. Delivered exactly 0.8942732854482 Mars — the
    /// directed-rounding tail that plain rational arithmetic misses.
    #[test]
    fn swap_in_matches_mainnet_mars_fill() {
        let out = swap_asset_in((177_984_940, 0), me("179.7202514951749"), (899_058, 0), 1000, false);
        assert_eq!(out, (8_942_732_854_482_000, -16));
    }

    /// AMM-favoring rounding: buying back the delivered amount never costs
    /// more than what was swapped in.
    #[test]
    fn swap_out_bounds_swap_in() {
        let pool_in = me("1071.86732039761");
        let pool_out = (241_780_980u128, 0);
        let inp = me("27.1356091373919");
        let out = swap_asset_in(pool_in, pool_out, inp, 0, true);
        let back = swap_asset_out(pool_in, pool_out, out, 0, false, false).unwrap();
        assert!(n_cmp(back, inp) != Ordering::Greater);
    }

    /// The AMM keylet must reproduce the mainnet AMMID of the XRP/LEDGEND
    /// pool (6DAA4FDF…).
    #[test]
    fn amm_keylet_matches_mainnet_ammid() {
        let mut led_cur = [0u8; 20];
        led_cur[..7].copy_from_slice(b"LEDGEND");
        let mut c = [0u8; 20];
        c.copy_from_slice(&hex::decode("4C454447454E4400000000000000000000000000").unwrap());
        let iss = <[u8; 20]>::try_from(
            hex::decode("2FA8DB6A7F8FE411B3759B82FE19D983496EA501").unwrap().as_slice(),
        )
        .unwrap();
        let key = keylet::amm_key(&[0u8; 20], &[0u8; 20], &c, &iss);
        assert_eq!(
            hex::encode_upper(key.0),
            "6DAA4FDF97EBFFF94E197FFAF09E9982E1CDE2A0F3D3AF4CB5539BF3A28C8502"
        );
    }
}

#[cfg(test)]
mod large330_tests {
    use super::*;
    use crate::tx::number::{MantissaScale, ScaleGuard};

    /// AMMCreate on devnet #5595244 (campaign 25, 0-13): 200 CLW against
    /// 20 XRP. `ammLPTokens` is `root2(200 × 20000000)` under Downward, then
    /// `toSTAmount` (AMMHelpers.cpp:43-52): 63245.55320336758 on devnet, where
    /// Number runs at nineteen digits, 63245.55320336755 at mainnet's sixteen.
    #[test]
    fn the_initial_lp_mint_follows_the_number_scale() {
        let (clw, drops): (Me, Me) = ((2_000_000_000_000_000, -13), (20_000_000, 0));
        assert_eq!(amm_lp_tokens(clw, drops), (6_324_555_320_336_755, -11));
        let _scale = ScaleGuard::new(MantissaScale::Large330);
        assert_eq!(amm_lp_tokens(clw, drops), (6_324_555_320_336_758, -11));
    }

    /// At Large330 the `n_*` helpers are `Number` operations whose results
    /// keep nineteen digits from one call to the next (the vectors are
    /// rippled's own, src/tests/libxrpl/basics/Number.cpp:787-789, 1095,
    /// 1247, 276-279), and a value becomes a 16-digit amount only through
    /// `to_amount` / `st_iou`, under the mode given.
    #[test]
    fn the_helpers_carry_nineteen_digits_and_amounts_keep_sixteen() {
        let _scale = ScaleGuard::new(MantissaScale::Large330);
        let third: Me = (3_333_333_333_333_333_333, -19);
        assert_eq!(n_div((1, 0), (3, 0), Rnd::Near), third);
        assert_eq!(n_div((2, 0), (3, 0), Rnd::Up), (6_666_666_666_666_666_667, -19));
        assert_eq!(n_div((2, 0), (3, 0), Rnd::Down), (6_666_666_666_666_666_666, -19));
        let root2: Me = (1_414_213_562_373_095, -15);
        assert_eq!(n_mul(root2, root2, Rnd::Near), (1_999_999_999_999_999_862, -18));
        assert_eq!(n_mul(root2, root2, Rnd::Down), (1_999_999_999_999_999_861, -18));
        assert_eq!(n_sqrt((2, 0)), (1_414_213_562_373_095_049, -18));
        assert_eq!(n_add((1_000_000_000_000_000, -15), (6_555_555_555_555_555, -29), Rnd::Near), (1_000_000_000_000_065_556, -18));
        assert_eq!(n_sub((1, 0), third, Rnd::Near), (6_666_666_666_666_666_667, -19));
        assert_eq!(n_sub(third, (1, 0), Rnd::Near), (0, 0));
        assert_eq!(n_cmp(third, (3_333_333_333_333_333, -16)), Ordering::Greater);
        assert_eq!(n_pow((2, 0), 10), (1_024_000_000_000_000_000, -15));

        assert_eq!(to_amount(third, false, Rnd::Up), (3_333_333_333_333_334, -16));
        assert_eq!(to_amount(third, false, Rnd::Down), (3_333_333_333_333_333, -16));
        assert_eq!(to_amount(third, false, Rnd::Near), (3_333_333_333_333_333, -16));
        // `toAmount` installs its mode for XRP only: an IOU follows the ambient one.
        assert_eq!(to_amount_ambient(third, false, Rnd::Up, Rnd::Near), (3_333_333_333_333_333, -16));
        assert_eq!(to_amount_ambient((25, -1), true, Rnd::Up, Rnd::Near), (3, 0));
        assert_eq!(to_amount_ambient((25, -1), true, Rnd::Down, Rnd::Up), (2, 0));
        assert_eq!(st_iou(third, Rnd::Up), (3_333_333_333_333_334, -16));
        assert_eq!(st_amount(third, false, Rnd::Up), (3_333_333_333_333_334, -16));
        assert_eq!(st_amount((1_234_567, 0), true, Rnd::Up), (1_234_567, 0));
        // A quality and an IOU amount stay at sixteen digits.
        assert_eq!(n_norm_pub(third), (3_333_333_333_333_333, -16));
        assert_eq!(rate_of((1, 0), (3, 0)), rate_of((1_000_000_000_000_000, -15), (3_000_000_000_000_000, -15)));
        // `adjustLPTokens`: (T + t) − T under Downward, each an LP amount.
        let lpt: Me = (6_324_555_320_336_758, -11);
        assert_eq!(adjust_lp_tokens(lpt, (1_000_000_000_000_000, -15), true), (1_000_000_000_000_000, -15));
        assert_eq!(adjust_lp_tokens(lpt, (1_234_567_890_123_456, -20), true), (1_234_567_000_000_000, -20));
    }

    /// `swapAssetOut` at Large330: `pool.out - assetOut` is `TOut - TOut`, an AMOUNT (AMMHelpers.h:555-556) — for
    /// an IOU `IOUAmount::operator-=`, the difference cut to sixteen digits under the Downward mode in force —
    /// while every other step mixes a Number in and keeps nineteen. The numbers are libxrpl 3.4.1's own
    /// (`AMMLiquidity::getOffer` trace, mainnet #106743104 F8084760 replayed with SingleAssetVault enabled, second
    /// Fibonacci slice): balances 1717.88520463883 / 24.06851082715967, out 0.005956956429722, fee 1 % →
    /// in 0.4295776216216354. All nineteen digits throughout give …210586, sixteen throughout …222223.
    #[test]
    fn swap_asset_out_subtracts_the_out_amounts_as_amounts() {
        let _scale = ScaleGuard::new(MantissaScale::Large330);
        let inp = swap_asset_out((171_788_520_463_883, -11), (2_406_851_082_715_967, -14), (5_956_956_429_722_000, -18), 1000, false, false);
        assert_eq!(inp.map(n_norm_pub), Some((4_295_776_216_216_354, -16)));
    }

    /// `cur.out * kFib[n]` is `Number{IOUAmount} * Number{uint32}` under the ambient mode, and the path engine
    /// runs at ToNearest: libxrpl 3.4.1's own slices (`AMMLiquidity::getOffer, created …` in its flow trace of
    /// mainnet multi-path payments replayed at Large330) are the product rounded to NEAREST in 68 of 68 slices
    /// where nearest and downward differ, e.g. 558.517350148429 × 21 = 11728.864353117009 → 11728.86435311701.
    /// Nothing in that expression depends on the scale but Number's width, so at the Small scale it is the
    /// sixteen-digit product at nearest too (Number's multiply is fuzzed against libxrpl at both scales).
    ///
    /// At the Small scale the choice is almost never visible: the first slice's out is `pool.out - ratio`, twelve
    /// or thirteen digits, and no slice larger than out0 × 2584 fits in a pool, so the product is exact. It shows
    /// only when out0 carries fourteen digits (the pool's out balance within 0.025 % above a power of ten) from
    /// the fifteenth iteration on: 2500.1234567891 × 987 = 2467621.8518508417.
    #[test]
    fn a_fibonacci_slice_multiplies_at_nearest() {
        let out0: Me = (2_500_123_456_789_100, -12);
        assert_eq!(fib_slice_out(out0, 8, false), (2_000_098_765_431_280, -11), "exact: nothing to round");
        assert_eq!(fib_slice_out(out0, 987, false), (2_467_621_851_850_842, -9), "Small: nearest, not …841");
        assert_eq!(fib_slice_out((6_862_360, 0), 21, true), (144_109_560, 0), "XRP slices are whole drops");
        let _scale = ScaleGuard::new(MantissaScale::Large330);
        assert_eq!(fib_slice_out((5_585_173_501_484_290, -13), 21, false), (1_172_886_435_311_701, -11), "libxrpl's own slice");
    }

    /// Outside a guard — mainnet — nothing has moved: sixteen digits in,
    /// sixteen out, and the amount conversions hand the pair back.
    #[test]
    fn the_small_scale_is_untouched() {
        assert_eq!(n_div((1, 0), (3, 0), Rnd::Near), (3_333_333_333_333_333, -16));
        let root2: Me = (1_414_213_562_373_095, -15);
        assert_eq!(n_mul(root2, root2, Rnd::Near), (2_000_000_000_000_000, -15));
        assert_eq!(n_sqrt((2, 0)), root2);
        assert_eq!(st_iou((123, 0), Rnd::Up), (123, 0));
        assert_eq!(st_amount((3_333_333_333_333_333, -16), false, Rnd::Up), (3_333_333_333_333_333, -16));
        assert_eq!(to_amount_ambient((3_333_333_333_333_333, -16), false, Rnd::Up, Rnd::Down), (3_333_333_333_333_333, -16));
        assert!(!crate::flow::payment_flow::port_enabled() || std::env::var("XRPL_FLOW_ENGINE").is_ok());
        let _scale = ScaleGuard::new(MantissaScale::Large330);
        assert!(crate::flow::payment_flow::port_enabled());
    }
}

/// [`rate_of`] now delegates to `keylet::rate_encode_native` ([`rate_of_legs`]), and anchored_slice's spot and
/// fixAMMv1_2 maxOffer tests read an XRP side whole. Ordinary values encode exactly as before: sixteen-digit IOU
/// amounts at any exponent, and XRP below 1e16 drops (which sixteen digits hold exactly). Only XRP at or past 1e16
/// drops moves: getRate's `divide` keeps every digit of an integral operand, and wraps a quotient past 2^63.
#[cfg(test)]
mod rate_tests {
    use super::*;

    /// The encoding `rate_of_before` used (verbatim).
    fn encode_rate(n: Me) -> u64 {
        if n.0 == 0 {
            return 0;
        }
        // A quality's mantissa is an STAmount's: sixteen digits at any scale.
        let n = n_norm_pub(n);
        (((n.1 + 100) as u64) << 56) | n.0 as u64
    }

    /// `rate_of` as it was before it delegated (verbatim): both sides rounded to sixteen digits, then getRate.
    fn rate_of_before(pays: Me, gets: Me) -> u64 {
        if pays.0 == 0 || gets.0 == 0 {
            return 0;
        }
        let (nm, ne) = n_norm_pub(pays);
        let (dm, de) = n_norm_pub(gets);
        let v = nm * 100_000_000_000_000_000u128 / dm + 5;
        let mut e = ne - de - 17;
        let mut k = 0u32;
        let mut t = v;
        while t >= HI {
            t /= 10;
            k += 1;
        }
        let d = 10u128.pow(k);
        let (mut q, r) = (v / d, v % d);
        let twice = r * 2;
        if twice > d || (twice == d && q & 1 == 1) {
            q += 1;
        }
        e += k as i32;
        if q >= HI {
            q /= 10;
            e += 1;
        }
        if !(-96..=80).contains(&e) {
            return 0;
        }
        encode_rate((q, e))
    }

    /// A deterministic spread of values: xorshift64.
    fn spread(n: usize, mut seed: u64) -> Vec<u64> {
        (0..n)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed
            })
            .collect()
    }

    /// Sixteen-digit IOU amounts on both sides, exponents across the whole range (the result's included past
    /// [-96, 80], where both answer 0), and fewer-digit mantissas that sixteen digits hold: identical encodings.
    #[test]
    fn sixteen_digit_iou_rates_are_unchanged() {
        let r = spread(40_000, 0x9E37_79B9_7F4A_7C15);
        let mut zeros = 0;
        for w in r.chunks(4) {
            let m = |x: u64| u128::from(x % 9_000_000_000_000_000) + LO; // [1e15, 1e16)
            let e = |x: u64| (x % 190) as i32 - 96; // [-96, 93]
            let (pays, gets) = ((m(w[0]), e(w[2])), (m(w[1]), e(w[3])));
            let before = rate_of_before(pays, gets);
            assert_eq!(rate_of(pays, gets), before, "{pays:?} / {gets:?}");
            assert_eq!(rate_of_legs(pays, gets, false, false), before);
            zeros += usize::from(before == 0);
            // A short mantissa (what a Me may carry before it is an amount): the same value, the same rate.
            let short = |x: Me| (x.0 / 1000, x.1 + 3);
            assert_eq!(rate_of(short(pays), short(gets)), rate_of_before(short(pays), short(gets)));
        }
        assert!(zeros > 0 && zeros < 10_000 / 2, "the sweep reaches past the exponent range, not mostly: {zeros}");
        // Seventeen-digit and longer operands round to sixteen first, as before (Large330 intermediates).
        for w in spread(4000, 7).chunks(2) {
            let pays = (u128::from(w[0]) * 1000 + 7, -20);
            let gets = (u128::from(w[1] % 100_000_000_000_000_000) + 1, -3);
            assert_eq!(rate_of(pays, gets), rate_of_before(pays, gets), "{pays:?} / {gets:?}");
        }
    }

    /// XRP below 1e16 drops (whole drops, exponent 0) against IOU amounts and against XRP: the native reading gives
    /// the encoding the old one did, the boundaries included.
    #[test]
    fn xrp_below_1e16_drops_rates_are_unchanged() {
        let mut drops: Vec<u128> = vec![1, 9, 10, 999_999, 1_000_000, 999_999_999_999_999, 1_000_000_000_000_000, 9_999_999_999_999_999];
        drops.extend(spread(3000, 0xD1B5_4A32_D192_ED03).iter().map(|x| u128::from(x % 9_999_999_999_999_999) + 1));
        let ious: Vec<Me> = spread(64, 3).iter().map(|x| (u128::from(x % 9_000_000_000_000_000) + LO, (x % 40) as i32 - 30)).collect();
        for (i, &d) in drops.iter().enumerate() {
            let xrp = (d, 0);
            let iou = ious[i % ious.len()];
            assert_eq!(rate_of_legs(xrp, iou, true, false), rate_of_before(xrp, iou), "{d} drops / {iou:?}");
            assert_eq!(rate_of_legs(iou, xrp, false, true), rate_of_before(iou, xrp), "{iou:?} / {d} drops");
            let other = (drops[(i * 7 + 3) % drops.len()], 0);
            assert_eq!(rate_of_legs(xrp, other, true, true), rate_of_before(xrp, other), "{d} / {other:?} drops");
        }
        // A zero side is 0, as before.
        assert_eq!(rate_of_legs((0, 0), (5, 0), true, false), 0);
        assert_eq!(rate_of_legs((5, 0), (0, 0), true, true), 0);
    }

    /// At or past 1e16 drops the two differ, and the native reading is rippled's `divide`: every digit of the
    /// integral operand, and the 2^63 wrap (keylet::rate_encode_native, findings 240 and 276).
    #[test]
    fn xrp_from_1e16_drops_keeps_every_digit_and_wraps_past_2_63() {
        let enc = |m: u64, e: i32| (((e + 100) as u64) << 56) | m;
        // 12345678901234567 drops for 1 of an IOU: muldiv(12345678901234567, 1e17, 1e15) + 5 = 1234567890123456705 at
        // offset 0 + 15 - 17 = -2, to sixteen digits 1234567890123457e1.
        let pays = (12_345_678_901_234_567u128, 0);
        let gets = (1_000_000_000_000_000u128, -15);
        let native = rate_of_legs(pays, gets, true, false);
        assert_eq!(native, keylet::rate_encode_native(pays.0, pays.1, true, gets.0, gets.1, false).unwrap());
        assert_eq!(native, enc(1_234_567_890_123_457, 1));
        assert_eq!(rate_of_before(pays, gets), enc(1_234_567_890_123_457, 1), "here the 16-digit rounding happens to agree");
        // ...and here it does not: the dropped digit decides the last one.
        let pays = (10_000_000_000_000_015u128, 0);
        let gets = (3_000_000_000_000_000u128, -15);
        assert_eq!(rate_of_legs(pays, gets, true, false), keylet::rate_encode_native(pays.0, pays.1, true, gets.0, gets.1, false).unwrap());
        assert_ne!(rate_of_legs(pays, gets, true, false), rate_of_before(pays, gets));
        // #106963823 13CE0F71D3C6's shape: 1e17 drops for 1e11 of an IOU. muldiv(1e17, 1e17, 1e15) + 5 is past 2^63;
        // the STAmount keeps 2^64 - v, 8446744073709552e-10, where the arithmetic means 1e6.
        let (pays, gets) = ((100_000_000_000_000_000u128, 0), (1_000_000_000_000_000u128, -4));
        assert_eq!(rate_of_legs(pays, gets, true, false), enc(8_446_744_073_709_552, -10));
        assert_eq!(rate_of_before(pays, gets), enc(1_000_000_000_000_000, -9));
    }
}
