//! OfferCreate and OfferCancel transaction types.
//!
//! OfferCreate: places a new order on the DEX, crossing against existing offers.
//! OfferCancel: removes an existing order.
//!
//! Offer crossing walks the order book and matches compatible offers.
//! When offers cross: balances adjust, consumed offers are deleted,
//! partial fills modify the remaining amount.
//!
//! # DEAD CODE WARNING
//!
//! This module is **not called** by the live validator. Production transaction
//! application is delegated to rippled's C++ engine via FFI — see
//! `crates/xrpl-ffi/src/lib.rs` and `crates/xrpl-node/src/ffi_engine.rs`.
//!
//! This code is retained as a reference implementation / learning artifact.
//! Tests in this module prove the code works in isolation; they do NOT prove
//! the validator is correct.
//!
//! If you are adding a new amendment or tx type: add it to the FFI path,
//! not here. See `ffi/ARCHITECTURE.md` for the architectural decision record.

use crate::ledger::keylet;
use crate::ledger::sandbox::Sandbox;
use crate::ledger::transactor::{Transactor, TxFields, TxResult};
use xrpl_core::types::Hash256;

/// Parse an Amount field — returns (drops, is_xrp).
/// XRP amounts are strings of drops. IOU amounts are objects with currency/issuer/value.
fn parse_amount(val: &serde_json::Value) -> Option<Amount> {
    match val {
        serde_json::Value::String(s) => {
            let drops: u64 = s.parse().ok()?;
            Some(Amount::Xrp(drops))
        }
        serde_json::Value::Number(n) => {
            Some(Amount::Xrp(n.as_u64()?))
        }
        serde_json::Value::Object(obj) => {
            let currency = obj.get("currency")?.as_str()?.to_string();
            let issuer = obj.get("issuer")?.as_str()?.to_string();
            let value: f64 = obj.get("value")?.as_str()?.parse().ok()?;
            if !value.is_finite() || value < 0.0 {
                return None;
            }
            Some(Amount::Iou { currency, issuer, value })
        }
        _ => None,
    }
}

/// A currency's 20 bytes from the way JSON spells it (`to_string(Currency)`): "XRP" is all zeros, "1" is 0x00…01 (`noCurrency`, findings 369 and
/// 455), three characters stand at bytes 12 to 14, and anything else is in hex.
pub(crate) fn currency20(code: &str) -> Option<[u8; 20]> {
    let mut b = [0u8; 20];
    match code.len() {
        _ if code == "XRP" => {}
        1 if code == "1" => b[19] = 1,
        3 => b[12..15].copy_from_slice(code.as_bytes()),
        40 => hex::decode_to_slice(code, &mut b).ok()?,
        _ => return None,
    }
    Some(b)
}

/// 20-byte currency code of an amount (XRP = zeros; 3-char ASCII at bytes
/// 12..15; 40-hex verbatim).
pub(crate) fn amount_currency20(v: &serde_json::Value) -> Option<[u8; 20]> {
    match v {
        serde_json::Value::String(_) => Some([0u8; 20]), // XRP
        serde_json::Value::Object(o) => {
            let c = o.get("currency")?.as_str()?;
            if let Some(b) = currency20(c) {
                return Some(b);
            }
            let cb = c.as_bytes();
            if cb.is_empty() || cb.len() > 8 {
                return None;
            }
            let mut b = [0u8; 20];
            b[12..12 + cb.len()].copy_from_slice(cb);
            Some(b)
        }
        _ => None,
    }
}

/// 20-byte issuer of an amount (XRP = account-zero; hex or base58 r-address).
pub(crate) fn amount_issuer20(v: &serde_json::Value) -> Option<[u8; 20]> {
    match v {
        serde_json::Value::String(_) => Some([0u8; 20]),
        serde_json::Value::Object(o) => {
            let s = o.get("issuer")?.as_str()?;
            if let Ok(b) = hex::decode(s) {
                if b.len() == 20 {
                    return <[u8; 20]>::try_from(b.as_slice()).ok();
                }
            }
            xrpl_core::types::AccountId::from_address(s).ok().map(|a| a.0)
        }
        _ => None,
    }
}

#[derive(Debug, Clone)]
enum Amount {
    Xrp(u64),
    Iou { currency: String, issuer: String, value: f64 },
}

impl Amount {
    fn is_xrp(&self) -> bool {
        matches!(self, Amount::Xrp(_))
    }

    /// Compute exchange rate as f64 (self per 1 unit of other).
    fn rate_against(&self, other: &Amount) -> f64 {
        let self_val = match self {
            Amount::Xrp(d) => *d as f64,
            Amount::Iou { value, .. } => *value,
        };
        let other_val = match other {
            Amount::Xrp(d) => *d as f64,
            Amount::Iou { value, .. } => *value,
        };
        if other_val == 0.0 { return f64::MAX; }
        self_val / other_val
    }
}

// ===========================================================================
// Integer crossing engine — (mantissa u128, exponent i32) arithmetic, faithful
// keylet-quality math (see keylet::offer_quality), directed rounding at fill
// boundaries (taker pays UP, receives DOWN — rippled Quality::ceil_in/out).
// The differential gate compares (key, kind) sets; exact fill values decide
// full-vs-partial maker consumption, so the integer math matters even though
// stored byte values are not compared.
// ===========================================================================

/// Mainnet owner reserve (drops) today: base 1 XRP + 0.2 XRP per owned object.
/// Tests only — the engine reads the ledger's own schedule (`ledger::fees`).
#[cfg(test)]
pub(crate) const XRP_RESERVE_BASE: u128 = 1_000_000;
#[cfg(test)]
pub(crate) const XRP_RESERVE_INC: u128 = 200_000;

pub(crate) type Me = (u128, i32);

#[derive(Clone, Debug, PartialEq)]
pub struct Leg {
    pub xrp: bool,
    pub cur: [u8; 20],
    pub issuer: [u8; 20],
}

pub(crate) fn leg_of(v: &serde_json::Value) -> Option<Leg> {
    Some(Leg { xrp: v.is_string(), cur: amount_currency20(v)?, issuer: amount_issuer20(v)? })
}

pub(crate) fn decode20(s: &str) -> Option<[u8; 20]> {
    if let Ok(b) = hex::decode(s) {
        if b.len() == 20 {
            return <[u8; 20]>::try_from(b.as_slice()).ok();
        }
    }
    xrpl_core::types::AccountId::from_address(s).ok().map(|a| a.0)
}

/// Exact `Me` addition (no 16-digit re-rounding): align to the smaller
/// exponent and add the mantissas. Used for the leg-B group's XRP totals,
/// whose members are whole drops except the partial one's ceil16 product —
/// that fraction is what the pass-level drop rounding decides on.
pub(crate) fn me_add_xrp(a: Me, b: Me) -> Me {
    if a.0 == 0 {
        return b;
    }
    if b.0 == 0 {
        return a;
    }
    let e = a.1.min(b.1);
    let scale = |m: Me| -> u128 { m.0 * 10u128.pow((m.1 - e) as u32) };
    (scale(a) + scale(b), e)
}

pub(crate) fn me_rescale(a: Me, e: i32, ceil: bool) -> u128 {
    if a.1 >= e {
        let d = (a.1 - e).min(38) as u32;
        a.0.saturating_mul(10u128.saturating_pow(d))
    } else {
        let d = 10u128.saturating_pow(((e - a.1).min(38)) as u32);
        if ceil { a.0.div_ceil(d) } else { a.0 / d }
    }
}

pub(crate) fn me_cmp(a: Me, b: Me) -> std::cmp::Ordering {
    let e = a.1.min(b.1);
    me_rescale(a, e, false).cmp(&me_rescale(b, e, false))
}

pub(crate) fn me_is_zero(a: Me) -> bool {
    a.0 == 0
}

/// STAmount-faithful RUNNING-REMAINDER subtraction. rippled's walk
/// remainders are STAmounts: every subtraction re-rounds to 16 significant
/// digits (Number half-even), so a subtrahend below the minuend's 16-digit
/// window VANISHES and the remainder stays canonical. Our exact me kept the
/// full difference — l106267220 round 5 (the mulRatio-campaign cliff):
/// a 2-drop residual offer priced at 1e-16 turned the trial's 1e6 grant
/// into a 22-DIGIT mantissa; every later comparison rescaled into
/// saturation, the walk stalled after the dust, the balance-diff measured
/// ZERO (the 1e-16 sits below the granted line's ulp), and size_book_hop's
/// ladder read "no liquidity" — the unbounded sentinel then bought 653.86
/// for 2 drops and the payment failed tecPATH_PARTIAL.
///
/// Kept EXACT while the difference fits 17 digits — the regime every
/// calibrated specimen lives in (e.g. #105923760's final-fill truncation,
/// #105831615's 4.38e-11 round accounting) — and normalized half-even to
/// 16 only when operand misalignment (≥2 orders past the STAmount window)
/// would mint an 18+-digit mantissa.
pub(crate) fn me_sub16(a: Me, b: Me) -> Me {
    let r = me_sub(a, b);
    let mut digits = 0u32;
    let mut x = r.0;
    while x > 0 {
        x /= 10;
        digits += 1;
    }
    if digits < 18 {
        return r;
    }
    let over = digits - 16;
    let p = 10u128.pow(over);
    let q = r.0 / p;
    let rem = r.0 % p;
    let m = match (2 * rem).cmp(&p) {
        std::cmp::Ordering::Greater => q + 1,
        std::cmp::Ordering::Equal => q + (q & 1),
        std::cmp::Ordering::Less => q,
    };
    (m, r.1 + over as i32)
}

pub(crate) fn me_sub(a: Me, b: Me) -> Me {
    let e = a.1.min(b.1);
    (me_rescale(a, e, false).saturating_sub(me_rescale(b, e, false)), e)
}

pub(crate) fn me_norm(mut a: Me) -> Me {
    while a.0 >= 100_000_000_000_000_000_000 {
        a.0 /= 10;
        a.1 += 1;
    }
    a
}

/// a*b/c with directed rounding (mantissas kept ≤ ~1e20 so the product fits).
/// `a * b` rounded UP to 16 significant digits — rippled's
/// `mulRound(a, b, asset, roundUp=true)`, which is how `Quality::ceil_out`
/// prices an out-limited fill (`result.in = mulRound(limit, quality.rate(),
/// …)`, Quality.cpp `ceilOutImpl`).
///
/// `norm16` cannot serve: it TRUNCATES the mantissa, and the discarded digits
/// are exactly what decides the achieved-quality judge. The drop must be a
/// single division so the round-up is applied once — dropping digits one at a
/// time and carrying each non-zero remainder over-rounds by up to a digit.
/// rippled's `AMMContext` for one flow. `ammIters_` is FLOW-wide — it counts
/// iterations that consumed AMM liquidity, not per pool — while each
/// `AMMLiquidity` captures its own `initialBalances_` the first time it is
/// used and sizes every later fib slice against those, not against the
/// balances as they move (AMMLiquidity.cpp `generateFibSeqOffer`).
///
/// Only a MULTI-STRAND payment needs this. `AMMContext::multiPath()` is
/// `activeStrands.size() > 1`, and with one strand rippled sizes the pool by
/// `maxOffer` instead — which is exactly what `amm_swap::consume` already
/// does, so single-strand callers pass None and are untouched.
#[derive(Clone, Default, Debug)]
pub(crate) struct AmmFib {
    pub(crate) iters: u32,
    // Set when a pool moved value during the CURRENT pass; the round loop
    // folds it into `iters` once per WINNING round — rippled's
    // `ammContext.update()` counts an AMM iteration once per driver
    // iteration, however many pools the strand touched. Incrementing per
    // consumption ran the fib at double pace on two-pool strands:
    // #106360400 E133BD25's slices went ×1,2,5,13 where rippled's go
    // ×1,1,2,3,5,8,13 (FLOWDRIVER-DESIGN §5.1).
    pub(crate) used: bool,
    pub(crate) init: std::collections::BTreeMap<[u8; 20], (Me, Me)>,
}

pub(crate) fn mul_round16_up(a: Me, b: Me) -> Me {
    // rippled's `mulRound(v1, v2, asset, roundUp = true)` — STAmount.cpp
    // `mulRoundImpl<canonicalizeRound, DontAffectNumberRoundMode>` (:1705).
    // It IS a round-up, but a LOSSY one, and the loss is the point:
    //
    //   amount = muldivRound(m1, m2, 1e14, 1e14 - 1);   // ceil -> 17-18 digits
    //   canonicalizeRound(false, amount, offset, true): // :1477
    //       while (value > 10 * kMaxValue) { value /= 10; ++offset; }  // TRUNCATE to 17
    //       value += 9; value /= 10; ++offset;                         // ceil on digit 17
    //
    // So everything below the 17th digit is DISCARDED before the ceiling is
    // applied. Rounding up on the full remainder — what we did — is the
    // `canonicalizeRoundStrict` behaviour, which rippled reserves for
    // `mulRoundStrict` (:1711) and does NOT use here. rippled's own comment at
    // :1511 names the difference: the original "ignored low order bits that
    // could influence rounding decisions".
    //
    // Being stricter than rippled is a defect, same as being more precise: our
    // partial fills came out ONE ULP high whenever digit 17 was 0 and something
    // below it was not, which is the 1-lsd class — 8 offer residuals all
    // exactly one low, each with its trust line paired against it.
    //
    // ⚠ The `MightSaveRound(TowardsZero)` on the STAmount construction is NOT
    // the rounding; it only stops `Number` rounding a SECOND time. Reading it
    // as "mulRound truncates" is wrong, and
    // `an_out_limited_fill_is_priced_through_the_offers_encoded_quality`
    // (anchored to rippled's own `limitQuality` log for #105924683) catches it.
    let (a, b) = (norm16(a), norm16(b));
    if a.0 == 0 || b.0 == 0 {
        return (0, 0);
    }
    const TEN14: u128 = 100_000_000_000_000;
    const MAXV: u128 = 9_999_999_999_999_999;
    // 16-digit mantissas => product < 1e32, well inside u128.
    let prod = a.0 * b.0;
    let mut m = prod / TEN14 + u128::from(prod % TEN14 != 0);
    let mut e = a.1 + b.1 + 14;
    if m > MAXV {
        while m > 10 * MAXV {
            m /= 10;
            e += 1;
        }
        m = (m + 9) / 10;
        e += 1;
    }
    while m < 1_000_000_000_000_000 {
        m *= 10;
        e -= 1;
    }
    // Finding 281: an exponent under STAmount's kMinOffset (−96) canonicalises
    // to zero, and `mulRoundImpl` then answers a round-up with the minimum
    // positive IOU, `kMinValue × 10^kMinOffset`.
    if e < -96 {
        return (1_000_000_000_000_000, -96);
    }
    (m, e)
}

/// `mulRound(a, b, iouAsset, roundUp = false)` — the floor sibling of
/// `mul_round16_up`: product floored at the 14-shift, canonicalized by pure
/// truncation (no ceil step). `TOffer::limitOut(…, roundUp=false)` lands
/// here when a maker's FUNDS bound the fill (BookStep.cpp:779-793) — the in
/// side of a funds-limited partial rounds DOWN, "so that the quality of an
/// offer left in the ledger is as good or better than its book page".
pub(crate) fn mul_round16_down(a: Me, b: Me) -> Me {
    let (a, b) = (norm16(a), norm16(b));
    if a.0 == 0 || b.0 == 0 {
        return (0, 0);
    }
    const TEN14: u128 = 100_000_000_000_000;
    const MAXV: u128 = 9_999_999_999_999_999;
    let prod = a.0 * b.0;
    let mut m = prod / TEN14;
    let mut e = a.1 + b.1 + 14;
    while m > MAXV {
        m /= 10;
        e += 1;
    }
    while m > 0 && m < 1_000_000_000_000_000 {
        m *= 10;
        e -= 1;
    }
    (m, e)
}

/// `mulRoundStrict(a, b, XRP, round_up)` — `a * b` as whole DROPS.
///
/// `TOffer::limitOut` does not call `mulRound`: "It turns out that the ceil_out
/// implementation has some slop in it, which ceil_out_strict removes"
/// (Offer.h:200-202). For an IOU result the two canonicalisers are byte
/// identical — `canonicalizeRoundStrict`'s non-integral branch is a verbatim
/// copy of `canonicalizeRound`'s — which is why `mul_round16_up` is right
/// everywhere else. For an INTEGRAL (XRP) result they diverge, and only the
/// strict form keeps the digits that decide a whole drop
/// (STAmount.cpp:1477 vs :1516). After dividing down to offset −1:
///
///   canonicalizeRound        value += 9;                                  value /= 10;
///   canonicalizeRoundStrict  value += (hadRemainder && roundUp) ? 10 : 9; value /= 10;
///
/// With `roundUp` that `10` makes it a true CEILING of the exact product,
/// while the legacy form discards everything below a TENTH OF A DROP before
/// the carry can happen.
///
/// #105924683 7CB7E834 is one drop of difference and it decides a payment:
/// 20.17908820997 RLUSD at the filed 921429.6903074811 is
/// 18593611.000000000249 drops. The legacy form drops the `…249` and yields
/// 18593611 — exactly the SendMax remaining — so the fill looks affordable and
/// we hand over the full 20.17908820997. rippled ceilings to 18593612, finds
/// it cannot afford that, and re-derives the output from the 18593611 it does
/// have: `New flow iter (iter, in, out): 3 18593611 20.17908820996999`.
pub(crate) fn mul_round_drops_strict(a: Me, b: Me, round_up: bool) -> u128 {
    let (a, b) = (norm16(a), norm16(b));
    if a.0 == 0 || b.0 == 0 {
        return 0;
    }
    const TEN14: u128 = 100_000_000_000_000;
    // `muldivRound(m1, m2, tenTo14, roundUp ? tenTo14m1 : 0)` — a ceiling
    // division only when rounding up; rounding down truncates here too
    // (finding 280's second half: the one strict-down fuzz case left was
    // this stage ceiling, one drop high).
    let prod = a.0 * b.0;
    let mut m = prod / TEN14 + u128::from(round_up && prod % TEN14 != 0);
    let mut e = a.1 + b.1 + 14;
    if e < 0 {
        let mut had_remainder = false;
        while e < -1 {
            let nv = m / 10;
            had_remainder |= m != nv * 10;
            m = nv;
            e += 1;
        }
        // Finding 280 (track-1 fuzz, 15,492 of 20,000 `roundUp = false`
        // cases off by one drop): `canonicalizeRoundStrict` runs only when
        // `resultNegative != roundUp` — for a positive product, only when
        // rounding UP. Rounding down, the mantissa goes straight into
        // `STAmount(asset, amount, offset)` whose XRP conversion runs under
        // TowardsZero (`NumberRoundModeGuard`): a plain truncation, no `+9`.
        m += if round_up { if had_remainder { 10 } else { 9 } } else { 0 };
        m /= 10;
        e += 1;
    }
    let drops = m.saturating_mul(10u128.saturating_pow(e.clamp(0, 38) as u32));
    // Finding 281: rounding up, a zero result from non-zero operands is one
    // drop (`mulRoundImpl`'s closing clamp, shared with the legacy form).
    if round_up && drops == 0 { 1 } else { drops }
}

/// `mulRound(a, b, IOU, roundUp = false)` — the LEGACY form rounding down,
/// which is not a floor: `mulRoundImpl<canonicalizeRound, DontAffectNumberRoundMode>`
/// truncates the product at 1e14 (18 digits), skips `canonicalizeRound` (it
/// runs only for `resultNegative != roundUp`), and hands the 18-digit
/// mantissa to `STAmount(asset, amount, offset)` — whose canonicalisation
/// runs under Number's DEFAULT mode, ToNearest. So "down" is round-to-nearest
/// of the truncated product. Track-1 fuzz: 6,597 of 20,000 cases differ from
/// a floor (finding 279). No caller yet: each `mul_round16_down` site is a
/// rippled `mulRound` OR `mulRoundStrict` call and must be classified before
/// it moves here.
pub(crate) fn mul_round16_legacy_down(a: Me, b: Me) -> Me {
    let (a, b) = (norm16(a), norm16(b));
    if a.0 == 0 || b.0 == 0 {
        return (0, 0);
    }
    const TEN14: u128 = 100_000_000_000_000;
    let m = a.0 * b.0 / TEN14; // truncating muldiv
    let e = a.1 + b.1 + 14;
    crate::tx::amm_swap::round16(m, e, false, crate::tx::amm_swap::Rnd::Near)
}

/// `mulRound(a, b, XRP, roundUp)` — `a * b` as whole DROPS, the NON-strict way.
///
/// The mirror of `mul_round_drops_strict`, and the distinction is which rippled
/// call site you are modelling. `TOffer::limitOut` uses `ceilOutStrict` and gets
/// a true ceiling; `flowCross`'s residual uses plain `mulRound`
///     afterCross.in = mulRound(afterCross.out, rate, takerAmount.in.asset(), true);
/// which lands in `canonicalizeRound`, whose INTEGRAL branch IGNORES `roundUp`
/// entirely and reads (STAmount.cpp:1477):
///     while (offset < -1) { value /= 10; ++offset; ++loops; }
///     value += (loops >= 2) ? 9 : 10;   // add before last divide
///     value /= 10;
/// So it ceils at a TENTH OF A DROP: everything below 0.1 drop is discarded
/// before the carry. That "slop" is not a defect to be corrected here — it IS
/// the behaviour, and a plain ceiling cannot reproduce it.
///
/// Two mainnet residuals pin it, and no single rounding direction satisfies
/// rippled `divRoundStrict(num, rate, xrpAsset, roundUp = false)` — the
/// tfSell residual's TakerPays: numerator x 1e17 / rate, FLOOR at every
/// stage, canonicalized straight to whole drops (STAmount.cpp divRoundImpl
/// with the strict canonicalize, which for round-down is plain truncation).
fn div_round_drops_strict_floor(a: Me, rate: Me) -> u128 {
    let (a, r) = (norm16(a), norm16(rate));
    if a.0 == 0 || r.0 == 0 {
        return 0;
    }
    const TEN17: u128 = 100_000_000_000_000_000;
    let mut m = a.0.saturating_mul(TEN17) / r.0;
    let mut e = a.1 - r.1 - 17;
    while e < 0 && m > 0 {
        m /= 10;
        e += 1;
    }
    while e > 0 {
        m = m.saturating_mul(10);
        e -= 1;
    }
    m
}

/// rippled `divRound(num, den, iouAsset, roundUp = true)` — the NON-strict
/// one (`divRoundImpl<DontAffectNumberRoundMode>`, STAmount.cpp:1570), whose
/// ceiling is LOSSY the same way `mul_round16_up`'s is: `muldivRound(num,
/// 1e17, den, den − 1)` ceils the 17-18-digit quotient, then
/// `canonicalizeRound` (:1329) TRUNCATES an 18-digit result to 17 digits and
/// only then adds 9 and divides once more. Digit 18 never reaches the
/// ceiling: a quotient …293|0|6 lands on …293 where a true ceiling says
/// …294. This is `divideRound(amount, transferRate, asset, true)`
/// (Rate2.cpp:80) — the "gateway fee divided back out" of a tfSell
/// residual, OfferCreate.cpp:501.
///
/// Finding 160 (#106755998 A3D3541FD33F, rURtT5MM tfSell 0.12393 BTC →
/// RLUSD, BTC rate 1.0015): the crossing debits 0.05880101336798101 gross;
/// rippled's non-gateway in is …293 and the rested TakerGets
/// 0.06521705604794707, repriced to 5274.658319744447. `mul_ratio`'s
/// nearest-and-bump said …294 and we rested …706 / …446, one ulp low on
/// both sides of the placed offer.
pub(crate) fn div_round16_up(a: Me, rate: Me) -> Me {
    let (a, r) = (norm16(a), norm16(rate));
    if a.0 == 0 || r.0 == 0 {
        return (0, 0);
    }
    const TEN17: u128 = 100_000_000_000_000_000;
    const MAXV: u128 = 9_999_999_999_999_999;
    // 16-digit mantissas: num < 1e33, quotient in (1e16, 1e18).
    let num = a.0.saturating_mul(TEN17);
    let mut m = (num + (r.0 - 1)) / r.0;
    let mut e = a.1 - r.1 - 17;
    if m > MAXV {
        while m > 10 * MAXV {
            m /= 10;
            e += 1;
        }
        m += 9;
        m /= 10;
        e += 1;
    }
    // Finding 281: `divRoundImpl` closes the same way as `mulRoundImpl` — a
    // quotient under kMinOffset rounds up to the minimum positive IOU.
    if e < -96 {
        return (1_000_000_000_000_000, -96);
    }
    (m, e)
}

/// rippled `divRoundStrict(num, rate, iouAsset, roundUp = false)` — 16-digit
/// floor of the quotient.
fn div_round16_down(a: Me, rate: Me) -> Me {
    let (a, r) = (norm16(a), norm16(rate));
    if a.0 == 0 || r.0 == 0 {
        return (0, 0);
    }
    const TEN17: u128 = 100_000_000_000_000_000;
    let mut m = a.0.saturating_mul(TEN17) / r.0;
    let mut e = a.1 - r.1 - 17;
    while m >= 10_000_000_000_000_000 {
        m /= 10;
        e += 1;
    }
    (m, e)
}

/// both:
///   #106308202 6B6D7EFC  283956.0452856067 -> 283956  (0.045 discarded)
///   #105672435 B409D45C  165388.7424863569 -> 165389  (0.7 carries)
/// F81 — a strand's remainders live in `TIn`/`TOut` (IOUAmount / XRPAmount):
/// every `remainingIn -= stpAmt.in` / `remainingOut -= stpAmt.out` in
/// `BookStep::revImp`/`fwdImp` and StrandFlow's `remainingIn -= f.in` is
/// IOUAmount arithmetic — `Number`, normalized to 16 digits, nearest — while
/// `me_sub` kept every digit. The next in-limited fill is sized from that
/// remainder, so the walk drifted one ULP on the last fill. #106702066
/// 344657FD (tfSell|tfIoC, 73409.392239516 XSPECTAR into XRP over nine
/// iterations): rippled's total in is 73409.39223951599 — one ULP of dust
/// stays on the taker's line, the last maker's offer and line sit one ULP
/// the other way; we consumed the line to exactly zero.
/// `IOUAmount::normalize()` (IOUAmount.cpp:91-107): a Number-normalized
/// 16-digit mantissa, and anything whose exponent falls below −96 IS ZERO
/// (STAmount's cMinOffset). A strand's remainders are IOUAmounts, so a dust
/// remainder cannot shrink forever: #106703062 AC58204A (BTC→FLR partial
/// payment) delivered all but 2e-14 FLR in its first round, and our
/// unbounded remainders (exponents past −2700) kept the flow spinning until
/// the 1000-round cap fired telFAILED_PROCESSING where rippled's next round
/// found the pool's slice rounding to nothing and went dry.
pub(crate) fn iou_amount(v: Me) -> Me {
    if v.0 == 0 {
        return (0, 0);
    }
    let n = crate::tx::amm_swap::n_norm_pub(v);
    if n.1 < -96 {
        (0, 0)
    } else {
        n
    }
}

pub(crate) fn mul_round_drops(a: Me, b: Me) -> u128 {
    let (a, b) = (norm16(a), norm16(b));
    if a.0 == 0 || b.0 == 0 {
        return 0;
    }
    const TEN14: u128 = 100_000_000_000_000;
    let prod = a.0 * b.0;
    let mut m = prod / TEN14 + u128::from(prod % TEN14 != 0);
    let mut e = a.1 + b.1 + 14;
    if e < 0 {
        let mut loops = 0;
        while e < -1 {
            m /= 10;
            e += 1;
            loops += 1;
        }
        m += if loops >= 2 { 9 } else { 10 };
        m /= 10;
        e += 1;
    }
    let drops = m.saturating_mul(10u128.saturating_pow(e.clamp(0, 38) as u32));
    // Finding 281: `mulRoundImpl` ends `if (roundUp && !resultNegative &&
    // !result) → amount = 1` — a product too small for a drop rounds up to
    // ONE drop, never to zero (track-1 fuzz: 1.000000000000027e-2 ×
    // 7.384998913361 → libxrpl 1 drop, ours 0).
    if drops == 0 { 1 } else { drops }
}

pub(crate) fn me_muldiv(a: Me, b: Me, c: Me, ceil: bool) -> Me {
    if c.0 == 0 {
        return (0, 0);
    }
    let (a, b, c) = (me_norm(a), me_norm(b), me_norm(c));
    let mut num = a.0.saturating_mul(b.0);
    let mut e = a.1 + b.1 - c.1;
    // Keep ~16 significant digits in the quotient: mixed-scale operands
    // (XRP drops against 1e-11-exponent IOU mantissas) otherwise truncate
    // to zero (bridge slice sizing found this the hard way).
    while num != 0
        && num < c.0.saturating_mul(1_000_000_000_000_000)
        && num < u128::MAX / 10
    {
        num = num.saturating_mul(10);
        e -= 1;
    }
    let m = if ceil { num.div_ceil(c.0) } else { num / c.0 };
    me_norm((m, e))
}

pub(crate) fn me_to_value_string(a: Me) -> String {
    if a.0 == 0 {
        return "0".into();
    }
    // Large330 only: a pair that still carries a Number's nineteen digits is
    // rounded to an amount's sixteen at nearest, never truncated. Every
    // audited path has already made it an amount (`amm_swap::to_amount`,
    // `st_iou`); this is the net under the ones that have not.
    let a = if a.0 >= 10_000_000_000_000_000
        && crate::tx::number::mantissa_scale() != crate::tx::number::MantissaScale::Small
    {
        crate::tx::amm_swap::round16(a.0, a.1, false, crate::tx::amm_swap::Rnd::Near)
    } else {
        a
    };
    // Finding 258: spell the value the way the decoder (rippled
    // STAmount::getText, STAmount.cpp:696) spells it, so an engine write and
    // a decoded pre-image of the SAME number are the same text: canonical
    // 16-digit mantissa, then "<mantissa>e<exponent>" when the exponent is
    // outside [-25, -5] (and non-zero), else decimal with the fraction's
    // trailing zeros trimmed. The old decimal-only form padded a positive
    // exponent with at most 40 zeros, so 9999999999999999e80 — the size of
    // mainnet's gateway bridge offers — came back as 9999999999999999e40.
    // #106908905 94F7CFBF7ADB: a 34322054.3 fill of the USDCAllow→USDC
    // bridge offer 575275AC leaves both 1e96 amounts untouched (STAmount
    // alignment truncates the addend; rippled drops the identical node,
    // ApplyStateTable.cpp:152); we rewrote and threaded it.
    let (mut m, mut e) = a;
    while m >= 10_000_000_000_000_000 {
        m /= 10;
        e += 1;
    }
    while m < 1_000_000_000_000_000 {
        m *= 10;
        e -= 1;
    }
    if e != 0 && !(-25..=-5).contains(&e) {
        return format!("{m}e{e}");
    }
    let s = m.to_string();
    if e >= 0 {
        return format!("{}{}", s, "0".repeat(e as usize));
    }
    let k = (-e) as usize;
    let out = if s.len() > k {
        format!("{}.{}", &s[..s.len() - k], &s[s.len() - k..])
    } else {
        format!("0.{}{}", "0".repeat(k - s.len()), s)
    };
    out.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Remainder amount in the same JSON shape as the original tx field.
pub(crate) fn me_amount_json(orig: &serde_json::Value, a: Me) -> serde_json::Value {
    match orig {
        serde_json::Value::String(_) => {
            serde_json::Value::String(me_rescale(a, 0, false).to_string())
        }
        serde_json::Value::Object(o) => serde_json::json!({
            "currency": o.get("currency").cloned().unwrap_or_default(),
            "issuer": o.get("issuer").cloned().unwrap_or_default(),
            "value": me_to_value_string(a),
        }),
        _ => serde_json::Value::Null,
    }
}

pub(crate) fn json_at(sandbox: &Sandbox, key: &xrpl_core::types::Hash256) -> Option<serde_json::Value> {
    sandbox.read(key).and_then(|d| serde_json::from_slice(&d).ok())
}

pub(crate) fn put_json(sandbox: &mut Sandbox, key: xrpl_core::types::Hash256, v: &serde_json::Value) {
    sandbox.write(key, serde_json::to_vec(v).unwrap_or_default());
}

pub(crate) fn dirnum(v: &serde_json::Value) -> u64 {
    if let Some(n) = v.as_u64() {
        return n;
    }
    if let Some(s) = v.as_str() {
        return u64::from_str_radix(s, 16).ok().or_else(|| s.parse().ok()).unwrap_or(0);
    }
    0
}

/// Signed (negative, magnitude) of an amount value string.
pub(crate) fn signed_value(v: &serde_json::Value) -> (bool, Me) {
    let s = match v {
        serde_json::Value::Object(o) => o.get("value").and_then(|x| x.as_str()).unwrap_or("0"),
        serde_json::Value::String(s) => s.as_str(),
        _ => "0",
    };
    let neg = s.starts_with('-');
    // An IOU object goes to the parser AS an object: finding 303's sixteen-
    // digit cap applies to IOU values only, and re-wrapping the value as a
    // bare string read it as drops — a 96-digit deliver-max Amount then
    // overflowed to (0, 0) and the port's payment delivered nothing
    // (payment_ninety_six_digit_amount_parses_fuzz_107009438).
    let me = match v {
        serde_json::Value::Object(_) => keylet::amount_mant_exp(v).unwrap_or((0, 0)),
        _ => keylet::amount_mant_exp(&serde_json::Value::String(s.trim_start_matches('-').to_string())).unwrap_or((0, 0)),
    };
    (neg && me.0 > 0, me)
}

/// Signed add with rippled's STAmount alignment.
///
/// `STAmount operator+` brings both operands to the LARGER exponent by integer
/// division:
///     while (ov1 < ov2) { vv1 /= 10; ++ov1; }
///     while (ov2 < ov1) { vv2 /= 10; ++ov2; }
/// so an addend too small to affect the other simply becomes ZERO and the
/// balance is unchanged. `signed_add` aligns to the SMALLER exponent instead,
/// keeping precision u128 can hold but a real IOU cannot.
///
/// #105840045 3F942A682131 pays 0.000001 ZERPS between accounts holding
/// 137,330,862,022.1269 and 254,893,727,053.43. rippled truncates the addend to
/// zero, both balances are untouched, and its meta is ONE node — the sender's
/// AccountRoot for the fee — still tesSUCCESS. We moved the value and invented
/// two Modified nodes.
///
/// `IOUAmount(Number)`: an exponent under STAmount's kMinOffset (−96) is zero;
/// over kMaxOffset (80) rippled throws `std::overflow_error` — and two in-range
/// operands DO get there (6e95 + 6e95). Mapped to zero here, as it always was;
/// [`stamount_signed_add_checked`] tells the overflow apart.
pub(crate) fn stamount_signed_add(aneg: bool, a: Me, bneg: bool, b: Me) -> (bool, Me) {
    stamount_signed_add_checked(aneg, a, bneg, b).unwrap_or((false, (0, 0)))
}

/// [`stamount_signed_add`], None where rippled's STAmount sum throws
/// `std::overflow_error` (a result past kMaxOffset, or past `Number`'s range).
pub(crate) fn stamount_signed_add_checked(aneg: bool, a: Me, bneg: bool, b: Me) -> Option<(bool, Me)> {
    if b.0 == 0 {
        return Some((aneg, a));
    }
    if a.0 == 0 {
        return Some((bneg, b));
    }
    // Canonicalise to STAmount's 16-digit mantissa BEFORE aligning. rippled
    // keeps every IOU in that form, so its exponent is always tied to the
    // magnitude; our Me can hold un-normalised pairs like (1, 6), and aligning
    // to such an exponent would truncate precision rippled retains. Skipping
    // this step zeroed legitimate movements: batch2 #105933892 D0BDF094CE78
    // went from clean to missing a Modified line, and #105949459 from 1
    // divergence to 3.
    // ROUNDED to 16 digits, not truncated. An STAmount operand is ALREADY
    // canonical in rippled — it was rounded when it was produced — so reducing
    // an over-precise operand by truncation drops exactly the digit that
    // decides the result. DX_TRUNC caught it naming its own caller:
    //   DX_TRUNC norm16 10899215705147927 e-7 -> 1089921570514792 (dropped 7/10)
    //      1: stamount_signed_add   2: offer_residual
    // a 7 discarded where half-even must carry.
    use crate::tx::amm_swap::{round16, Rnd};
    let a = round16(a.0, a.1, false, Rnd::Near);
    let b = round16(b.0, b.1, false, Rnd::Near);
    // rippled adds IOUs through `Number`: STAmount `operator+` →
    // `IOUAmount::operator+=` → `Number{a} + Number{b}` at the 16-digit Small
    // scale (Rules.cpp selects the 19-digit scales only under SingleAssetVault
    // or LendingProtocol, neither live). `tx::number` is that operator ported
    // line for line — the Guard alignment, the borrow loop, `doRoundDown`,
    // the cusp that loses a digit — replacing the two models that preceded it:
    // exact-then-half-even (finding 47: #106143011's pool sum
    // 2000892.236615386 + 100.153148870651 = …256|651 stored as …257) and
    // finding 209's cusp special case (#106823197 4332E5712967: the line at
    // 12727272727272.72 paying 2727272727272.727 lands on 10^15 with 0.7 in
    // the guard and re-scales to 9999999999999.990, not the exact …993).
    // The track-1 fuzz (2026-09-14) put 20,000 subtractions per rounding mode
    // through libxrpl and the port: identical, where the exact model differed
    // on 1,277 / 115 / 91 of them.
    use crate::tx::number::{Number, Rounding};
    let to_number = |neg: bool, m: Me| Number::from_parts(neg, m.0, m.1, Rounding::ToNearest);
    let (Ok(x), Ok(y)) = (to_number(aneg, a), to_number(bneg, b)) else {
        return None;
    };
    // `IOUAmount::fromNumber`: back to sixteen digits (a no-op at the Small
    // scale, the sum's one rounding at Large330).
    match x.add(y, Rounding::ToNearest).and_then(|r| r.iou_parts(Rounding::ToNearest)) {
        Ok((_, m, e)) if m != 0 && e > 80 => None,
        Ok((_, m, e)) if m == 0 || e < -96 => Some((false, (0, 0))),
        Ok((negative, m, e)) => Some((negative, (m as u128, e))),
        Err(_) => None,
    }
}

pub(crate) fn signed_add(aneg: bool, a: Me, bneg: bool, b: Me) -> (bool, Me) {
    if aneg == bneg {
        let e = a.1.min(b.1);
        return (aneg, (me_rescale(a, e, false) + me_rescale(b, e, false), e));
    }
    match me_cmp(a, b) {
        std::cmp::Ordering::Equal => (false, (0, 0)),
        std::cmp::Ordering::Greater => (aneg, me_sub(a, b)),
        std::cmp::Ordering::Less => (bneg, me_sub(b, a)),
    }
}

// Finding 134 (#106738595 94693121): rippled's PaymentSandbox remembers an
// account's owner count at its FIRST adjustment inside the flow
// (`DeferredCredits::ownerCount`), and `ownerCountHook` hands `xrpLiquid`
// the larger of the current and the remembered count — the reserve an
// offer's deletion frees never funds the same owner's later offers within
// the payment. The epoch is the PaymentSandbox's lifetime: Payment's flow,
// and OfferCreate's crossing AFTER its OfferSequence cancel (that cancel
// runs on the plain sandbox and its decrement does count).
thread_local! {
    static ORIG_OWNER_COUNTS: std::cell::RefCell<std::collections::HashMap<[u8; 20], u64>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}
pub(crate) fn owner_count_epoch_start() {
    ORIG_OWNER_COUNTS.with(|m| m.borrow_mut().clear());
}
fn owner_count_remembered(id: &[u8; 20]) -> Option<u64> {
    ORIG_OWNER_COUNTS.with(|m| m.borrow().get(id).copied())
}
pub(crate) fn owner_count_add(sandbox: &mut Sandbox, id: &[u8; 20], delta: i64) {
    let key = keylet::account_root_key(id);
    if let Some(mut a) = json_at(sandbox, &key) {
        let c = a["OwnerCount"].as_u64().unwrap_or(0) as i64;
        ORIG_OWNER_COUNTS.with(|m| {
            m.borrow_mut().entry(*id).or_insert(c.max(0) as u64);
        });
        a["OwnerCount"] = serde_json::Value::Number(((c + delta).max(0) as u64).into());
        put_json(sandbox, key, &a);
    }
}

thread_local! {
    // Finding 153: offers the walk deleted as "became unfunded" — stepped
    // past like every offer the stream leaves behind (BookTip::step deletes
    // the previous entry in the iteration's sandbox), but never
    // `permRmOffer`'d (OfferStream::step: `originalFunds != ownerFunds`), so
    // they come back when the TRANSACTION fails: tecKILLED applies
    // `sbCancel`, which carries only the permanent removals
    // (OfferCreate.cpp:461-466). The round-rollback re-delete keeps them
    // (rippled's iteration sandbox was applied); the kill paths skip them.
    static SOFT_STALE: std::cell::RefCell<std::collections::HashSet<[u8; 32]>> =
        std::cell::RefCell::new(std::collections::HashSet::new());
}
pub(crate) fn soft_stale_clear() {
    SOFT_STALE.with(|c| c.borrow_mut().clear());
}
fn soft_stale_mark(k: &Hash256) {
    SOFT_STALE.with(|c| {
        c.borrow_mut().insert(k.0);
    });
}
fn soft_stale_contains(k: &Hash256) -> bool {
    SOFT_STALE.with(|c| c.borrow().contains(&k.0))
}
/// Finding 296 (#107009438 2877CBCC88C9): offers `reap_if_dead` removed FOR
/// GOOD (expired, empty, unfunded or dust on a pristine line, unauthorized)
/// — rippled's `ofrsToRm`, which BOTH passes of every attempted strand fill
/// and the driver deletes from the base view after the iteration
/// (StrandFlow.h:706 `SetUnion`, applied whether the strand won or failed).
/// Our REVERSE sizing runs in a snapshot (`measure_hop`), so reaps it found
/// past the forward pass's reach were rolled back: rDeXHa's three unfunded
/// RLUSD offers behind the one funded tip stayed on mainnet's deleted list
/// and off ours (9 mutations for 17). Cleared per round, drained after it.
thread_local! {
    static DEAD_REAPED: std::cell::RefCell<Vec<Hash256>> = std::cell::RefCell::new(Vec::new());
}
fn dead_reaped_mark(k: &Hash256) {
    DEAD_REAPED.with(|c| c.borrow_mut().push(*k));
}
pub(crate) fn dead_reaped_clear() {
    DEAD_REAPED.with(|c| c.borrow_mut().clear());
}
pub(crate) fn take_dead_reaped() -> Vec<Hash256> {
    DEAD_REAPED.with(|c| std::mem::take(&mut *c.borrow_mut()))
}

/// Every thread-local the offer walk keeps between calls, cleared. rippled
/// carries nothing from one transaction into the next; these carry what the
/// PREVIOUS application left — and a discarded application (a fuzz mutant,
/// a dry-run) leaves the most. Called from the per-transaction entry.
thread_local! {
    /// Finding 336: the walk's GROSS in-fold — rippled's `sum(savedIns)`,
    /// what the taker paid including the gateway's cut. A tfSell
    /// FillOrKill is filled only when flow()'s `remainingIn` — the gross
    /// sendMax (clamped to the balance) minus that fold — is EXACTLY zero
    /// (StrandFlow.h:884-897); an ulp past it is tecPATH_PARTIAL, and
    /// CreateOffer kills the offer with every fill rolled back.
    /// #107078027 CFFAB9071559 and three siblings from rKjqjLdp in one
    /// hour: rippled's total in 0.05301369003189998 against a sendMax of
    /// 0.0530136900318999 (its whole line), we judged the NET budget spent
    /// to zero and filled.
    static SELL_IN_FOLD: std::cell::Cell<Option<Me>> = const { std::cell::Cell::new(None) };
}
fn sell_in_fold_set(f: Me) {
    SELL_IN_FOLD.with(|c| c.set(Some(f)));
}
pub(crate) fn take_sell_in_fold() -> Option<Me> {
    SELL_IN_FOLD.with(|c| c.take())
}

pub(crate) fn thread_state_reset() {
    ORIG_OWNER_COUNTS.with(|m| m.borrow_mut().clear());
    SOFT_STALE.with(|c| c.borrow_mut().clear());
    DEAD_REAPED.with(|c| c.borrow_mut().clear());
    PASSTHROUGH.with(|p| p.borrow_mut().clear());
    SELF_MAKER_CREDITS.with(|c| c.borrow_mut().clear());
    SELL_IN_FOLD.with(|c| c.set(None));
}
/// The permanent reaps in `stale` — what `sbCancel` carries on a failure.
fn hard_stale(stale: &[Hash256]) -> Vec<Hash256> {
    stale.iter().filter(|k| !soft_stale_contains(k)).copied().collect()
}
/// (maker, currency) pairs drained to zero by the CURRENT iteration's own
/// fills — the offers they still hold are "became unfunded" (finding 153).
pub(crate) type Drained = std::collections::HashSet<([u8; 20], [u8; 20])>;

/// How much of `leg` the account can actually deliver.
pub(crate) fn available(sandbox: &Sandbox, id: &[u8; 20], leg: &Leg) -> Me {
    available_before(sandbox, id, leg, 0)
}

/// [`available`] before the account paid this fee: what preclaim sees.
pub(crate) fn available_before(sandbox: &Sandbox, id: &[u8; 20], leg: &Leg, fee: u64) -> Me {
    if leg.xrp {
        let key = keylet::account_root_key(id);
        let Some(a) = json_at(sandbox, &key) else { return (0, 0) };
        let bal: u128 = a["Balance"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0) + u128::from(fee);
        let oc_now = a["OwnerCount"].as_u64().unwrap_or(0);
        // Finding 134: `ownerCountHook` — the larger of the current and the
        // count remembered at the flow's first adjustment.
        let oc = owner_count_remembered(id).map_or(oc_now, |r| r.max(oc_now)) as u128;
        // The ledger's reserves (FeeSettings as of the parent, `fees::`), not constants: rippled's
        // `xrpLiquid` reads `view.fees().accountReserve` (finding H12, pre-freeze hunt).
        let reserve = (crate::flow::view::xrp_reserve(sandbox, &a, oc as i64 - oc_now as i64 + crate::tx::sponsor::owns(&a))) as u128;
        // Finding 192: what the account may SPEND is its original balance
        // less its debits in this flow (PaymentSandbox::balanceHook via
        // xrpLiquid) — XRP credited to it earlier in the same flow does not
        // fund it. #106804064 335BC2814C3A (r9nKwYtEbe, circular 100M XQK →
        // XRP under tfPartialPayment): iteration 0 takes 16217439 drops from
        // the pool INTO the sender; iteration 1 then meets the sender's OWN
        // XRP-for-XQK offer 870E3D10. rippled funds it from the original
        // balance alone — 10489581 drops after the reserve — fills that,
        // finds the offer unfunded and removes it, then takes the pool and
        // rGW67HJbw's offer for the rest. We funded it with the fresh
        // 16217439 as well (26707020), filled 23473874 drops in one go and
        // ended the flow early: two makers never touched, the own offer left
        // partially filled, the sender's lines off (15 objects across the
        // ledger's cascade).
        let basis = deferred_cap(sandbox, id, leg, (bal, 0));
        let basis = me_rescale(basis, 0, false);
        (basis.saturating_sub(reserve), 0)
    } else if id == &leg.issuer {
        (9_999_999_999_999_999, 80) // issuers deliver their own IOU without limit: as much as an amount can be (finding 502)
    } else {
        // rippled reads spendable IOU through `accountHolds` with
        // `fhZERO_IF_FROZEN`, so a FROZEN holder has no funds at all, however
        // large the balance. `isFrozen` (RippleStateHelpers.cpp:127) is the
        // issuer's GLOBAL freeze, or the ISSUER's side of the line —
        // `(issuer > account) ? lsfHighFreeze : lsfLowFreeze`.
        //
        // #105878507 475EA928 and ten siblings: rLiq73yy holds 5811047220.15868
        // ARK and offers to sell it, but rBWfabv7 has frozen that line, so
        // mainnet claims the fee and returns tecUNFUNDED_OFFER (1 mutation)
        // while we crossed and placed (4). Reading the balance alone is what
        // let a frozen holder trade.
        if let Some(iss) = json_at(sandbox, &keylet::account_root_key(&leg.issuer)) {
            if iss["Flags"].as_u64().unwrap_or(0) & 0x0040_0000 != 0 {
                return (0, 0); // lsfGlobalFreeze
            }
        }
        let lkey = keylet::ripple_state_key(id, &leg.issuer, &leg.cur);
        let Some(line) = json_at(sandbox, &lkey) else { return (0, 0) };
        let issuer_freeze = if &leg.issuer > id { 0x0080_0000 } else { 0x0040_0000 };
        if line["Flags"].as_u64().unwrap_or(0) & issuer_freeze != 0 {
            return (0, 0);
        }
        // getLineIfUsable (TokenHelpers.cpp:285-291) also refuses a line that
        // `isDeepFrozen` — EITHER side's deep-freeze bit (lsfLowDeepFreeze
        // 0x02000000, lsfHighDeepFreeze 0x04000000), so a holder that
        // deep-froze its own side has nothing to spend.
        if line["Flags"].as_u64().unwrap_or(0) & (0x0200_0000 | 0x0400_0000) != 0 {
            return (0, 0);
        }
        // getLineIfUsable's fixFrozenLPTokenTransfer arm (3.4.1
        // TokenHelpers.cpp:293-312; 3.5.0 :296-315): an AMM's LPToken is
        // unusable while a pool asset is frozen for the holder (the pool
        // asset's issuer froze the holder's line, or froze globally). On
        // mainnet since the amendment: OfferCreate's tecUNFUNDED_OFFER
        // (OfferCreate.cpp:205), CheckCash's tecPATH_PARTIAL (:173), the NFT
        // offers' tecUNFUNDED_OFFER / tecINSUFFICIENT_FUNDS
        // (NFTokenHelpers.cpp:878, NFTokenAcceptOffer.cpp:198, :267),
        // AMMCreate's tecUNFUNDED_AMM ahead of its LPToken refusal (:159-186).
        if crate::flow::view::lp_token_line_unusable(sandbox, id, &leg.issuer) {
            return (0, 0);
        }
        let (neg, bal) = signed_value(&line["Balance"]);
        let holds = if id < &leg.issuer { !neg } else { neg }; // positive toward the party?
        // Balance is from the LOW account's perspective: positive = high owes
        // low. The party HOLDS the IOU when the balance points toward them.
        let party_low = id < &leg.issuer;
        let party_holds = if party_low { !neg } else { neg };
        let _ = holds;
        let live = if party_holds && bal.0 > 0 { bal } else { (0, 0) };
        // Finding 165: what the account may GIVE is capped by its original
        // balance less its debits so far — credits it received in this
        // transaction do not fund it.
        deferred_cap(sandbox, id, leg, live)
    }
}

/// Finding 197: rippled's DirectStep bounds an iteration's in by the taker's
/// line AS THE LEDGER CARRIES IT — `maxSrcToDst` read through
/// `PaymentSandbox::balanceHookIOU` = min(live balance, original − Σdebits)
/// — so the exhausting slice's verbatim gross remainder (F50/F51: budget −
/// the 16-digit fold of the spends) can never exceed what the line still
/// holds after the sequential per-iteration debits. The two chains drift an
/// ulp apart on a long crossing, and rippled takes the smaller.
///
/// #106806079 E6A85AF43436 (rsPrWzpYp5, tfSell 236 USD/RLUSD holding only
/// 23.59578284547195 USD, six iterations through the RLUSD book and the
/// USD/XRP pool): the fold leaves 9.13174059843837, the line 9.131740598438366;
/// mainnet debits the line figure and the line closes at EXACT ZERO and is
/// deleted (reserve released, both owner directories written). We debited
/// the fold's …370 and left the line at −4e-15: not deleted, five objects.
/// `available` already IS balanceHookIOU (finding 165's deferred table).
fn line_bound_gross(sandbox: &Sandbox, taker: &[u8; 20], leg: &Leg, verb: Me) -> Me {
    if leg.xrp || taker == &leg.issuer {
        return verb;
    }
    let held = available(sandbox, taker, leg);
    if me_cmp(held, verb).is_lt() { held } else { verb }
}

/// The most a payment can land on `dest`'s trust line for `leg` — rippled
/// `DirectStepI::maxPaymentFlow` (DirectStep.cpp:476-488), the ceiling the
/// strand's final issuer→dest step imposes. When `dest` already holds the IOU
/// (balance ≥ 0) the room is `creditLimit(dest,issuer) − held`: a destination
/// at or over its own trust limit can receive NOTHING and the whole strand is
/// dry (every strand shares that last step). When `dest` instead owes the
/// issuer (negative balance) it may receive up to what it owes — the Redeems
/// branch (:483). Returns `None` when there is no such ceiling: XRP, or
/// `dest == issuer` (the issuer redeems its own IOU without limit), or no line
/// yet (a missing line is the caller's own dry guard, not a zero cap). A
/// returned zero means the destination can receive nothing ⇒ `tecPATH_DRY`.
pub(crate) fn dest_receivable(sandbox: &Sandbox, dest: &[u8; 20], leg: &Leg) -> Option<Me> {
    if leg.xrp || dest == &leg.issuer {
        return None;
    }
    let lkey = keylet::ripple_state_key(dest, &leg.issuer, &leg.cur);
    let line = json_at(sandbox, &lkey)?;
    // Balance is stored from the LOW account's view (positive ⇒ high owes low
    // ⇒ low holds), so `dest` holds when it is low with a positive balance or
    // high with a negative one — the same test `available()` uses above.
    let (bneg, bmag) = signed_value(&line["Balance"]);
    // An issuer with lsfRequireAuth cannot put its IOU into a line that lacks
    // the ISSUER-side auth flag while that line is still EMPTY — all three
    // conditions together (DirectStep.cpp:430-437, DirectIPaymentStep::check).
    // An existing balance is grandfathered. This runs at STRAND CONSTRUCTION,
    // so a failing strand is never built and the payment has no path at all:
    // tecPATH_DRY, not a short fill.
    //
    // 6 payments in the fresh batch answered tesSUCCESS where mainnet said
    // tecPATH_DRY — e.g. #105933892 845CB9790984, all self-payments converting
    // XRP to RUBY under tfPartialPayment with no Paths. The XRP/RUBY book is
    // empty; the liquidity we found was the XRP/RUBY AMM (644 XRP). Issuer
    // rG71TpU2 sets lsfRequireAuth and the senders' RUBY lines are
    // unauthorized with balance 0, so mainnet has no usable strand at all.
    const LSF_REQUIRE_AUTH: u64 = 0x0004_0000; // AccountRoot
    const LSF_LOW_AUTH: u64 = 0x0004_0000;     // RippleState
    const LSF_HIGH_AUTH: u64 = 0x0008_0000;    // RippleState
    if bmag.0 == 0 {
        let issuer_requires_auth = json_at(sandbox, &keylet::account_root_key(&leg.issuer))
            .and_then(|a| a["Flags"].as_u64())
            .is_some_and(|f| f & LSF_REQUIRE_AUTH != 0);
        if issuer_requires_auth {
            // rippled: authField = (issuer > dest) ? lsfHighAuth : lsfLowAuth —
            // the flag sits on the ISSUER's side of the line.
            let auth_bit = if &leg.issuer < dest { LSF_LOW_AUTH } else { LSF_HIGH_AUTH };
            if line["Flags"].as_u64().unwrap_or(0) & auth_bit == 0 {
                return Some((0, 0));
            }
        }
    }
    let dest_low = dest < &leg.issuer;
    let dest_holds = if dest_low { !bneg } else { bneg };
    if !dest_holds && bmag.0 > 0 {
        // Negative balance: dest owes the issuer and may redeem up to that.
        return Some(bmag);
    }
    // Non-negative balance: ceiling is the trust limit minus what is held.
    let held = if dest_holds { bmag } else { (0, 0) };
    let limit_field = if dest_low { "LowLimit" } else { "HighLimit" };
    let limit = keylet::amount_mant_exp(&line[limit_field]).unwrap_or((0, 0));
    // Finding 262 (#106913870 B63308CA10E3, rapido's XRP→USDT self-payment
    // with DeliverMin): the headroom is an IOUAmount subtraction, not an
    // exact one. rapido files its limits at STAmount's ceiling —
    // 9999999999999999e79 — and `me_sub` rescales the limit to the held
    // balance's exponent (1e-25 here), 104 orders down, which
    // `me_rescale` saturates at u128::MAX: the "room" came out as
    // 340282366920938463463373607431768211455e-40 = 0.034 USDT, the
    // strand was sized to that, 0.0341 landed against a 0.0777 DeliverMin
    // and we answered tecPATH_PARTIAL where mainnet delivered the whole
    // 0.07781135333001987. `stamount_signed_add` is rippled's arithmetic:
    // an operand more than 22 orders below the other is not a change.
    if me_cmp(limit, held).is_gt() {
        Some(stamount_signed_add(false, limit, true, held).1)
    } else {
        Some((0, 0))
    }
}

/// `requireAuth(view, issue, account)` — RippleStateHelpers.cpp:556 — as the
/// BOOK walk needs it: may `owner` hold `leg` at all? XRP and the issuer
/// itself always may. Under the issuer's lsfRequireAuth the line must carry
/// the ISSUER-side auth flag (issuer low ⇒ lsfLowAuth, else lsfHighAuth —
/// the 0x40000/0x80000 RippleState bits, NOT the 0x10000/0x20000 reserve
/// bits), and a MISSING line is tecNO_LINE. There is NO balance grandfather
/// here — that mercy is DirectStep.cpp:430's endpoint check
/// (`dest_receivable` above), not this one. BookStep.cpp:755 runs this per
/// offer OWNER — an AMM pool account included — and perm-removes the
/// unauthorized "even if no crossing occurs".
///
/// #106588526 0CEFB5D8/B0E70AB8: the CAMP/PINGU pool (rnSAXkQ…) holds its
/// CAMP on a line with flags 0x01010000 — no auth bit — while issuer
/// rfxucs… (0x408C0000) sets lsfRequireAuth: rippled's rev pass builds the
/// synthetic, the stream then yields nothing, "Strand found dry in rev".
///
/// Returns None when a verdict needs state not in hand (issuer root
/// unhydrated; or no line AND no owner root — the walk's "an unhydrated
/// maker is never condemned" rule). Some(false) ⇒ reap/skip.
pub(crate) fn require_auth_known(sandbox: &Sandbox, leg: &Leg, owner: &[u8; 20]) -> Option<bool> {
    const LSF_REQUIRE_AUTH: u64 = 0x0004_0000; // AccountRoot
    const LSF_LOW_AUTH: u64 = 0x0004_0000; // RippleState
    const LSF_HIGH_AUTH: u64 = 0x0008_0000; // RippleState
    if leg.xrp || owner == &leg.issuer {
        return Some(true);
    }
    let iss = json_at(sandbox, &keylet::account_root_key(&leg.issuer))?;
    if iss["Flags"].as_u64().unwrap_or(0) & LSF_REQUIRE_AUTH == 0 {
        return Some(true);
    }
    let line = json_at(sandbox, &keylet::ripple_state_key(owner, &leg.issuer, &leg.cur));
    match line {
        Some(line) => {
            let auth_bit = if &leg.issuer < owner { LSF_LOW_AUTH } else { LSF_HIGH_AUTH };
            // Finding 420: fixCleanup3_4_0 (RippleStateHelpers.cpp:592)
            // reaches the pool here too — an AMM is implicitly authorized.
            Some(
                line["Flags"].as_u64().unwrap_or(0) & auth_bit != 0
                    || (crate::ledger::amendments::fix_cleanup_3_4_0(sandbox)
                        && crate::tx::misc::is_pseudo_account(sandbox, owner)),
            )
        }
        None => json_at(sandbox, &keylet::account_root_key(owner)).map(|_| false),
    }
}

/// rippled `requireAuth(view, issue, account, authType)` as a verdict
/// (RippleStateHelpers.cpp): XRP or the issuer itself → Success; a STRONG
/// check with no line → tecNO_LINE; an issuer with lsfRequireAuth → the
/// line's auth bit for this side (lsfLowAuth when the account sorts above
/// the issuer, else lsfHighAuth) or tecNO_AUTH, and tecNO_LINE without a
/// line at all. None when the issuer's root is not in hand.
///
/// Finding 104 — #106721484 3F14213E0C76: a single-asset 5 XRP deposit into
/// the XRP/BFOOT pool by an account holding no BFOOT line while the BFOOT
/// issuer requires auth; AMMDeposit::preclaim runs this WEAK check on both
/// pool assets (AMMDeposit.cpp:263) and mainnet claims the fee with
/// tecNO_LINE. We minted LP tokens.
pub(crate) fn require_auth_ter(
    sandbox: &Sandbox,
    leg: &Leg,
    account: &[u8; 20],
    strong: bool,
) -> Option<crate::ledger::transactor::TxResult> {
    use crate::ledger::transactor::TxResult;
    const LSF_REQUIRE_AUTH: u64 = 0x0004_0000;
    const LSF_LOW_AUTH: u64 = 0x0004_0000;
    const LSF_HIGH_AUTH: u64 = 0x0008_0000;
    if leg.xrp || account == &leg.issuer {
        return Some(TxResult::Success);
    }
    let line = json_at(sandbox, &keylet::ripple_state_key(account, &leg.issuer, &leg.cur));
    if line.is_none() && strong {
        return Some(TxResult::NoLine);
    }
    let iss = json_at(sandbox, &keylet::account_root_key(&leg.issuer))?;
    if iss["Flags"].as_u64().unwrap_or(0) & LSF_REQUIRE_AUTH != 0 {
        return Some(match line {
            Some(l) => {
                let bit = if account > &leg.issuer { LSF_LOW_AUTH } else { LSF_HIGH_AUTH };
                if l["Flags"].as_u64().unwrap_or(0) & bit != 0 {
                    TxResult::Success
                } else if crate::ledger::amendments::fix_cleanup_3_4_0(sandbox)
                    && crate::tx::misc::is_pseudo_account(sandbox, account)
                {
                    // fixCleanup3_4_0 (RippleStateHelpers.cpp:592): a
                    // pseudo-account (AMM, Vault) cannot submit transactions
                    // and only holds for its object — implicitly authorized.
                    TxResult::Success
                } else {
                    TxResult::NoAuth
                }
            }
            None => TxResult::NoLine,
        });
    }
    Some(TxResult::Success)
}

/// rippled `checkFrozen(view, account, asset)` → tecFROZEN when the issuer
/// has GlobalFreeze or the account's line is frozen by the issuer's side
/// (isFrozen). None when the issuer's root is not in hand.
pub(crate) fn frozen_ter(
    sandbox: &Sandbox,
    leg: &Leg,
    account: &[u8; 20],
) -> Option<crate::ledger::transactor::TxResult> {
    use crate::ledger::transactor::TxResult;
    const LSF_GLOBAL_FREEZE: u64 = 0x0040_0000;
    const LSF_LOW_FREEZE: u64 = 0x0040_0000;
    const LSF_HIGH_FREEZE: u64 = 0x0080_0000;
    if leg.xrp || account == &leg.issuer {
        return Some(TxResult::Success);
    }
    let iss = json_at(sandbox, &keylet::account_root_key(&leg.issuer))?;
    if iss["Flags"].as_u64().unwrap_or(0) & LSF_GLOBAL_FREEZE != 0 {
        return Some(TxResult::Frozen);
    }
    if let Some(l) = json_at(sandbox, &keylet::ripple_state_key(account, &leg.issuer, &leg.cur)) {
        // The ISSUER's side of the line carries the freeze that binds the holder.
        let bit = if &leg.issuer < account { LSF_LOW_FREEZE } else { LSF_HIGH_FREEZE };
        if l["Flags"].as_u64().unwrap_or(0) & bit != 0 {
            return Some(TxResult::Frozen);
        }
    }
    Some(TxResult::Success)
}

/// Adjust one party's side of an IOU movement (line balance ±amt), creating
/// the line if the receiver has none (rippled offer-crossing behavior).
/// Finding 165 — rippled's deferred-credits table (`PaymentSandbox::
/// balanceHookIOU`, PaymentSandbox.cpp:284): an account's funds for GIVING an
/// IOU inside a transaction are `min(live balance, origBalance − Σ debits)`,
/// where `origBalance` is the line as it stood at the account's first
/// adjustment in the transaction and the debits are a sixteen-digit running
/// sum. Credits received earlier in the same transaction are invisible.
/// This applies to every source — a maker included — not only the sender's
/// spend (finding 133 folded that one).
///
/// #106772946 C9E92CF8532F (rLc1HmTpWg, a circular tfPartialPayment whose
/// path crosses the payer's OWN FUZZY offers): the payer is credited as the
/// destination and debited as the maker on one line. rippled sizes the last
/// self-fill from `orig − fold(debits)`, a hair above the live line, and the
/// line ends at −4e-11; ours drained the live line to exactly zero
/// (#106773978 −3e-9 and #106777783 −2e-11 the same way).
#[derive(Default, Clone, Copy)]
struct DeferredEntry {
    orig_neg: bool,
    orig: (u128, i32),
    debits: (u128, i32),
    // The line took a CREDIT in this transaction (kept for the trace).
    credited: bool,
}
type DeferredTable = std::collections::HashMap<String, DeferredEntry>;
fn deferred_key(party: &[u8; 20], leg: &Leg) -> String {
    format!("{}{}{}", hex::encode(party), hex::encode(leg.issuer), hex::encode(leg.cur))
}
// The table rides the sandbox as a JSON object: key -> [orig_neg, orig_m, orig_e, deb_m, deb_e]
// (mantissas as decimal strings — u128 does not fit a JSON number).
fn deferred_load(sandbox: &Sandbox) -> DeferredTable {
    let mut t = DeferredTable::new();
    let Some(d) = sandbox.aux_get() else { return t };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(&d) else { return t };
    if let Some(o) = v.as_object() {
        for (k, e) in o {
            let a = e.as_array().map(|a| a.as_slice()).unwrap_or(&[]);
            if a.len() != 6 {
                continue;
            }
            let m = |i: usize| a[i].as_str().and_then(|s| s.parse::<u128>().ok()).unwrap_or(0);
            let x = |i: usize| a[i].as_i64().unwrap_or(0) as i32;
            t.insert(
                k.clone(),
                DeferredEntry {
                    orig_neg: a[0].as_bool().unwrap_or(false),
                    orig: (m(1), x(2)),
                    debits: (m(3), x(4)),
                    credited: a[5].as_bool().unwrap_or(false),
                },
            );
        }
    }
    t
}
fn deferred_store(sandbox: &mut Sandbox, t: &DeferredTable) {
    let mut o = serde_json::Map::new();
    for (k, e) in t {
        o.insert(
            k.clone(),
            serde_json::json!([e.orig_neg, e.orig.0.to_string(), e.orig.1, e.debits.0.to_string(), e.debits.1, e.credited]),
        );
    }
    if let Ok(d) = serde_json::to_vec(&serde_json::Value::Object(o)) {
        sandbox.aux_set(d);
    }
}
/// The party's holding before this adjustment is remembered on first touch;
/// a debit joins the sixteen-digit fold.
fn deferred_record(sandbox: &mut Sandbox, party: &[u8; 20], leg: &Leg, holding_neg: bool, holding: Me, amt: Me, receiving: bool) {
    let mut t = deferred_load(sandbox);
    let e = t.entry(deferred_key(party, leg)).or_insert_with(|| DeferredEntry {
        orig_neg: holding_neg,
        orig: holding,
        debits: (0, 0),
        credited: false,
    });
    if !receiving {
        e.debits = stamount_signed_add(false, e.debits, false, amt).1;
    } else {
        e.credited = true;
    }
    if std::env::var("DX_DEFER").is_ok() {
        eprintln!("DX_DEFER record party={} recv={receiving} amt={amt:?} orig={:?}{:?} debits={:?}", hex::encode(party), e.orig_neg, e.orig, e.debits);
    }
    deferred_store(sandbox, &t);
}
/// `min(live, orig − debits)` for a giving party, or `live` when the table
/// has never seen it.
fn deferred_cap(sandbox: &Sandbox, party: &[u8; 20], leg: &Leg, live: Me) -> Me {
    let t = deferred_load(sandbox);
    let Some(e) = t.get(&deferred_key(party, leg)) else { return live };
    if e.orig_neg && e.orig.0 > 0 {
        return (0, 0);
    }
    let (neg, adj) = stamount_signed_add(false, e.orig, true, e.debits);
    let adj = if neg && adj.0 > 0 { (0, 0) } else { adj };
    if std::env::var("DX_DEFER").is_ok() {
        eprintln!("DX_DEFER cap party={} live={live:?} orig={:?} debits={:?} adj={adj:?} binds={}", hex::encode(party), e.orig, e.debits, me_cmp(adj, live).is_lt());
    }
    if me_cmp(adj, live).is_lt() { adj } else { live }
}

/// rippled's `sum(savedOuts)` / `sum(savedIns)` (StrandFlow.h flow()): the
/// saved per-iteration amounts live in a `flat_multiset` — ASCENDING — and the
/// sum folds them in that order, each `+=` an STAmount add canonicalised to
/// sixteen digits. Finding 202 (the bridged walk's twin of finding 173).
fn fold16_multiset(v: &[Me]) -> Me {
    let mut sorted: Vec<Me> = v.to_vec();
    sorted.sort_by(|a, b| me_cmp(*a, *b));
    let mut t: Me = (0, 0);
    for e in &sorted {
        t = stamount_signed_add(false, t, false, *e).1;
    }
    t
}

/// `remainingOut = outReq − sum(savedOuts)` — sixteen digits, clipped at zero.
fn rem_from_fold(entry: Me, saved: &[Me]) -> Me {
    let (neg, m) = stamount_signed_add(false, entry, true, fold16_multiset(saved));
    if neg { (0, 0) } else { m }
}

pub(crate) fn line_adjust(sandbox: &mut Sandbox, party: &[u8; 20], leg: &Leg, amt: Me, receiving: bool) {
    if party == &leg.issuer {
        return;
    }
    // AlphaNet: a currency with an entry of its own counts what is out.
    crate::tx::alphanet::tokens::moved(sandbox, party, &leg.issuer, &leg.cur, amt, receiving);
    let lkey = keylet::ripple_state_key(party, &leg.issuer, &leg.cur);
    let party_low = party < &leg.issuer;
    // rippled flag layout (per side of the line).
    const LOW_RESERVE: u64 = 0x0001_0000;
    const HIGH_RESERVE: u64 = 0x0002_0000;
    const LOW_NO_RIPPLE: u64 = 0x0010_0000;
    const HIGH_NO_RIPPLE: u64 = 0x0020_0000;
    const LOW_FREEZE: u64 = 0x0040_0000;
    const HIGH_FREEZE: u64 = 0x0080_0000;
    if let Some(mut line) = json_at(sandbox, &lkey) {
        // Snapshot so an arithmetically-inert update writes NOTHING. IOU values
        // carry ~16 significant digits, so adding a tiny amount to a large
        // balance rounds straight back to the stored mantissa — rippled then
        // emits no node for that line at all.
        //
        // #105840045 3F942A682131 pays 0.000001 ZERPS between accounts holding
        // 137,330,862,022.1269 and 254,893,727,053.43. Neither balance can
        // represent the change, so mainnet's meta is ONE node — the sender's
        // AccountRoot for the fee — and the result is still tesSUCCESS. We
        // wrote both lines and invented two Modified nodes (3C38BC1E, AEFF2748).
        let line_before = line.clone();
        let (lneg, lbal) = signed_value(&line["Balance"]);
        // Compare the balance NUMERICALLY, not as JSON text: mainnet serialises
        // this line as "1373308620221269e-4" while me_to_value_string writes
        // "137330862022.1269". Same value, different string — a text comparison
        // would call every inert update a change.
        let balance_before = (lneg && lbal.0 > 0, lbal);
        // party's holding: low holds when balance positive, high when negative
        let (pneg, pmag) = if party_low { (lneg, lbal) } else { (!lneg, lbal) };
        // Finding 165: remember the holding before the first touch, fold debits.
        deferred_record(sandbox, party, leg, pneg && pmag.0 > 0, pmag, amt, receiving);
        // A balance past the IOU range: rippled's `rippleCreditIOU` throws at
        // `saBalance -= saAmount` (3.4.1 TokenHelpers.cpp:728) — an offer owner
        // already holding ~6e95 that is paid 6e95 more; offers are not capped
        // by the owner's limit. Inside the ported flow that throw ends the flow
        // tecINTERNAL; elsewhere it ends the transaction (`Transactor::run`,
        // finding 482).
        let (nneg, nmag) = stamount_signed_add_checked(pneg && pmag.0 > 0, pmag, !receiving, amt).unwrap_or_else(|| {
            crate::flow::exception::throw_overflow();
            (false, (0, 0))
        });
        // DX_LINEADJ=<key prefix|1>: print every balance adjustment landing on
        // a matching RippleState — the credit-granularity receipt for the
        // 1-ulp census class (each flush is one half-even 16-digit add, so the
        // SEQUENCE of flushes decides the final ulp, invisible in any total).
        if let Ok(want) = std::env::var("DX_LINEADJ") {
            let kh = hex::encode_upper(lkey.0);
            if want == "1" || kh.starts_with(&want) {
                eprintln!(
                    "DX_LINEADJ {kh} party={} recv={receiving} amt={amt:?} prev={}{:?} new={}{:?}",
                    hex::encode(party),
                    if pneg && pmag.0 > 0 { "-" } else { "+" },
                    pmag,
                    if nneg && nmag.0 > 0 { "-" } else { "+" },
                    nmag,
                );
            }
        }
        let (wneg, wmag) = if party_low { (nneg, nmag) } else { (!nneg, nmag) };
        let sign = if wneg && wmag.0 > 0 { "-" } else { "" };
        let moved = (wneg && wmag.0 > 0) != (lneg && lbal.0 > 0)
            || me_cmp(wmag, lbal) != std::cmp::Ordering::Equal;
        if moved {
            line["Balance"]["value"] =
                serde_json::Value::String(format!("{}{}", sign, me_to_value_string(wmag)));
        }

        // rippled rippleCreditIOU: a line the SENDER just spent from positive
        // down to zero-or-below reverts to its default state — release their
        // reserve, clear their reserve flag, and delete the line outright
        // once the counterparty holds no reserve on it either. Guarded the
        // rippled way: their side must be unfrozen, NoRipple-vs-DefaultRipple
        // divergent, with a zero limit and zero quality settings.
        // Finding 429: the sender is the issuer when the party receives, and it
        // too may have held something here before: two gateways that hold each
        // other's money on one line. And the balance need not stop at zero.
        let (sender, sender_low) = if receiving { (&leg.issuer, !party_low) } else { (party, party_low) };
        let holds = |owes: bool, m: Me| m.0 > 0 && owes == receiving;
        let spent_out = holds(pneg, pmag) && !holds(nneg, nmag);
        if spent_out {
            let flags = line["Flags"].as_u64().unwrap_or(0);
            let (my_reserve, my_no_ripple, my_freeze, my_limit, their_reserve) = if sender_low {
                (LOW_RESERVE, LOW_NO_RIPPLE, LOW_FREEZE, "LowLimit", HIGH_RESERVE)
            } else {
                (HIGH_RESERVE, HIGH_NO_RIPPLE, HIGH_FREEZE, "HighLimit", LOW_RESERVE)
            };
            let limit_zero = line[my_limit]["value"].as_str().map(|v| v == "0").unwrap_or(true);
            let default_ripple = json_at(sandbox, &keylet::account_root_key(sender))
                .and_then(|a| a["Flags"].as_u64())
                .map(|f| f & 0x0080_0000 != 0)
                .unwrap_or(false);
            // The SENDER's quality settings only (TokenHelpers.cpp ~756-760: `bSenderHigh ? sfHighQualityIn :
            // sfLowQualityIn`, and QualityOut the same): a counterparty's QualityIn/Out on its own side doesn't keep
            // the sender's side out of its default state. Absent or 0 is zero (getFieldU32 of an absent field).
            let q = |f: &str| line.get(f).and_then(|v| v.as_u64()).unwrap_or(0) == 0;
            let quality_zero = if sender_low {
                q("LowQualityIn") && q("LowQualityOut")
            } else {
                q("HighQualityIn") && q("HighQualityOut")
            };
            if flags & my_reserve != 0
                && (flags & my_no_ripple != 0) != default_ripple
                && flags & my_freeze == 0
                && limit_zero
                && quality_zero
                && !crate::tx::alphanet::firewall::on_line(&line, !sender_low)
            {
                crate::tx::sponsor::line_side_gone(sandbox, &mut line, !sender_low, sender);
                line["Flags"] = serde_json::Value::from(flags & !my_reserve);
                if nmag.0 == 0 && flags & their_reserve == 0 {
                    // Default on both sides: the line stops existing.
                    //
                    // Both removals need the line's LowNode/HighNode page hint,
                    // exactly as TrustSet's trustDelete passes them. Without a
                    // hint owner_dir_remove cannot locate the entry in a
                    // MULTI-page directory, and the side that silently fails is
                    // always the issuer's — a counterparty on one trust line has
                    // a single-page directory, while an IOU issuer holding
                    // thousands of lines does not.
                    //
                    // 8 Payments diverged on exactly this, each missing exactly
                    // one Modified DirectoryNode and nothing else: six in
                    // #105854147 all missing 6ABA617A (owner rU5wZyCbZ2, the
                    // HIYO issuer) while the sender's own dir EE79B4E5 came out
                    // right, plus #105843539 BB9651ABA1B6 and #105872154
                    // D217CCCAE1E3 against their own issuers.
                    let hint = |v: &serde_json::Value| -> Option<u64> {
                        v.as_u64()
                            .or_else(|| v.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()))
                    };
                    let (party_node, issuer_node) = if party_low {
                        (hint(&line["LowNode"]), hint(&line["HighNode"]))
                    } else {
                        (hint(&line["HighNode"]), hint(&line["LowNode"]))
                    };
                    // rippled erases the line it just credited (rippleCreditIOU sets the balance and flags on
                    // the SLE, then trustDelete), so the metadata's DeletedNode FinalFields carry the zero
                    // balance (#107541106 F3DC8E3560FD): the deletion takes the updated line, not the old one.
                    sandbox.write(lkey, serde_json::to_vec(&line).unwrap_or_default());
                    sandbox.delete(lkey);
                    crate::ledger::directory::owner_dir_remove(sandbox, party, &lkey, party_node, false);
                    crate::ledger::directory::owner_dir_remove(
                        sandbox,
                        &leg.issuer,
                        &lkey,
                        issuer_node,
                        false,
                    );
                    return;
                }
            }
        }
        let balance_after = (wneg && wmag.0 > 0, wmag);
        let balance_moved = balance_after.0 != balance_before.0
            || me_cmp(balance_after.1, balance_before.1) != std::cmp::Ordering::Equal;
        if balance_moved || line != line_before {
            put_json(sandbox, lkey, &line);
        }
    } else if receiving {
        if let Ok(want) = std::env::var("DX_LINEADJ") {
            let kh = hex::encode_upper(lkey.0);
            if want == "1" || kh.starts_with(&want) {
                eprintln!("DX_LINEADJ {kh} CREATE party={} amt={amt:?}", hex::encode(party));
            }
        }
        let (lo, hi) = if party_low { (party, &leg.issuer) } else { (&leg.issuer, party) };
        let bal_neg = !party_low; // holding sits on the party's side
        let sign = if bal_neg { "-" } else { "" };
        let cur_str = hex::encode_upper(leg.cur);
        // rippled rippleCredit's create: the RECEIVER carries the reserve,
        // and their side gets NoRipple unless their account has
        // DefaultRipple set (`noRipple = !receiverAccount->isFlag(
        // lsfDefaultRipple)`, RippleStateHelpers.cpp:458). trustCreate then
        // ALSO stamps the PEER's side when the peer — the issuer here —
        // lacks DefaultRipple: "The other side's default is no rippling"
        // (:277-281). Typical issuers carry DefaultRipple, which kept the
        // missing peer arm invisible; ported with the #106455241 TrustSet
        // sibling.
        let default_ripple = json_at(sandbox, &keylet::account_root_key(party))
            .and_then(|a| a["Flags"].as_u64())
            .map(|f| f & 0x0080_0000 != 0)
            .unwrap_or(false);
        let peer_default_ripple = json_at(sandbox, &keylet::account_root_key(&leg.issuer))
            .and_then(|a| a["Flags"].as_u64())
            .map(|f| f & 0x0080_0000 != 0)
            .unwrap_or(false);
        let mut flags = if party_low { LOW_RESERVE } else { HIGH_RESERVE };
        if !default_ripple {
            flags |= if party_low { LOW_NO_RIPPLE } else { HIGH_NO_RIPPLE };
        }
        if !peer_default_ripple {
            flags |= if party_low { HIGH_NO_RIPPLE } else { LOW_NO_RIPPLE };
        }
        let mut line = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Flags": flags,
            // Balance issuer = noAccount()/ACCOUNT_ONE (View.cpp
            // trustCreate) — the zero account is one nibble wrong on the
            // wire (#106455039 A72B9486).
            "Balance": {"currency": cur_str, "issuer": "0000000000000000000000000000000000000001",
                         "value": format!("{}{}", sign, me_to_value_string(amt))},
            "LowLimit": {"currency": cur_str, "issuer": hex::encode(lo), "value": "0"},
            "HighLimit": {"currency": cur_str, "issuer": hex::encode(hi), "value": "0"},
        });
        // The line joins BOTH owner directories, but only the receiver pays
        // the reserve — the issuer's OwnerCount is untouched. Both dir hints
        // are SoeRequired on the line (byte census: ours lacked LowNode).
        let party_node = crate::ledger::directory::owner_dir_insert(sandbox, party, &lkey);
        let issuer_node = crate::ledger::directory::owner_dir_insert(sandbox, &leg.issuer, &lkey);
        let (lo_node, hi_node) =
            if party_low { (party_node, issuer_node) } else { (issuer_node, party_node) };
        line["LowNode"] = serde_json::Value::String(format!("{lo_node:x}"));
        line["HighNode"] = serde_json::Value::String(format!("{hi_node:x}"));
        put_json(sandbox, lkey, &line);
        owner_count_add(sandbox, party, 1);
    }
}

/// Move `net` of `leg` to the receiver while the sender parts with `gross` —
/// rippled's `rippleSend` (View.cpp), which is ONE credit per party:
///
///   saActual = saAmount + saTransitFee;
///   rippleCredit(issuer, receiver, saAmount);   // receiver gets the NET
///   rippleCredit(sender, issuer, saActual);     // sender pays the GROSS
///
/// Debiting the net and then adjusting the fee is TWO roundings of the sender's
/// line where rippled has one, and a balance re-rounds to 16 digits at every
/// touch. #105954798 D5887FD7 is the ledger that cares: the direct head inside
/// its bridge moves 0.02788127288328903 BTC net / 0.02792309479261397 gross
/// against a 0.15% issuer, and the taker's own line lands
///   net then fee   0.3458715267976857 -> 0.3179902539143967 -> …0050718  <- ours
///   gross, once    0.3458715267976857 ------------------------> …0050717  <- mainnet
/// Same family as `4556384` and `44c20d9`: hold no more intermediate precision
/// than the ledger does, and touch a balance as many times as rippled does — no
/// more.
pub(crate) fn move_leg_gross(
    sandbox: &mut Sandbox,
    from: &[u8; 20],
    to: &[u8; 20],
    leg: &Leg,
    net: Me,
    gross: Me,
) {
    if from == to {
        return; // Finding 184: sender == receiver is a no-op, fee included.
    }
    // F75b — an XRP leg has no transfer rate, so gross == net by construction;
    // a caller that nevertheless hands a different gross must not push XRP
    // down the IOU line path: `line_adjust` on an XRP leg fabricates a
    // RippleState against the zero account plus its owner directory
    // (#106700231's phantom `owner_dir(zero)` A317582B…, seen again in
    // #106701366 and #106701473). Net moves through the roots, always.
    if leg.xrp || me_cmp(gross, net) == std::cmp::Ordering::Equal {
        move_leg(sandbox, from, to, leg, net);
        return;
    }
    // The receiver first, as in `move_leg`.
    if !me_is_zero(net) && !passthrough(to, leg, PassRole::Out) {
        line_adjust(sandbox, to, leg, net, true);
    }
    if !me_is_zero(gross) && !passthrough(from, leg, PassRole::In) {
        line_adjust(sandbox, from, leg, gross, false);
    }
}

/// rippled `mulRatio(IOUAmount, num, den, roundUp)` — IOUAmount.cpp:182.
/// NOT a plain ceiling. The 128-bit product/quotient is scaled to ~18-19
/// digits (roomToGrow), the IOUAmount ctor then NORMALIZES to 16 digits at
/// Number's half-even NEAREST, and only THEN a remainder bumps the rounded
/// mantissa by one ulp (roundUp && positive). Net effect for a positive
/// amount: nearest16(exact) + 1 when inexact — which exceeds a true ceil
/// whenever the discarded fraction is above one half.
///
/// #106455044 32DD7192 (full-ledger replay, shim-traced): net
/// 0.02184144723105913 x 1.003 = ...230.739 exact; our exact ceil said
/// ...231, rippled's LIMITSTEPOUT prints stpIn=0.02190697157275232.
pub(crate) fn mul_ratio(a: Me, num: u128, den: u128, round_up: bool) -> Me {
    let (m, e) = norm16(a);
    if m == 0 || num == 0 {
        return (0, 0);
    }
    let prod = m * num;
    let mut low = prod / den;
    let mut rem = prod % den;
    let mut exp = e;
    let ceil_log10 = |v: u128| -> i32 {
        let mut d = 0i32;
        let mut x = 1u128;
        while x < v {
            x = x.saturating_mul(10);
            d += 1;
        }
        d
    };
    if rem != 0 {
        let room = 18 - ceil_log10(low);
        if room > 0 {
            let p = 10u128.pow(room as u32);
            low *= p;
            rem *= p;
            exp -= room;
            low += rem / den;
            rem %= den;
        }
    }
    let mut has_rem = rem != 0;
    let shrink = ceil_log10(low) - 18;
    if shrink > 0 {
        let p = 10u128.pow(shrink as u32);
        let sav = low;
        low /= p;
        exp += shrink;
        has_rem |= sav != low * p;
    }
    // IOUAmount(low, exp) normalization: reduce to 16 digits at half-even.
    let (mut nm, mut ne) = (low, exp);
    while nm >= 10_000_000_000_000_000 {
        let over = ceil_log10(nm) - 16;
        let p = 10u128.pow(over.max(1) as u32);
        let q = nm / p;
        let r = nm % p;
        nm = match (2 * r).cmp(&p) {
            std::cmp::Ordering::Greater => q + 1,
            std::cmp::Ordering::Equal => q + (q & 1),
            std::cmp::Ordering::Less => q,
        };
        ne += over.max(1);
        // The ctor's own rounding loss does NOT feed the roundUp bump —
        // rippled computes hasRem BEFORE `IOUAmount result(...)` and never
        // folds the normalize remainder in.
    }
    // `IOUAmount(low, exp)` below the smallest amount is nothing, and rounded away from nothing it is that one (`minPositiveAmount`; finding 496).
    if nm != 0 && norm16((nm, ne)).1 < -96 {
        return if has_rem && round_up { (1_000_000_000_000_000, -96) } else { (0, 0) };
    }
    if has_rem && round_up {
        nm += 1;
        if nm >= 10_000_000_000_000_000 {
            nm /= 10;
            ne += 1;
        }
    }
    while nm != 0 && nm < 1_000_000_000_000_000 {
        nm *= 10;
        ne -= 1;
    }
    (nm, ne)
}

/// The gross an input transfer rate makes the taker part with for `net`.
/// `mulRatio(ofrAmt.in, ofrInRate, QUALITY_ONE, roundUp)` — BookStep.cpp:770.
///
/// ⚠ Still the exact ceil, NOT `mul_ratio` above. Rerouting this through
/// the faithful mulRatio (nearest + bump) regressed #106455042/43's
/// funding-bound drains: rippled's first DirectStep is GROSS-PRIMARY when
/// the line binds (srcToDst = the whole line, net derived by division), so
/// its debit lands on exactly zero however mulRatio rounds — our net-first
/// fills only drain exactly under the ceil. The one-ulp #106455044
/// 32DD7192 site needs the mulRatio semantics wired together WITH
/// gross-primary funding, one campaign, not piecemeal.
pub(crate) fn gross_in(fee_rate: Option<u64>, net: Me) -> Me {
    match fee_rate {
        // rippled mulRatio (BookStep.cpp:770 stpIn = mulRatio(ofrIn, trIn,
        // QUALITY_ONE, roundUp=true)) — nearest-16 + bump on a pre-normalize
        // remainder, NOT exact ceil. #106455107 7844199C pins it: net
        // 0.01536809504818859 × 1.003 = …315|577 → nearest …316 → bump …317
        // (the mainnet spend-line debit); the ceil said …316 and left the
        // dust remainder one ulp high. The funding-bound drains that the
        // ceil's floor-sizing identity used to protect are covered by the
        // spend-side gross-primary rule in the walk (gets_gross).
        Some(r) => mul_ratio(net, r as u128, 1_000_000_000, true),
        None => net,
    }
}

/// Move `amt` of `leg` from one account to another.
/// A payment's PASS-THROUGH intermediate (finding 98). rippled's strand hands
/// a BookStep's output straight to the next step — the issuer's DirectStep or
/// the next book's makers — and the SENDER's own line in that currency is
/// never touched. Our hop chain settles every hop against the taker, so a hop
/// that is not the first (its IN) or not the last (its OUT) parks the
/// intermediate on the sender's line and takes it back one hop later. Inert
/// on an existing line; on a MISSING one it CREATES the line — owner-dir
/// entries on both sides, OwnerCount + 1 — and the round trip is one rounding
/// residue away from never reverting it. #106712861 1A6A9DA7AD0A: the sender
/// has no PAX line, hop 0 parks 903.5709982659300 PAX, hop 1 takes
/// 903.5709982659301, and the ledger keeps a phantom directory entry and
/// OwnerCount 730 for mainnet's 729 — every ledger, from a bot that fires the
/// shape ten times a ledger (the 9935C581 receipts).
///
/// `set_passthrough` names the (party, leg, role) pairs the current hop must
/// not touch; every taker-side value move consults it. The ROLE keeps a
/// self-owned maker honest: the sender crossing its own offer is still
/// credited and debited AS A MAKER, because a maker's OUT is a debit of the
/// leg the sender only ever RECEIVES as pass-through, and vice versa.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum PassRole {
    In,
    Out,
}
thread_local! {
    static PASSTHROUGH: std::cell::RefCell<Vec<([u8; 20], Leg, PassRole)>> = std::cell::RefCell::new(Vec::new());
}
/// Finding 294 (#107052630 32386DDEB6B8): the taker's OWN offers filled on the
/// walk's gets leg — the `pay` each fill credits the owner, rippled's
/// issuer→owner `accountSend` in `consumeOffer`. Finding 260 keeps the walk
/// from moving the sender's line for them; a caller that restores that line
/// after the walk (the mixed strand's run-fed fiction) lands these again, per
/// fill, in order. Drained by `take_self_maker_credits` before every walk.
thread_local! {
    static SELF_MAKER_CREDITS: std::cell::RefCell<Vec<Me>> = std::cell::RefCell::new(Vec::new());
}
pub(crate) fn take_self_maker_credits() -> Vec<Me> {
    SELF_MAKER_CREDITS.with(|c| std::mem::take(&mut *c.borrow_mut()))
}
pub(crate) fn set_passthrough(list: Vec<([u8; 20], Leg, PassRole)>) {
    PASSTHROUGH.with(|p| *p.borrow_mut() = list);
}
pub(crate) fn clear_passthrough() {
    PASSTHROUGH.with(|p| p.borrow_mut().clear());
}
/// Clears the pass-through registry on every exit path of the strand pass
/// that armed it — a leftover would silently skip a later transaction's
/// settlement for the same account and leg.
pub(crate) struct PassGuard;
impl Drop for PassGuard {
    fn drop(&mut self) {
        clear_passthrough();
    }
}
pub(crate) fn passthrough(party: &[u8; 20], leg: &Leg, role: PassRole) -> bool {
    PASSTHROUGH.with(|p| {
        p.borrow().iter().any(|(a, l, r)| {
            a == party && *r == role && l.xrp == leg.xrp && l.cur == leg.cur && l.issuer == leg.issuer
        })
    })
}

pub(crate) fn move_leg(sandbox: &mut Sandbox, from: &[u8; 20], to: &[u8; 20], leg: &Leg, amt: Me) {
    // Finding 184: `accountSend` with sender == receiver is a no-op (View.cpp)
    // — a taker crossing its OWN offer on a bridge leg moves nothing.
    if me_is_zero(amt) || from == to {
        return;
    }
    if leg.xrp {
        let drops = me_rescale(amt, 0, false);
        for (id, add) in [(from, false), (to, true)] {
            if passthrough(id, leg, if add { PassRole::Out } else { PassRole::In }) {
                continue;
            }
            let key = keylet::account_root_key(id);
            if let Some(mut a) = json_at(sandbox, &key) {
                let bal: u128 = a["Balance"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
                // Finding 192: XRP moves join the deferred-credit table too —
                // rippled's PaymentSandbox `balanceHook` (xrpLiquid → adjusted
                // balance) lets an account spend only its ORIGINAL balance
                // less its debits so far; XRP it received earlier in the same
                // flow is deferred until the transaction completes.
                deferred_record(sandbox, id, leg, false, (bal, 0), (drops, 0), add);
                let nb = if add { bal.saturating_add(drops) } else { bal.saturating_sub(drops) };
                a["Balance"] = serde_json::Value::String(nb.to_string());
                put_json(sandbox, key, &a);
            }
        }
    } else {
        // `directSendNoLimitIOU` credits the receiver, then takes from the sender: a line that begins and one that ends share the issuer's
        // directory, and which goes first decides the new one's page.
        if !passthrough(to, leg, PassRole::Out) {
            line_adjust(sandbox, to, leg, amt, true);
        }
        if !passthrough(from, leg, PassRole::In) {
            line_adjust(sandbox, from, leg, amt, false);
        }
    }
}

/// Fully remove a maker offer: object + owner-dir entry + book-dir entry +
/// maker OwnerCount.
///
/// During a flow, offer deletions are DEFERRED — rippled queues crossed
/// offers as removable (OfferCreate.cpp:460) and stale ones in `ofrsToRm`
/// (applied between iterations, StrandFlow.h:694), so within the walk the
/// owner's OwnerCount, hence reserve, keeps its PRE-WALK value for every
/// funding check. Our sandbox deletes inline, freeing one owner-reserve
/// unit per deletion; this pins the reserve to the OwnerCount at the
/// maker's FIRST funding peek instead.
/// #106093264 60F15308: after the first full fill, rippled prices the next
/// offer's funding at OwnerCount 23 (2060885); our inline delete said 22
/// (2260885) — and each subsequent reap re-inflated the pot, so the walk
/// milked six extra 200000-clips mainnet never took.
/// F55 (#106693634 C3ECD3): what a maker can DELIVER on a rated out-leg.
/// The owner pays the out-issuer's TransferRate ON TOP of what the taker
/// receives — `ownerGives = mulRatio(ofrAmt.out, ofrOutRate, roundUp=false)`
/// bounded by funds, so a funding-limited fill sizes on `funds / rate`,
/// rounded DOWN: `stpAmt.out = mulRatio(ownerFunds, QUALITY_ONE, ofrOutRate,
/// roundUp=false)` (BookStep.cpp:816-826). The maker held 7173.556608098586
/// EVR at rate 1.002 and mainnet's book leg delivered 7159.238131834916 —
/// we delivered the raw balance and split the fill 874,298 drops off.
/// Parity when the owner or the strand destination IS the issuer. Zero and
/// reap tests stay on the RAW funds — rippled reaps on ownerFunds itself.
fn maker_out_rate(sandbox: &Sandbox, leg: &Leg, maker: &[u8; 20], beneficiary: &[u8; 20]) -> Option<u64> {
    transfer_rate(sandbox, leg).filter(|_| maker != &leg.issuer && beneficiary != &leg.issuer)
}

fn deliverable(
    sandbox: &Sandbox,
    maker: &[u8; 20],
    leg: &Leg,
    beneficiary: &[u8; 20],
    funds: Me,
) -> Me {
    match maker_out_rate(sandbox, leg, maker, beneficiary) {
        Some(r) => mul_ratio(funds, 1_000_000_000, r as u128, false),
        None => funds,
    }
}

/// The maker's DEBIT for a fill delivering `give`: `ownerGives =
/// mulRatio(out, ofrOutRate, roundUp=false)`, except the funding-CLAMPED
/// fill where ownerGives is the raw funds VERBATIM (the clamp sets it
/// first and derives the out from it) — #106693634's maker line drains to
/// exact zero while the taker receives funds/rate.
fn owner_gives(orate: Option<u64>, give: Me, funded_sized: Me, funded_raw: Me) -> Me {
    match orate {
        None => give,
        Some(_) if !me_cmp(give, funded_sized).is_lt() => funded_raw,
        Some(r) => mul_ratio(give, r as u128, 1_000_000_000, false),
    }
}

fn walk_available(
    sandbox: &Sandbox,
    maker: &[u8; 20],
    pays_leg: &Leg,
    oc0: Option<&mut std::collections::HashMap<[u8; 20], u64>>,
) -> Me {
    let Some(oc0) = oc0 else { return available(sandbox, maker, pays_leg) };
    if !pays_leg.xrp {
        return available(sandbox, maker, pays_leg);
    }
    let key = keylet::account_root_key(maker);
    let Some(a) = json_at(sandbox, &key) else { return (0, 0) };
    let bal: u128 = a["Balance"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
    let cur = a["OwnerCount"].as_u64().unwrap_or(0);
    // Finding 134: rippled's `ownerCountHook` is the larger of the current
    // count and the one remembered at the flow's first adjustment; the
    // first-sight map alone missed a maker whose first fill took its whole
    // offer (no funds check, no entry) and was then deleted — #106738595's
    // r28cc8bb5 read 13 for its second offer where mainnet's reserve held
    // at 14, and the fill overshot the owner's funds by 0.2 XRP.
    let oc = (*oc0.entry(*maker).or_insert(cur))
        .max(cur)
        .max(owner_count_remembered(maker).unwrap_or(0));
    let reserve = crate::ledger::fees::account_reserve(sandbox, oc as u64) as u128;
    // Finding 192: the walk's maker funding is `accountFunds` on the
    // PaymentSandbox — the deferred basis (original balance less debits in
    // this flow), never XRP the maker was paid earlier in the same flow.
    let basis = me_rescale(deferred_cap(sandbox, maker, pays_leg, (bal, 0)), 0, false);
    (basis.saturating_sub(reserve), 0)
}

pub(crate) fn delete_maker_offer(
    sandbox: &mut Sandbox,
    okey: &xrpl_core::types::Hash256,
    offer: &serde_json::Value,
    maker: &[u8; 20],
) {
    if std::env::var("DX_DEL").is_ok() {
        eprintln!("DX_DEL delete_maker_offer okey={} maker={} soft={}", hex::encode_upper(&okey.0[..6]), hex::encode(&maker[..6]), soft_stale_contains(okey));
    }
    let hint = |f: &str| offer.get(f).map(dirnum).filter(|n| *n > 0);
    let owner_hint = offer.get("OwnerNode").map(dirnum);
    let book_hint = offer.get("BookNode").map(dirnum);
    let _ = hint;
    sandbox.delete(*okey);
    crate::ledger::directory::owner_dir_remove(sandbox, maker, okey, owner_hint, false);
    if let Some(bd) = offer
        .get("BookDirectory")
        .and_then(|v| v.as_str())
        .and_then(|s| hex::decode(s).ok())
        .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
        .map(xrpl_core::types::Hash256)
    {
        crate::ledger::directory::dir_remove(sandbox, &bd, okey, book_hint, false);
    }
    // Finding 334: a hybrid's open-book entry goes with it (View.cpp
    // offerDelete :1953-1968).
    remove_additional_books(sandbox, okey, offer);
    owner_count_add(sandbox, maker, -1);
}

/// Unlink every `AdditionalBooks` entry of a (hybrid) offer.
pub(crate) fn remove_additional_books(sandbox: &mut Sandbox, okey: &xrpl_core::types::Hash256, offer: &serde_json::Value) {
    for b in offer.get("AdditionalBooks").and_then(|v| v.as_array()).into_iter().flatten() {
        let book = b.get("Book").unwrap_or(b);
        let Some(bd) = book
            .get("BookDirectory")
            .and_then(|v| v.as_str())
            .and_then(|s| hex::decode(s).ok())
            .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
            .map(xrpl_core::types::Hash256)
        else { continue };
        let node = book.get("BookNode").map(dirnum);
        crate::ledger::directory::dir_remove(sandbox, &bd, okey, node, false);
    }
}

/// The issuer-published TickSize governing a pair: the smaller of the two
/// issuers' TickSize fields (XRP has none). 16 means "no tick rounding"
/// (rippled's Quality::maxTickSize).
/// The issuer's TransferRate, QUALITY_ONE-relative (1e9 = no fee). `None` for
/// XRP, for an issuer that charges nothing, or when the issuer account is not
/// hydrated.
pub(crate) fn transfer_rate(sandbox: &Sandbox, leg: &Leg) -> Option<u64> {
    if leg.xrp {
        return None;
    }
    if let Some(own) = crate::tx::alphanet::tokens::rate(sandbox, &leg.issuer, &leg.cur) {
        return (own > 1_000_000_000).then_some(u64::from(own));
    }
    let acct = json_at(sandbox, &keylet::account_root_key(&leg.issuer))?;
    let rate = acct.get("TransferRate")?.as_u64()?;
    (rate > 1_000_000_000).then_some(rate)
}

pub(crate) fn tick_size_for(sandbox: &Sandbox, a: &Leg, b: &Leg) -> u32 {
    let mut ts = 16u32;
    for leg in [a, b] {
        if leg.xrp {
            continue;
        }
        if let Some(acct) = json_at(sandbox, &keylet::account_root_key(&leg.issuer)) {
            if let Some(t) = acct.get("TickSize").and_then(|v| v.as_u64()) {
                if t > 0 {
                    ts = ts.min(t as u32);
                }
            }
        }
    }
    ts
}

/// rippled Quality::round(digits): round the rate mantissa UP to `digits`
/// significant decimal digits.
pub(crate) fn quality_round_up(rate: u64, digits: u32) -> u64 {
    if digits >= 16 {
        return rate;
    }
    let modulus = 10u64.pow(16 - digits);
    let exp = rate >> 56;
    let man = rate & 0x00FF_FFFF_FFFF_FFFF;
    let man = man + modulus - 1;
    let man = man - (man % modulus);
    (exp << 56) | man
}

/// Normalize a mantissa into rippled's STAmount range [1e15, 1e16).
pub(crate) fn norm16(x: Me) -> Me {
    let (mut m, mut e) = x;
    if m == 0 {
        return (0, 0);
    }
    // DX_TRUNC: report every reduction that DISCARDS a nonzero remainder, with
    // a backtrace naming the caller. An STAmount holds 16 digits, so a value
    // carrying more has to be reduced — the only question is whether rippled
    // rounds it or we truncate it, and this says WHERE we decided.
    static DX_TRUNC: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if m >= 10_000_000_000_000_000 && *DX_TRUNC.get_or_init(|| std::env::var("DX_TRUNC").is_ok()) {
        let (mut t, mut dropped) = (m, 0u128);
        let mut scale: u128 = 1;
        while t >= 10_000_000_000_000_000 {
            dropped += (t % 10) * scale;
            scale *= 10;
            t /= 10;
        }
        if dropped != 0 {
            eprintln!(
                "DX_TRUNC norm16 {m} e{e} -> {t} (dropped {dropped}/{scale})\n{}",
                std::backtrace::Backtrace::force_capture()
            );
        }
    }
    while m >= 10_000_000_000_000_000 {
        m /= 10;
        e += 1;
    }
    while m < 1_000_000_000_000_000 {
        m *= 10;
        e -= 1;
    }
    (m, e)
}

/// `num/den` rounded half-even to 16 significant digits — Number's real
/// rounding, with the division remainder folded into the tie comparison.
/// The legacy `+5`/`+7` half-adjust tricks approximate this under
/// TRUNCATING canonicalize; mixing them with a nearest pass double-rounds
/// (0EAE58BB fixed / 42071037 broken taught this the hard way).
fn div_nearest_16(num: u128, den: u128, e: i32) -> Me {
    if num == 0 || den == 0 {
        return (0, 0);
    }
    let q = num / den;
    let r = num % den;
    let mut k = 0u32;
    let mut t = q;
    while t >= 10_000_000_000_000_000 {
        t /= 10;
        k += 1;
    }
    let d = 10u128.pow(k);
    let (mut m, rr) = (q / d, q % d);
    // ⚠ The division REMAINDER IS DISCARDED, not folded into the tie.
    // `Number::operator/=` at the SMALL 16-digit scale — the one mainnet runs —
    // takes `zm = numerator / dm` and leaves `dropped = false`; Stages 2 and 3,
    // which would recover the remainder for the Guard, are gated on
    // `range.scale != MantissaScale::Small` and never execute. Only the digits
    // shed while normalising into range reach the rounding.
    //
    // This is the same defect `e7183b3` fixed in `amm_swap::n_div`, in the
    // sibling primitive — which is why that commit moved Payment and
    // OfferCreate but left all 11 AMM hits untouched: `st_divide` is used ONLY
    // by the AMM deposit/withdraw sizing.
    //
    // ⚠ Inert for the multiply caller below, which passes den = 1 so r is
    // always 0 and the comparison is unchanged.
    let _ = r;
    let lhs = 2 * rr;
    let rhs = d;
    if lhs > rhs || (lhs == rhs && m & 1 == 1) {
        m += 1;
    }
    let mut e = e + k as i32;
    if m >= 10_000_000_000_000_000 {
        m /= 10;
        e += 1;
    }
    while m > 0 && m < 1_000_000_000_000_000 {
        m *= 10;
        e -= 1;
    }
    (m, e)
}

/// rippled `Number / Number` (and `Number{amount} / balance`): the exact
/// quotient rounded half-even at 16 digits (drops for XRP). This is the
/// fraction of `equalDepositLimit` / `equalWithdrawLimit` / AMMClawback
/// (`Number{amount} / amountBalance`, `adjustFracByTokens`'s
/// `tokens / lptAMMBalance`) — NOT of rippled's STAmount `divide()`, which
/// is `st_divide_legacy` below.
pub(crate) fn st_divide(num: Me, den: Me, xrp: bool) -> Me {
    if num.0 == 0 || den.0 == 0 {
        return (0, 0);
    }
    if !xrp && crate::tx::number::mantissa_scale() != crate::tx::number::MantissaScale::Small {
        // Large330: the quotient is a `Number` and stays one — nineteen
        // digits, division's stages 2 and 3 included (Number.cpp:1292-1354).
        return crate::tx::amm_swap::n_div(num, den, crate::tx::amm_swap::Rnd::Near);
    }
    let (nm, ne) = norm16(num);
    let (dm, de) = norm16(den);
    if xrp {
        let v = nm * 100_000_000_000_000_000u128 / dm + 5;
        (me_rescale_nearest((v, ne - de - 17)), 0)
    } else {
        div_nearest_16(nm * 100_000_000_000_000_000u128, dm, ne - de - 17)
    }
}

/// rippled STAmount `divide(num, den, issue)` (STAmount.cpp): the TRUNCATED
/// `muldiv(num, 10^17, den)` quotient — 17 or 18 digits — plus the legacy
/// half-up bias of 5, handed to the STAmount constructor. Under
/// fixUniversalNumber `canonicalize()` is `*this = iou()`: the 17/18-digit
/// mantissa is normalised to 16 by Number under the AMBIENT rounding mode
/// (to_nearest, half-even), so the +5 that once meant "round half up, then
/// truncate" now rounds the quotient UP whenever its 17th digit is 1-9 and
/// half-even only when it is 0. Used where rippled calls `divide()` on two
/// STAmounts: `equalWithdrawTokens` (AMMWithdraw.cpp:797) and
/// `equalDepositTokens` (AMMDeposit.cpp:663). #106696548 9FEB2A66 (finding
/// 61, tfWithdrawAll BCFT/XRP): tokens/lptAMMBalance = 0.11188530290227921591…
/// — every nearest rule gives …792, mainnet's share needs …793, and
/// 11188530290227921 + 5 → …7926 → Number-nearest → …793 is the only path
/// to it. The tfTwoAsset deposit/withdraw fractions are `Number` divisions
/// (`st_divide`) and keep the exact quotient.
pub(crate) fn st_divide_legacy(num: Me, den: Me) -> Me {
    if num.0 == 0 || den.0 == 0 {
        return (0, 0);
    }
    let (nm, ne) = norm16(num);
    let (dm, de) = norm16(den);
    div_nearest_16(nm * 100_000_000_000_000_000u128 / dm + 5, 1, ne - de - 17)
}

/// rippled `multiply(v1, v2, issue)` under Number semantics: exact product
/// rounded half-even at 16 digits (drops for XRP).
///
/// The XRP side is `Number{v1} * Number{v2}` then `XRPAmount{Number}`
/// (STAmount.cpp:1416, canonicalize :880): TWO half-even roundings — the
/// product to Number's 16 digits, then to integer drops ("round to nearest,
/// even on tie", Number.h:395). It used to carry the legacy `+7` form
/// (`muldiv(v1, v2, 10^14) + 7`, :1451), which is dead under
/// STNumberSwitchover and breaks every exact half-drop tie upward.
/// #106710940 3F9DDD254714 (finding 95): tfSell 16.71404 SOL for 1250 XRP
/// under the issuer's TickSize 6 — rate rounds up to 74787500 drops/SOL,
/// TakerPays = 1250001266.5 → mainnet files 1250001266 (even); `+7` filed
/// 1250001267 and rested the offer one book level off (`…22D4AD189` for
/// `…22CEF8678`).
pub(crate) fn st_multiply(a: Me, b: Me, xrp: bool) -> Me {
    if a.0 == 0 || b.0 == 0 {
        return (0, 0);
    }
    if crate::tx::number::mantissa_scale() != crate::tx::number::MantissaScale::Small {
        // Large330: `Number{v1} * Number{v2}` at nineteen digits, then
        // `STAmount{asset, r}` (STAmount.cpp:1304-1305; fromNumber, under the
        // ambient ToNearest): drops through `operator rep()`, an IOU rounded
        // once to sixteen digits.
        use crate::tx::amm_swap::{n_mul, to_amount, Rnd};
        return to_amount(n_mul(a, b, Rnd::Near), xrp, Rnd::Near);
    }
    // `Number{STAmount}`: more XRP than sixteen digits hold is rounded to them, not cut (finding 493).
    let number = |x: Me| norm16(crate::tx::amm_swap::round16(x.0, x.1, false, crate::tx::amm_swap::Rnd::Near));
    let ((am, ae), (bm, be)) = (number(a), number(b));
    if xrp {
        let (m, e) = fold16(am * bm, ae + be);
        (me_rescale_nearest((m, e)), 0)
    } else {
        div_nearest_16(am * bm, 1, ae + be)
    }
}

/// rippled `getRate(pays, gets)` on raw mantissa/exponent pairs — the same
/// algorithm as `keylet::offer_quality`, without the JSON round-trip. Both
/// now share one implementation, so the book level an offer is PLACED on and
/// the level it is read back from can never disagree.
///
/// Offer crossing judges a pass at its quality COMPOSED with the OUT
/// issuer's transfer rate: `BookOfferCrossingStep::getQualityFunc` builds
/// the CLOB quality function with `WaiveTransferFee::No`, so "Path
/// rejected by limitQuality" fires on filed × trOut while
/// `qualityUpperBound` (admission) deliberately waives the fee. Same rule,
/// in the walk's encoding: judge the RAW realised quality against the
/// threshold tightened by the rate. AMM fills waive (OfferType::Amm at
/// BookStep.cpp:580), and so does a bridge leg-B offer owned by the taker
/// (getOfrOutRate's prev-is-book exemption, :497-508). rate(out, strandDst)
/// is parity when the taker IS the issuer.
///
/// #106067994 C966717C pins it: a tfPassive RLUSD→BTC.Bitstamp offer whose
/// bridged strand BOUNDS at 63986.14 (admitted against limit 64036.19) and
/// then flows an iteration judged at 63986 × 1.002 ≈ 64108 — rejected,
/// "Total flow: in: 0 out: 0", the offer rests whole. We accepted the same
/// fills judged raw: 39 mutations against mainnet's 8. The instrumented
/// oracle showed NO offer ever executes — the rejection is at sizing time,
/// which per-fill judging before any mutation reproduces.
pub(crate) fn crossing_judge_threshold(
    sandbox: &Sandbox,
    pays_leg: &Leg,
    gets_leg: &Leg,
    taker: &[u8; 20],
    threshold: u64,
) -> u64 {
    // NEITHER side's transfer rate composes into the judge. The trOut
    // factor briefly lived here (`0d4ce0f`) on the strength of C966717C —
    // which the unbounded-AMM rule has since re-explained: those fills
    // never happen at all, so the judge never sees them. What the factor
    // actually did was false-reject legitimate fills: #106225714 8ED637DD
    // buys USD.Bitstamp through a CLOB tip at 971817.3 against a limit of
    // 971914.49 — the MAKER pays the 1.0015 fee on top (`ownerGives`
    // 3091.368 vs `stpOut` 3086.738), the step amounts rippled judges are
    // fee-free, and mainnet fills; the composed threshold 970457 rejected
    // it into tecKILLED. trIn cancels for the reason below; trOut never
    // belonged: `New flow iter` in/out are STEP amounts, and the owner's
    // fee rides OUTSIDE them.
    //
    // trIn: rippled charges the IN issuer's rate on the taker's gross
    // spend AND looses the crossing's limitQuality by the same rate — the
    // two cancel in the judge. The gate proved it: the IoC canary
    // #105887283 4A13D048 (SGB 1.003 on the gets side) went 8v17 the
    // moment the gets-side factor landed.
    let _ = (sandbox, pays_leg, gets_leg, taker);
    threshold
}

fn rate_of_me(pays: Me, gets: Me) -> Option<u64> {
    keylet::rate_encode(pays.0, pays.1, gets.0, gets.1)
}

/// `rate_of_me` with each side told whether it is NATIVE (drops), for the
/// rate a crossed offer's remainder is repriced through (`flowCross`'s
/// `Quality{takerAmount.out, takerAmount.in}.rate()`). rippled's `divide`
/// never shrinks a native mantissa (Finding 240, keylet::rate_encode_native),
/// so a seventeen-digit TakerPays reaches the muldiv whole: the quotient is
/// then only sixteen digits and the `+ 5` lands on its last digit instead of
/// rounding a seventeenth away. Finding 421 (#107696010 548165639AD7): a
/// tfSell for 99997497183537090 drops (TakerGets 749999978876 IOU) crossed and
/// rested; mainnet's rate is 7500187504687616 + 5 = …621 and the remainder
/// 99997497175366980 drops, where the shrunk divisor gave …617 (nearest) and
/// 99997497175367033 — 53 drops high, the book page (filed natively) right.
fn rate_of_me_native(pays: Me, pays_native: bool, gets: Me, gets_native: bool) -> Option<u64> {
    keylet::rate_encode_native(pays.0, pays.1, pays_native, gets.0, gets.1, gets_native)
}

/// Scale a mantissa/exponent to an integer drop count, rounding to nearest
/// (rippled's `XRPAmount{Number}` conversion under the default round mode).
fn me_rescale_nearest(x: Me) -> u128 {
    let (m, e) = x;
    if m == 0 {
        return 0;
    }
    if e >= 0 {
        return m * 10u128.pow(e.unsigned_abs().min(30));
    }
    let shift = e.unsigned_abs().min(39);
    let d = 10u128.pow(shift);
    let q = m / d;
    let r = m % d;
    let twice = r.saturating_mul(2);
    if twice > d || (twice == d && q & 1 == 1) {
        q + 1
    } else {
        q
    }
}

/// `STAmount::canonicalize`: a value that is too small for a token's amount is zero, and one that is too large (or more than 1e17 drops) throws.
pub(crate) fn as_stamount(m: Me, native: bool) -> Result<Me, ()> {
    if m.0 == 0 {
        return Ok((0, 0));
    }
    if native {
        let (max, drops) = (100_000_000_000_000_000u128, m.0.checked_mul(10u128.checked_pow(m.1.max(0) as u32).ok_or(())?).ok_or(())?);
        return if m.1 >= 0 && drops > max || m.1 < 0 && me_cmp(m, (max, 0)).is_gt() { Err(()) } else { Ok(m) };
    }
    match norm16(m).1 {
        ..-96 => Ok((0, 0)),
        -96..=80 => Ok(m),
        _ => Err(()),
    }
}

/// Apply issuer tick-size rounding to a requested offer, exactly as
/// rippled's CreateOffer does BEFORE crossing: round the rate up to the
/// tick, then re-derive the side that isn't held exact — TakerPays for a
/// tfSell offer, TakerGets otherwise.
///
/// The last of the three: whether TakerGets is less than nothing (finding 494, [`stamount_divide`]).
pub(crate) fn apply_tick_size(pays: Me, gets: Me, sell: bool, tick: u32, pays_xrp: bool, gets_xrp: bool) -> (Me, Me, bool) {
    if tick >= 16 {
        return (pays, gets, false);
    }
    // `Quality{saTakerGets, saTakerPays}`: getRate on the amounts as they are, a native one whole.
    let Some(rate) = rate_of_me_native(pays, pays_xrp, gets, gets_xrp) else {
        return (pays, gets, false);
    };
    let rounded = quality_round_up(rate, tick);
    let rate_me = ((rounded & 0x00FF_FFFF_FFFF_FFFF) as u128, ((rounded >> 56) as i32) - 100);
    // ⚠ The two sides round DIFFERENTLY, and mainnet pins each of them:
    //
    // * The DIVIDE side takes rippled's STAmount `divide` — truncating muldiv
    //   at 10^17 then `+5`. #105777146 sells 0.00059094 WETH (issuer TickSize
    //   6) for 1 XRP and mainnet stored TakerGets 0.0005909397123305481, one
    //   ulp ABOVE the half-even result, which is what makes its rate encode to
    //   `…ABFB5800`. Using the fill-path divide gave `…5480` and rested the
    //   offer a level off at `…ABFB5801` (4v4, the ledger's sole divergence).
    // * The MULTIPLY side keeps Number's exact half-even (`st_multiply`).
    //   #105667130 `42071037` and #105761560 `DE32DB155A71` are both tfSell
    //   WETH offers whose stored book level is `…E000`; the `+7` STAmount form
    //   puts them at `…E001`. These are the same two ledgers `0EAE58BB` /
    //   `42071037` taught the half-even lesson on originally.
    //
    // Do not "unify" these on one rule — it has now been tried in both
    // directions and each choice breaks the other side's mainnet cases.
    if sell {
        // Hold TakerGets, re-derive TakerPays = TakerGets × rate.
        (st_multiply(gets, rate_me, pays_xrp), gets, false)
    } else {
        // Hold TakerPays, re-derive TakerGets = TakerPays ÷ rate.
        let (negative, gets) = stamount_divide(pays, pays_xrp, rate_me, gets_xrp);
        (pays, gets, negative)
    }
}

/// Fold a raw muldiv result down to 16 significant digits, half-even over the
/// discarded tail — rippled's STAmount canonicalize.
fn fold16(v: u128, e0: i32) -> Me {
    const LO: u128 = 1_000_000_000_000_000;
    const HI: u128 = 10_000_000_000_000_000;
    if v == 0 {
        return (0, 0);
    }
    let mut k = 0u32;
    let mut t = v;
    while t >= HI {
        t /= 10;
        k += 1;
    }
    let d = 10u128.pow(k);
    let (mut m, r) = (v / d, v % d);
    if 2 * r > d || (2 * r == d && m & 1 == 1) {
        m += 1;
    }
    let mut e = e0 + k as i32;
    if m >= HI {
        m /= 10;
        e += 1;
    }
    while m > 0 && m < LO {
        m *= 10;
        e -= 1;
    }
    (m, e)
}

/// rippled `STAmount divide(num, den, asset)`: truncating muldiv at 10^17,
/// `+5`, canonicalize. Distinct from [`st_divide`], which implements Number's
/// exact half-even for the flow/fill path — see [`keylet::rate_encode`].
///
/// `num_native`: the numerator is XRP. rippled takes the mantissas as they stand and only scales an integral one
/// UP toward kMinValue (STAmount.cpp:1235-1247), so a native numerator of seventeen digits (1e16 drops and more)
/// reaches the muldiv whole; an IOU's is already sixteen. The quotient of such a one can pass 63 bits, and `STAmount::iou()` reads that as less
/// than nothing (before MPTokensV2): the sign comes back beside the value (finding 494).
fn stamount_divide(num: Me, num_native: bool, den: Me, xrp: bool) -> (bool, Me) {
    if num.0 == 0 || den.0 == 0 {
        return (false, (0, 0));
    }
    let (nm, ne) = if num_native && num.1 == 0 && num.0 >= 10_000_000_000_000_000 && num.0 < 1_000_000_000_000_000_000 {
        num
    } else {
        norm16(num)
    };
    let (dm, de) = norm16(den);
    let v = nm * 100_000_000_000_000_000u128 / dm + 5;
    let e = ne - de - 17;
    if xrp {
        return (false, (me_rescale_nearest((v, e)), 0));
    }
    let signed = v as u64 as i64;
    (signed < 0, fold16(signed.unsigned_abs() as u128, e))
}

/// The directory pages of a book that HOLD something — rippled's `BookTip::step`
/// walks `succ()` from page to page and `continue`s past any whose `dirFirst`
/// finds no entry, so an empty page is no level: not the tip, not a quality
/// the pool is measured against, not a stop for the walk.
///
/// Finding 283 (#106983394 5B4E06B079D4, rapido5rxP RLUSD → USD → CNY → XRP):
/// the CNY.rKiCet8/XRP book carries an EMPTY root page at 4D0ADF550834D180,
/// a quality better than every resting offer and than the pool's spot. Our
/// level list took it as the tip: the pool's turn measured against it
/// ("CLOB better") and never generated the slice, and the walk went on to
/// consume rN5nsAc5's and rwvLbHQ's offers at 4F21… instead — 16 mutations
/// against mainnet's 10, the pool's account and CNY line untouched. rippled's
/// tip is the first non-empty page, 4F21342332122000, the pool's
/// `changeSpotPriceQuality` beats it, and the slice carries the whole 519.24
/// CNY. The bundle drill could not show it: an empty page appears in no meta.
fn book_dir_keys(sandbox: &Sandbox, base: &Hash256) -> Vec<Hash256> {
    sandbox
        .keys_with_prefix(&base.0[..24])
        .into_iter()
        .filter(|dk| {
            json_at(sandbox, dk)
                .and_then(|p| p.get("Indexes").and_then(|v| v.as_array()).map(|a| !a.is_empty()))
                .unwrap_or(false)
        })
        .collect()
}

/// Quality-ordered (rate, offer key) ladder of a book — every resting offer,
/// best first, capped.
fn book_offer_ladder(sandbox: &Sandbox, base: &Hash256, cap: usize) -> Vec<(u64, Hash256)> {
    let mut out = Vec::new();
    for dk in sandbox.keys_with_prefix(&base.0[..24]) {
        let q = u64::from_be_bytes(dk.0[24..32].try_into().unwrap_or_default());
        let mut page_key = dk;
        for _ in 0..10_000 {
            let Some(page) = json_at(sandbox, &page_key) else { break };
            for ent in page.get("Indexes").and_then(|v| v.as_array()).into_iter().flatten() {
                if let Some(k) = ent.as_str().and_then(|s| hex::decode(s).ok())
                    .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                {
                    out.push((q, Hash256(k)));
                    if out.len() >= cap {
                        return out;
                    }
                }
            }
            let next = page.get("IndexNext").map(dirnum).unwrap_or(0);
            if next == 0 {
                break;
            }
            page_key = keylet::dir_page_key(&dk, next);
        }
    }
    out
}

/// Decode a u64-encoded rate into (mantissa, exponent).
/// The best quality ONE hop can offer, in-per-out — the book head competing
/// with the pool's current slice, and NOT a function of how much the pass will
/// move. That independence is the whole point: it is the per-step
/// `qualityUpperBound` that `ActiveStrands::activateNext` ranks strands on.
///
/// Same formula as `d_tip` in `cross_bridged`, which matched rippled's own
/// FLOWDBG `ub strand` value exactly on #105912454.
/// A hop's quality upper bound — rippled's `BookStep::tip`: the book's tip
/// unless `getOffer` hands back a pool offer of better quality (or there is
/// no book at all). The pool offer's SHAPE follows `ammContext.multiPath()`:
///   * multi-path: the fib slice for the flow's iteration count (an
///     overflowing slice is NO offer under fixAMMOverflowOffer);
///   * single-path: anchored at the book's tip when the spot beats it —
///     quality ≈ the tip — or `maxOffer` when no book, whose quality is the
///     feeless spot `Quality{balances}`.
/// Finding 107: sizing the single-path bound by the fib slice let a counted
/// iteration index overflow the slice and drop the pool from a strand that
/// rippled still walks (#106723025, round 18 of 30).
/// Finding 109 (#106723438 23BA5CD6): the fib slice a bound is priced by
/// must be the slice the pass will CONSUME. rippled's `AMMLiquidity` keeps
/// `initialBalances_` from the flow's start and `generateFibSeqOffer` seeds
/// every slice from them; our consume path records the same in `AmmFib.init`
/// at a pool's first use — but the bound sized its slice from the pool's
/// CURRENT balances, so after a few rounds the two drifted ~1e-4 apart and a
/// near-tie between the direct pool and the XRP bridge flipped: we ran a
/// ninth direct fib round where rippled already took the bridge, and came up
/// 2.8 xSPECTAR under DeliverMin (tecPATH_PARTIAL vs tesSUCCESS).
pub(crate) fn hop_tip(
    sandbox: &Sandbox,
    taker: &[u8; 20],
    in_leg: &Leg,
    out_leg: &Leg,
    amm_iters: u32,
    multi: bool,
    fib_init: Option<&std::collections::BTreeMap<[u8; 20], (Me, Me)>>,
) -> Option<Me> {
    let base = keylet::book_base(&in_leg.cur, &out_leg.cur, &in_leg.issuer, &out_leg.issuer);
    let book = book_offer_ladder(sandbox, &base, 1).first().map(|(q, _)| rate_me(*q));
    let pool = crate::tx::amm_swap::discover(sandbox, in_leg, out_leg, taker).and_then(|a| {
        let init = fib_init
            .and_then(|m| m.get(&a.account).copied())
            .unwrap_or_else(|| crate::tx::amm_swap::pool_balances(sandbox, &a, out_leg, in_leg));
        if multi {
            crate::tx::amm_swap::fib_slice(sandbox, &a, init, amm_iters, out_leg, in_leg)
                .map(|s| crate::tx::amm_swap::slice_rate(s.0, s.1))
        } else {
            (init.0.0 > 0 && init.1.0 > 0).then(|| crate::tx::amm_swap::slice_rate(init.0, init.1))
        }
    });
    match (book, pool) {
        // Single-path: the anchored offer's quality is the tip's own; only a
        // book-less hop is priced by the pool (the feeless spot).
        (Some(b), Some(_)) if !multi => Some(b),
        (Some(b), Some(p)) => Some(if me_cmp(p, b).is_lt() { p } else { b }),
        (Some(b), None) => Some(b),
        (None, Some(p)) => Some(p),
        (None, None) => None,
    }
}

/// The hop's candidates SPLIT: the live CLOB tip rate and the AMM with its
/// current frozen-aware pool balances — the raw inputs `limitOut`'s quality
/// function needs (`hop_tip` folds them into one rate; the QF cannot use
/// that fold because only the AMM contributes a non-constant term).
pub(crate) fn hop_tip_parts(
    sandbox: &Sandbox,
    taker: &[u8; 20],
    in_leg: &Leg,
    out_leg: &Leg,
) -> (Option<Me>, Option<(crate::tx::amm_swap::Amm, Me, Me)>) {
    let base = keylet::book_base(&in_leg.cur, &out_leg.cur, &in_leg.issuer, &out_leg.issuer);
    let lob = book_offer_ladder(sandbox, &base, 1).first().map(|(q, _)| rate_me(*q));
    let amm = crate::tx::amm_swap::discover(sandbox, in_leg, out_leg, taker).map(|a| {
        let (pin, pout) = crate::tx::amm_swap::pool_balances(sandbox, &a, out_leg, in_leg);
        (a, pin, pout)
    });
    (lob, amm)
}

/// Decode a u64-encoded rate into (mantissa, exponent).
pub(crate) fn rate_me(q: u64) -> Me {
    ((q & 0x00FF_FFFF_FFFF_FFFF) as u128, ((q >> 56) as i32) - 100)
}

/// First ladder entry whose offer still exists, is an Offer, is non-empty,
/// and is funded. With `mutate`, dead offers encountered on the way are
/// deleted exactly like the direct walk does — but ONLY when their funding
/// state is actually KNOWN (a maker whose root/line was never loaded is
/// skipped, not condemned; phantom deletions poisoned the first bridge
/// attempt). Without `mutate`, this is a pure peek: nothing is touched and
/// the caller's index is not advanced.
/// rippled's `OfferStream::step` → `shouldRmSmallIncreasedQOffer`
/// (fixRmSmallIncreasedQOffers): an offer whose EFFECTIVE amounts — clipped
/// to the owner's funds with ceilOutStrict (round DOWN) when the owner is not
/// the issuer and short — have a TakerPays at the asset's smallest positive
/// unit and a quality, recomputed from those amounts, WORSE than the
/// directory it sits in, is removed unexecuted and the walk steps on.
/// TakerGets in XRP is never subject to it; two IOUs only when TakerPays <
/// TakerGets. `q` is the directory's quality, `wants`/`gives` the offer's
/// TakerPays/TakerGets, `funded_raw` the owner's funds in `maker_pays_leg`.
///
/// Finding 112 (#106727096 DD7DCA711B8A): tfSell|tfIOC selling ONE drop for
/// 0.000001 USD. The tip 5B469CA9 is a one-drop remainder (1 drop for
/// 0.0000013709342 USD) whose recomputed rate lands a digit above the
/// directory's 729429.6108449260: rippled deletes it untouched and takes the
/// drop from the next level BD4970D4. We crossed the remainder.
fn small_increased_q_offer(
    q: u64,
    wants: Me,
    gives: Me,
    funded_raw: Me,
    maker: &[u8; 20],
    maker_pays_leg: &Leg,
    maker_gets_leg: &Leg,
) -> bool {
    if maker_pays_leg.xrp {
        return false;
    }
    if !maker_gets_leg.xrp && me_cmp(wants, gives).is_ge() {
        return false;
    }
    let (eff_in, eff_out) = if maker != &maker_pays_leg.issuer && me_cmp(funded_raw, gives).is_lt() {
        // `Quality::ceilOutStrict(ofrAmts, ownerFunds, roundUp=false)`: the
        // clipped IN is `mulRoundStrict` in the IN asset — for XRP, whole
        // drops rounded DOWN, so a funded remainder worth less than a drop
        // reads as an in of ZERO and the offer is removed (OfferStream.cpp:
        // 166-176 "If either the effective in or out are zero then remove the
        // offer"). Finding 115 (#106731793 E3E8726F): rfD9A7M8's 9EABC3F5,
        // left 0.0003525 XRPCAT by the pass, is 0.0008 drops of in —
        // stepped past as "became tiny", which is how the stream reached the
        // unfunded 8BB6A1F0 behind it.
        let eff_in = mul_round16_down(funded_raw, rate_me(q));
        let eff_in = if maker_gets_leg.xrp { (me_rescale(eff_in, 0, false), 0) } else { eff_in };
        (eff_in, funded_raw)
    } else {
        (wants, gives)
    };
    if me_is_zero(eff_in) || me_is_zero(eff_out) {
        return true;
    }
    let one_unit: Me = if maker_gets_leg.xrp { (1, 0) } else { (1_000_000_000_000_000, -96) };
    if me_cmp(eff_in, one_unit).is_gt() {
        return false;
    }
    // Quality{effective} < offer.quality(): a LARGER rate is the worse quality.
    rate_of_me(eff_in, eff_out).is_some_and(|eq| eq > q)
}

fn live_head(
    sandbox: &mut Sandbox,
    ladder: &[(u64, Hash256)],
    start: &mut usize,
    taker: &[u8; 20],
    maker_pays_leg: &Leg,
    // What the maker RECEIVES — the book's IN asset, which its owner must be
    // authorized to hold (`require_auth_known`).
    maker_gets_leg: &Leg,
    // Self-offers and DEAD offers (expired/unfunded) are removed under
    // separate flags: a stream-step reaps dead offers it passes even in a
    // PEEK once the strand is running (#106093637 1BE79D4A), but a peeked
    // SELF-offer must stay — strands are priced against the unmodified view
    // and removals apply only when execution steps onto them (#105930662).
    mutate_self: bool,
    mutate_dead: bool,
    stale: &mut Vec<Hash256>,
    // Finding 143: the DIRECT strand's pass only removes a self-offer that is
    // INSIDE the taker's limit (`limitSelfCrossQuality`: `offer.quality() >=
    // qualityThreshold_`); one beyond it fails `checkQualityThreshold` and
    // ENDS the pass. `Some(limit)` = that strand; `None` = peeks and bridge
    // legs (which keep their existing behaviour).
    self_limit: Option<u64>,
    // Finding 153: (maker, currency) pairs the CURRENT iteration drained —
    // their remaining offers are "became unfunded": stepped past and deleted
    // in the sandbox, but not permanently (`soft_stale_mark`).
    drained: Option<&Drained>,
    // Finding 184: a BRIDGE leg crosses the taker's own offer like any
    // other — `limitSelfCrossQuality` is gated on `defaultPath_`, the direct
    // strand only (BookStep.cpp:402-445). True on the autobridged legs.
    self_is_maker: bool,
) -> Option<(u64, Hash256, serde_json::Value, [u8; 20], Me, Me)> {
    let mut i = *start;
    let result = loop {
        if i >= ladder.len() {
            break None;
        }
        let (q, okey) = ladder[i];
        let Some(offer) = json_at(sandbox, &okey) else { i += 1; continue };
        if offer.get("LedgerEntryType").and_then(|v| v.as_str()) != Some("Offer") {
            i += 1;
            continue;
        }
        let Some(maker) = offer.get("Account").and_then(|v| v.as_str()).and_then(decode20) else {
            i += 1;
            continue;
        };
        // Finding 230: OfferStream::step removes an EXPIRED offer before any
        // self-cross or quality logic ever sees it (OfferStream.cpp:192,
        // "Removing expired offer"), whoever owns it and wherever it sits
        // against the limit. The self-offer branch below stops the step on a
        // self-offer beyond the limit — right for a LIVE one, but it used to
        // catch the taker's own expired offer first and leave it standing.
        // #106845273 ED647CC0C250: rKVBZwTWcN's expired 9E5F5669 at the level
        // past its limit — mainnet reaps offer and page (OwnerCount 5 → 4).
        if let Some(exp) = offer.get("Expiration").and_then(|v| v.as_u64()) {
            if exp != 0 && sandbox.base().header.close_time as u64 >= exp {
                if mutate_dead {
                    delete_maker_offer(sandbox, &okey, &offer, &maker);
                    stale.push(okey);
                }
                i += 1;
                continue;
            }
        }
        if &maker == taker && !self_is_maker {
            // Finding 143 (#106742126, rMsXVzCug7 quoting both sides of
            // BTC/RLUSD): a bid at 82,090 RLUSD/BTC meets the taker's own
            // asks at 82,420 and 82,502 on the direct tip — outside its
            // limit. rippled leaves them (the pass stops there); we deleted
            // both, two owner-directory entries short from then on.
            if let Some(lim) = self_limit {
                if q > lim {
                    break None;
                }
            }
            if mutate_self {
                delete_maker_offer(sandbox, &okey, &offer, &maker);
                stale.push(okey);
            }
            i += 1;
            continue;
        }
        // EXPIRED OFFERS ARE NEVER CROSSED. `hasExpired` is inclusive against
        // the BASE ledger's close time (View.cpp:48; BookStep.cpp builds the
        // stream with `sb.parentCloseTime()`), and rippled's stream collects
        // them as removable — "Removing expired offer".
        //
        // The DIRECT walk has tested this since #105776250 and
        // `reap_to_live_head` tests it too; `live_head` — which is what the
        // BRIDGED walk steps with — did not. A rule at one call site and not
        // its sibling, again.
        //
        // #106348756 2763653C: the leg-B book head at iteration 3 is
        // rLDyWWMiW6sQ's 0CCFCEC1, funded with 14.545506 RLUSD and EXPIRED.
        // rippled removes it (with rD8VchnJEJ5A, rBtVeRQ8NWUj, rwnJpjMn18m7)
        // and walks on to rURtT5MM at a worse rate — 533196 drops for the
        // remaining 0.533553078068178. We crossed the expired offer instead and
        // paid 533119, taking the same output from liquidity that does not
        // exist. 43 mutations against 59.
        //
        // ⚠ Funding is NOT the discriminator here: every expired offer above is
        // well funded. An offer can be live, funded and still uncrossable.
        if let Some(exp) = offer.get("Expiration").and_then(|v| v.as_u64()) {
            if exp != 0 && sandbox.base().header.close_time as u64 >= exp {
                if mutate_dead {
                    delete_maker_offer(sandbox, &okey, &offer, &maker);
                    stale.push(okey);
                }
                i += 1;
                continue;
            }
        }
        let (Some(gives), Some(wants)) = (
            offer.get("TakerGets").and_then(keylet::amount_mant_exp),
            offer.get("TakerPays").and_then(keylet::amount_mant_exp),
        ) else {
            i += 1;
            continue;
        };
        // Funding is only judgeable when the backing object is in state.
        let funding_known = if maker_pays_leg.xrp {
            json_at(sandbox, &keylet::account_root_key(&maker)).is_some()
        } else {
            maker == maker_pays_leg.issuer
                || json_at(sandbox, &keylet::ripple_state_key(&maker, &maker_pays_leg.issuer, &maker_pays_leg.cur)).is_some()
            // ...or whose ACCOUNT ROOT we hold. A maker we have hydrated but
            // that has NO trust line for the currency it is selling holds ZERO
            // of it — absence IS the answer, not a gap in what we loaded. The
            // guard exists so an UNHYDRATED maker is never condemned; a maker
            // whose root is in hand plainly was hydrated.
            //
            // #106096771 69A1FF138D85: rDaQRnUv rests three STSH offers
            // (F8068209, 7E1CCB88, 8EBA0006) across three quality levels and
            // holds no STSH trust line AT ALL — `ledger_entry` says
            // entryNotFound on mainnet itself. rippled logs `Removing unfunded
            // offer` for each; we read "cannot judge" and left all three, plus
            // their emptied book pages: 8 mutations against 16. The same book
            // costs the Payment 9EBC82AB5041 two more.
            //
            // Safe now that a dropped fetch aborts the verdict (cae6b85): the
            // only way a real line goes missing is a hydration failure, and
            // that no longer reaches a divergence verdict.
                || json_at(sandbox, &keylet::account_root_key(&maker)).is_some()
        };
        if !funding_known {
            i += 1;
            continue;
        }
        if gives.0 == 0 || wants.0 == 0 || me_is_zero(available(sandbox, &maker, maker_pays_leg)) {
            // Finding 153 — "became unfunded": an owner drained by THIS
            // iteration's own fill is stepped past and deleted in the
            // iteration's sandbox, but the removal is not permanent; it is
            // resurrected when the transaction fails. #106746952
            // AC39E946C478 (rwHSyWL5Yd, tfSell|FoK XRPH → XRPHAI, tecKILLED):
            // rhVbJJS1's XRPHAI offer ACB8 was drained by its own 51E6 one
            // round earlier — rippled's trace steps onto it twice, "Removing
            // became unfunded offer", and the ledger keeps it; we reaped it
            // for good (offer, page, owner dir, OwnerCount — four extra
            // mutations on a killed transaction).
            //
            // Finding 275: rippled's test is against the PRISTINE view —
            // "If the owner's balance in the pristine view is the same, we
            // haven't modified the balance and therefore the offer is 'found
            // unfunded' versus 'became unfunded'" (OfferStream.cpp:279-305),
            // i.e. a maker whose line this TRANSACTION moved, in any
            // iteration, not only the one just closed. The deferred-credits
            // table (Finding 165) records exactly those lines. `drained`
            // alone missed a maker drained two iterations back once the
            // round in between rolled back and cleared it (#106914017
            // 43DA5E1B21C5, rMsXVzCug7's DBABF24D: soft on iteration 4's
            // trial, "found unfunded" — permanent — on iteration 5's).
            let soft = gives.0 != 0
                && wants.0 != 0
                && (drained.is_some_and(|d| d.contains(&(maker, maker_pays_leg.cur)))
                    || deferred_load(sandbox).contains_key(&deferred_key(&maker, maker_pays_leg)));
            if std::env::var("DX_RM").is_ok() {
                eprintln!(
                    "DX_RM dead okey={} maker={} gives={gives:?} wants={wants:?} avail={:?} soft={soft} mutate_dead={mutate_dead} drained_has={} drained_n={}",
                    hex::encode_upper(&okey.0[..6]), hex::encode(&maker[..6]),
                    available(sandbox, &maker, maker_pays_leg),
                    drained.is_some_and(|d| d.contains(&(maker, maker_pays_leg.cur))),
                    drained.map(|d| d.len()).unwrap_or(0)
                );
            }
            if mutate_dead {
                delete_maker_offer(sandbox, &okey, &offer, &maker);
                stale.push(okey);
                if soft {
                    soft_stale_mark(&okey);
                }
            }
            i += 1;
            continue;
        }
        // BookStep.cpp:755 — an owner unauthorized for the asset flowing INTO
        // it is never crossable; the stream perm-removes it "even if no
        // crossing occurs" (deletion under the same flag as the other dead
        // arms; a peek still advances past it).
        if require_auth_known(sandbox, maker_gets_leg, &maker) == Some(false) {
            if mutate_dead {
                delete_maker_offer(sandbox, &okey, &offer, &maker);
                stale.push(okey);
            }
            i += 1;
            continue;
        }
        if small_increased_q_offer(q, wants, gives, available(sandbox, &maker, maker_pays_leg), &maker, maker_pays_leg, maker_gets_leg) {
            // Finding 277: rippled splits this removal exactly as it splits
            // the unfunded one (OfferStream.cpp:308-332) — "Removing tiny
            // offer due to reduced quality" is `permRmOffer` when the owner's
            // funds are what the pristine view held, "Removing tiny offer
            // that BECAME tiny due to reduced quality" is the strand's own
            // sandbox otherwise, discarded with a rejected trial or a killed
            // transaction. #106963526 51FE06BA22C9 (tfSell|tfFillOrKill,
            // tecKILLED): 6186AFBA and EF22C1D5 became tiny behind iteration
            // 0's fill; mainnet's kill keeps both, their pages, and their
            // owners' counts — three mutations — we reaped them for good.
            let became = deferred_load(sandbox).contains_key(&deferred_key(&maker, maker_pays_leg));
            if std::env::var("DX_WALK").is_ok() {
                eprintln!("DX_WALK rm-small-increased-q okey={} q={q:x} became={became}", hex::encode(okey.0));
            }
            if mutate_dead {
                delete_maker_offer(sandbox, &okey, &offer, &maker);
                stale.push(okey);
                if became {
                    soft_stale_mark(&okey);
                }
            }
            i += 1;
            continue;
        }
        break Some((q, okey, offer, maker, gives, wants));
    };
    // Only the true mutation-walk persists the cursor: a reaping PEEK must
    // not advance it past skipped self-offers — `d_tip` prices the strand
    // from the ladder at this index, and moving it re-decides multiPath.
    if mutate_self {
        *start = i;
    }
    result
}

/// Advance one book level to its first crossable offer, deleting the dead
/// ones ahead of it, and report whether such an offer remains.
///
/// rippled steps the offer stream BEFORE it consults the pool
/// (`BookStep::forEachOffer`, BookStep.cpp:835 `if (offers.step())` …
/// `tryAMM(offers.tip().quality())`), and `OfferStream::step` reaps every
/// dead offer it advances past — missing, expired, empty, frozen, unfunded —
/// into `permToRemove`, which the step returns whether or not anything
/// crossed (BookStep.cpp:852). Two consequences we were missing: dead offers
/// are removed even when no value moves, and the pool's `clobQuality` is the
/// first LIVE offer's quality, not the first book level's.
///
/// The reap set here is a subset of what the page walk in `cross_engine_to`
/// already deletes on reaching an offer, so a level the walk fully enters
/// behaves exactly as before; what changes is the levels it never enters —
/// the pool satisfying the whole fill at the first level, or a level past the
/// taker's limit. A self-owned offer stops the scan instead of being
/// cancelled: `step` has no owner==taker case (self-crossing belongs to offer
/// crossing, not to a payment's book step), so the page walk keeps that job.
///
/// #105795716 5CDFDC74: the XRP→RPLS book's only level held one offer that
/// had expired 1h50m before the parent closed. Mainnet reaped it — offer and
/// its emptied book page Deleted, the maker's root and owner dir Modified,
/// and **no RippleState**, so nothing crossed — then filled from the pool.
/// We anchored the pool to that dead level, filled the whole 39549 drops from
/// it, and broke out before ever reading the page (8 muts vs 12).
///
/// Funding is judged only when the maker's backing object is in state; an
/// unhydrated maker is treated as live rather than condemned, as in
/// `live_head` (phantom deletions poisoned the first bridge attempt).
/// `shouldRmSmallIncreasedQOffer` (OfferStream.cpp:136), applied by `step`
/// immediately after the unfunded test (OfferStream.cpp:302): an offer backed
/// by so little owner funding that the fill it could actually make floors away
/// — or lands at a strictly worse quality than it advertises — is REMOVED
/// rather than crossed for nothing.
///
/// #105778999 6B2A11B3: three offers each selling 5,907,469.49 POSAA for
/// 343.742177 XRP whose owners held 0.0028–0.0103 POSAA. Clamped to owner
/// funds the input is ~0.36 drops, which floors to zero, so mainnet deleted
/// all three — `OwnerCount` decremented, not one balance moved.
fn is_dust_offer(
    sandbox: &mut Sandbox,
    maker: &[u8; 20],
    m_wants0: Me,
    m_gives0: Me,
    pays_leg: &Leg,
    gets_leg: &Leg,
) -> bool {
    // "If `TakerGets` is XRP, the worst this offer's quality can change is to
    // about 10^-81 `TakerPays` and 1 drop `TakerGets`. This will be remarkably
    // good quality for any realistic asset, so these offers don't need this
    // extra check."
    if pays_leg.xrp {
        return false;
    }
    // Both sides IOU: only when `TakerPays` < `TakerGets`.
    if !gets_leg.xrp && me_cmp(m_wants0, m_gives0).is_ge() {
        return false;
    }
    let funds = available(sandbox, maker, pays_leg);
    // `ceilOutStrict(ofrAmts, ownerFunds, roundUp=false)` — note the rounding
    // is DOWN here, unlike the crossing walk's `pay`, which is what makes a
    // dust-backed fill vanish instead of costing a drop.
    let (eff_in, eff_out) = if maker != &pays_leg.issuer && me_cmp(funds, m_gives0).is_lt() {
        let mut i = me_muldiv(funds, m_wants0, m_gives0, false);
        if gets_leg.xrp {
            i = (me_rescale(i, 0, false), 0);
        }
        (i, funds)
    } else {
        (m_wants0, m_gives0)
    };
    if me_is_zero(eff_in) || me_is_zero(eff_out) {
        return true;
    }
    // `effectiveAmounts.in > TTakerPays::minPositiveAmount()` — above the
    // smallest representable input the quality cannot have shifted enough to
    // matter. For an IOU input that bound is ~1e-81, so only the zero case
    // above ever fires there.
    if !gets_leg.xrp || me_cmp(eff_in, (1, 0)).is_gt() {
        return false;
    }
    // `effectiveQuality < offer_.quality()` — our rates are inverted, so a
    // strictly WORSE effective quality is a strictly GREATER rate.
    match (rate_of_me(eff_in, eff_out), rate_of_me(m_wants0, m_gives0)) {
        (Some(e), Some(o)) => e > o,
        _ => false,
    }
}

/// The dead tests `OfferStream::step` applies to one offer, in its order
/// (OfferStream.cpp:192): expired, either amount zero, owner unfunded. Returns
/// whether the offer was reaped; `false` means the stream stops here.
///
/// An offer the stream cannot judge is left alone rather than condemned — an
/// unhydrated maker reads as unfunded and phantom deletions poisoned the first
/// bridge attempt. Deep-frozen and out-of-domain, the two remaining
/// `permRmOffer` conditions, are unmodelled here exactly as they are in the
/// crossing walk.
///
/// A SELF-OWNED offer is judged by these tests like any other. `step` has no
/// owner==taker case — every condition it applies reads `offer_.owner()` and
/// none compares it to the taker — so a self-owned offer that is DEAD is
/// reaped here; only a LIVE one stops the scan, because cancelling that is
/// offer crossing's `limitSelfCrossQuality`, not the stream's job. This
/// function used to bail on `maker == taker` before any test, which inverted
/// that reading: it took "step has no owner==taker case" as grounds to skip
/// self-owned offers entirely, when it is grounds to treat them normally.
///
/// #105949459 4A03010A4B1E: `rKkBNf2d` buys 63 ShearPepe while holding NONE,
/// and its own `EC95059B` (seq 93095690) sits at the head of that very book
/// promising to sell 63 it does not have. The pool fills the whole 708735
/// drops, so the walk never enters the page, and the bail then stopped the
/// level scan from reaping it — 4 mutations against 7, the missing three being
/// exactly that offer, its emptied book page `079C9589`, and the owner
/// directory `7B6745CD`. rippled logs `Removing unfunded offer EC95059B…`.
///
/// ⚠ Unmodelled: rippled separates "found unfunded" from "became unfunded"
/// (OfferStream.cpp, `originalFunds == *ownerFunds_`) and only the former is a
/// `permRmOffer`. This runs before the level's AMM turn, so current funds are
/// still the pristine funds and the distinction cannot bite here; a reap sited
/// after a fill would need it.
fn reap_if_dead(
    sandbox: &mut Sandbox,
    okey: &Hash256,
    offer: &serde_json::Value,
    maker: &[u8; 20],
    pays_leg: &Leg,
    gets_leg: &Leg,
    oc0: Option<&mut std::collections::HashMap<[u8; 20], u64>>,
    stale: &mut Vec<Hash256>,
    drained: Option<&Drained>,
) -> bool {
    // `hasExpired`: the BASE ledger's close time is the test (View.cpp:48, and
    // BookStep.cpp:705 builds the stream with `sb.parentCloseTime()`).
    if let Some(exp) = offer.get("Expiration").and_then(|v| v.as_u64()) {
        if exp != 0 && sandbox.base().header.close_time as u64 >= exp {
            delete_maker_offer(sandbox, okey, offer, maker);
            stale.push(*okey);
            dead_reaped_mark(okey);
            return true;
        }
    }
    let (Some(m_gives0), Some(m_wants0)) = (
        offer.get("TakerGets").and_then(keylet::amount_mant_exp),
        offer.get("TakerPays").and_then(keylet::amount_mant_exp),
    ) else { return false };
    if m_gives0.0 == 0 || m_wants0.0 == 0 {
        delete_maker_offer(sandbox, okey, offer, maker);
        stale.push(*okey);
        dead_reaped_mark(okey);
        return true;
    }
    // Finding 337 (OfferStream.cpp:293-301): an offer carrying a DomainID
    // whose owner is NO LONGER in that domain — `permissioned_dex::
    // offerInDomain` — is removed for good ("Removing offer no longer in
    // domain"), whichever book the stream reached it through (a hybrid
    // offer rests in the open book too). Devnet 5422969 556E025939A5: r4uY's
    // domain offer BF23A33D after the issuer deleted its KYC credential —
    // rQNx's crossing offer removed it and RESTED; we crossed it.
    if let Some(d) = offer
        .get("DomainID")
        .and_then(|v| v.as_str())
        .and_then(|h| hex::decode(h).ok())
        .filter(|b| b.len() == 32)
        .map(|b| {
            let mut k = [0u8; 32];
            k.copy_from_slice(&b);
            Hash256(k)
        })
    {
        if !crate::tx::misc::account_in_domain(sandbox, maker, &d) {
            if std::env::var("DX_RM").is_ok() {
                eprintln!("DX_RM domain-orphan okey={} maker={}", hex::encode(okey.0), hex::encode(maker));
            }
            delete_maker_offer(sandbox, okey, offer, maker);
            stale.push(*okey);
            dead_reaped_mark(okey);
            return true;
        }
    }
    if std::env::var("DX_RM").is_ok() {
        eprintln!(
            "DX_RM peek maker={} gives0={m_gives0:?} avail={:?} acct={}",
            hex::encode(maker),
            available(sandbox, maker, pays_leg),
            json_at(sandbox, &keylet::account_root_key(maker))
                .map(|a| format!("bal={:?} oc={:?}", a.get("Balance"), a.get("OwnerCount")))
                .unwrap_or_default(),
        );
    }
    let funding_known = if pays_leg.xrp {
        json_at(sandbox, &keylet::account_root_key(maker)).is_some()
    } else {
        maker == &pays_leg.issuer
            || json_at(sandbox, &keylet::ripple_state_key(maker, &pays_leg.issuer, &pays_leg.cur)).is_some()
            // See `live_head` above: a hydrated maker with no line for what it
            // sells holds zero of it, and absence is the answer.
            || json_at(sandbox, &keylet::account_root_key(maker)).is_some()
    };
    // Findings 275/277: rippled's pristine-view test — a maker whose line
    // this TRANSACTION moved (the deferred-credits table has it) "became"
    // unfunded or tiny, and that removal is the strand's own, not permanent.
    let became = drained.is_some_and(|d| d.contains(&(*maker, pays_leg.cur)))
        || deferred_load(sandbox).contains_key(&deferred_key(maker, pays_leg));
    if funding_known && me_is_zero(walk_available(sandbox, maker, pays_leg, oc0)) {
        delete_maker_offer(sandbox, okey, offer, maker);
        stale.push(*okey);
        // Finding 153: drained by this iteration's own fill → not permanent.
        if became {
            soft_stale_mark(okey);
        } else {
            dead_reaped_mark(okey);
        }
        return true;
    }
    if funding_known && is_dust_offer(sandbox, maker, m_wants0, m_gives0, pays_leg, gets_leg) {
        // Finding 277: #106963526 51FE06BA22C9 — EF22C1D5, left dust by the
        // same owner's 05EC0554 fill one level up in this very pass, was
        // reaped here for good; rippled's "became tiny due to reduced
        // quality" dies with the kill and mainnet keeps it.
        if std::env::var("DX_WALK").is_ok() {
            eprintln!("DX_WALK rm-dust okey={} became={became}", hex::encode(okey.0));
        }
        delete_maker_offer(sandbox, okey, offer, maker);
        stale.push(*okey);
        if became {
            soft_stale_mark(okey);
        } else {
            dead_reaped_mark(okey);
        }
        return true;
    }
    // BookStep.cpp:755 — after the stream's own dead tests, the caller
    // perm-removes any offer whose OWNER may not hold the asset flowing INTO
    // it (the maker receives `gets_leg`), "even if no crossing occurs".
    if require_auth_known(sandbox, gets_leg, maker) == Some(false) {
        delete_maker_offer(sandbox, okey, offer, maker);
        stale.push(*okey);
        dead_reaped_mark(okey);
        return true;
    }
    false
}

fn reap_to_live_head(
    sandbox: &mut Sandbox,
    dk: &Hash256,
    pays_leg: &Leg,
    gets_leg: &Leg,
    mut oc0: Option<&mut std::collections::HashMap<[u8; 20], u64>>,
    stale: &mut Vec<Hash256>,
    drained: Option<&Drained>,
) -> bool {
    let mut page_key_h = *dk;
    for _ in 0..10_000 {
        // An unreadable page is unknown, not empty: claiming the level dead
        // would suppress the pool's anchor on evidence we do not have. Report
        // it live and leave the level exactly as it behaved before.
        //
        // Finding 117 (#106733197 DFD1E132035C): a page this apply has already
        // DELETED is not unknown — it is a level the walk itself emptied.
        // The rev-extent scan (F114) reaps dead offers on the levels ahead of
        // the funded walk, and a level whose last offer it removed loses its
        // page; when the walk then reaches that level, reporting it "live"
        // ended the stepping there. rippled's stream simply steps through
        // (the directory has no such page any more, `succ` skips to the next
        // level). The specimen's taker takes three underfunded makers whole
        // across three levels; rippled's next iteration then steps from the
        // tip again and finds rD7q6194Bw's remaining D8118C65 and 119270E3
        // "found unfunded" — reaped with their pages — before the live
        // FF165009 ends it. We stopped at the first emptied level and left
        // both behind (OwnerCount and owner page off).
        let Some(page) = json_at(sandbox, &page_key_h) else {
            return !matches!(
                sandbox.modifications().get(&page_key_h),
                Some(crate::ledger::sandbox::SandboxEntry::Deleted)
            );
        };
        let entries: Vec<String> = page
            .get("Indexes")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        for ent in entries {
            let Some(okey) = hex::decode(&ent)
                .ok()
                .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                .map(xrpl_core::types::Hash256)
            else { continue };
            let Some(offer) = json_at(sandbox, &okey) else { continue };
            if offer.get("LedgerEntryType").and_then(|v| v.as_str()) != Some("Offer") {
                continue;
            }
            let Some(maker) = offer.get("Account").and_then(|v| v.as_str()).and_then(decode20)
            else { continue };
            if !reap_if_dead(sandbox, &okey, &offer, &maker, pays_leg, gets_leg, oc0.as_deref_mut(), stale, drained) {
                return true;
            }
        }
        let next = page.get("IndexNext").map(dirnum).unwrap_or(0);
        if next == 0 {
            return false;
        }
        page_key_h = keylet::dir_page_key(dk, next);
    }
    false
}

/// Finding 114 (#106730661 3241437EB11D): rippled's REV pass sizes a level
/// against the strand's WANT — `deliver` for a buy, "the largest possible
/// amount" for a sell (OfferCreate.cpp:416-441) — before the first DirectStep
/// limits the sender to their funds (StrandFlow.h:187 rev, :227 fwd), and
/// `limitOut` only ever shrinks that want for a strand with an AMM step
/// (StrandFlow.h:378-410, "QualityFunction is constant → remainingOut").
/// Every WHOLE consumption returns true — "return true b/c even if the payment
/// is satisfied, we need to consume the offer" (BookStep.cpp:1034-1043) — and
/// `do { execOffer(tip) } while (offers.step())` (BookStep.cpp:840-844) then
/// STEPS: `OfferStream::step` reaps every dead offer it passes until it lands
/// on a live one, which `execOffer` refuses without touching it when it sits
/// on a worse level (`*ofrQ != offer.quality()`, BookStep.cpp:719) or the want
/// is already met (`remainingOut <= 0`, :1031). A PARTIAL consumption returns
/// `offer.fullyConsumed()` and stops. The reaps outlive the pass — "rm bad
/// offers even if the strand fails" (StrandFlow.h:698), applied to the base
/// view (:766) or handed back as `ofrsToRmOnFail` for `sbCancel`.
///
/// The specimen buys 20.58 XRP with RLUSD from a balance of 0.0000206 RLUSD.
/// rev consumes the 2.456-XRP tip 2B30E6F4 whole (3.368041 RLUSD), steps,
/// removes the expired 729F17CE and 392EFC07 on the next level (…4F04DF824B0B
/// C6DD) and stops at the live offer behind them; the DirectStep then limits
/// the strand to the taker's funds ("Limiting … in: 0.00002055542526") and the
/// fwd pass is "rejected by limitQuality" → nothing crossed, tecKILLED, the two
/// expired offers and their page gone. Our walk sizes every fill by
/// min(want, funds) from the first offer, so it never left the tip.
///
/// This scan is the rev pass's STEPPING only: it consumes nothing and reaps
/// exactly what `OfferStream::step` would, at this level past the point the
/// funded walk stops and — when the want carries the whole level — across the
/// following levels up to their first live offer (`reap_to_live_head`, the
/// same stepper the beyond-limit levels already use). `rev_out` is None for a
/// sell: the rev want is unbounded, every offer at the level is whole.
#[allow(clippy::too_many_arguments)]
fn rev_extent_reap(
    sandbox: &mut Sandbox,
    dirs: &[Hash256],
    di: usize,
    rev_out: Option<Me>,
    // Finding 289: the IN side of the extent — a payment's fwd pass steps
    // the book by what it carries in (`fwdImp`: `forEachOffer` runs while
    // `remainingIn > 0`), so an offer is consumed whole only when the carry
    // covers its whole (funded) TakerPays. `None` = uncapped (a sell's rev
    // want, finding 239).
    rev_in: Option<Me>,
    taker: &[u8; 20],
    beneficiary: &[u8; 20],
    pays_leg: &Leg,
    gets_leg: &Leg,
    offer_crossing: bool,
    oc0: &mut std::collections::HashMap<[u8; 20], u64>,
    stale: &mut Vec<Hash256>,
) {
    if di >= dirs.len() {
        return;
    }
    let trace = std::env::var("DX_REV").is_ok();
    let mut rem = rev_out;
    let mut rem_in = rev_in;
    // What the scan's whole consumptions took from each maker (F115).
    let mut consumed: std::collections::HashMap<[u8; 20], Me> = Default::default();
    if rev_scan_level(
        sandbox, &dirs[di], &mut rem, &mut rem_in, &mut consumed, true, taker, beneficiary, pays_leg,
        gets_leg, offer_crossing, oc0, stale, trace,
    ) {
        return;
    }
    // The level is spent by the want: the stream steps to the next LIVE
    // offer, wherever it sits, reaping what it passes.
    for dk2 in &dirs[di + 1..] {
        if trace {
            eprintln!("DX_REV step across to level {}", hex::encode(&dk2.0[24..]));
        }
        if rev_scan_level(
            sandbox, dk2, &mut rem, &mut rem_in, &mut consumed, false, taker, beneficiary, pays_leg,
            gets_leg, offer_crossing, oc0, stale, trace,
        ) {
            return;
        }
    }
}

/// One level of the rev extent. `consume` is true at the level being
/// executed — its live offers are consumed by the want — and false on the
/// levels the stepping crosses afterwards, where the first live offer ends
/// it (`execOffer` refuses a worse level before touching it).
///
/// Finding 115 (#106731793 E3E8726FA355, the F114 rule's second face):
/// `consumed` carries what the scan's whole consumptions took from each
/// maker. rippled's rev pass applies them to its sandbox, so a maker's LATER
/// offer reads as "became unfunded" (OfferStream.cpp:279-305: funds now zero
/// but not zero before the transaction) — skipped without removal, and the
/// stream steps on past it. The specimen sells 1.5 XRP for XRPCAT: rev takes
/// rfD9A7M8's 01EA78BD whole (its entire 1.9M XRPCAT), reaps rn2zm7j6's
/// unfunded 1F26E638 beside it, steps to the next level, passes rfD9A7M8's
/// 9EABC3F5 as became-unfunded and reaps rn2zm7j6's unfunded 8BB6A1F0 behind
/// it; the funded fwd pass then takes 653713 XRPCAT of 01EA78BD and 9EABC3F5
/// rests untouched. Without the tracking the scan stops at 9EABC3F5 (funded
/// in the base view) and 8BB6A1F0 survives.
///
/// Returns true when the stepping stopped — on a live offer, a partial
/// consumption or a met want — and false when the level was exhausted with
/// the stream still stepping.
#[allow(clippy::too_many_arguments)]
fn rev_scan_level(
    sandbox: &mut Sandbox,
    dk: &Hash256,
    rem: &mut Option<Me>,
    rem_in: &mut Option<Me>,
    consumed: &mut std::collections::HashMap<[u8; 20], Me>,
    consume: bool,
    taker: &[u8; 20],
    beneficiary: &[u8; 20],
    pays_leg: &Leg,
    gets_leg: &Leg,
    offer_crossing: bool,
    oc0: &mut std::collections::HashMap<[u8; 20], u64>,
    stale: &mut Vec<Hash256>,
    trace: bool,
) -> bool {
    let lvl = hex::encode(&dk.0[24..]);
    let mut page_key_h = *dk;
    for _ in 0..10_000 {
        // An unreadable page is unknown, not empty: stop stepping rather
        // than reap on evidence we do not have.
        let Some(page) = json_at(sandbox, &page_key_h) else { return true };
        let entries: Vec<String> = page
            .get("Indexes")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
            .unwrap_or_default();
        for ent in entries {
            let Some(okey) = hex::decode(&ent)
                .ok()
                .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                .map(xrpl_core::types::Hash256)
            else { continue };
            let Some(offer) = json_at(sandbox, &okey) else { continue };
            if offer.get("LedgerEntryType").and_then(|v| v.as_str()) != Some("Offer") {
                continue;
            }
            let Some(maker) = offer.get("Account").and_then(|v| v.as_str()).and_then(decode20)
            else { continue };
            // The taker's own offer: at the executing level
            // `limitSelfCrossQuality` removes it and returns true — the loop
            // steps on (the sweep above owns the removal itself); on a later
            // level the quality check refuses it first, like any live offer.
            if offer_crossing && &maker == taker {
                if consume {
                    continue;
                }
                return true;
            }
            if reap_if_dead(sandbox, &okey, &offer, &maker, pays_leg, gets_leg, Some(oc0), stale, None) {
                if trace {
                    eprintln!("DX_REV level={lvl} reaped {}", hex::encode(okey.0));
                }
                continue;
            }
            let Some(m_gives0) = offer.get("TakerGets").and_then(keylet::amount_mant_exp) else {
                continue;
            };
            let funded_raw = walk_available(sandbox, &maker, pays_leg, Some(oc0));
            let funded = match if offer_crossing {
                maker_out_rate(sandbox, pays_leg, &maker, beneficiary)
            } else {
                None
            } {
                Some(r) => mul_ratio(funded_raw, 1_000_000_000, r as u128, false),
                None => funded_raw,
            };
            let taken = consumed.get(&maker).copied().unwrap_or((0, 0));
            let left = if me_cmp(funded, taken).is_gt() { me_sub(funded, taken) } else { (0, 0) };
            if me_is_zero(left) {
                // Became unfunded inside the pass: skipped, not removed.
                if trace {
                    eprintln!("DX_REV level={lvl} became-unfunded {} (skipped)", hex::encode(okey.0));
                }
                continue;
            }
            // `shouldRmSmallIncreasedQOffer` judges the offer at what its
            // owner can still fund inside the pass (OfferStream.cpp:308-332):
            // tiny and priced worse than its level, it is removed when the
            // funds are untouched ("found") and merely stepped past when the
            // pass itself shrank them ("became tiny") — the specimen's
            // 9EABC3F5, left 0.0003525 XRPCAT by 01EA78BD's whole consumption.
            let q = u64::from_be_bytes(dk.0[24..32].try_into().unwrap_or_default());
            let Some(m_wants0) = offer.get("TakerPays").and_then(keylet::amount_mant_exp) else {
                continue;
            };
            if small_increased_q_offer(q, m_wants0, m_gives0, left, &maker, pays_leg, gets_leg) {
                if me_is_zero(taken) {
                    // Finding 277 (see `live_head`): permanent only when the
                    // owner's funds are untouched by this TRANSACTION.
                    let became = deferred_load(sandbox).contains_key(&deferred_key(&maker, pays_leg));
                    if trace {
                        eprintln!("DX_REV level={lvl} reaped tiny {} became={became}", hex::encode(okey.0));
                    }
                    delete_maker_offer(sandbox, &okey, &offer, &maker);
                    stale.push(okey);
                    if became {
                        soft_stale_mark(&okey);
                    }
                } else if trace {
                    eprintln!("DX_REV level={lvl} became-tiny {} (skipped)", hex::encode(okey.0));
                }
                continue;
            }
            if !consume {
                if trace {
                    eprintln!("DX_REV level={lvl} live {} ends the stepping", hex::encode(okey.0));
                }
                return true;
            }
            let m_gives = if me_cmp(left, m_gives0).is_lt() { left } else { m_gives0 };
            // Finding 289: what the whole (funded) offer takes IN — `ceilIn`
            // of the funded gives at the offer's own rate.
            let m_wants = if me_cmp(m_gives, m_gives0).is_lt() {
                me_muldiv(m_wants0, m_gives, m_gives0, true)
            } else {
                m_wants0
            };
            let whole_out = match *rem {
                None => true,
                Some(r) if me_is_zero(r) => {
                    // Stepped onto with the want already met: refused untouched.
                    if trace {
                        eprintln!("DX_REV level={lvl} want met at {}", hex::encode(okey.0));
                    }
                    return true;
                }
                Some(r) => me_cmp(m_gives, r).is_le(),
            };
            let whole_in = match *rem_in {
                None => true,
                Some(r) if me_is_zero(r) => {
                    if trace {
                        eprintln!("DX_REV level={lvl} in spent at {}", hex::encode(okey.0));
                    }
                    return true;
                }
                Some(r) => me_cmp(m_wants, r).is_le(),
            };
            let whole = whole_out && whole_in;
            if trace {
                eprintln!(
                    "DX_REV level={lvl} {} {} gives={m_gives:?} rem={rem:?}",
                    if whole { "whole" } else { "partial" },
                    hex::encode(okey.0)
                );
            }
            if !whole {
                return true;
            }
            if let Some(r) = *rem {
                *rem = Some(me_sub(r, m_gives));
            }
            if let Some(r) = *rem_in {
                *rem_in = Some(if me_cmp(r, m_wants).is_gt() { me_sub(r, m_wants) } else { (0, 0) });
            }
            consumed.insert(maker, stamount_signed_add(false, taken, false, m_gives).1);
        }
        let next = page.get("IndexNext").map(dirnum).unwrap_or(0);
        if next == 0 {
            break;
        }
        page_key_h = keylet::dir_page_key(dk, next);
    }
    false
}

/// A maker offer's remaining side after a fill, as an STAmount.
///
/// `TOffer::consume` subtracts through STAmount, so the result is rounded back
/// to 16 significant digits (half-even, via `Number` under fixUniversalNumber).
/// `me_sub` is EXACT — it keeps every digit of the difference — so whenever
/// `gives0 - give` needs more than 16 digits we stored precision the ledger
/// cannot hold and rippled does not have.
///
/// Same family as the fused-vs-stepwise arithmetic elsewhere: `Number`'s
/// operations are implementations, not ideal maths, and being more precise than
/// rippled is a defect.
///
/// Finding 127 (#106736673 9C615823, #106736674 939B1191): that rounding is
/// an IOU rule. rippled's native STAmount holds drops as an int64 and
/// `operator-` subtracts them EXACTLY — an ask wanting 89963508158877567
/// drops (seventeen digits) filled for 3526798 rests at …769 on mainnet;
/// rounded back to sixteen digits it read …770, and the next ledger's fill
/// of 1013201 drops read …570 for mainnet's …568. An XRP side subtracts in
/// drops; only an IOU side rounds.
fn offer_residual(a: Me, b: Me, xrp: bool) -> Me {
    if xrp {
        me_sub(a, b)
    } else {
        stamount_signed_add(false, a, true, b).1
    }
}

/// Consume `give` of the maker's gives / `pay` of their wants against one
/// offer: move both legs and update or delete the offer object.
#[allow(clippy::too_many_arguments)]
fn settle_fill(
    sandbox: &mut Sandbox,
    okey: &Hash256,
    offer: &serde_json::Value,
    maker: &[u8; 20],
    from_taker: &[u8; 20],
    to_beneficiary: &[u8; 20],
    pays_leg: &Leg,
    gets_leg: &Leg,
    give: Me,
    pay: Me,
    // What the TAKER parts with on the gets leg — `pay` plus the input
    // issuer's transfer fee, which the issuer destroys. Equal to `pay` where
    // no rate applies. See `move_leg_gross`.
    pay_gross: Me,
    // What the MAKER parts with on the pays leg — `give` plus the OUT
    // issuer's transfer fee (`ownerGives`, F55). Equal to `give` where no
    // rate applies.
    give_gross: Me,
    gives0: Me,
    wants0: Me,
) {
    move_leg_gross(sandbox, maker, to_beneficiary, pays_leg, give, give_gross);
    move_leg_gross(sandbox, from_taker, maker, gets_leg, pay, pay_gross);
    let funded = available(sandbox, maker, pays_leg);
    let consumed = me_cmp(give, gives0).is_ge() || me_is_zero(funded);
    if consumed {
        delete_maker_offer(sandbox, okey, offer, maker);
    } else if me_is_zero(give) && me_is_zero(pay) {
        // Finding 40 (#106668867 575275AC, live shadow PRE-UNKNOWN(no-meta)):
        // a ZERO fill is an offer examined, not an offer moved — rewriting it
        // with identical amounts changes nothing except the threading stamp,
        // and rippled leaves walked-past offers untouched (canonical stamp on
        // the specimen still reads ledger 95475679 from 2023). The delete arm
        // above still handles the walk-past-unfunded case (funded == 0).
    } else {
        let mut off2 = offer.clone();
        off2["TakerGets"] = me_amount_json(&offer["TakerGets"], offer_residual(gives0, give, pays_leg.xrp));
        off2["TakerPays"] = me_amount_json(&offer["TakerPays"], offer_residual(wants0, pay, gets_leg.xrp));
        put_json(sandbox, *okey, &off2);
    }
}

/// IOU↔IOU crossing with XRP autobridging (rippled FlowCross): at every step
/// the DIRECT book competes with the two-book XRP bridge; the better maker
/// rate is consumed one offer (or one bridge slice) at a time. Engaged only
/// when both bridge books have depth — otherwise the plain direct walk runs.
/// Reaching here means two strands, i.e. rippled's `AMMContext::multiPath` is
/// true, which is why the pool competes with Fibonacci slices below.
#[allow(clippy::too_many_arguments)]
/// Delete the taker's OWN offers off the tip of the book instead of crossing
/// them — rippled `limitSelfCrossQuality`, BookStep.cpp:415-455, whose own
/// commentary explains the choice: "We could skip over the self offer in the
/// book and only cross offers that are not our own. This would make a lot of
/// sense, but we don't do it. Part of the rationale is that we can only operate
/// on the tip of the order book. We can't leave an offer behind -- it would sit
/// on the tip and block access to other offers." Removal is unconditional on
/// any fill: "Remove this offer even if no crossing occurs."
///
/// Three conditions, all required (BookStep.cpp:443):
///   a. `defaultPath_` — the DIRECT strand only, never the autobridged one;
///   b. `offer.quality() >= qualityThreshold_` — inside the taker's limit;
///   c. `strandSrc == strandDst == offer.owner()` — offer crossing, and ours.
///
/// (b) is the condition both earlier attempts at this omitted, and it is doing
/// real work: it is met here only because the taker's limit is priced off the
/// transfer-rate-inflated `sendMax`. At rate 1.0 nothing qualifies.
///
/// The check lives in `execOffer`, which `forEachOffer` reaches only when
/// `tryAMM` did NOT exhaust the strand (BookStep.cpp:855-865 — `if
/// (tryAMM(offers.tip().quality())) { do { execOffer(offers.tip()) } while
/// (offers.step()); }`). The pool therefore gets its turn FIRST, and an order
/// the pool fills on its own removes nothing at all. Call sites must preserve
/// that order.
///
/// Finding 158 (#106755558 15B9744CE01E, rw7nJtEN selling 256225 BBRL for
/// 50000 RLUSD at 5.1243): the tip is the taker's own 20000 RLUSD bid at
/// 5.1232 and the next level its own bid at 5.1238 — both inside the limit.
/// `execOffer` removes the first with `offerAttempted` still false, so
/// `ofrQ = std::nullopt` ("it's okay to move to a different quality"), steps
/// onto the second and removes that too; only a foreign offer ends the walk.
/// Mainnet deletes both offers and both book pages and crosses nothing; we
/// removed the tip alone and carried an owner-directory entry and an
/// OwnerCount unit too many. The walk is a RUN from the ladder's head: gone,
/// foreign-typed and expired entries are stepped past exactly as the raw-tip
/// peek steps past them (an expired offer never reaches `execOffer`), a
/// self-offer beyond the limit fails `limitSelfCrossQuality` (b) and then
/// `checkQualityThreshold`, ending the pass with the offer in place.
/// Returns how many offers it removed.
fn reap_self_offers_at_head(
    sandbox: &mut Sandbox,
    ladder: &[(u64, Hash256)],
    start: usize,
    taker: &[u8; 20],
    threshold: u64,
    stale: &mut Vec<Hash256>,
) -> usize {
    let close_time = sandbox.base().header.close_time as u64;
    let mut removed = 0;
    for &(q, okey) in ladder.iter().skip(start) {
        if q > threshold {
            return removed;
        }
        let Some(offer) = json_at(sandbox, &okey) else { continue };
        if offer.get("LedgerEntryType").and_then(|v| v.as_str()) != Some("Offer") {
            continue;
        }
        if let Some(exp) = offer.get("Expiration").and_then(|v| v.as_u64()) {
            if exp != 0 && close_time >= exp {
                continue;
            }
        }
        let Some(maker) = offer.get("Account").and_then(|v| v.as_str()).and_then(decode20)
        else { continue };
        // Stops at the first offer that is not ours: rippled removes only what
        // sits AT the tip, then crosses whatever it uncovers.
        if &maker != taker {
            return removed;
        }
        delete_maker_offer(sandbox, &okey, &offer, &maker);
        stale.push(okey);
        removed += 1;
    }
    removed
}

fn cross_bridged(
    taker: &[u8; 20],
    beneficiary: &[u8; 20],
    mut rem_pays: Me,
    mut rem_gets: Me,
    pays_leg: &Leg,
    gets_leg: &Leg,
    threshold: u64,
    // rippled's true `limitQuality` (transfer-rate inflated): self-cross gate only.
    threshold_self: u64,
    sell: bool,
    inv_base: &Hash256,
    amm: &Option<crate::tx::amm_swap::Amm>,
    // The crossing's GROSS in-budget (see `gets_gross_cap` on the walk):
    // rippled consumes flowCross's grossed sendMax, and the slice that
    // exhausts it takes the remainder VERBATIM, net by division (F50/F51).
    gets_gross_cap: Option<Me>,
    sandbox: &mut Sandbox,
    stale: &mut Vec<Hash256>,
) -> Option<(Me, Me, u32)> {
    // Finding 144: the crossing's residual is `takerAmount.in - actualAmountIn`
    // (OfferCreate.cpp:497-520), where actualAmountIn is the STAmount SUM of
    // the iterations' ins — `sum(savedIns)`, each `+=` canonicalized to 16
    // digits — not the running subtraction we carried. `in_gross_spent` is
    // that sum (the gross side); `out_sum` is its `savedOuts` twin.
    let entry_gets = rem_gets;
    let entry_pays = rem_pays;
    let mut out_sum: Me = (0, 0);
    // Finding 202 (#106812132 D14C85E904F5, rnCEEqDnCu tfSell 1000 XAH → 2
    // RLUSD, six bridged iterations): rippled's `remainingOut` after every
    // iteration is `outReq − sum(savedOuts)` with the saved outs folded
    // ASCENDING at sixteen digits (StrandFlow.h:743, `flat_multiset`), not
    // the sequential `remainingOut −= out` chain this walk carried. The six
    // outs fold to 1.891770442283155 (the exact 1.8917704422831554 rounded
    // once), so the last pass asks 0.108229557716845 of the RLUSD tip;
    // subtracting fill by fill we asked …8440. The maker's give, its line
    // and its residual offer each sat one ulp off. Crossings only, as
    // finding 173 in the direct walk; a payment keeps the exact remainder.
    let mut saved_outs: Vec<Me> = Vec::new();
    let mut in_gross_spent: Me = (0, 0);
    // Finding 226: rippled recomputes `remainingIn = sendMax - sum(savedIns)`
    // after every iteration (StrandFlow.h:745), and `savedIns` is a sorted
    // multiset — the sixteen-digit fold runs in ASCENDING order, exactly as
    // finding 202 already does for `savedOuts`. The insertion-order Σ in
    // `in_gross_spent` can land an ulp away (#106835966 E9F0B9C69653), so
    // the exhausting fill's verbatim remainder folds this multiset instead.
    let mut saved_ins: Vec<Me> = Vec::new();
    // Fee-composed judge threshold for CLOB leg-B fills (AMM and
    // taker-owned leg-B offers waive) — crossing_judge_threshold.
    let thr_judge = crossing_judge_threshold(sandbox, pays_leg, gets_leg, taker, threshold);
    let xrp_leg = Leg { xrp: true, cur: [0u8; 20], issuer: [0u8; 20] };
    let zero = [0u8; 20];
    // Leg A's input issuer charges its TransferRate because the taker is
    // REDEEMING the IOU it spends: `trIn = redeems(prevStepDir) ? rate(book_.in,
    // strandDst_) : parity` (BookStep.cpp:352), applied as
    // `stpAmt.in = mulRatio(ofrAmt.in, ofrInRate, QUALITY_ONE, roundUp)` (:770).
    // The MAKER receives `gets_in`; the TAKER parts with `gets_in * rate` and
    // the issuer DESTROYS the difference. `None` when the taker issues the
    // currency itself — issuing is free.
    //
    // ⚠ This changes NOTHING about sizing, and must not. Measured on
    // #105887283 4A13D048, our slices already match rippled's to the last
    // digit once its `in` is read as GROSS:
    //     ours 0.005771047782      x1.0015 = 0.005779704353673   = rippled
    //     ours 0.0034269515228004  x1.0015 = 0.003432091950084601 = rippled
    // and TakerGets bounds the NET, which is why rippled's total in
    // (0.009211796303757601) legitimately EXCEEDS TakerGets (0.0092).
    // Three earlier attempts divided a budget by this rate instead — the
    // direct walk, the call site, and `net_cap` on both bridged clamps. All
    // three re-sized fills that were already correct and all three regressed,
    // #105887283 as far as 87/88 at KEY level. The missing piece was only ever
    // the taker's debit.
    let fee_rate = match transfer_rate(sandbox, gets_leg) {
        Some(r) if taker != &gets_leg.issuer => Some(r),
        _ => None,
    };
    // Leg A: spend our gets, acquire XRP. Leg B: spend XRP, acquire our pays.
    let base_a = keylet::book_base(&gets_leg.cur, &zero, &gets_leg.issuer, &zero);
    let base_b = keylet::book_base(&zero, &pays_leg.cur, &zero, &pays_leg.issuer);
    // Finding 179: a bridge leg's ladder ends where rippled's does —
    // kMaxOffersToConsume, 1000 offers per BookStep per transaction
    // (BookStep.cpp:60, :1085/:1247) — not at 128. Surfaced by #106743104
    // F8084760, a 54-iteration XRPH→XRP→RLUSD crawl whose bundle probe went
    // dry at round 50; that probe turned out to lack the XRPH/XRP book tip
    // rippled anchors the pool to (never consumed, so never in the meta),
    // so the cap is aligned on rippled's constant alone.
    let la = book_offer_ladder(sandbox, &base_a, 1000);
    let lb = book_offer_ladder(sandbox, &base_b, 1000);
    // Finding 239 (#106863376 7597883D5031): leg B's rev extent needs the
    // book's LEVELS, not just its ladder of offers — `rev_extent_reap` steps
    // level by level. (Withdrawn by finding 244, re-derived here — F251.)
    let dirs_b = book_dir_keys(sandbox, &base_b); // finding 283: no empty pages
    let dir_at = |dirs: &[Hash256], q: u64| {
        dirs.iter().position(|d| u64::from_be_bytes(d.0[24..32].try_into().unwrap_or_default()) == q)
    };
    let mut oc_b: std::collections::HashMap<[u8; 20], u64> = Default::default();
    // Per-leg AMM liquidity: each bridge leg is a BookStep of its own pair.
    let amm_a = crate::tx::amm_swap::discover(sandbox, gets_leg, &xrp_leg, taker);
    let amm_b = crate::tx::amm_swap::discover(sandbox, &xrp_leg, pays_leg, taker);
    if std::env::var("DX_BRIDGE").is_ok() {
        let ka = keylet::amm_key(&gets_leg.cur, &gets_leg.issuer, &xrp_leg.cur, &xrp_leg.issuer);
        let kb = keylet::amm_key(&xrp_leg.cur, &xrp_leg.issuer, &pays_leg.cur, &pays_leg.issuer);
        eprintln!(
            "DX_BRIDGE ammdisc a={} a_key={} a_in_sb={} b={} b_key={} b_in_sb={}",
            amm_a.is_some(), hex::encode(&ka.0[..8]), sandbox.exists(&ka),
            amm_b.is_some(), hex::encode(&kb.0[..8]), sandbox.exists(&kb),
        );
    }
    let amm_a_init = amm_a
        .as_ref()
        .map(|a| crate::tx::amm_swap::pool_balances(sandbox, a, &xrp_leg, gets_leg))
        .unwrap_or(((0, 0), (0, 0)));
    let amm_b_init = amm_b
        .as_ref()
        .map(|a| crate::tx::amm_swap::pool_balances(sandbox, a, pays_leg, &xrp_leg))
        .unwrap_or(((0, 0), (0, 0)));
    // rippled keeps ONE `ammIters_` for the whole flow (AMMContext), not one
    // per pool, and `ammContext.update()` bumps it once per ITERATION in which
    // any AMM was used. Every pool's fib slice is therefore indexed by the
    // SAME counter — consuming the direct pair's pool grows the BRIDGE legs'
    // slices too, which is what makes a bridged strand's quality decay as the
    // crossing proceeds.
    //
    // #105876680 26AF14542086: rippled's bridge upper bound goes 73.44102575
    // -> 73.44102375 -> 73.4592084 across the three iterations while its leg A
    // slice doubles (1124.099/13860373 -> 2248.755/27720746). Ours stayed at
    // 73.44102575 because leg A had its own counter that never moved — the
    // direct pool was doing the crossing — so on iteration 2 the bridge looked
    // BETTER than the pool and we abandoned the pool for it: 10 mutations
    // against 5, all five extra.
    if (la.is_empty() && amm_a.is_none()) || (lb.is_empty() && amm_b.is_none()) {
        if std::env::var("DX_BRIDGE").is_ok() {
            eprintln!("DX_BRIDGE bail la={} lb={} base_a={} base_b={}",
                la.len(), lb.len(), hex::encode_upper(&base_a.0[..12]), hex::encode_upper(&base_b.0[..12]));
        }
        return None; // no bridge: caller runs the direct walk
    }
    let ld = book_offer_ladder(sandbox, inv_base, 128);
    // Finding 282: the direct strand's rev extent (see the trial below).
    let dirs_d = book_dir_keys(sandbox, inv_base);
    let mut oc_d: std::collections::HashMap<[u8; 20], u64> = Default::default();
    // Finding 139: rippled has ONE limitQuality for the crossing —
    // `Quality{takerAmount.out, sendMax}` with the gateway transfer fee
    // INSIDE sendMax (OfferCreate.cpp:380-393) — and holds the strands' RAW
    // upper bounds against it (`adjustQualityWithFees` returns the tip's own
    // quality for CLOB and multi-path pool offers): strand activation
    // (StrandFlow.h `activateNext`), the per-strand `qualityUpperBound <
    // limitQuality` skip, and the step's `checkQualityThreshold`. Ours held
    // the raw bounds against the fee-FREE taker quality — 0.15% too strict
    // under ETH's 1.0015 rate. #106738901 B7B46440CED2 (rMsXVzCug7, tfPassive
    // ETH → RLUSD): the direct book's tip is the taker's own 7B23C16BD7DF at
    // 3.997041e-4, inside mainnet's 3.9975457e-4 limit and outside our
    // 3.9915584e-4; mainnet keeps two strands active (`multiPath` → three
    // Fibonacci pool slices), we dropped to one and anchored after the first.
    // The realised-fill judge stays on the fee-free rate against the NET in
    // (`jthr`) — the same test as rippled's fee-inclusive rate on the gross.
    let thr = (threshold != u64::MAX).then(|| {
        rate_me(if threshold_self != 0 && threshold_self != u64::MAX { threshold_self } else { threshold })
    });
    let (mut di, mut ai, mut bi) = (0usize, 0usize, 0usize);
    let mut crossed = 0u32;
    // Finding 121: the direct strand went dry on a pass that anchored the
    // pool on the taker's own tip and consumed nothing (see below).
    let mut direct_dry = false;
    // Offer crossing is always multi-strand (direct + XRP bridge), so the pool
    // competes with FIB-sequence offers off its starting balances. Single-
    // strand walks never reach here — they size the AMM through
    // `amm_swap::consume` on the direct walk instead.
    let amm_init = amm.as_ref().map(|a| crate::tx::amm_swap::pool_balances(sandbox, a, pays_leg, gets_leg));
    let mut amm_iters = 0u32;
    // Set when any pool moved value this iteration; folded into `amm_iters`
    // at the end of the pass, mirroring `ammContext.update()`.
    let mut amm_used;
    let done = |rp: Me, rg: Me| me_is_zero(rg) || (!sell && me_is_zero(rp));
    // `AMMContext::multiPath()` as the ADMISSION sees it: `activateNext` runs
    // BEFORE `setMultiPath`, so each iteration's `qualityUpperBound` prices
    // its AMM contributions under the PREVIOUS iteration's flag — true on
    // entry (Flow.cpp:106, `strands.size() > 1`). The round's own `multi_now`
    // (computed after admission, below) becomes next round's flag.
    let mut multi_prev = true;
    // Finding 123 (#106734683 208D914F): rounds after the first take rippled's
    // CURRENT `activateNext` verdict (see `mp_entry` below).
    let mut bridged_round: u32 = 0;
    // Finding 211: the pool turn was refused by a rival strand's bound this
    // round / the round is being re-run with the pool admitted by its own tip.
    let mut pool_bq_blocked: bool;
    let mut pool_unblocked = false;
    // Finding 214: the walk's own remaining-in chain at the previous round's
    // top and the bounded budget that replaced it for that round.
    let mut chain_gets: Option<(Me, Me)> = None;
    // Finding 215 (#106823884 BCD057CAA9E8, rphatRpwXc selling 136.7844
    // BONSAI for 1899.99940554 USDM; #106823887 the same): strands DIE.
    // rippled's `ActiveStrands` (StrandFlow.h) rebuilds `next_` each
    // iteration only from the strands that produced this iteration (`push`)
    // and the untried remainder behind the winner (`pushRemainingCurToNext`);
    // `activateNext` drops a pending strand whose upper bound misses
    // limitQuality when more than one is pending, and never re-checks a lone
    // one. A strand dropped or run dry is gone for the rest of the crossing.
    // At iteration 6 the bridge's bound missed the limit and only the direct
    // pool ran (single path, 58.81489564576 BONSAI); at iteration 7 that
    // pool's max offer missed too — "All strands dry", 110.686 BONSAI in,
    // 1544.76 USDM out, the rest placed. We re-admitted the bridge from its
    // bound (0.0718211 against the 0.0719918 limit) as the lone strand and
    // sold 14.88771277639 BONSAI more through both pools.
    let mut direct_alive = true;
    let mut bridge_alive = true;
    // Finding 215 (cont.): a round re-run for finding 211 is the SAME rippled
    // iteration — its activation and multiPath stand.
    let mut retry_multi = false;
    // Finding 153: makers drained to zero by a round's fills; the next
    // round's peeks treat their remaining offers as "became unfunded".
    let mut drained_next: Drained = Default::default();
    for _ in 0..512 {
        if done(rem_pays, rem_gets) {
            break;
        }
        amm_used = false;
        pool_bq_blocked = false;
        let drained_prev = std::mem::take(&mut drained_next);
        // Finding 212 (#106823771 C43DE0F7B8DF, rphatRpwXc selling 2099.99
        // USDM for BONSAI with 1352.29801127919 in hand: six bridged fib
        // iterations, then two direct-pool slices, the last exhausting):
        // every strand of a crossing begins with the taker's DirectStep, and
        // rippled bounds its in by `balanceHookIOU` = min(live line,
        // original − Σdebits) on each iteration (finding 197 for the
        // exhausting book fills, finding 208 for the direct walk's pool
        // turns). The seven debits summed through Number sit 3e-13 above the
        // line's sequential adjustments: mainnet's exhausting pool slice is
        // 141.0277204892860 and the line keeps 3e-13 — and the next
        // iteration finds BOTH strands dry, the bound now being zero. We
        // handed the pool the walk's remainder and sold 141.0277204892863,
        // and a round later the bridge sold the dust the bound would have
        // refused. Gross, net of the in-side rate, like the fills.
        // Finding 214 (#106823899 9985C6C67C38, the same offer with
        // 1431.153930007916 USDM): the slice that exhausts the bounded budget
        // debits the taker the GROSS bound verbatim — rippled's in is gross,
        // and finding 118's exhausting book fills already take the remaining
        // gross cap as it stands. Re-grossing the pool's net take-in landed
        // 219.9845725933745 against the bound's …750, and the line kept 1e-12
        // where mainnet keeps 5e-13.
        let mut round_gross_cap: Option<Me> = None;
        // Finding 214 (cont.): the bound is per iteration — rippled's strand
        // keeps its own `remainingIn` and the DirectStep re-reads the line
        // each pass — so the walk's chain continues from what the round
        // actually spent, not from the bound. Persisting the bound at
        // iteration 4 (one unit under the line) left the chain a unit short
        // at the exhausting iteration, where it undercut the deferred bound
        // itself: 219.9845725933745 against mainnet's …750.
        if let Some((chain, bounded)) = chain_gets.take() {
            let spent = me_sub(bounded, rem_gets);
            rem_gets = stamount_signed_add(false, chain, true, spent).1;
        }
        if let (Some(cap), false) = (gets_gross_cap, me_is_zero(rem_gets)) {
            // Finding 243 (#106871187 7866B5998F0C, rLgwudPW86 32.832483 EVR → XAH
            // IoC through the EVR/XAH pool, six fib slices): rippled's
            // `remainingIn` is GROSS-primary — `maxIn − sum(savedIns)` at
            // sixteen digits (StrandFlow) — and the slice that exhausts it
            // debits that remainder verbatim, the net being derived. Re-grossing
            // the NET remainder (13.10356557426634 × 1.002 → …488) sat two ulps
            // above the fold remainder 13.12977270541486, and the taker's EVR
            // line kept …78097 where mainnet keeps …78099. So the round's cap
            // is the fold remainder always, not only when the line binds; the
            // line bound (finding 212) still caps it below.
            // The finding-212 comparison keeps the re-grossed NET chain as its
            // yardstick — that is the figure the deferred line is measured
            // against, and it also sets `rem_gets = bounded` so the exhausting
            // slice's NET is the bounded one (#106823771: the pool takes
            // 141.0277204892860, not the chain's …863). When the line does NOT
            // bind, the round's cap is the gross fold remainder (finding 243);
            // the exhausting slice then debits that and keeps the chain's net.
            let verb_gross = gross_in(fee_rate, rem_gets);
            round_gross_cap = Some(rem_from_fold(cap, &saved_ins));
            let bound_gross = line_bound_gross(sandbox, taker, gets_leg, verb_gross);
            if me_cmp(bound_gross, verb_gross).is_lt() {
                round_gross_cap = Some(bound_gross);
                if std::env::var("DX_AMM").is_ok() {
                    eprintln!("DX_AMM F212 round budget line-bound {verb_gross:?} -> {bound_gross:?}");
                }
                let bounded = match fee_rate {
                    None => bound_gross,
                    Some(r) => mul_ratio(bound_gross, 1_000_000_000, r as u128, false),
                };
                chain_gets = Some((rem_gets, bounded));
                rem_gets = bounded;
                if done(rem_pays, rem_gets) {
                    break;
                }
            }
        }
        // PEEK both sources (no mutation) to pick the better rate within the
        // threshold; only the chosen source is then walked with mutation, so
        // dead-offer cleanup happens exactly where rippled's walk reaches.
        // Each BRIDGE LEG is a BookStep of its own pair, so its book head
        // competes with that pair's pool (fib slice) — #105666830's XAH leg
        // filled from the XAH/XRP pool on mainnet.
        // Once the crossing has EXECUTED a fill, the strand is definitely
        // built and every subsequent stream-step removes the dead offers it
        // passes — rippled reaps them even in an iteration whose liquidity
        // then comes from the AMM. #106093637 1BE79D4A: iter 0 crosses the
        // legB head (rD8V, funded 0.59584264555), iter 1's stream steps over
        // the EXPIRED rsqztuzpo (exp 839271795 ≤ parent close 839271841) and
        // removes it — offer, book page, owner dir and OwnerCount — while
        // the 0.404 fill itself comes from the pool. Our peeks skipped it
        // silently. Before any fill the peeks stay non-mutating: a strand
        // that is never built reaps nothing (#105795013-analog).
        let peek_rm = crossed > 0;
        // Finding 121 (#106733288 9954A265, recurring #106734683): the tip
        // rippled anchors `tryAMM` on is the raw head of the book — the
        // taker's OWN resting offer included; `limitSelfCrossQuality` only
        // removes it when `execOffer` steps onto it afterwards. `live_head`
        // skips self offers (they are never crossed), so peek the raw head
        // first: the first LIVE entry, if it is the taker's (consumed and
        // dead entries are stepped over, a live foreign one ends the peek).
        let raw_self_tip: Option<(u64, Hash256, serde_json::Value)> = {
            let mut found = None;
            // From the ladder's head, not the cursor: `live_head` advanced `di`
            // past this very offer in earlier rounds (#106734683's 73ACA46E,
            // placed by the bot's preceding tx, anchors iteration 4 at 5.1196).
            for (q, okey) in ld.iter() {
                let Some(offer) = json_at(sandbox, okey) else {
                    if std::env::var("DX_RAWTIP").is_ok() {
                        eprintln!("DX_RAWTIP q={q:016x} {} gone", hex::encode(&okey.0[..4]));
                    }
                    continue;
                };
                if std::env::var("DX_RAWTIP").is_ok() {
                    eprintln!(
                        "DX_RAWTIP q={q:016x} {} owner={} exp={:?}",
                        hex::encode(&okey.0[..4]),
                        offer.get("Account").and_then(|v| v.as_str()).map(|a| &a[..8]).unwrap_or("?"),
                        offer.get("Expiration")
                    );
                }
                if offer.get("LedgerEntryType").and_then(|v| v.as_str()) != Some("Offer") {
                    continue;
                }
                if let Some(exp) = offer.get("Expiration").and_then(|v| v.as_u64()) {
                    if exp != 0 && sandbox.base().header.close_time as u64 >= exp {
                        continue;
                    }
                }
                let Some(maker) = offer.get("Account").and_then(|v| v.as_str()).and_then(decode20)
                else { continue };
                if &maker == taker {
                    found = Some((*q, *okey, offer));
                }
                break;
            }
            found
        };
        // Finding 125 (#106735332 F24954BB): rippled ranks the strands on
        // `qualityUpperBound` — `tipOfferQuality`, a `BookTip::step` over the
        // view as it stands when the iteration OPENS: the winning strand's
        // sandbox and every stream's dead offers were applied at the END of
        // the previous iteration (StrandFlow.h `best->sb.apply(sb)` and the
        // `ofrsToRm` `offerDelete` loop), and `BookTip` reads the directory,
        // not the offer — a self-offer, an expired or unfunded one still
        // prices the strand until a stream steps onto it. Our ladder cursor
        // persists only through the mutation walk, so after round 1 emptied
        // 4D9233FD's level (72.486 XAH/RLUSD) it still named it while the
        // live tip was DE6AD7AC at 150; ranked on the stale 72.486 the direct
        // strand beat the bridge's 72.502 and the pass crossed the 150 offer
        // mainnet never touched — rippled's iteration 1 is the bridge,
        // 36.5559691 XAH for the remaining 0.5042040783120998. Read the first
        // entry the sandbox still holds, BEFORE this round's peeks reap what
        // rippled's streams only find inside the iteration.
        let d_book_ub = ld[di.min(ld.len())..]
            .iter()
            .find(|(_, k)| json_at(sandbox, k).is_some())
            .map(|(q, _)| rate_me(*q));
        // Finding 153: the peeks model the PREVIOUS iteration's trailing
        // stream steps, so a maker that iteration drained is "became unfunded".
        // Finding 233: the peeks themselves never reap. rippled removes the
        // dead offers a stream steps past only in a strand it FLOWS this
        // iteration, and a strand is flowed only when its quality upper bound
        // (raw tips and pools, StrandFlow.h `qualityUpperBound < limitQuality
        // => continue`) is inside the limit — a fill on the OTHER strand says
        // nothing about that. The reaping moves below, once the strands this
        // round flows are known.
        let dpeek = live_head(sandbox, &ld, &mut di, taker, pays_leg, gets_leg, false, false, stale, None, Some(&drained_prev), false);
        let apeek = live_head(sandbox, &la, &mut ai, taker, &xrp_leg, gets_leg, false, false, stale, None, Some(&drained_prev), true);
        let bpeek = live_head(sandbox, &lb, &mut bi, taker, pays_leg, &xrp_leg, false, false, stale, None, Some(&drained_prev), true);
        let a_fib = amm_a.as_ref().and_then(|am| {
            crate::tx::amm_swap::fib_slice(sandbox, am, amm_a_init, amm_iters, &xrp_leg, gets_leg)
                .map(|s| (crate::tx::amm_swap::slice_rate(s.0, s.1), s))
        });
        let b_fib = amm_b.as_ref().and_then(|am| {
            crate::tx::amm_swap::fib_slice(sandbox, am, amm_b_init, amm_iters, pays_leg, &xrp_leg)
                .map(|s| (crate::tx::amm_swap::slice_rate(s.0, s.1), s))
        });
        let qa_book = apeek.as_ref().map(|(q, ..)| rate_me(*q));
        let qb_book = bpeek.as_ref().map(|(q, ..)| rate_me(*q));
        // Each leg pool's SPOT quality — `Quality{balances}`, the comparison
        // quality `maxOffer` hands `tip`. Raw in/out off CURRENT balances, no
        // trading fee: `Quality{balances}` applies none.
        let spot_of = |am: Option<&crate::tx::amm_swap::Amm>, out_leg: &Leg, in_leg: &Leg, sandbox: &mut Sandbox| -> Option<Me> {
            let a = am?;
            let (pin, pout) = crate::tx::amm_swap::pool_balances(sandbox, a, out_leg, in_leg);
            if pin.0 == 0 || pout.0 == 0 { return None; }
            Some(me_muldiv(pin, (1u128, 0i32), pout, true))
        };
        let spot_a = spot_of(amm_a.as_ref(), &xrp_leg, gets_leg, sandbox);
        let spot_b = spot_of(amm_b.as_ref(), pays_leg, &xrp_leg, sandbox);
        // The pool wins a leg only when STRICTLY better than the book head.
        let a_use_amm = match (&a_fib, qa_book) {
            (Some((qf, _)), Some(qb)) => me_cmp(*qf, qb).is_lt(),
            (Some(_), None) => true,
            _ => false,
        };
        // F76 — the pool-vs-tip CHOICE is made on the tip's RAW filed quality:
        // `tryAMM(offers.tip().quality())` → `getOffer(view, clobQuality)`
        // bails "higher clob quality" on the feeless spot and, in multi-path,
        // returns no offer when `Quality{amounts} < clobQuality` — the fib
        // slice must strictly beat the tip AS FILED (AMMLiquidity.cpp:78-92,
        // BookStep.cpp:838-869). `ownerPaysTransferFee_` only shows up at
        // EXECUTION (the maker delivers less); rippled never re-ranks on it.
        // #106701467 DAE80780 (FLR/USD, out fee 1.002): the XRP→USD tip is a
        // 2-drop dust offer filed at 7.4074e-10, the pool's fib-0 slice sits
        // at 7.4138e-10; rippled consumes the dust first ("New flow iter 0:
        // 0.000394 → 0.0000049"), we took the pool because the discounted tip
        // (7.4222e-10) looked worse — every later fib index then ran one
        // iteration early, and the pass rippled rejects on limitQuality was
        // accepted here.
        let b_use_amm = match (&b_fib, qb_book) {
            (Some((qf, _)), Some(qb)) => me_cmp(*qf, qb).is_lt(),
            (Some(_), None) => true,
            _ => false,
        };
        // fixAMMv1_1 `qualityThreshold` override (BookStep.cpp:461, 475-481):
        // in SINGLE-path crossing, when the strand's limitQuality is BETTER
        // than a leg's LOB tip — a unit-blind Quality compare, so on bridge
        // legs it contrasts cross-pair rates and drops-inflation decides — the
        // AMM is not anchored to the tip: `getAMMOffer(nullopt)` emits the
        // unbounded curve-priced maxOffer, and `checkQualityThreshold` prunes
        // every CLOB offer by the same compare, so the pool is that leg's ONLY
        // liquidity. C966717C legB receipt: `TRYAMM lob=59555359684 thr=none`
        // — the better-priced 59555 CLOB tip never executes; the pool prices
        // 0.02981 BTC at 1809.549786 XRP and the realised 64107.6 misses
        // limit 64036.19, resting the offer. `qualityThreshold_` is rippled's
        // TRUE limitQuality — our transfer-rate-inflated `threshold_self`.
        // Single-path only ("Multi-path AMM offers work the same as LOB
        // offers"), so the forcing is applied after `multi_now` is known;
        // admission (ub) and candidate selection stay tip-based, exactly as
        // rippled's `qualityUpperBound` does.
        let a_unb_raw = amm_a.is_some()
            && threshold_self != 0
            && apeek.as_ref().is_some_and(|(q, ..)| threshold_self < *q);
        let b_unb_raw = amm_b.is_some()
            && threshold_self != 0
            && bpeek.as_ref().is_some_and(|(q, ..)| threshold_self < *q);
    // An AMM leg does NOT price linearly. `b_out_full/b_in_full` is the ratio of
    // that leg's fib SLICE — on #105912454 leg B the slice is ~26.1M drops while
    // the pass moves 1M — so scaling it down linearly under-delivers and every
    // quality computed from it comes out pessimistic. Reprice the actual amount
    // through the pool instead, which is what rippled's AMMOffer does on
    // execution (swapAssetIn / swapAssetOut), reserving the slice purely for
    // sizing.
    let reprice_b = |use_amm: bool, xrp: Me, lin: Me, sandbox: &Sandbox| -> Me {
        match (use_amm, amm_b.as_ref()) {
            (true, Some(am)) => {
                let (pin, pout) = crate::tx::amm_swap::pool_balances(sandbox, am, pays_leg, &xrp_leg);
                if pin.0 == 0 || pout.0 == 0 {
                    return lin;
                }
                crate::tx::amm_swap::swap_asset_in(pin, pout, xrp, am.tfee, pays_leg.xrp)
            }
            _ => lin,
        }
    };
    // The INVERSES of reprice_a/reprice_b. `AMMOffer::limitIn`/`limitOut` run
    // the conservation function in BOTH directions for a single-path pool, so
    // backing `xrp` out of a clamped leg amount must also go through the pool.
    // Doing that step linearly at the offer's average ratio is what still broke
    // #105940336 after the forward repricing was fixed: at `maxOffer` the
    // average is ~100x off spot, so the reverse map produced an absurd `xrp`.
    let unreprice_b = |use_amm: bool, pays_out: Me, lin: Me, sandbox: &Sandbox| -> Me {
        match (use_amm, amm_b.as_ref()) {
            (true, Some(am)) => {
                let (pin, pout) = crate::tx::amm_swap::pool_balances(sandbox, am, pays_leg, &xrp_leg);
                if pin.0 == 0 || pout.0 == 0 {
                    return lin;
                }
                crate::tx::amm_swap::swap_asset_out(pin, pout, pays_out, am.tfee, xrp_leg.xrp, pays_leg.xrp)
                    .filter(|v| v.0 != 0)
                    .unwrap_or(lin)
            }
            _ => lin,
        }
    };
    let unreprice_a = |use_amm: bool, gets_in: Me, lin: Me, sandbox: &Sandbox| -> Me {
        match (use_amm, amm_a.as_ref()) {
            (true, Some(am)) => {
                let (pin, pout) = crate::tx::amm_swap::pool_balances(sandbox, am, &xrp_leg, gets_leg);
                if pin.0 == 0 || pout.0 == 0 {
                    return lin;
                }
                let v = crate::tx::amm_swap::swap_asset_in(pin, pout, gets_in, am.tfee, xrp_leg.xrp);
                if v.0 == 0 { lin } else { v }
            }
            _ => lin,
        }
    };
    let reprice_a = |use_amm: bool, xrp: Me, lin: Me, sandbox: &Sandbox| -> Me {
        match (use_amm, amm_a.as_ref()) {
            (true, Some(am)) => {
                let (pin, pout) = crate::tx::amm_swap::pool_balances(sandbox, am, &xrp_leg, gets_leg);
                if pin.0 == 0 || pout.0 == 0 {
                    return lin;
                }
                match crate::tx::amm_swap::swap_asset_out(pin, pout, xrp, am.tfee, gets_leg.xrp, xrp_leg.xrp) {
                    Some(v) if v.0 != 0 => v,
                    _ => lin,
                }
            }
            _ => lin,
        }
    };
        let qa = if a_use_amm { a_fib.as_ref().map(|(q, _)| *q) } else { qa_book };
        let qb = if b_use_amm { b_fib.as_ref().map(|(q, _)| *q) } else { qb_book };
        let dq = dpeek.as_ref().map(|(q, ..)| rate_me(*q));
        let bq = match (qa, qb) {
            (Some((am, ae)), Some((bm, be))) => Some(norm16((am * bm, ae + be))),
            _ => None,
        };
        // The bridged strand's UPPER BOUND — a different quantity from `bq`,
        // and it must not reuse it.
        //
        // rippled: "It is important that `qualityUpperBound` is an upper bound
        // on the quality (it is used to ignore strands whose quality cannot
        // meet a minimum threshold). When calculating quality assume no fee is
        // charged, or the estimate will no longer be an upper bound."
        // `adjustQualityWithFees` (BookStep.cpp) therefore returns `ofrQ`
        // UNCHANGED for a CLOB tip and for a multi-path AMM, and even in the
        // single-path AMM case charges only `trIn` — `trOut` is hardcoded to
        // parity because "AMM doesn't pay the transfer fee on the out amount".
        //
        // (Until F76 the CHOICE below discounted the tip by the output
        // transfer rate — "the maker delivers that much less" — which rippled
        // never does: `getOffer` compares the fib slice with the tip as filed.
        // Admission never charged it either: a pessimistic estimate stops
        // being a bound at all.)
        //
        // Measured on #105912454 FE592890B233 against rippled's own FLOWDBG:
        //     rippled ub strand 1  63800.63315852392
        //     ours    bq           63862.84779828923   (discount flipped legB
        //                                               to the pool)
        //     ours    bq_ub        63800.63315852392   <- raw book, matches
        // so we read "no candidate clears the limit" where rippled kept a live
        // bridge strand. `bq` prices; `bq_ub` admits.
        let b_use_amm_ub = match (&b_fib, qb_book) {
            (Some((qf, _)), Some(qbk)) => me_cmp(*qf, qbk).is_lt(),
            (Some(_), None) => true,
            _ => false,
        };
        // A leg's ub contribution under the PREVIOUS iteration's multiPath
        // flag. Multi: the fib offer's own quality (as before). SINGLE-path,
        // the anchored-case admission (#106093637 BDB95F8A): with the
        // qualityThreshold override (unb — the taker's limit beats the leg's
        // book) `getAMMOffer(nullopt)` emits maxOffer, whose quality() is the
        // pool's feeless SPOT — `ub strand 1` 64717.04 = tip 1.06832e-6 ×
        // spot 6.05785e10 in the FLOWDBG receipt — and likewise with no book
        // at all; the pool only participates when spot strictly beats the
        // book (`getOffer` bails "higher clob quality"). WITHOUT the
        // override the anchored offer's quality EQUALS the book's, so the
        // strand admits at its BOOK. (`adjustQualityWithFees` would charge
        // trIn on a single-path AMM tip; every specimen's in-asset is
        // rate-free, so that factor is not modeled — noted, not forgotten.)
        let single_ub = |spot: Option<Me>, book: Option<Me>, unb: bool| -> Option<Me> {
            match (spot, book) {
                (Some(s), Some(bk)) if unb && me_cmp(s, bk).is_lt() => Some(s),
                (Some(s), None) => Some(s),
                (_, bk) => bk,
            }
        };
        // Finding 257 (#106906800 062555D5D965, rMsXVzCug7's tfPassive
        // 0.02472 BTC → 1912.65096 RLUSD bridged through the BTC/XRP and
        // XRP/RLUSD pools): rippled's SINGLE-path bound for a leg whose pool
        // is live is `tip()` = `getOffer(lobQuality)` — the offer
        // `changeSpotPriceQuality` sizes AGAINST the book tip, whose average
        // quality sits between the spot and the tip (finding 99's rule for
        // the direct walk, AMMLiquidity.cpp:184-222) — and only the
        // qualityThreshold override (unb) or an empty book hands it the
        // spot. `single_ub` knew spot and book alone, so leg A here was
        // bounded at its BTC/XRP tip (1.7776e-11 × leg B = 1.3016e-5 against
        // the 1.2944e-5 limit) and the seventh round — both legs pool-served,
        // in 0.004377774539248429 BTC for the last 339.204090452 RLUSD — was
        // never attempted: we placed the remainder mainnet had crossed, and
        // 50 later objects in the ledger cascaded off the phantom offer.
        // A bridge leg's peeked head: (quality, key, offer, maker, gives, wants).
        type LegPeek = Option<(u64, Hash256, serde_json::Value, [u8; 20], Me, Me)>;
        // Finding 288 (#106990975 36B71A8A3816, rMsXVzCug7's tfPassive 0.02447
        // BTC → 1907.06654 RLUSD, bridged through the BTC/XRP and XRP/RLUSD
        // pools): the bound rippled admits a strand on is `BookStep::tip`,
        // and its CLOB half is `BookTip::step` — the FIRST directory entry as
        // it stands, with no expiry or funding test (BookTip.cpp: `succ` →
        // `dirFirst` → `peek`; the "Removing expired offer" step belongs to
        // the OfferStream, which only runs once the strand is flowed). Leg
        // B's raw tip was rGssxjk-style dead wood: E21DCFAF, expired to the
        // second (842747460 against a parent close of 842747460), filed at
        // 7.056046e5 drops/RLUSD, with the live 9059D2A8 behind it at
        // 7.057412e5. rippled bounded the bridge on the expired page
        // (1.28300e-5 BTC/RLUSD, inside the 1.28313e-5 net limit), flowed
        // it, reaped the expired offer in the rev pass, and rejected the
        // realised 1.287848e-5 against the 1.285047e-5 limit — "All strands
        // dry", the offer rests, and the reap stays (offer, its page
        // CFEC8953, the owner-dir entry and one OwnerCount). We bounded on
        // the live head — 1.28321e-5, outside by 0.006% — never flowed the
        // strand, and left all four. The raw tip prices ADMISSION only; the
        // pool-versus-tip choice at execution stays on the live tip
        // (`forEachOffer` asks `offers.tip()`, past the dead ones).
        let raw_tip_q = |sb: &Sandbox, l: &[(u64, Hash256)], i: usize| -> Option<u64> {
            l.iter().skip(i).find_map(|(q, k)| {
                let e = json_at(sb, k)?;
                (e.get("LedgerEntryType").and_then(|v| v.as_str()) == Some("Offer")).then_some(*q)
            })
        };
        let qa_raw = raw_tip_q(sandbox, &la, ai);
        let qb_raw = raw_tip_q(sandbox, &lb, bi);
        let qa_book_raw = qa_raw.map(rate_me).or(qa_book);
        let qb_book_raw = qb_raw.map(rate_me).or(qb_book);
        if std::env::var("DX_BRIDGE").is_ok() {
            eprintln!("DX_RAWTIP qa_raw={qa_raw:?} qb_raw={qb_raw:?} qa_book_raw={qa_book_raw:?} qb_book_raw={qb_book_raw:?} threshold_self={threshold_self:x}");
        }
        let anch_ub = |sb: &Sandbox,
                       am: &Option<crate::tx::amm_swap::Amm>,
                       raw: Option<u64>,
                       out_leg: &Leg, in_leg: &Leg, spot: Option<Me>, book: Option<Me>| -> Option<Me> {
            // `qualityThreshold(lobQuality)` on the raw tip: the taker's limit
            // beating it means no anchor and the unbounded curve offer.
            let unb = am.is_some() && threshold_self != 0 && raw.is_some_and(|q| threshold_self < q);
            match (am, raw) {
                (Some(a), Some(q)) if !(threshold_self != 0 && threshold_self < q) => {
                    crate::tx::amm_swap::anchored_offer_quality(sb, a, out_leg, in_leg, q)
                        .map(rate_me)
                        .or_else(|| single_ub(spot, book, unb))
                }
                _ => single_ub(spot, book, unb),
            }
        };
        let qa_ub = if multi_prev { qa } else { anch_ub(sandbox, &amm_a, qa_raw, &xrp_leg, gets_leg, spot_a, qa_book_raw) };
        let qb_ub = if multi_prev {
            if b_use_amm_ub { b_fib.as_ref().map(|(q, _)| *q) } else { qb_book }
        } else {
            anch_ub(sandbox, &amm_b, qb_raw, pays_leg, &xrp_leg, spot_b, qb_book_raw)
        };
        let bq_ub = match (qa_ub, qb_ub) {
            (Some((am, ae)), Some((bm, be))) => Some(norm16((am * bm, ae + be))),
            _ => None,
        };
        // DX_ULP — is the admission decided by the last digit of the composed
        // upper bound?
        //
        // `norm16` TRUNCATES the product to 16 significant digits. On
        // #105912454 that gives …641 where rippled's `ub strand 1` is …642 —
        // exactly one ulp, and `mul_round16_up` reproduces rippled's value.
        // In me-space (in-per-out) SMALLER is better and `within` admits on
        // `q <= thr`, so truncating makes our bound one ulp MORE OPTIMISTIC:
        // the risk is ADMITTING a strand rippled drops, not dropping one.
        // (The 005ad9a commit note stated that backwards.)
        //
        // Whether rippled systematically rounds this composition up is ONE
        // data point, not a rule — so this detector is direction-agnostic: it
        // fires only where the two roundings give DIFFERENT admission
        // verdicts, i.e. where a ledger could actually decide the question.
        // Nothing is changed on inference; the floor is calibrated by d6f7589.
        if std::env::var("DX_ULP").is_ok() {
            if let (Some((am, ae)), Some((bm, be)), Some(t)) = (qa_ub, qb_ub, thr) {
                let trunc = norm16((am * bm, ae + be));
                let up = mul_round16_up((am, ae), (bm, be));
                if me_cmp(trunc, t).is_le() != me_cmp(up, t).is_le() {
                    eprintln!(
                        "DX_ULP ADMISSION-DECIDED-BY-LAST-DIGIT trunc={trunc:?} up={up:?} \
thr={t:?} admits_trunc={} admits_up={}",
                        me_cmp(trunc, t).is_le(),
                        me_cmp(up, t).is_le()
                    );
                } else if trunc.1 == t.1 {
                    // Near-miss telemetry. A bare "no ledger decides it" is
                    // weak — it cannot distinguish "close, we got lucky" from
                    // "nowhere near". Report the distance to the limit in ulps
                    // of the 16-digit mantissa so the closest approach across a
                    // sweep is a real number.
                    // `DX_ULP=<n>` caps the report at n ulps; any other value
                    // reports every one. Calibration: on #105912454 the bound
                    // sits 3.81e12 ulps from the limit — 0.06% away — so a cap
                    // of a few thousand reports NOTHING and reads as a false
                    // all-clear. Pick the cap from that scale, not from the
                    // size of the rounding error being chased.
                    let ulps = (trunc.0 as i128 - t.0 as i128).abs();
                    let cap = std::env::var("DX_ULP")
                        .ok()
                        .and_then(|v| v.parse::<i128>().ok())
                        .unwrap_or(i128::MAX);
                    if ulps <= cap {
                        eprintln!("DX_ULP NEAR ulps={ulps} trunc={trunc:?} thr={t:?}");
                    }
                }
            }
        }
        // The DIRECT strand's ADMISSION quality — a different question from
        // `dq`, and it must not reuse it. `BookStep::tip` reads the raw book
        // through `BookTip`, which applies NO owner filter, so an offer of the
        // TAKER's own still prices the strand for admission; self-offers are
        // dropped later, inside `forEachOffer`'s `limitSelfCrossQuality`. `dq`
        // comes from `live_head`, which skips them — right for pricing what we
        // can actually trade, wrong here.
        //
        // The ladder entry deliberately keeps pricing this strand after
        // `reap_self_offers_at_head` has deleted the offer: removals are
        // collected as `ofrsToRm` and applied only once the whole flow is
        // done, so within it every strand is still judged against the
        // unmodified view. #105930662 turns on this — rippled takes a SECOND
        // fib slice, which it could not if the reap dropped the direct strand
        // and with it multi-path, and the pass instead ends where the bridge's
        // own composition falls outside the limit.
        let d_tip = {
            // Finding 125: the round-open tip (see `d_book_ub` above), not the
            // ladder at the cursor.
            let book = d_book_ub;
            let pool = amm.as_ref().zip(amm_init.as_ref()).and_then(|(a, init)| {
                crate::tx::amm_swap::fib_slice(sandbox, a, *init, amm_iters, pays_leg, gets_leg)
                    .map(|s| crate::tx::amm_swap::slice_rate(s.0, s.1))
            });
            match (book, pool) {
                (Some(b), Some(p)) => Some(if me_cmp(p, b).is_lt() { p } else { b }),
                (Some(b), None) => Some(b),
                (None, Some(p)) => Some(p),
                (None, None) => None,
            }
        };
        if std::env::var("DX_BRIDGE").is_ok() {
            let hk = |p: &Option<(u64, Hash256, serde_json::Value, [u8; 20], Me, Me)>| {
                p.as_ref().map(|(_, k, ..)| hex::encode_upper(&k.0[..6])).unwrap_or_else(|| "-".to_string())
            };
            let raw_a = la.get(ai).map(|(q, _)| rate_me(*q));
            let raw_b = lb.get(bi).map(|(q, _)| rate_me(*q));
            let rk = |l: &[(u64, Hash256)], i: usize| {
                l.get(i).map(|(_, k)| hex::encode_upper(&k.0[..6])).unwrap_or_else(|| "-".to_string())
            };
            eprintln!(
                "DX_HEADS d={} a={} b={} qa_book={qa_book:?} qb_book={qb_book:?} qa={qa:?} qb={qb:?} a_amm={a_use_amm} b_amm={b_use_amm}",
                hk(&dpeek), hk(&apeek), hk(&bpeek)
            );
            eprintln!(
                "DX_RAWHEADS a={} b={} raw_a={raw_a:?} raw_b={raw_b:?} ai={ai} bi={bi} la={} lb={}",
                rk(&la, ai), rk(&lb, bi), la.len(), lb.len()
            );
        }
        // rippled evaluates `activateNext` (drop strands whose upper bound
        // misses limitQuality) and `setMultiPath(active > 1)` BEFORE the
        // iteration's strand passes — so the FIRST pass already runs
        // single-path when the bridge is out. Carrying last round's verdict
        // (`multi_prev`) made round 1 consume a FIB slice where rippled's
        // iteration 0 anchors at the LOB: #106455042 446DCA57's oracle trace
        // reads "FLOWDBG iter 0 activeStrands 1 multiPath false" with bridge
        // ub 1.351643746978908 (== our bq_ub to the ulp) against
        // limitQuality 1.3436715, and ONE anchored slice
        // 197.6261655980808 → 147.15278879855 at exactly the 1.343 tip.
        // `multi_prev` still shapes the UPPER-BOUND composition at the round
        // top — rippled's qualityUpperBound reads the PREVIOUS iteration's
        // ammContext there, the same one-round lag.
        let thr_admit = (threshold_self != 0 && threshold_self != u64::MAX)
            .then(|| rate_me(threshold_self));
        // Finding 215: `activateNext` — with more than one strand pending, a
        // bound that misses the limit drops the strand for good; a lone
        // pending strand is activated unchecked. `multiPath` is then the
        // count of the activated strands.
        if !pool_unblocked {
            let live_d = direct_alive && !direct_dry;
            let pending = live_d as u8 + bridge_alive as u8;
            if pending == 0 {
                break;
            }
            if pending > 1 {
                if let Some(t) = thr_admit {
                    let w = |q: Option<Me>| q.is_some_and(|v| me_cmp(v, t).is_le());
                    if !w(d_tip) {
                        direct_alive = false;
                    }
                    if !w(bq_ub) {
                        bridge_alive = false;
                    }
                }
            }
        }
        // No limitQuality (a payment): rippled enters with multiPath =
        // `strands.size() > 1`, which a bridged payment satisfies — until a
        // strand dies.
        let multi_now = if pool_unblocked { retry_multi } else { direct_alive && !direct_dry && bridge_alive };
        // The iteration-ENTRY multiPath — rippled's getOffer sees strands
        // BUILT (>1) for iteration 0 and the PREVIOUS iteration's active
        // count after (#106455293's FFI_GETOFFER: multiPath=1 iters=0 while
        // the same round's activeStrands ends 0).
        // Finding 123 (#106734683 208D914F, the F121 bot buying back): rippled
        // sets `multiPath` at the TOP of every iteration from the strands
        // `activateNext` just kept — those whose upper bound still meets
        // limitQuality when more than one is pending (StrandFlow.h
        // ActiveStrands::activateNext). At iteration 4 the bridge's next fib
        // slice misses the limit, only the direct strand survives, and the
        // direct pool's offer is the single-path, limit-sized one
        // (0.003821352718250826 BBRL for 0.000746416288641 RLUSD), which
        // mainnet takes. Carrying the previous round's verdict ran a fib
        // slice there and refused it. Round 0 keeps the built-strand entry
        // (#106455293: multiPath=1 at iters=0 with the round ending empty).
        // Finding 142 (#106742048 7AFAC4E00D8F, r3rhWeE31Jt5 selling 19.73
        // USDC for BTC): iteration 0 is no exception. `flow()` runs
        // `activateNext` at the TOP of every iteration — including the first —
        // and only then `setMultiPath(activeStrands.size() > 1)`; a strand
        // whose upper bound misses limitQuality is dropped before the pools
        // are asked for offers. Here the bridge's bound (8.25e4 USDC/BTC)
        // misses the 8.11e4 limit, one strand survives, and mainnet's direct
        // pool answers SINGLE-path: the limit-sized slice, 0.0201 USDC for
        // 2.48e-7 BTC at exactly the limit quality. We handed round 0 the
        // built-strand entry (`multi_prev`), asked the pool for a Fibonacci
        // slice, refused it as worse than the limit and rested the whole
        // offer. (#106455042 446DCA57's oracle trace already read "iter 0
        // activeStrands 1 multiPath false" with the bridge out.)
        let mp_entry = multi_now;
        // The upper-bound composition lags one round (finding 145).
        let mp_ub = multi_prev;
        bridged_round += 1;
        multi_prev = multi_now;
        // AMM turn: the direct-pair pool competes with the best BOOK rate.
        // Under MULTI-path it offers FIB slices; a SINGLE-path round anchors
        // instead — rippled re-arbitrates every driver iteration
        // (`activateNext` drops strands whose upper bound misses the limit,
        // then `setMultiPath(activeStrands.size() > 1)`, StrandFlow.h:672-674),
        // and single-path `qualityThreshold` returns nullopt whenever the
        // LIMIT is better than the LOB tip (BookStep.cpp:474-481: "The limit
        // out value generates the maximum AMM offer in this case, which
        // matches the quality threshold"), with the lone strand's `limitOut`
        // solving `outFromAvgQ(limitQuality)` (StrandFlow.h:680-686). For the
        // pool that IS a slice anchored AT THE LIMIT; a LOB tip inside the
        // limit anchors at the tip as usual.
        //
        // #106455041 098271FA (full-ledger replay): CNY→XLM, limit 1.34067,
        // bridge upper bound outside it → single-path from rippled's first
        // iteration. Mainnet's CNY/XLM pool fills 29.9838423467 →
        // 22.3648193416 — realized EXACTLY 1.34067 — while our fib slice
        // (q 1.3406974) was refused every round and the pool never crossed.
        // `multi_prev` carries last round's active-strand verdict, so the
        // anchored arm engages one round after the dust CLOB fill drops the
        // tip past the limit — same fills, same final state.
        // Finding 121 (third face, #106734683): rippled steps onto the tip —
        // and removes a self offer there — only when its pass consumed NO
        // pool offer first or consumed one at the tip's own quality; a fib
        // slice at any other quality ends the pass at `*ofrQ !=
        // offer.quality()` before the tip is reached, whether or not that
        // strand wins the round. TRUE when the pool generated an offer this
        // round that the tip's level cannot follow.
        let mut pool_offer_this_round = false;
        if let (Some(a), Some(init)) = (amm, &amm_init) {
            // F78 — the DIRECT strand's pool slice pays the in-issuer's rate like
            // every other in: rippled's BookStep `trIn` grosses the step's in
            // (BookStep.cpp:734-739), and the direct walk's `amm_turn` sites
            // already pass `pay_in_rate`; this controller passed None, so the
            // taker was debited NET. #106701467 DAE80780: 1.257009702543272 FLR
            // debited where mainnet takes 1.260780731650903 (× 1.003).
            let rg_before = rem_gets;
            let rp_before = rem_pays;
            let (rp, rg, used) = if direct_dry || !direct_alive {
                (rem_pays, rem_gets, false)
            } else if !multi_now && threshold != u64::MAX {
                // Anchor from the LIVE direct head (dpeek skips consumed and
                // self offers) — `ld[di]` lags one fill behind and anchored
                // round 2 at the already-consumed dust offer's rate, which
                // sat BELOW the pool's spot and refused the slice.
                // Finding 121 / 120: the anchor is the raw tip — self offer
                // included — whenever it is inside rippled's TRUE threshold
                // (`qualityThreshold(lobQuality)` unanchors the pool only when
                // the tip is worse than the transfer-rate-inflated limit).
                // The specimen's RLUSD/BBRL pool (2.5007/12.874, fee 1000)
                // anchored on the taker's own tip at 0.19612 cannot be moved
                // there (getAMMOfferStartWithTakerPays: pool.out·rate −
                // pool.in/f < 0, "changeSpotPrice calc failed"); anchored on
                // the limit instead, ours sold 0.005170288597693149 BBRL.
                let tip_q = raw_self_tip
                    .as_ref()
                    .map(|(q, ..)| *q)
                    .or(dpeek.as_ref().map(|(q, ..)| *q));
                let (anchor_clob, limit_anchor) = match tip_q {
                    Some(t) if t <= threshold_self => (Some(t), false),
                    _ => (None, true),
                };
                // An anchored offer sits at the tip's own quality, so the pass
                // reaches the tip either way (removal handled below); only an
                // unanchored max offer can end the pass before it.
                pool_offer_this_round = limit_anchor;
                // ADMISSION precedes limitOut, and the pool leg's admission
                // quality is CONTEXT-DEPENDENT (FFI_GETOFFER receipts,
                // AMMLiquidity.cpp):
                //  - multiPath context (strands built > 1 — rippled sets it
                //    BEFORE iteration 0): getOffer emits the FIB slice and
                //    the ub is `Quality{amounts}` — the slice's AVERAGE.
                //    #106455293 4BC56D5F: fib avg 1.350266180729305 >
                //    limitQuality 1.35 → activeStrands 0 → the offer PLACES
                //    (our limit-anchored consume had filled 2.48 XLM).
                //  - single-path (the driver collapsed to one active
                //    strand): the no-clob/override branch emits maxOffer,
                //    whose constructed quality is `Quality{balances}` — the
                //    RAW SPOT (:150-152), NOT the amounts' average.
                //    #106455041 098271FA iter 1: ub 1.336342189754254 =
                //    spot ≤ 1.34067 → admitted → the limitOut-trimmed fill
                //    realizes the limit exactly.
                // `multi_prev` is our carry of rippled's iteration-entry
                // multiPath (the 4ee4288 calibration).
                // Finding 145 (#106742494 3E0D8EB82426, rTeLeproT3 selling
                // 15,000 XAH for RLUSD): the direct pool is consulted in a
                // single-path round only if the DIRECT STRAND survived
                // `activateNext` — whose bound is `d_tip`, composed at the
                // round top with the PREVIOUS iteration's multiPath (the pool's
                // Fibonacci slice at this iteration count when it was multi)
                // and held against rippled's one, fee-inclusive limitQuality.
                // At iteration 6 the 13x slice (883.69 XAH / 12.4666 RLUSD)
                // misses the 70.87 XAH/RLUSD limit, mainnet drops the strand
                // and the bridge's anchored pass sells the remaining 3815.40
                // XAH; we admitted the pool on its single-path SPOT bound
                // against the fee-free rate and took two limit slices first.
                // (#106742048 stays: the seed slice sits inside the fee-
                // inclusive limit there, so the strand is kept and, alone,
                // consumes single-path.)
                let pool_admitted = if limit_anchor {
                    let thr_me = rate_me(threshold_self);
                    let strand_kept = thr_admit.is_some_and(|t| d_tip.is_some_and(|v| me_cmp(v, t).is_le()));
                    if std::env::var("DX_AMM").is_ok() {
                        eprintln!("DX_AMM bridged-single strand_kept={strand_kept} d_tip={d_tip:?} thr_self={thr_me:?} mp_prev_ub={mp_ub}");
                    }
                    // Finding 169a (#106766924 961C38C7, IoC XLM→CNY, iteration 1):
                    // `activateNext`'s bound is `tip()` — the AMM offer when it
                    // beats the LOB tip, else the LOB tip (BookStep.cpp:921-953).
                    // A LOB tip BEYOND the limit does not drop the strand by
                    // itself: qualityThreshold(lob) is then nullopt, getOffer
                    // emits the maxOffer (single path; quality = the feeless
                    // spot) or the Fibonacci slice (multi path), and the strand
                    // lives while THAT bound clears the limit. Here the next
                    // direct offer sat at 0.83737 XLM/CNY against the 0.83724
                    // limit, the pool's spot at 0.83465 — mainnet kept the
                    // strand and the limit-sized pool slice took the taker's
                    // last 5.1288833183 XLM (6.1262472753 CNY); the old gate
                    // dropped it and left the XLM on the taker's line. The
                    // checks below ARE the AMM bound when the pool is the only
                    // live strand. With the BRIDGE alive too, rippled's flow
                    // runs this iteration multi-path: the pool's offer is the
                    // Fibonacci slice, which must clear the limit and beat the
                    // funded tip, and the two strands then compete by quality —
                    // q172 #106742536 7F8370E9 iteration 6: the slice misses
                    // the 0.55772 limit, the bridge alone flows and the pool
                    // stays untouched. That competition is not modelled at
                    // this site, so a LOB tip beyond the limit keeps the old
                    // bridge-first answer whenever the bridge is alive.
                    let bridge_alive = thr_admit.is_some_and(|t| bq_ub.is_some_and(|v| me_cmp(v, t).is_le()));
                    if !strand_kept && bridge_alive {
                        false
                    } else if mp_ub {
                        match crate::tx::amm_swap::fib_slice(
                            sandbox, a, *init, amm_iters, pays_leg, gets_leg,
                        ) {
                            Some((fi, fo)) => {
                                let q = crate::tx::amm_swap::slice_rate(fi, fo);
                                let within_limit = !me_cmp(q, thr_me).is_gt();
                                // getOffer's own gate: a fib slice not
                                // strictly better than the CLOB tip is
                                // withheld (Quality{amounts} < clobQuality).
                                let beats_tip = match dpeek.as_ref().map(|(t, ..)| *t) {
                                    Some(t) => me_cmp(q, rate_me(t)).is_lt(),
                                    None => true,
                                };
                                if std::env::var("DX_AMM").is_ok() {
                                    eprintln!(
                                        "DX_AMM bridged-single fib slice fi={fi:?} fo={fo:?} q={q:?} thr={thr_me:?} within={within_limit} beats_tip={beats_tip} tip={:?} iters={amm_iters}",
                                        dpeek.as_ref().map(|(t, ..)| rate_me(*t))
                                    );
                                }
                                within_limit && beats_tip
                            }
                            None => {
                                if std::env::var("DX_AMM").is_ok() {
                                    eprintln!("DX_AMM bridged-single fib slice NONE iters={amm_iters}");
                                }
                                false
                            }
                        }
                    } else {
                        crate::tx::amm_swap::spot_upper_bound(sandbox, a, pays_leg, gets_leg)
                            <= threshold_self
                    }
                } else {
                    true
                };
                if std::env::var("DX_AMM").is_ok() {
                    eprintln!(
                        "DX_AMM site=bridged-single anchor={anchor_clob:?} limit_anchor={limit_anchor} admitted={pool_admitted} mp={mp_entry} iters={amm_iters} thr={threshold:x}"
                    );
                }
                if !pool_admitted {
                    (rem_pays, rem_gets, false)
                } else {
                crate::tx::amm_swap::consume(
                    sandbox, a, taker, beneficiary, None, round_gross_cap, rem_pays, rem_gets, pays_leg, gets_leg,
                    threshold, threshold_self, sell, anchor_clob, fee_rate, limit_anchor, None,
                )
                }
            } else {
                let best_book_ranked = match (dq, bq) {
                    (Some(d), Some(b)) => Some(if me_cmp(d, b).is_le() { d } else { b }),
                    (Some(d), None) => Some(d),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };
                // Finding 211 (#106823772 BF4C20293858, rphatRpwXc selling
                // 2099.99934297 USDM for 136.7844 BONSAI while its USDM line
                // holds 3e-13; sixteen more of the bot's offers in
                // #106823771…945): ranking the pool's fib slice against the
                // best BOOK rate is `flow()` trying the active strands
                // best-bound first — but a strand that runs and produces
                // NOTHING does not end the iteration; the next active strand
                // runs. The AMM offer itself is gated by ITS OWN book's CLOB
                // tip alone (`AMMLiquidity::getOffer(sb, clobQuality)`,
                // `tryAMM(lobQuality)`). Here the bridge (the better bound)
                // turns the dust into zero drops and is dry; rippled runs the
                // direct USDM/BONSAI pool, sells the 3e-13 for 2e-14 BONSAI —
                // every other balance absorbs that below its last digit — and
                // the offer is "crossed": tesSUCCESS, the USDM line closed at
                // exact zero, nothing placed for want of reserve. Gated on the
                // bridge's quality the pool was refused, nothing crossed, and
                // the reserve gate answered tecINSUF_RESERVE_OFFER; the bot's
                // later offers then found 3e-13 on a line mainnet had emptied.
                // A round whose candidates all fail while the pool was refused
                // only by a rival strand's bound is re-run with the pool
                // admitted by its own tip (see the round's exit).
                let best_book = if pool_unblocked { dq } else { best_book_ranked };
                pool_unblocked = false;
                if std::env::var("DX_AMM").is_ok() {
                    eprintln!("DX_AMM site=bridged best_book={best_book:?}");
                }
                let fib = crate::tx::amm_swap::fib_slice(sandbox, a, *init, amm_iters, pays_leg, gets_leg);
                pool_offer_this_round = fib.is_some();
                pool_bq_blocked = fib.is_some_and(|(s_in, s_out)| {
                    let q = crate::tx::amm_swap::slice_rate(s_in, s_out);
                    // Finding 306 (fuzz #20 off 107009438, 7665065807E8 with
                    // TakerGets doubled — r3rhWeE3's FLR→BTC offer over a
                    // direct pool and a two-leg XRP bridge): at iteration 8
                    // the direct pool's fib slice (1.2377) fell behind the
                    // direct tip — the taker's OWN resting offer at 1.2346 —
                    // and rippled's direct strand ran dry ("Strand found dry
                    // in rev"), was never pushed back, and the lone bridge
                    // then ran single-path (changeSpotPriceQuality on leg A,
                    // 56551.28 FLR for the whole 0.004443 BTC). We spared the
                    // strand as "refused only by the rival's bound" (the
                    // bridge's 1.23459 was also better), re-ran it next
                    // round with the self-offer gone, took a ninth slice, and
                    // stayed multi-path. A pool its OWN tip refuses was not
                    // spared by anyone.
                    !crate::tx::amm_swap::fib_refused_by_own_tip(
                        sandbox, a, d_book_ub, (s_in, s_out), pays_leg, gets_leg, amm_iters,
                    ) && best_book.is_some_and(|b| !me_cmp(q, b).is_lt())
                        && dq.is_none_or(|d| me_cmp(q, d).is_lt())
                        && (threshold == u64::MAX || !me_cmp(q, rate_me(threshold)).is_gt())
                });
                crate::tx::amm_swap::consume_fib(
                    sandbox, a, taker, beneficiary, None, round_gross_cap, rem_pays, rem_gets, pays_leg, gets_leg,
                    threshold, sell, *init, amm_iters, best_book, fee_rate,
                    d_book_ub, // finding 298: the pool's own-book gate
                )
            };
            rem_pays = rp;
            // Finding 213 (#106823807 AE481B5F05C8, rphatRpwXc, the same offer
            // with 1899.99940554 USDM in hand, eight direct-pool fib slices):
            // a crossing's remaining in is an STAmount — rippled's
            // `remainingIn` is an IOUAmount and the DirectStep's bound a line
            // balance, both sixteen digits (finding 118 for the book fills).
            // The pool turn kept the exact difference: after seven slices
            // 684.77358996884592, eight femto-units UNDER the line's
            // 684.7735899688460, so the deferred bound (finding 212) never
            // engaged, the exhausting slice took the exact figure, and the
            // line — debited its sixteen-digit rounding …459 — kept 1e-13
            // where mainnet's slice is the line itself and it closes at zero.
            rem_gets = if used && gets_gross_cap.is_some() {
                stamount_signed_add(false, rg_before, true, me_sub(rg_before, rg)).1
            } else {
                rg
            };
            out_sum = stamount_signed_add(false, out_sum, false, me_sub(rp_before, rp)).1;
            if !me_is_zero(me_sub(rp_before, rp)) {
                saved_outs.push(me_sub(rp_before, rp));
                if threshold != u64::MAX && !pays_leg.xrp {
                    rem_pays = rem_from_fold(entry_pays, &saved_outs); // finding 202
                }
            }
            // Finding 121: after `tryAMM` at this level, `execOffer` steps onto
            // the tip; the taker's own offer there is removed whatever the pool
            // did ("Remove this offer even if no crossing occurs",
            // limitSelfCrossQuality), and a pass that consumed nothing leaves
            // the direct strand dry — no unanchored retry.
            // The removal lands on the pass whose anchored pool attempt yields
            // NOTHING: a pass that consumed the anchored slice leaves the self
            // tip in place to anchor the next one (#106734683: iteration 4
            // takes the 5.1196-anchored 0.000746 RLUSD, iteration 5 finds the
            // spot already there — "changeSpotPrice calc failed" — steps onto
            // the self tip, removes it and goes dry).
            // Finding 158: `execOffer` does not stop at the tip — every
            // consecutive self-offer inside the limit goes with it (the level
            // quality resets after each removal while nothing was attempted).
            if let Some((sq, ..)) = raw_self_tip.as_ref() {
                if !direct_dry && !multi_now && threshold != u64::MAX && *sq <= threshold_self && !used {
                    let removed = reap_self_offers_at_head(sandbox, &ld, 0, taker, threshold_self, stale);
                    if std::env::var("DX_RM").is_ok() {
                        eprintln!("DX_RM SELF-RUN removed={removed} tip_q={sq:016x} thr_self={threshold_self:016x}");
                    }
                    direct_dry = true;
                }
            }
            // Finding 341: the bridged pool's refusals are modelled by finding
            // 306's own rules; drop the direct-walk flag so it cannot leak.
            let _ = crate::tx::amm_swap::take_turn_rejected();
            if used {
                // The slice's GROSS joins the walk's spend (see gets_gross_cap).
                // Finding 336: the slice that EXHAUSTS the round's in is
                // settled at the round's gross cap verbatim (settle_slice's
                // exhaust branch, finding 243) — so that is what rippled's
                // savedIns holds for the iteration, not the re-grossed net.
                // #106871187 7866B5998F0C: re-grossing 13.10356557426634 ×
                // 1.002 lands …488, two ulps over the …486 remainder rippled
                // debited, and the closing fold overshoots TakerGets by 2e-14
                // — a FillOrKill sell mainnet fills, judged tecKILLED.
                let slice_net = me_sub(rg_before, rg);
                let slice_gross = match round_gross_cap {
                    Some(cap) if me_is_zero(rg) => cap,
                    _ => gross_in(fee_rate, slice_net),
                };
                in_gross_spent = stamount_signed_add(false, in_gross_spent, false, slice_gross).1;
                saved_ins.push(slice_gross);
                amm_iters += 1;
                // The flow-wide AMMContext counts this iteration too (F107).
                crate::tx::amm_swap::amm_ctx_walk_iteration();
                crossed += 1;
                if done(rem_pays, rem_gets) {
                    break;
                }
                continue;
            }
            if done(rem_pays, rem_gets) {
                break;
            }
        }
        // The DIRECT strand is always built in offer crossing — "Always invoke
        // flow() with the default path", OfferCreate.cpp:376 — so its BookStep
        // runs whether or not the bridge turns out to be the better source this
        // iteration, and its `execOffer` clears our own offers off the tip
        // before any crossing decision is taken. The peeks above skip
        // self-offers silently, which is right for PRICING (a removed offer
        // never trades) but leaves them sitting in the ledger.
        //
        // #105922825 E2EB1A413C5E: the taker's own 5767DC43 is the tip at
        // 1898.22 RLUSD/ETH, just inside its own 1898.02 limit; the bridge won
        // the iteration, so we priced past it and deleted nothing. Mainnet
        // removes it and its now-empty book page and crosses no value at all.
        // The direct walk in `cross_engine_to` already does this inline, after
        // its own AMM turn.
        // Finding 139 (cont.): that is only true when the direct strand is
        // EXECUTED. `flow()` tries the active strands best-bound first and
        // stops at the first that produces (`best.emplace(…); break;`), so a
        // direct strand sorted behind a winning bridge never runs its
        // BookStep and its self-offers stay (#106738901: 7B23C16BD7DF,
        // 95ED71B7C939, CB12CC10E9DF all survive; we reaped them at every
        // round's opening). The direct candidate's own `live_head` below
        // reaps the tip self-offers the moment that strand runs, whether or
        // not its pass is kept — rippled's `permRmOffer` lands in
        // `ofrsToRm`, "rm bad offers even if the strand fails".
        let _ = &pool_offer_this_round;
        // Choose on what each candidate REALISES, not on its marginal rate.
        // A source's marginal quality prices that source's own slice; the pass
        // moves a different (usually much smaller) amount and prices better.
        // rippled flows EACH strand's actual pass and keeps the best by the
        // quality it realised (StrandFlow `flow()` per strand + BestStrand).
        //
        // #105912454 FE592890B233: marginal dq 63857.53 beats marginal bq
        // 63862.85, so we took the DIRECT strand, whose fill is worse than the
        // 63856.19 limit and gets rejected — crossing nothing. rippled takes
        // the BRIDGE, realising 63847.50, inside the limit. The bridge's
        // realised rate beats its marginal one because leg B's fib slice is
        // ~26.1M drops while the pass moves only 1M.
        //
        // Both estimates come from the non-mutating peeks, mirroring the sizing
        // the execution branches do, so those branches stay untouched.
        let est_direct = dpeek.as_ref().and_then(|(_, _, _, maker, gives0, wants0)| {
            let funded =
                deliverable(sandbox, maker, pays_leg, beneficiary, available(sandbox, maker, pays_leg));
            let m_gives = if me_cmp(funded, *gives0).is_lt() { funded } else { *gives0 };
            let mut give = if !sell && me_cmp(rem_pays, m_gives).is_lt() { rem_pays } else { m_gives };
            let mut pay = me_muldiv(give, *wants0, *gives0, true);
            if me_cmp(pay, rem_gets).is_gt() {
                pay = rem_gets;
                give = me_muldiv(pay, *gives0, *wants0, false);
            }
            if me_is_zero(give) || me_is_zero(pay) { return None; }
            rate_of_me(pay, give)
        });
        let est_bridge = (|| {
            let (a_cap, a_in_f, a_out_f) = if a_use_amm {
                let (_, (s_in, s_out)) = a_fib.as_ref()?;
                (*s_out, *s_in, *s_out)
            } else {
                let (_, _, _, am, ag, aw) = apeek.as_ref()?;
                let funded = available(sandbox, am, &xrp_leg);
                let cap = if me_cmp(funded, *ag).is_lt() { funded } else { *ag };
                (cap, *aw, *ag)
            };
            let (b_cap, b_in_f, b_out_f) = if b_use_amm {
                let (_, (s_in, s_out)) = b_fib.as_ref()?;
                (*s_in, *s_in, *s_out)
            } else {
                let (_, _, _, _, bg, bw) = bpeek.as_ref()?;
                (*bw, *bw, *bg)
            };
            let mut xrp = if me_cmp(a_cap, b_cap).is_lt() { a_cap } else { b_cap };
            let mut gets_in = me_muldiv(xrp, a_in_f, a_out_f, true);
            if me_cmp(gets_in, rem_gets).is_gt() {
                gets_in = rem_gets;
                xrp = me_muldiv(gets_in, a_out_f, a_in_f, false);
            }
            let mut pays_out = reprice_b(b_use_amm, xrp, me_muldiv(xrp, b_out_f, b_in_f, false), sandbox);
            if !sell && me_cmp(pays_out, rem_pays).is_gt() {
                pays_out = rem_pays;
                xrp = me_muldiv(pays_out, b_in_f, b_out_f, true);
                gets_in = reprice_a(a_use_amm, xrp, me_muldiv(xrp, a_in_f, a_out_f, true), sandbox);
            }
            if me_is_zero(gets_in) || me_is_zero(pays_out) { return None; }
            rate_of_me(gets_in, pays_out)
        })();
        // ⛔ DX_SEL REMOVED 2026-08-07 — it had served its purpose and become
        // a trap. It compared rippled's upper-bound model against our
        // then-current estimate-based one; since `03c2cb9` the engine SELECTS
        // by that upper-bound model (see `order` below), so the detector was
        // comparing an abandoned model against the live one and reporting
        // "mismatches" that described nothing. `DX_CAND` (under `DX_BRIDGE`)
        // covers the useful ground: each candidate's realised fill and the
        // judge's verdict.
        //
        // What it established, still true and worth keeping:
        //
        // rippled does NOT keep the best strand by realised quality — the
        // `BestStrand` type name says so and is misleading; it holds the
        // strand that was PICKED, not the winner of a contest.
        // `ActiveStrands::activateNext` sorts candidates by
        // `qualityUpperBound`, best first, and DROPS any whose bound misses
        // limitQuality; the loop walks that order and on `Path rejected by
        // limitQuality` does `continue` — falling through to the NEXT
        // candidate — taking the FIRST survivor (StrandFlow.h:647-722).
        //
        // Measured against rippled's own FLOWDBG bounds on #105912454:
        //
        //     rippled  ub strand 0 (direct) 63857.53          limit 63856.194
        //     rippled  ub strand 1 (bridge) 63800.63315852392
        //     ours     d_tip                63857.53            <- EXACT match
        //     ours     bq                   63862.84779828923   <- WRONG quantity
        //
        // `d_tip` is faithful to `qualityUpperBound`; `bq` was not, because it
        // carried the output-transfer discount. Hence `bq_ub` (`005ad9a`):
        // `bq` prices, `bq_ub` admits.
        // Candidate set and ORDER, per `ActiveStrands::activateNext`: sort by
        // `qualityUpperBound`, BEST FIRST, and drop any strand whose upper
        // bound misses `limitQuality`. Not by estimated realised quality —
        // rippled never ranks strands on what they realise, it ranks on the
        // bound and then lets the pass prove itself (see the loop below).
        let ub_ok = |q: Option<Me>| q.filter(|v| thr.is_none_or(|t| me_cmp(*v, t).is_le()));
        // Finding 205 (#106804746 D1A6CBC75CF3, rBERMc8i2D's tfSell of 2.923 USD
        // for RLUSD while holding 0.0904): the round's admission priced the
        // bridge under multiPath — leg A by its fib slice at the pool's spot
        // (1.3935e-6 USD/drop), leg B by the RLUSD tip — 0.98698 USD/RLUSD,
        // inside the 1.0015 limit. But once that verdict leaves ONE strand,
        // rippled's next `activateNext` re-prices it under multiPath=false —
        // leg A by the pool offer ANCHORED on the USD/XRP tip (67.63 USD →
        // 47865569 drops, 1.4264e-6) — and 1.0103 misses the limit: the
        // trace shows that single-path bound computed twice and no rev pass
        // ("All strands dry"), and the offer rests whole. We executed on the
        // multipath bound and filled the 0.09 USD through both pools. So a
        // bridge admitted by its multipath bound is admitted for execution
        // only if its single-path bound clears the limit too.
        let bq_adm = if mp_ub && !multi_now && bq_ub.is_some() {
            // Finding 288: the single-path bound reads the RAW tip too (see
            // `raw_tip_q` above) — `anch_ub` is that bound.
            let qa_s = anch_ub(sandbox, &amm_a, qa_raw, &xrp_leg, gets_leg, spot_a, qa_book_raw);
            let qb_s = anch_ub(sandbox, &amm_b, qb_raw, pays_leg, &xrp_leg, spot_b, qb_book_raw);
            let bq_s = match (qa_s, qb_s) {
                (Some((am, ae)), Some((bm, be))) => Some(norm16((am * bm, ae + be))),
                _ => None,
            };
            if std::env::var("DX_BRIDGE").is_ok() {
                eprintln!("DX_BRIDGE single-path re-admission qa_s={qa_s:?} qb_s={qb_s:?} bq_s={bq_s:?} thr={thr:?}");
            }
            // rippled composes leg A's in-side transfer rate (`trIn`, the
            // taker redeems its USD into the book) into the bound and judges
            // it against the fee-inflated limitQuality; our legs are priced
            // NET, so the same comparison is net bound against NET limit —
            // 1.000741 against 0.999999 here, not against the inflated 1.0015.
            match bq_s {
                Some(v) if threshold != u64::MAX && me_cmp(v, rate_me(threshold)).is_gt() => None,
                _ => bq_ub,
            }
        } else {
            bq_ub
        };
        if std::env::var("DX_BRIDGE").is_ok() {
            eprintln!(
                "DX_ADMIT d_tip={d_tip:?} ub_ok(d)={:?} direct_dry={direct_dry} direct_alive={direct_alive} bq_adm={bq_adm:?} bq_ub={bq_ub:?} ub_ok(b)={:?} bridge_alive={bridge_alive} thr_admit={thr_admit:?}",
                ub_ok(d_tip), ub_ok(bq_adm)
            );
        }
        let order: &[bool] = match (ub_ok(d_tip).filter(|_| !direct_dry && direct_alive), ub_ok(bq_adm).filter(|_| bridge_alive)) {
            (Some(d), Some(b)) => {
                if me_cmp(d, b).is_le() {
                    &[true, false]
                } else {
                    &[false, true]
                }
            }
            (Some(_), None) => &[true],
            (None, Some(_)) => &[false],
            // Every candidate's upper bound misses the limit: rippled drops
            // them all and the flow ends — "All strands dry".
            (None, None) => break,
        };
        // Finding 233 (#106848589 CE3A4ED69A26): rsPrWzpYp5 buys 1026.35
        // USD.rKiCet8 with RLUSD it only holds 102.7 of. The direct book
        // fills twice; the RLUSD→XRP→USD bridge is never flowed — its upper
        // bound (pool spot 6.9875e5 × leg a) is 1.0110 against a 1.0005
        // limit — yet after the first fill our bridge peeks reaped the
        // EXPIRED raw tip of the XRP/USD leg (rGSooBxy's BB79E605, exp
        // 842198336 ≤ parent close 842198531): offer, book page, owner-dir
        // entry and one OwnerCount unit that mainnet leaves alone, since
        // rippled's stream never stepped there. A strand rippled flows this
        // round DOES reap what its stream passes, even when its liquidity is
        // not taken (#106093637 1BE79D4A) — so reap here for exactly those:
        // a strand this round admits, or one whose RAW tip (dead or not —
        // `BookTip::step` reads the first directory entry as it stands) sits
        // inside the limit, which is what `qualityUpperBound` sees.
        let raw_q = |l: &[(u64, Hash256)], i: usize| l.get(i).map(|(q, _)| rate_me(*q));
        let raw_bridge = match (raw_q(&la, ai), raw_q(&lb, bi)) {
            (Some((am, ae)), Some((bm, be))) => Some(norm16((am * bm, ae + be))),
            _ => None,
        };
        let flows_direct = !direct_dry && direct_alive
            && (order.contains(&true) || ub_ok(raw_q(&ld, di)).is_some());
        let flows_bridge = bridge_alive
            && (order.contains(&false) || ub_ok(raw_bridge).is_some());
        // Finding 275: the gate's reaps now run INSIDE each candidate's
        // attempt (see the loop below) — a "became unfunded" removal lives in
        // the trial's sandbox and is discarded with a rejected trial.
        if peek_rm && std::env::var("DX_BRIDGE").is_ok() {
            eprintln!("DX_BRIDGE F233 reap gate: direct={flows_direct} bridge={flows_bridge} raw_d={:?} raw_bridge={raw_bridge:?}", raw_q(&ld, di));
        }
        // Finding 239 (#106863376 7597883D5031, rHxwV4vsoa tfSell 0.005472
        // BTC.rchGBxcD -> EUR.rhub8VRN, bridged through XRP): the F233 gate
        // above only reaps what a peek's `live_head` lands ON, and only once
        // something has crossed. rippled's REV pass on the flowed strand goes
        // further, and goes there on the FIRST iteration: leg B's BookStep is
        // called with the strand's out request — `4999999999999999e80`, the
        // sell's "largest possible amount", since the terminal DirectStep is
        // non-limiting — so it consumes the head level WHOLE (rGssxjk's
        // D21ABBCA for its entire 9248.15479200975 EUR) and then STEPS,
        // reaping what it passes until the first live offer ends the
        // iteration on a worse level (`*ofrQ != offer.quality()`,
        // BookStep.cpp:719). The forward pass then re-sizes the whole strand
        // to the taker's 0.005472678415921056 BTC — 298797108 drops, 368.263
        // EUR — so D21ABBCA rests partially consumed, but the removals the
        // rev pass made are permanent ("rm bad offers even if the strand
        // fails", StrandFlow.h:698). rMwarjay's D7DDDE09 sat one level behind
        // it, expired since 842221845 against a parent close of 842255710;
        // mainnet took the offer, its book page CA462483 and one OwnerCount,
        // and our fills — byte-exact on both legs — left all three.
        //
        // This is F114's rule applied to the bridge: the direct walk has run
        // `rev_extent_reap` per level since then, and cross_bridged never
        // did. Leg B only. Leg A's rev want is not the strand's — it is
        // whatever leg B's rev pass asked for in XRP — and no specimen has
        // convicted it yet.
        if std::env::var("DX_BRIDGE").is_ok() {
            eprintln!("DX_EST direct={est_direct:?} bridge={est_bridge:?} thr={threshold} order={order:?}");
            eprintln!("DX_BRIDGE dq={dq:?} bq={bq:?} bq_ub={bq_ub:?} thr={thr:?} order={order:?} di={di} ai={ai} bi={bi} ld={} la={} lb={}", ld.len(), la.len(), lb.len());
        }
        // No marginal bail: the realised estimates above already gated this
        // iteration, and the judge below checks what it actually moved.
        // A bridged pass cannot stop at the pool. Off the default path
        // `BookOfferCrossingStep::checkQualityThreshold` (BookStep.cpp:~470,
        // `!defaultPath_ || quality >= qualityThreshold_`) is disabled, so
        // after consuming the AMM offer the step keeps stepping into that
        // leg's CLOB, and StrandFlow judges the pass AS A WHOLE — rejecting
        // and DISCARDING it entirely when the average quality misses
        // limitQuality (StrandFlow.h:717-722). No `limitOut` trim rescues it:
        // that needs a single active strand (:657) and offer crossing always
        // has two. A fib slice is 0.025% of the pool, so any request
        // materially larger than one slice is dominated by that CLOB
        // continuation — the bridge is usable only when its BOOK composition
        // also clears the limit.
        //
        // #105807256 84FD7DC8 sells 3105.662739 BBRL for RLUSD. Leg A's pool
        // (20.898474 XRP / 116.0000692564219 BBRL, fee 1%) quotes 5.60671
        // BBRL/XRP while leg A's BOOK starts at 399.996 — 71x worse. We took
        // six pool slices and crossed 8 objects; mainnet rested all 4 nodes.
        //
        // ⚠ The book-only composition this gate used to test was a MODEL of
        // that pass. Traced 2026-08-04 on #105930662 40FB322EC16C, the model's
        // premise is false: rippled never steps into leg A's CLOB there, and
        // the real rule is narrower and observable.
        //
        // A bridged leg's POOL may price the strand only while MORE THAN ONE
        // strand is still a candidate. `AMMContext::multiPath()` is
        // `activeStrands.size() > 1` (StrandFlow.h:649), re-evaluated every
        // iteration, and it selects which offer `AMMLiquidity::getOffer` hands
        // back (AMMLiquidity.cpp):
        //   multi  — `generateFibSeqOffer`, priced at the POOL's own quality,
        //            so `BookStep::tip` returns the pool whenever it beats the
        //            LOB tip;
        //   single — `changeSpotPriceQuality` matched to the LOB tip, whose
        //            quality EQUALS the LOB's, so `tip`'s
        //            `ammOffer->quality() > lobQuality` is false and the
        //            strand falls back to its BOOK.
        //
        // The second single-path branch, which DOES lift the strand — but at
        // the pool's SPOT quality, not at any amount it would actually trade.
        // `BookOfferCrossingStep::qualityThreshold` (BookStep.cpp:475-480)
        // returns lobQuality only while `qualityThreshold_ <= lobQuality`; when
        // the taker's limit BEATS the leg's book it returns nullopt, and
        // `getAMMOffer(view, nullopt)` yields `maxOffer` — whose AMMOffer is
        // built `AMMOffer(*this, amounts, balances, Quality{balances})`
        // (AMMLiquidity.cpp maxOffer). **Its quality() is the pool's SPOT
        // quality**, while its AMOUNTS drain ~99% of the pool's output side.
        // `tip` compares on quality(), so the pool wins whenever spot beats the
        // book, and being an Amm tip its transfer fee is WAIVED where a Clob
        // tip pays the output issuer's rate (BookStep::qualityUpperBound).
        //
        // ⚠ An AMM offer's COMPARISON quality and its EXECUTION rate are
        // different quantities and this gate wants the first. Measured on
        // #105940336 leg B (pool rQBeAgh, 103807148357 drops /
        // 1.745915504076971 BTC):
        //     spot / quality()   1.681884e-11 BTC/drop   <- what `tip` compares
        //     fib slice          1.681144e-11   (0.025% of the pool)
        //     maxOffer AVERAGE   1.681564e-13   (99% of pool BTC out, 100x)
        // Reading that 100x average as the comparison quality is what made this
        // ledger look unexplainable; the figure itself has been misread by 100x
        // three separate times. Compute, never eyeball.
        //
        // The pool contributes nothing when spot is no better than the book:
        // `getOffer` bails "higher clob quality" on
        // `spotPriceQ <= clobQuality` BEFORE either branch. That is why
        // #105807256 84FD7DC8 stays rejected — its leg B pool is worse than its
        // book, so the strand reads book-only either way.
        //
        // A strand whose `qualityUpperBound` misses limitQuality is dropped
        // from the candidate set — silently, `continue` with no log line, in
        // both `activateNext` and the strand loop (StrandFlow.h:682-690).
        //
        // #105930662 40FB322EC16C is the case that pins this. The taker's OWN
        // offer 991CFC15 is the direct book's tip at 5.1422 BBRL/RLUSD, just
        // inside its own 5.14324 limit, so the direct strand stays a candidate,
        // two strands stay active, and leg A's pool — 72x better than its book
        // — prices the bridge as a fib slice. rippled crosses two slices
        // (0.05836943136803854 BBRL for 0.01135940238 RLUSD) and we crossed
        // nothing: 6 mutations against 13, all 7 missing ones Modified.
        //
        // #105807256 84FD7DC8 is the mirror and stays rejected: its direct book
        // tip 5.11260 misses the 5.11221 limit, so the direct strand is dropped
        // at admission, one strand remains, leg A's pool is throttled to its
        // book — 71x worse — and the bridge is dropped too. Mainnet moves no
        // value and rests all 4 nodes. Its trace is the proof: no `New flow
        // iter` line at all, straight to `All strands dry`.
        // rippled evaluates `setMultiPath(activeStrands.size() > 1)` AFTER
        // `activateNext` filtered the candidates, and `AMMLiquidity::getOffer`
        // picks the slice SHAPE from it.
        // Admission compares fee-free upper bounds against rippled's TRUE
        // limitQuality — the transfer-rate-INFLATED `threshold_self`, not the
        // net `threshold` the realised-side gates use (there trIn's grossing
        // cancels the inflation; at admission nothing grosses, so the
        // inflated limit is what admits fee-bearing strands). 4A13D048
        // (l105887283, BTC.Bitstamp 1.0015): direct-tip 1.5271e-5 admits
        // against 1.5288e-5 but fails the net 1.5265e-5 — rippled's receipt
        // is `activeStrands 2 multiPath true`, AMM anchored, CLOB fills.
        // (multi_now is computed ABOVE the AMM turn now — rippled evaluates
        // activateNext + setMultiPath BEFORE the strand passes of the same
        // iteration, StrandFlow.h:672-674.)
        // The qualityThreshold override is single-path only: force the pool
        // leg now that multiPath is known (see a_unb_raw above).
        // Finding 111 (#106723136 DDE9287F69AF, RLUSD→USDC 172.013 each, no
        // flags): single-path, and a leg whose BOOK tip sits inside the limit
        // while the POOL's spot beats that tip. rippled's `tryAMM(tip)` runs
        // before the tip's own offer: `getOffer(tip)` anchors a pool offer at
        // the tip's quality (changeSpotPriceQuality) and BookStep consumes
        // it first — the trace shows leg A (RLUSD→XRP) filled by the
        // XRP/RLUSD pool's anchored 301.29 RLUSD / 222.98 XRP and the tip
        // 8FD686B8 untouched. We priced the leg by the multi-path fib slice
        // (whose slippage lost to the tip by 1.4e-4), took the tip's offer,
        // and wrote the maker's nodes for the pool's. The anchored slice
        // `slice_of` sizes below caps the leg exactly as rippled's offer
        // does; the tip's own level follows on the NEXT pass, once the pool
        // has been drawn down to it (`spotPriceQ <= clobQuality` → no offer).
        let anchored = |amm: &Option<crate::tx::amm_swap::Amm>,
                        peek: &Option<(u64, Hash256, serde_json::Value, [u8; 20], Me, Me)>,
                        out_leg: &Leg, in_leg: &Leg| -> bool {
            match (amm, peek) {
                (Some(a), Some((q, ..))) => {
                    !(threshold_self != 0 && threshold_self < *q)
                        && crate::tx::amm_swap::anchored_offer_quality(sandbox, a, out_leg, in_leg, *q).is_some()
                }
                _ => false,
            }
        };
        let a_anchored = !multi_now && anchored(&amm_a, &apeek, &xrp_leg, gets_leg);
        let b_anchored = !multi_now && anchored(&amm_b, &bpeek, pays_leg, &xrp_leg);
        // Finding 103 (#106720945 527C1FA56527, tfSell|tfFillOrKill XDC→XRPH):
        // the quality a single-path leg is JUDGED by. rippled's `tip()` hands
        // back the pool offer's own `quality()`: for the anchored offer that
        // is Quality{amounts} — the AVERAGE over the slice that walks the spot
        // up to the tip, far better than the tip when the slice is deep —
        // while `maxOffer` carries Quality{balances}, the feeless spot. q83:
        // leg A's anchored 550,390,143.78 XDC / 466,550,412 drops is 1.1797
        // XDC per drop against a tip of 1.408; composed with leg B's spot the
        // bridge is 11,714 XDC per XRPH inside the 12,378 limit, and rippled
        // fills 30,920,313.975492 XDC → 3084.200478487 XRPH in one pass. We
        // judged the leg at the tip, read 13,986, and killed the offer.
        let anchored_q = |amm: &Option<crate::tx::amm_swap::Amm>,
                          peek: &Option<(u64, Hash256, serde_json::Value, [u8; 20], Me, Me)>,
                          out_leg: &Leg, in_leg: &Leg| -> Option<Me> {
            match (amm, peek) {
                (Some(a), Some((q, ..))) => {
                    crate::tx::amm_swap::anchored_offer_quality(sandbox, a, out_leg, in_leg, *q).map(rate_me)
                }
                _ => None,
            }
        };
        let a_anch_q = a_anchored.then(|| anchored_q(&amm_a, &apeek, &xrp_leg, gets_leg)).flatten();
        let b_anch_q = b_anchored.then(|| anchored_q(&amm_b, &bpeek, pays_leg, &xrp_leg)).flatten();
        if std::env::var("DX_BRIDGE").is_ok() {
            eprintln!("DX_ANCHOR a_anchored={a_anchored} b_anchored={b_anchored} a_unb={a_unb_raw} b_unb={b_unb_raw} multi_now={multi_now}");
        }
        let a_fib_better = a_use_amm;
        let b_fib_better = b_use_amm;
        let a_use_amm = a_use_amm || (!multi_now && (a_unb_raw || a_anchored));
        let b_use_amm = b_use_amm || (!multi_now && (b_unb_raw || b_anchored));
        // (The served-by verdict must be the override-aware one above: on
        // #106873753 the round's fib compare said CLOB, the single-path
        // override said pool — and rippled's narration shows the pool's
        // unbounded maxOffer taking the pass.)
        // Finding 251 — finding 239's leg-B rev extent, back with its reach
        // derived from both specimens. rippled's stream reaps a dead offer
        // only where it LANDS: after a CLOB-served pass it steps on past the
        // consumed run, removing expired/unfunded offers until the first live
        // one (#106863376: D21ABBCA consumed whole, then "Removing expired
        // offer D7DDDE09"). When the POOL serves the pass — `tryAMM` wins the
        // tip comparison — the stream only peeks the CLOB tip's funds and never
        // steps onto the book at all (#106873753 C4FEF57142AA: the XRP/RLUSD
        // pool gave the whole 1910.13728 want; rwnJpjMn's tip was read, not
        // consumed; rLDyWWMiW6's dead EE68DEE8 behind it stayed — finding 244
        // withdrew the extent for reaping it). The pass runs, and reaps, even
        // when the round is then refused (tfPassive: "Path rejected by
        // limitQuality … All strands dry"): rippled keeps the rev pass's
        // removals ("rm bad offers even if the strand fails").
        // ⚠ Under multiPath, a clamped POOL fill is priced at the OFFER'S
        // QUALITY, not re-swapped through the conservation function:
        //     if (ammLiquidity_.multiPath())
        //         return quality().ceilOutStrict(offerAmount, limit, roundUp);
        //     return {swapAssetOut(balances_, limit, tradingFee()), limit};
        // (AMMOffer::limitOut, AMMOffer.cpp; `limitIn` branches the same way).
        // The comment on `unreprice_a` below already said the conservation
        // function runs "for a SINGLE-PATH pool" — the gate was just never
        // applied, so we repriced through the pool on every path.
        //
        // #105802230 EF1642A9 is the specimen: tfIoC, 1000 XAH for 3 RLUSD,
        // autobridged with leg A on a pool and TWO active strands, so
        // `multiPath` is true. rippled's leg-A offer is
        // 1092.406235156812 XAH / 13576137 XRP, and taking 2720349 drops at
        // that offer's own quality is
        //     2720349 * 1092.406235156812 / 13576137 = 218.8933574699931
        // to the digit — its `Total flow: in`. Re-swapping the same 2720349
        // through the pool gives 218.8500354154254, which is 0.0433220545677
        // cheaper and is what we charged.
        let rp_a = |xrp: Me, lin: Me, sandbox: &Sandbox| -> Me {
            if multi_now { lin } else { reprice_a(a_use_amm, xrp, lin, sandbox) }
        };
        let rp_b = |xrp: Me, lin: Me, sandbox: &Sandbox| -> Me {
            if multi_now { lin } else { reprice_b(b_use_amm, xrp, lin, sandbox) }
        };
        let urp_a = |gets_in: Me, lin: Me, sandbox: &Sandbox| -> Me {
            if multi_now { lin } else { unreprice_a(a_use_amm, gets_in, lin, sandbox) }
        };
        let urp_b = |pays_out: Me, lin: Me, sandbox: &Sandbox| -> Me {
            if multi_now { lin } else { unreprice_b(b_use_amm, pays_out, lin, sandbox) }
        };
        // SINGLE PATH takes `maxOffer`, not a fib slice. The UPPER BOUND above
        // keeps the fib slice deliberately — `activateNext` runs BEFORE
        // `setMultiPath`, and one tx traces both shapes: `created 5458/XRP` for
        // the bound, `created 2183017500/XRP` for the pass.
        // Single-path leg fills follow rippled's tryAMM decision tree
        // (BookStep.cpp:461-481): threshold better than the leg's tip ⇒
        // `getAMMOffer(nullopt)` = unbounded maxOffer, the leg's ONLY
        // liquidity (a_unb_raw — the C966717C case); a live tip WITHOUT the
        // override ⇒ the offer is ANCHORED at the tip, and once consumed the
        // next round's strictly-better head test fails and the walk CONTINUES
        // into that leg's CLOB (#106093637 BDB95F8A: mainnet takes the pool
        // slice then the rURtT5MM clip; maxOffer here fed the whole fill
        // through the pool and rested what mainnet crossed); no tip at all ⇒
        // maxOffer.
        let slice_of = |amm: &Option<crate::tx::amm_swap::Amm>, out_leg: &Leg, in_leg: &Leg,
                        tip: Option<u64>, unb: bool, sandbox: &Sandbox|
         -> Option<(Me, (Me, Me))> {
            let am = amm.as_ref()?;
            let s = match (tip, unb) {
                (Some(qb), false) => {
                    crate::tx::amm_swap::anchored_slice(sandbox, am, out_leg, in_leg, qb)?
                }
                _ => crate::tx::amm_swap::max_offer(sandbox, am, out_leg, in_leg)?,
            };
            Some((crate::tx::amm_swap::slice_rate(s.0, s.1), s))
        };
        let a_fill = if multi_now {
            a_fib
        } else {
            slice_of(&amm_a, &xrp_leg, gets_leg, apeek.as_ref().map(|(q, ..)| *q), a_unb_raw, sandbox)
        };
        let b_fill = if multi_now {
            b_fib
        } else {
            slice_of(&amm_b, pays_leg, &xrp_leg, bpeek.as_ref().map(|(q, ..)| *q), b_unb_raw, sandbox)
        };
        // `limitOut` — SIZE THE PASS TO THE LIMIT instead of taking the
        // maximum and then discarding it (StrandFlow.h:357; call site at
        // :655, "Limit only if one strand and limitQuality").
        //
        // A CLOB step's average quality is constant; an AMM's degrades
        // linearly in the output taken. Composing the strand's
        // `QualityFunction` and solving `outFromAvgQ(limitQuality)` gives the
        // output whose AVERAGE quality lands exactly on the taker's limit.
        // Without it `maxOffer` has no cap and we spend nearly the whole
        // request: on #106134431 our 3rd pass was 1905.22 RLUSD against
        // rippled's 20.53, so its realised quality missed and the judge threw
        // the pass away — we rested one offer short of mainnet.
        //
        // Only for a SINGLE active strand: with two, sizing one to the limit
        // would misstate the other's share.
        // Finding 128 (#106735983 92E1A551, #106735988 ED391EC4 — a tfPassive
        // RLUSD→BTC bot): `limitOut` composes each BookStep's quality function
        // from `tip()`, and `tip()` hands back the pool offer ONLY when the
        // offer it would generate beats the book's tip on its own quality —
        // `ammOffer->quality() > lobQuality` (BookStep.cpp `tip`). The
        // single-path forcing above (`b_unb_raw`: the unit-blind
        // `qualityThreshold` makes the pool the leg's only EXECUTED liquidity)
        // is `tryAMM`'s rule, not `tip()`'s. Leg B's unbounded maxOffer —
        // 9934678820119 drops for 1.781794014448948 BTC — is far worse than the
        // 55693 tip, so rippled's tip is the CLOB, the strand's function is
        // constant, `limitOut` leaves the pass at the full 0.02379, the pool
        // then executes first (1326817354 drops → 0.023486064930029) and the
        // pass misses the limit outright: "Path rejected by limitQuality …
        // All strands dry", the offer rests whole. We composed the pool's
        // curve, limited the output to 0.0001645576049539761 BTC and filled
        // exactly at the limit.
        let tip_amm = |fib_better: bool,
                       unb: bool,
                       anch_q: Option<Me>,
                       amm: &Option<crate::tx::amm_swap::Amm>,
                       book: Option<Me>,
                       out_leg: &Leg,
                       in_leg: &Leg,
                       sandbox: &Sandbox|
         -> bool {
            if multi_now {
                return fib_better;
            }
            let Some(am) = amm.as_ref() else { return false };
            let Some(lob) = book else { return true };
            if unb {
                // Finding 141 (#106740670 BEB587B55F6D): the unanchored
                // `maxOffer` carries `Quality{balances}` — the pool's feeless
                // SPOT — as its quality (AMMLiquidity.cpp `maxOffer`:
                // `AMMOffer(*this, {swapAssetOut(balances, out), out},
                // balances, Quality{balances})`), so the tip compare
                // `ammOffer->quality() > lobQuality` is SPOT against the book,
                // not the slice's average. The slice here is 9.9M XRP for
                // 1.78 BTC — 100x worse than the book — and comparing it
                // priced leg B as a fixed-rate book: the strand's quality
                // function went constant, `limitOut` had nothing to size, the
                // full-size pass missed the limit and we rested the whole
                // offer. mainnet: the pool tips leg B, the curve-shaped
                // function sizes the pass to exactly the limit quality
                // (115.85 RLUSD → 0.00142027347946324 BTC), and 1791.19
                // RLUSD rests.
                let (pin, pout) = crate::tx::amm_swap::pool_balances(sandbox, am, out_leg, in_leg);
                if pin.0 == 0 || pout.0 == 0 {
                    return false;
                }
                me_cmp(crate::tx::amm_swap::slice_rate(pin, pout), lob).is_lt()
                    && crate::tx::amm_swap::max_offer(sandbox, am, out_leg, in_leg).is_some()
            } else {
                anch_q.is_some_and(|q| me_cmp(q, lob).is_lt())
            }
        };
        let a_qf_amm = tip_amm(a_fib_better, a_unb_raw, a_anch_q, &amm_a, qa_book, &xrp_leg, gets_leg, sandbox);
        let b_qf_amm = tip_amm(b_fib_better, b_unb_raw, b_anch_q, &amm_b, qb_book, pays_leg, &xrp_leg, sandbox);
        let strand_qf = |sandbox: &Sandbox| -> Option<crate::tx::amm_swap::QualityFn> {
            use crate::tx::amm_swap::{pool_balances, QualityFn};
            let leg = |use_amm: bool, amm: &Option<crate::tx::amm_swap::Amm>,
                       book: Option<Me>, out_leg: &Leg, in_leg: &Leg| -> Option<QualityFn> {
                if use_amm {
                    let am = amm.as_ref()?;
                    let (pin, pout) = pool_balances(sandbox, am, out_leg, in_leg);
                    QualityFn::amm(pin, pout, am.tfee)
                } else {
                    QualityFn::clob(book?)
                }
            };
            // Strand order is source-first: leg A (gets -> XRP), then leg B.
            let leg_a = leg(a_qf_amm, &amm_a, qa_book, &xrp_leg, gets_leg)?;
            // Finding 224: BookStep::getQualityFunc folds the IN-side transfer
            // fee into the first leg's function — adjustQualityWithFees(kQOne,
            // prevStepDir) with the taker's DirectStep redeeming, so trIn is
            // the gets issuer's TransferRate — as a CLOB-like constant
            // combined BEFORE the pool curve (a CLOB tip gets the fee composed
            // into its quality: the same product). #106832069 123A0608ED05
            // (rMsXVzCug7, passive 0.02416 BTC → 1907.43 RLUSD, BTC/XRP pool
            // tfee 19 ∘ XRP/RLUSD pool tfee 205, BTC TransferRate 1.0015):
            // rippled's solve trims the ask to 5.593676743024166 RLUSD and
            // fills it; without the constant we solved 181.010803, sized the
            // pool slice to 33.25 RLUSD, rejected it on quality and placed the
            // whole offer.
            //
            // Finding 270 corrects the CLOB half of that claim. rippled's
            // `BookOfferCrossingStep::adjustQualityWithFees` (BookStep.cpp
            // :512-540) returns the offer quality UNTOUCHED for
            // `OfferType::Clob` — "Offer x-ing does not charge a transfer fee
            // … Single path AMM offer has to factor in the transfer in rate …
            // because single path AMM's offer quality is not constant" — so
            // only a single-path POOL leg carries trIn into the strand's
            // quality function; a book tip enters fee-free, while the
            // limitQuality it is solved against stays the fee-INFLATED one.
            // #106921838 C24060ADA9B9 (rBERMc8i2D, tfSell 24.98085862498086
            // USD.rhub → 24.9808586 USD.rvYA, rhub TransferRate 1.002; leg A
            // the USD.rhub/XRP book at 46.898/34.579208, leg B the XRP/
            // USD.rvYA pool 3464.77/4719.17 fee 220): rippled's fee-free
            // function against the 1.002000001002 limit sizes the pass to
            // 19.07910609351217, the realised rate 1.004004 (= 1.002²) then
            // misses the limit — "Path rejected by limitQuality … All
            // strands dry" — and the offer rests WHOLE. Folding trIn into
            // the book tip solved 9.678916361181241, a pass whose realised
            // rate sat inside the limit, and we crossed it.
            let mut qf = match fee_rate.filter(|_| a_qf_amm).and_then(|r| QualityFn::clob((r as u128, -9))) {
                Some(mut f) => {
                    f.combine(&leg_a);
                    f
                }
                None => leg_a,
            };
            qf.combine(&leg(b_qf_amm, &amm_b, qb_book, pays_leg, &xrp_leg)?);
            Some(qf)
        };
        // `remainingOut` for this pass: a tfSell offer is not bounded by the
        // pays side (rippled sets `deliver` to the max amount); everything
        // else is.
        let rem_out = (!sell).then_some(rem_pays);
        let limited = if multi_now {
            None
        } else {
            thr.and_then(|t| strand_qf(sandbox).and_then(|q| q.out_from_avg_q(t)))
        };
        // `std::min(out, remainingOut)`, plus "a tiny difference could be due
        // to the round off": within 1e-9 relative rippled keeps `remainingOut`
        // so `adjustedRemOut` stays FALSE.
        let (out_cap, adjusted) = match (limited, rem_out) {
            (Some(l), Some(r)) => {
                if me_cmp(l, r).is_ge()
                    || me_is_zero(me_muldiv(me_sub(r, l), (1_000_000_000, 0), r, false))
                {
                    (Some(r), false)
                } else {
                    (Some(l), true)
                }
            }
            (Some(l), None) => (Some(l), true),
            (None, r) => (r, false),
        };
        if std::env::var("DX_BRIDGE").is_ok() {
            eprintln!("DX_LIMITOUT limited={limited:?} rem_out={rem_out:?} cap={out_cap:?} adjusted={adjusted}");
        }
        // Walk the candidates in UPPER-BOUND order, taking the FIRST whose
        // realised fill survives the judge. rippled rejects a pass with
        // `continue` — which advances to the NEXT strand, not out of the loop
        // (StrandFlow.h:647-722) — so the judge and the fall-through are ONE
        // mechanism. Building the judge alone is what failed twice before: it
        // rejects the leading candidate and then crosses nothing.
        let mut filled = false;
        for &want_direct in order {
            let snap = sandbox.snapshot();
            let (rp0, rg0, cr0, di0, ai0, bi0, it0) =
                (rem_pays, rem_gets, crossed, di, ai, bi, amm_iters);
            let (igs0, os0) = (in_gross_spent, out_sum);
            let so0 = saved_outs.len();
            let si0 = saved_ins.len();
            let st0 = stale.len();
            // Finding 275 — the F233 reap gate, scoped to THIS trial. rippled's
            // `FlowOfferStream` deletes a "became unfunded" offer (funds zero
            // now, non-zero in the pristine view) in the STRAND'S sandbox: it
            // stays deleted only if that strand wins the iteration and is
            // applied; a rejected trial's sandbox — removal included — is
            // discarded ("Path rejected by limitQuality"). Only a "found
            // unfunded" offer is `permRmOffer`ed for good, and those keep
            // their place in `stale` for the tail's cleanup. The gate used to
            // run ahead of the candidates' snapshot, so a soft reap made in
            // a trial the judge then rejected survived the rollback.
            // #106914017 43DA5E1B21C5 (rURtT5MM, tfSell 3.833 ETH → RLUSD):
            // rMsXVzCug7's DBABF24D (4427.67 RLUSD) is drained to zero by
            // iteration 1's fill of its sibling; the direct trial of iteration
            // 4 steps over it — "Removing became unfunded offer DBABF24D" —
            // and is rejected on quality. Mainnet keeps the offer and its
            // book page 4327BA72; we deleted both.
            if peek_rm {
                if want_direct && flows_direct {
                    let mut i = di;
                    let _ = live_head(sandbox, &ld, &mut i, taker, pays_leg, gets_leg, false, true, stale, None, Some(&drained_prev), false);
                }
                if !want_direct && flows_bridge {
                    let (mut i, mut j) = (ai, bi);
                    let _ = live_head(sandbox, &la, &mut i, taker, &xrp_leg, gets_leg, false, true, stale, None, Some(&drained_prev), true);
                    let _ = live_head(sandbox, &lb, &mut j, taker, pays_leg, &xrp_leg, false, true, stale, None, Some(&drained_prev), true);
                }
            }
            amm_used = false;
            // (in, out) of this candidate's fill, in the same orientation as
            // `est_direct`/`est_bridge`: gets-side in, pays-side out.
            let mut fee_judged = false;
            let mut fill: Option<(Me, Me)> = None;
            'attempt: {
            if !want_direct {
                if let Some(t) = thr {
                    let within = |q: Option<Me>| q.is_some_and(|v| me_cmp(v, t).is_le());
                    // `activateNext` runs BEFORE `setMultiPath`, so it filters
                    // against the PREVIOUS iteration's flag — true on entry, from
                    // `Flow.cpp:106`'s `strands.size() > 1`. Both candidates are
                    // therefore judged with the pool in play, and the count that
                    // survives is what `setMultiPath` then sees.
                    let multi = multi_now;
                let _ = &within;
                    // Single path: the pool is matched to the book, so the book's
                    // composition IS the strand's quality. A leg with no book at
                    // all then composes nothing — off the default path the step
                    // keeps going into that leg's CLOB and StrandFlow judges the
                    // pass as a whole, and with no CLOB behind the pool there is
                    // nothing for it to clear.
                    //
                    // All 8 protected cases are Flags=65536 exactly (tfPassive),
                    // buy side, IOU<->IOU with no XRP leg, so every one is bridged.
                    // #105813899 44E799C6FF9B: lb=0, and its direct tip 1.895174
                    // misses thr 1.890193, so it is single-path and breaks here.
                    // Single path: each leg's tip is its BOOK, unless the taker's
                    // limit beats that book — then `qualityThreshold` is nullopt,
                    // `maxOffer` is generated, and its quality() is the pool SPOT.
                    // rippled compares the tx-level limit against a LEG's quality
                    // directly (`qualityThreshold_ > lobQuality`), which is
                    // dimensionally odd but is what the code does; in me-space
                    // (in-per-out, smaller is better) that is `thr < leg_book`.
                    //
                    // ⚠ KNOWN GAP (#106093637 BDB95F8A, parked): in the ANCHORED
                    // case rippled's admission also prices a pool-better leg at
                    // the feeless spot (`ub strand 1` 64717.04 = tip 1.06832e-6 ×
                    // spot 6.05785e10 — admitted, fills 12.03 through the
                    // rURtT5MM clip). Loosening ONLY the admission re-broke
                    // #105807256 84FD7DC8's protection: rippled then EXECUTES the
                    // pool capped at the ANCHORED SLICE and continues into the
                    // leg's CLOB, judging the pass whole — our leg execution is
                    // pool-only and unbounded, so admitting fills what mainnet
                    // rests. Fixing it needs the anchored-slice cap + CLOB
                    // continuation per leg — one build, both sites together.
                    // F77 — a leg with NO book offers is still a live leg when a
                    // pool stands behind it: `forEachOffer` falls to
                    // `tryAMM(std::nullopt)` (BookStep.cpp:866-869) and the
                    // single-path `getOffer` emits `maxOffer`, whose quality is
                    // the feeless spot — the leg's upper bound. #106701372
                    // 8BFFFACE (passive RLUSD/BTC): the direct book misses the
                    // limit, the XRP→BTC leg has no offers, and rippled fills
                    // 176.449 RLUSD through offer 7C87A968 + the XRP/BTC pool in
                    // one single-path iteration; we admitted nothing.
                    let single_tip = |book: Option<Me>, spot: Option<Me>, anch: Option<Me>| -> Option<Me> {
                        let Some(b) = book else { return spot };
                        match spot {
                            // `spotPriceQ <= clobQuality` bails "higher clob
                            // quality" first, so the pool must be STRICTLY better.
                            Some(s) if me_cmp(t, b).is_lt() && me_cmp(s, b).is_lt() => Some(s),
                            // Anchored: the offer's own (average) quality — F103.
                            _ => anch.or(Some(b)),
                        }
                    };
                    let admit = if multi {
                        bq
                    } else {
                        match (single_tip(qa_book, spot_a, a_anch_q), single_tip(qb_book, spot_b, b_anch_q)) {
                            (Some(a), Some(b)) => Some(norm16((a.0 * b.0, a.1 + b.1))),
                            _ => None,
                        }
                    };
                    if std::env::var("DX_BRIDGE").is_ok() {
                        eprintln!("DX_ADMIT d_tip={d_tip:?} multi={multi} admit={admit:?} thr={t:?}");
                    }
                    if !within(admit) {
                        break 'attempt;
                    }
                }
                // Finding 292 (#107002363 580C51AC and #106999572 6302A085,
                // rJfVTbJs selling ETH for RLUSD, tfSell|tfImmediateOrCancel,
                // two strands): FlowSortStrands (enabled) makes an iteration
                // flow its admitted strands IN BOUND ORDER and BREAK at the
                // first that succeeds and passes limitQuality
                // (StrandFlow.h: `best.emplace(...); pushRemainingCurToNext(
                // strandIndex + 1); break;`). The strands behind the winner are
                // not flowed that iteration — no rev pass, no stream, nothing
                // reaped. Here the direct ETH/RLUSD strand sorted first
                // (4.0391e-4 against the bridge's 4.0429e-4) and filled the
                // whole 4.039e-6 ETH; rippled's narration has one strand's
                // rev/fwd and six mutations. We ran leg B's rev extent for
                // every admitted bridge BEFORE the candidate loop (finding
                // 251's site) and reaped rfPBiFvF's expired BF0EA46B, its
                // page and an OwnerCount unit — ten mutations. The extent now
                // runs inside the bridge's own attempt, so it happens exactly
                // when rippled flows the bridge: when it sorts first, or when
                // every strand ahead of it failed. Finding 251's semantics are
                // unchanged — a refused bridge still keeps its removals (the
                // rollback re-applies hard stale).
                if flows_bridge && !b_use_amm {
                    if let Some(dj) = lb.get(bi).and_then(|(q, _)| dir_at(&dirs_b, *q)) {
                        if std::env::var("DX_REV").is_ok() {
                            eprintln!("DX_REV extent enter bi={bi} dj={dj} sell={sell} rem_pays={rem_pays:?} crossed={crossed} lb_q={:x}", lb[bi].0);
                        }
                        rev_extent_reap(
                            sandbox, &dirs_b, dj, if sell { None } else { Some(rem_pays) }, None,
                            taker, beneficiary, pays_leg, &xrp_leg, true, &mut oc_b, stale,
                        );
                    }
                }
            }
            if want_direct {
                let Some((q, okey, offer, maker, gives0, wants0)) =
                    live_head(sandbox, &ld, &mut di, taker, pays_leg, gets_leg, true, true, stale, (threshold_self != 0 && threshold_self != u64::MAX).then_some(threshold_self), Some(&drained_next), false)
                else { break 'attempt };
                // Finding 282 (#106983394 34561BC0DC71, rsPrWzpYp5 buying 9862
                // USDC.rcEGREd8 with RLUSD from a 316.5 RLUSD line): the direct
                // strand's REV pass sizes the book by the WANT (finding 114),
                // stepping past rUgWjzwo's head offer — consumed whole at
                // 399.04 USDC in the sandbox — to rDeXHakZ's ECB6743009C2
                // behind it, funded by a zero line: "Removing unfunded offer",
                // a `permRmOffer` that outlives the pass and the taker's funds
                // limit; its emptied page 2A7C2AB29622 goes with it and the
                // owner's count moves. The DirectStep then limits the strand to
                // the 316.5 the taker holds and the fwd pass fills a third of
                // the head. Finding 251 gave this stepping to the bridge's leg
                // B; the direct candidate sized its fill from the head alone
                // and never reached ECB6743009C2 — 8 mutations against
                // mainnet's 12. As for leg B, a pool-served pass does not step
                // onto the book (finding 244/251).
                if !pool_offer_this_round {
                    if let Some(dj) = ld.get(di).and_then(|(q, _)| dir_at(&dirs_d, *q)) {
                        if std::env::var("DX_REV").is_ok() {
                            eprintln!("DX_REV direct extent enter di={di} dj={dj} sell={sell} rem_pays={rem_pays:?} crossed={crossed}");
                        }
                        rev_extent_reap(
                            sandbox, &dirs_d, dj, if sell { None } else { Some(rem_pays) }, None,
                            taker, beneficiary, pays_leg, gets_leg, true, &mut oc_d, stale,
                        );
                    }
                }
                let funded_raw = available(sandbox, &maker, pays_leg);
                let d_orate = maker_out_rate(sandbox, pays_leg, &maker, beneficiary);
                let funded = match d_orate {
                    Some(r) => mul_ratio(funded_raw, 1_000_000_000, r as u128, false),
                    None => funded_raw,
                };
                let m_gives = if me_cmp(funded, gives0).is_lt() { funded } else { gives0 };
                // PRICE A PARTIAL FILL AT THE FILED RATE — the rule `e2a9c99`
                // gave the two bridge legs, which this third fill site inside
                // the same function never got. An offer carries two rates: the
                // one it is FILED under (low 64 bits of `BookDirectory`, a
                // 16-digit mantissa fixed at creation, which `live_head` hands
                // back as element 0 and this site used to discard) and its
                // current `TakerPays / TakerGets`, which drifts every time a
                // residual is re-rounded. rippled prices a PARTIAL fill at the
                // filed rate and a FULL one at the amounts.
                //
                // #105796380 A449F15D, a tfIoC selling RLUSD for BBRL against
                // maker offer 1C91F38A (1050.174129632103 BBRL for
                // 205.7501154775216 RLUSD, filed at 0.19592). The taker's line
                // runs out at 125.383911425968 RLUSD, so the fill is
                // INPUT-limited and the output is re-derived:
                //   filed  125.383911425968 / 0.19592            = 639.9750481113107  <- mainnet
                //   own    x 1050.174129632103/205.7501154775216 = 639.9750481113108  <- ours
                // one last place, reported twice — on the maker's BBRL line and
                // on the TakerGets it leaves behind.
                //
                // `whole` is None when the maker cannot fund the offer outright,
                // because a funding-limited head is a partial fill however much
                // of it trades.
                let whole = me_cmp(funded, gives0).is_ge().then_some(gives0);
                let price = |g: Me| -> Me {
                    if whole.is_none_or(|w| me_cmp(g, w).is_lt()) {
                        mul_round16_up(g, rate_me(q))
                    } else {
                        me_muldiv(g, wants0, gives0, true)
                    }
                };
                // WHICH side binds decides the rounding, exactly as at the
                // walk's fill site: a taker-bound partial is `limitStepOut` →
                // `limitOut(…, roundUp = true)` (BookStep.cpp:675, the ceil
                // above), but a MAKER-FUNDS-bound partial is the funds clamp →
                // `limitOut(…, roundUp = false)` (:790) — `mulRoundStrict` with
                // the Number guard at TowardsZero, a floor at 16 digits. This
                // site ceiled both. #106712068 070969D26A53 (finding 97): the
                // direct head D6259E0B is funded 807.6986554420118 of
                // 807.6986563115758 RLUSD; at the filed 0.9999989990000022 the
                // exact input is 807.697846935659479… — rippled charges
                // …594, we charged …595, and the drift rode into the next
                // maker's fill (220.3553047743405 for mainnet's …406).
                let taker_bound = !sell && me_cmp(rem_pays, m_gives).is_lt();
                let mut give = if taker_bound { rem_pays } else { m_gives };
                let mut pay = if !taker_bound && whole.is_none() {
                    mul_round16_down(give, rate_me(q))
                } else {
                    price(give)
                };
                let mut in_exhausted = false;
                let mut exhaust_gross: Option<Me> = None;
                if me_cmp(pay, rem_gets).is_gt() {
                    pay = rem_gets;
                    // Gross-primary on the exhausting fill (F50/F51): the
                    // remaining gross budget verbatim, its division as net.
                    if let Some(cap) = gets_gross_cap {
                        let verb = rem_from_fold(cap, &saved_ins); // F118: STAmount remainder; F226: sorted-multiset fold
                        if !me_is_zero(verb) {
                            // Finding 197: never more than the taker's line
                            // still holds (balanceHookIOU) — the debit below
                            // takes this same figure.
                            let verb = line_bound_gross(sandbox, taker, gets_leg, verb);
                            pay = match fee_rate {
                                None => verb,
                                Some(r) => mul_ratio(verb, 1_000_000_000, r as u128, false),
                            };
                            exhaust_gross = Some(verb);
                            in_exhausted = true;
                        }
                    }
                    // The clamp IS the partial case, so this always prices off
                    // the page — `a_unprice` takes the filed rate unconditionally
                    // for the same reason.
                    give = me_muldiv(pay, (1u128, 0i32), rate_me(q), false);
                    if me_is_zero(give) {
                        break 'attempt;
                    }
                }
                // Same input transfer fee as leg A — this is the DIRECT head
                // competing inside the bridge, and it spends the taker's gets
                // side too. #105954798 D5887FD7 needs both: it takes one
                // bridged slice and the rest through here, so charging only
                // leg A moved it 4.25e-5 -> 4.18e-5 and no further.
                //
                // Charged as ONE debit of the gross, not a net debit plus a fee
                // adjustment — `move_leg_gross` has the arithmetic.
                let d_gross = match (in_exhausted, gets_gross_cap) {
                    (true, Some(cap)) => exhaust_gross.unwrap_or(rem_from_fold(cap, &saved_ins)), // F197, F226
                    _ => gross_in(fee_rate, pay),
                };
                in_gross_spent = stamount_signed_add(false, in_gross_spent, false, d_gross).1;
                saved_ins.push(d_gross);
                out_sum = stamount_signed_add(false, out_sum, false, give).1;
                let give_gross = owner_gives(d_orate, give, funded, funded_raw);
                settle_fill(sandbox, &okey, &offer, &maker, taker, beneficiary,
                            pays_leg, gets_leg, give, pay, d_gross, give_gross, gives0, wants0);
                if me_is_zero(available(sandbox, &maker, pays_leg)) {
                    drained_next.insert((maker, pays_leg.cur));
                }
                // The taker's RUNNING remainder is an STAmount in rippled, so it
                // re-rounds to 16 digits at EVERY subtraction. `me_sub` is
                // exact, so ours accumulates precision rippled never has and
                // then loses it all at once, truncated, in the final fill.
                //
                // #105923760 3C6A5F07 is the specimen and it replays exactly.
                // A tfPassive 185722760 drops for 199.7244 RLUSD, nine makers;
                // the sixth fill is 0.499999223256619, which pushes the
                // remainder to EIGHTEEN digits:
                //   199.7244 -7.430635 -16.884494 -1.016862 -0.500628 -2.041095
                //     -0.499999223256619 -> 171.350686776743381
                //                        -> STAmount 171.3506867767434
                //     -1.051875          -> 170.2988117767434
                //     -1.489338          -> 168.8094737767434   <- mainnet
                // Ours held 168.809473776743381 and `norm16` TRUNCATED it to
                // 168.8094737767433, leaving the maker's TakerGets one high.
                //
                // Same defect as `offer_residual` (4556384), one level up: that
                // fixed what we STORE, this fixes what we CARRY.
                if std::env::var("DX_FILL").is_ok() {
                    eprintln!("DX_FILL give={give:?} pay={pay:?} rem_pays={rem_pays:?} rem_gets={rem_gets:?}");
                }
                // Finding 173 (#106769838 3F05F579): rippled's remainingOut is
                // an IOUAmount — `remainingOut = out − sum(savedOuts)` in the
                // BookStep and `remainingOut -= best.out` in StrandFlow — so it
                // carries 16 digits, half-even. 499.998999 − 31.85618977563462
                // is 468.1428092243654 to rippled and 468.14280922436538
                // exactly; the second maker's in then priced one ulp apart
                // (…4660 vs …4659). Offer crossing only, as finding 118's
                // in-side fold; a payment keeps finding 81b's exact remainder.
                // (cross_bridged carries no `offer_crossing`; a payment has no limitQuality)
                rem_pays = if threshold != u64::MAX && !pays_leg.xrp {
                    saved_outs.push(give);
                    rem_from_fold(entry_pays, &saved_outs) // finding 202
                } else {
                    me_sub(rem_pays, give)
                };
                // Finding 118: the remaining-in budget is an STAmount (see the
                // gross-cap remainder above) — subtract as rippled does.
                rem_gets = stamount_signed_add(false, rem_gets, true, pay).1;
                if in_exhausted {
                    rem_gets = (0, 0);
                }
                crossed += 1;
                fill = Some((pay, give));
                // Finding 230: when a fully consumed fill leaves the pass
                // wanting, rippled's stream STEPS ON inside the same pass,
                // reaping every dead offer it passes until the next live one
                // (which execOffer's checkQualityThreshold then judges). The
                // next round's peek is read-only, so step here.
                let consumed_now =
                    me_cmp(give, gives0).is_ge() || me_is_zero(available(sandbox, &maker, pays_leg));
                if consumed_now && !done(rem_pays, rem_gets) {
                    let mut dn = di + 1;
                    let _ = live_head(
                        sandbox, &ld, &mut dn, taker, pays_leg, gets_leg, false, true, stale,
                        (threshold_self != 0 && threshold_self != u64::MAX).then_some(threshold_self),
                        Some(&drained_next), false,
                    );
                }
            } else {
                // Resolve each leg's source: book maker offer or that pair's
                // pool fib slice. A-side capacity/rate in (XRP-out, gets-in),
                // B-side in (pays-out, XRP-in).
                // Finding 193: the stream STEPS before the pool's turn —
                // `while (offers.step())` opens BookStep::forEachOffer and
                // `tryAMM(offers.tip().quality())` runs inside it — so the
                // dead offers at a leg's head are reaped ("Removing unfunded
                // offer") even when the pool then takes the whole leg and no
                // CLOB offer is crossed. A pool-served leg used to skip its
                // head entirely. #106804073 729458F452EE (rnCEEqDnCu sells
                // 1000 XAH for 2 RLUSD, tfImmediateOrCancel): the XAH→XRP
                // head is rsvWreRXHt's 983050F6, funded to exactly zero
                // (37.2 XRP against 181 objects); rippled removes it, its
                // page and the owner-directory entry, then the XAH/XRP pool
                // fills the leg. Same fill, four objects short.
                if a_use_amm {
                    let _ = live_head(sandbox, &la, &mut ai, taker, &xrp_leg, gets_leg, false, true, stale, None, Some(&drained_next), true);
                }
                if b_use_amm {
                    let _ = live_head(sandbox, &lb, &mut bi, taker, pays_leg, &xrp_leg, false, true, stale, None, Some(&drained_next), true);
                }
                let a_book = if a_use_amm {
                    None
                } else {
                    match live_head(sandbox, &la, &mut ai, taker, &xrp_leg, gets_leg, true, true, stale, None, Some(&drained_next), true) {
                        Some(h) => Some(h),
                        None => break 'attempt,
                    }
                };
                let b_book = if b_use_amm {
                    None
                } else {
                    match live_head(sandbox, &lb, &mut bi, taker, pays_leg, &xrp_leg, true, true, stale, None, Some(&drained_next), true) {
                        Some(h) => Some(h),
                        None => break 'attempt,
                    }
                };
                // (xrp capacity, gets per that xrp) for leg A.
                //
                // `a_qbook` / `b_qbook` are the offers' filed BookDirectory
                // rates, carried alongside the amounts so a PARTIAL fill can be
                // priced the way rippled prices it — see `a_price` below.
                // Finding 138: a multi-path pool slice is a regular offer to
                // the step — `AMMOffer::limitOut/limitIn` go through
                // `quality().ceilOutStrict/ceilInStrict` (AMMOffer.cpp:82-121),
                // i.e. `mulRoundStrict(limit, rate)` / `divRoundStrict(limit,
                // rate)` on the slice's 16-digit `getRate` quality — NOT the
                // exact in/out ratio. #106739364 B2E8A289F84F iteration 0:
                // 99188 drops × 1.015419366759505e-4 = 10.07174161501417|82
                // → 10.07174161501418 (mainnet); the exact ratio ceils to …419.
                // The rate rides along as a `Me` for pools and books alike.
                // Finding 237 (#106858065 CC531C645642, #106858067 5BF83F3CC55E):
                // rippled's BookStep consumes EVERY live offer at the tip's
                // quality in one pass (`execOffer` keeps going while `ofrQ`
                // matches) and the next leg then prices their COMBINED XRP
                // once. Leg B has grouped its level this way since Finding
                // 137; leg A took one offer per round, handing the leg-B pool
                // one slice per offer instead of one per level. rBERMc8i2D
                // sells 12.5 USD.rvYA for USD.rhub through XRP against
                // rsRdjxq24y's ladder: mainnet's iteration 3 takes three
                // 1.061654 offers (2223825 drops) into ONE slice of the
                // XRP/USD.rhub pool for 3.27145919014, iteration 5 one full
                // and one partial 1.061646 into one slice for 1.38499032306.
                // Our three (and two) rounds sliced the pool anew each time,
                // and the taker's and the pool's USD.rhub lines ended 1.4e-6
                // apart. A single-member level keeps the pre-237 arithmetic
                // exactly.
                let a_group: Vec<(Hash256, serde_json::Value, [u8; 20], Me, Me, Me, bool)> = {
                    let mut g = Vec::new();
                    if let Some(head) = &a_book {
                        let q0 = head.0;
                        let mut members: Vec<(u64, Hash256, serde_json::Value, [u8; 20], Me, Me)> = vec![head.clone()];
                        let mut j = ai + 1;
                        while j < la.len() && la[j].0 == q0 && members.len() < 1000 {
                            let mut jj = j;
                            match live_head(sandbox, &la, &mut jj, taker, &xrp_leg, gets_leg, true, true, stale, None, Some(&drained_next), true) {
                                Some(h) if h.0 == q0 => {
                                    members.push(h);
                                    j = jj + 1;
                                }
                                _ => break,
                            }
                        }
                        for (_, key, offer, maker, gives0, wants0) in members {
                            let funded = available(sandbox, &maker, &xrp_leg);
                            let whole = me_cmp(funded, gives0).is_ge();
                            let cap = if whole { gives0 } else { funded };
                            g.push((key, offer, maker, gives0, wants0, cap, whole));
                        }
                    }
                    g
                };
                let (a_cap_xrp, a_in_full, a_out_full, a_qbook) = match (&a_book, &a_fill) {
                    (Some((q, _, _, amaker, a_gives0, a_wants0)), _) if a_group.len() <= 1 => {
                        let funded = available(sandbox, amaker, &xrp_leg);
                        let a_gives = if me_cmp(funded, *a_gives0).is_lt() { funded } else { *a_gives0 };
                        // Whole-offer only when the maker can actually fund it;
                        // a funding-limited head is a partial fill.
                        let whole = me_cmp(funded, *a_gives0).is_ge().then_some(*a_gives0);
                        (a_gives, *a_wants0, *a_gives0, Some((rate_me(*q), whole)))
                    }
                    (Some((q, ..)), _) => {
                        let r = rate_me(*q);
                        let mut cap = (0u128, 0i32);
                        let mut ins = (0u128, 0i32);
                        for m in &a_group {
                            cap = me_add_xrp(cap, m.5);
                            let in_m = if m.6 { m.4 } else { mul_round16_down(m.5, r) }; // F249: funds cap rounds down
                            ins = stamount_signed_add(false, ins, false, in_m).1;
                        }
                        (cap, ins, cap, Some((r, None)))
                    }
                    (None, Some((sq, (s_in, s_out)))) => (*s_out, *s_in, *s_out, Some((*sq, Some(*s_out)))),
                    (None, None) => break 'attempt,
                };
                // Finding 137: `BookStep::forEachOffer` consumes, in ONE pass,
                // every offer whose quality equals the first offer's
                // (`else if (*ofrQ != offer.quality()) return false;`,
                // BookStep.cpp) — the whole same-quality directory group —
                // and the flow iterates only when the quality changes. Ours
                // took one leg-B offer per iteration, so a ladder of equal-
                // priced XRP/RLUSD offers cost us an iteration each; the
                // pool on leg A advances its Fibonacci slice per ITERATION
                // (`AMMContext::curIters`), so by our iteration 6 the slice
                // had outgrown the CLOB maker's quality and we filled 19.88
                // XAH from the book where mainnet, done in 5 iterations,
                // never left the pool. #106739364 B2E8A289F84F (rnCEEqDn,
                // 1 RLUSD for XAH, IoC — the hot recurring key: every ~15
                // ledgers): iteration 1 takes THREE 68118-drop offers
                // (rMbww9t3 ×2 + rNycYwuF) as one group.
                //
                // The group is the head plus every following live ladder
                // entry filed under the SAME directory quality; each member
                // caps at what its owner can fund (`ownerFunds`, rounded
                // DOWN as `limitOut(…, roundUp = false)` does), the pass's
                // XRP is dealt through the members in order, and the last
                // member takes the partial at the shared filed rate.
                let b_group: Vec<(Hash256, serde_json::Value, [u8; 20], Me, Me, Me, Me, Option<u64>, Me, Me)> = {
                    // (key, offer, maker, gives0, wants0, deliverable, xrp_cap, orate, funded, funded_raw)
                    let mut g = Vec::new();
                    if let Some(head) = &b_book {
                        let q0 = head.0;
                        let mut members: Vec<(u64, Hash256, serde_json::Value, [u8; 20], Me, Me)> = vec![head.clone()];
                        let mut j = bi + 1;
                        while j < lb.len() && lb[j].0 == q0 && members.len() < 1000 {
                            let mut jj = j;
                            match live_head(sandbox, &lb, &mut jj, taker, pays_leg, &xrp_leg, true, true, stale, None, Some(&drained_next), true) {
                                Some(h) if h.0 == q0 => {
                                    members.push(h);
                                    j = jj + 1;
                                }
                                _ => break,
                            }
                        }
                        let rate = rate_me(q0);
                        for (_, key, offer, maker, gives0, wants0) in members {
                            let funded_raw = available(sandbox, &maker, pays_leg);
                            let orate = maker_out_rate(sandbox, pays_leg, &maker, beneficiary);
                            let funded = match orate {
                                Some(r) => mul_ratio(funded_raw, 1_000_000_000, r as u128, false),
                                None => funded_raw,
                            };
                            let (deliverable, xrp_cap) = if me_cmp(funded, gives0).is_lt() {
                                // `ownerGives = funds; ofrAmt = offer.limitOut(ofrAmt,
                                // stpAmt.out, roundUp = false)` — the in floors.
                                let fl = me_muldiv(funded, rate, (1u128, 0i32), false);
                                (funded, (me_rescale(fl, 0, false), 0))
                            } else {
                                (gives0, wants0)
                            };
                            g.push((key, offer, maker, gives0, wants0, deliverable, xrp_cap, orate, funded, funded_raw));
                        }
                    }
                    g
                };
                let (b_cap_xrp, b_in_full, b_out_full, b_qbook) = match (&b_book, &b_fill) {
                    (Some((q, ..)), _) => {
                        let mut cap = (0u128, 0i32);
                        let mut out = (0u128, 0i32);
                        for m in &b_group {
                            cap = me_add_xrp(cap, m.6);
                            out = stamount_signed_add(false, out, false, m.5).1;
                        }
                        (cap, cap, out, Some((rate_me(*q), Some(cap))))
                    }
                    (None, Some((sq, (s_in, s_out)))) => (*s_in, *s_in, *s_out, Some((*sq, Some(*s_in)))),
                    (None, None) => break 'attempt,
                };
                if std::env::var("DX_BRIDGE").is_ok() {
                    eprintln!("DX_CAPS a_cap_xrp={a_cap_xrp:?} a_in_full={a_in_full:?} a_out_full={a_out_full:?} b_cap_xrp={b_cap_xrp:?} b_in_full={b_in_full:?} b_out_full={b_out_full:?} b_n={}", b_group.len());
                }
                // rippled prices a PARTIAL fill at the offer's filed
                // BookDirectory quality, NOT at its current TakerPays/TakerGets
                // ratio — the two drift apart once an offer has been partially
                // consumed and its residual re-rounded. The DIRECT walk has
                // done this since `full_offer` above; the bridge did not.
                //
                // #105770848 F1880BA0 is the specimen, and it is exact. A tfSell
                // OfferCreate bridging XAH -> XRP -> RLUSD; leg A's maker offer
                // 67747F4E is partially consumed, so its own ratio has drifted
                // from the rate it is filed under:
                //   book rate 7.401924500370096e-5 x 881703 = 65.26299037749815  <- mainnet
                //   own ratio 7.40192434033347e-5  x 881703 = 65.26298896645042  <- ours
                // 1.411048e-6 XAH, which DX_VALCHECK reports as a conserved pair
                // on the two XAH trust lines plus the same figure left on the
                // maker's TakerPays.
                //
                // The book rate is only a 16-digit mantissa, so it cannot be
                // recovered from the amounts — it has to be read off the page.
                let a_price = |xrp: Me| -> Me {
                    if a_group.len() <= 1 {
                        return match a_qbook {
                            Some((r, whole)) if whole.is_none_or(|w| me_cmp(xrp, w).is_lt()) => {
                                // Finding 249: at the head's own FUNDS cap this is
                                // rippled's funds branch — `limitOut(ofrAmt, funds,
                                // roundUp = false)` (BookStep.cpp:779-793) rounds the
                                // in DOWN; below the cap the slice is limitStepOut's
                                // roundUp = true. #106891190 4C8DF8AB9B00 (rnCEEqDn,
                                // 1000 XAH → RLUSD IoC): rUtSVn's 1300000-drop head
                                // can fund 1146425; page rate 1.042644145553122e-4 →
                                // 119.53133145657379…, mainnet credits
                                // 119.5313314565737 where we credited …738. The
                                // same rule sizes every group member consumed AT its
                                // funds cap (the `_down(m.5, r)` sites).
                                if whole.is_none() && me_cmp(xrp, a_cap_xrp).is_eq() {
                                    mul_round16_down(xrp, r)
                                } else {
                                    mul_round16_up(xrp, r)
                                }
                            }
                            _ => me_muldiv(xrp, a_in_full, a_out_full, true),
                        };
                    }
                    // F237: whole members cost their own TakerPays, the member
                    // the slice ends in is priced at the level's filed rate.
                    let r = a_qbook.map(|(r, _)| r).unwrap_or((1, 0));
                    let mut rem = xrp;
                    let mut gets = (0u128, 0i32);
                    for m in &a_group {
                        if me_is_zero(rem) {
                            break;
                        }
                        if me_cmp(rem, m.5).is_ge() {
                            let in_m = if m.6 { m.4 } else { mul_round16_down(m.5, r) }; // F249: funds cap rounds down
                            gets = stamount_signed_add(false, gets, false, in_m).1;
                            rem = me_sub(rem, m.5);
                        } else {
                            gets = stamount_signed_add(false, gets, false, mul_round16_up(rem, r)).1;
                            rem = (0, 0);
                        }
                    }
                    gets
                };
                let a_unprice = |gets: Me| -> Me {
                    if a_group.len() <= 1 {
                        return match a_qbook {
                            Some((r, _)) => me_muldiv(gets, (1u128, 0i32), r, false),
                            None => me_muldiv(gets, a_out_full, a_in_full, false),
                        };
                    }
                    let r = a_qbook.map(|(r, _)| r).unwrap_or((1, 0));
                    let mut rem = gets;
                    let mut xrp = (0u128, 0i32);
                    for m in &a_group {
                        if me_is_zero(rem) {
                            break;
                        }
                        let in_m = if m.6 { m.4 } else { mul_round16_down(m.5, r) }; // F249: funds cap rounds down
                        if me_cmp(rem, in_m).is_ge() {
                            xrp = me_add_xrp(xrp, m.5);
                            rem = stamount_signed_add(false, rem, true, in_m).1;
                        } else {
                            xrp = me_add_xrp(xrp, me_muldiv(rem, (1u128, 0i32), r, false));
                            rem = (0, 0);
                        }
                    }
                    xrp
                };
                // Leg-B group walkers: whole members deliver their own
                // amounts (full fill = the offer's own TakerGets), the member
                // the slice ends in takes the partial at the shared filed rate
                // (`ceil_in` floors the out; `ceil_out` ceils the in).
                let b_price = |xrp: Me| -> Me {
                    if b_group.is_empty() {
                        return match b_qbook {
                            Some((r, whole)) if whole.is_none_or(|w| me_cmp(xrp, w).is_lt()) => {
                                me_muldiv(xrp, (1u128, 0i32), r, false)
                            }
                            _ => me_muldiv(xrp, b_out_full, b_in_full, false),
                        };
                    }
                    let r = b_qbook.map(|(r, _)| r).unwrap_or((1, 0));
                    let mut rem = xrp;
                    let mut out = (0u128, 0i32);
                    for m in &b_group {
                        if me_is_zero(rem) {
                            break;
                        }
                        if me_cmp(rem, m.6).is_ge() {
                            out = stamount_signed_add(false, out, false, m.5).1;
                            rem = me_sub(rem, m.6);
                        } else {
                            let part = me_muldiv(rem, (1u128, 0i32), r, false);
                            out = stamount_signed_add(false, out, false, part).1;
                            rem = (0, 0);
                        }
                    }
                    out
                };
                // Finding 268 (#106948593 757F9FE508F5, rnCEEqDn sells 1000
                // XAH for 1 RLUSD tfIoC, bridged through XRP): an OUT-limited
                // leg-B book partial is sized by `limitStepOut` →
                // `TOffer::limitOut` → `Quality::ceilOutStrict` (Offer.h:216-
                // 221, "the ceil_out implementation has some slop in it, which
                // ceil_out_strict removes") — a TRUE ceiling of the exact
                // product to whole drops. `mul_round16_up` is the lossy legacy
                // `mulRound`, which discards everything below the 17th digit
                // before its carry: iteration 1 asks 0.4496277284182357 RLUSD
                // of the 8040098/11 maker, exactly 328641.0000000000013726
                // drops — mainnet pays 328642 (FFI: `accountSendIOU … :
                // 328642/XRP`), the legacy form saw 328641.0000000000 and paid
                // 328641, one drop short on leg B and one drop split the other
                // way between leg A's two makers (F36DCB −1, 778A88 +1) with the
                // XAH lines and 94EC7E's residual following. Iteration 0
                // (402276.9999999999986 → 402277) is unchanged either way.
                let b_unprice = |pays: Me| -> Me {
                    if b_group.is_empty() {
                        return match b_qbook {
                            Some((r, _)) => (mul_round_drops_strict(pays, r, true), 0),
                            None => me_muldiv(pays, b_in_full, b_out_full, true),
                        };
                    }
                    let r = b_qbook.map(|(r, _)| r).unwrap_or((1, 0));
                    let mut rem = pays;
                    let mut xrp = (0u128, 0i32);
                    for m in &b_group {
                        if me_is_zero(rem) {
                            break;
                        }
                        if me_cmp(rem, m.5).is_ge() {
                            xrp = me_add_xrp(xrp, m.6);
                            rem = stamount_signed_add(false, rem, true, m.5).1;
                        } else {
                            xrp = me_add_xrp(xrp, (mul_round_drops_strict(rem, r, true), 0));
                            rem = (0, 0);
                        }
                    }
                    xrp
                };
                let mut xrp = if me_cmp(a_cap_xrp, b_cap_xrp).is_lt() { a_cap_xrp } else { b_cap_xrp };
                // `AMMOffer::limitOut` — for a SINGLE-PATH pool the clamped
                // fill is re-priced through the conservation function,
                // `{swapAssetOut(balances_, limit, fee), limit}`, NOT scaled by
                // the offer's average quality ("The offer quality is increased
                // in this case, but it doesn't matter since there is only one
                // path", AMMOffer.cpp:82-101). `reprice_a` IS that swap.
                //
                // Scaling linearly is harmless for a fib slice, whose average
                // is near spot, and catastrophic for `maxOffer`, whose average
                // is ~100x worse: it inflates `gets_in` until the pass misses
                // the limit and the judge discards it. That is exactly what
                // regressed #105940336 the first time maxOffer was wired in.
                let mut gets_in = rp_a(xrp, a_price(xrp), sandbox);
                // Set when this slice exhausts the gross in-budget: the in is
                // then GROSS-PRIMARY — the remainder verbatim on the debit,
                // its division on the net — exactly rippled's in-limited
                // iteration (F51, #106688646 5524F0F2: gross 4.070530048487853e-6
                // minus iter0's 3.146629230966003e-6 leaves 9.2390081752185e-7,
                // whose net is …911 where our net chain carried …912; the pool
                // then pays 1642 drops, not 1643).
                let mut in_exhausted = false;
                let mut exhaust_gross: Option<Me> = None;
                if me_cmp(gets_in, rem_gets).is_gt() {
                    gets_in = rem_gets;
                    if let Some(cap) = gets_gross_cap {
                        let verb = rem_from_fold(cap, &saved_ins); // F118: STAmount remainder; F226: sorted-multiset fold
                        if !me_is_zero(verb) {
                            // Finding 197: bounded by the taker's line (see
                            // `line_bound_gross`); the debit takes the same figure.
                            let verb = line_bound_gross(sandbox, taker, gets_leg, verb);
                            gets_in = match fee_rate {
                                None => verb,
                                Some(r) => mul_ratio(verb, 1_000_000_000, r as u128, false),
                            };
                            exhaust_gross = Some(verb);
                            in_exhausted = true;
                        }
                    }
                    xrp = urp_a(gets_in, a_unprice(gets_in), sandbox);
                }
                let mut pays_out = rp_b(xrp, b_price(xrp), sandbox);
                // Clamp on the limitOut-adjusted cap. For a tfSell offer
                // `rem_pays` is not a bound, but the limit-sized cap is.
                //
                // An out-side clamp that binds TIGHTER than the in-budget
                // supersedes the in-exhaustion above: the slice is then
                // OUT-limited — rippled's `ceil_out` iteration, whose in is
                // the DERIVED amount, not the remainder — so the budget is
                // not exhausted, whatever the raw offer said before the limit
                // applied. Leaving the flag set floored the pool mid (5253
                // for 5254), skipped the whole-drop reprice and debited the
                // taker's WHOLE remaining 929.66 XAH as the leg-A gross on
                // #106674447 2049BE47 (buys exactly 1.0 RLUSD) the moment F56
                // armed the cap for every fully-funded IOU-in taker: six
                // nodes off, forty ledgers of soak-98 cascade.
                let mut out_clamped = false;
                if let Some(cap) = out_cap {
                    if me_cmp(pays_out, cap).is_gt() {
                        pays_out = cap;
                        xrp = urp_b(pays_out, b_unprice(pays_out), sandbox);
                        gets_in = rp_a(xrp, a_price(xrp), sandbox);
                        out_clamped = true;
                        in_exhausted = false;
                    }
                }
                // A leg-B book maker can only deliver what it HOLDS. Leg A has
                // clamped its maker to `available()` since the bridge was
                // built (`a_gives` above); leg B took the offer's whole
                // TakerPays as capacity and never consulted the maker at all —
                // `live_head` tests funding only for ZERO, so an underfunded
                // maker passed straight through at full size.
                //
                // #106146362 75511674AD58: `rwnJpjMn18m7xd` holds
                // 0.64751384169623 RLUSD and rests TWO offers against it —
                // F5B677B8C8 for 9.328507 and 66B29DEB for 12.735909. We drove
                // the whole 1 RLUSD through F5B677B8C8 and wrote its owner's
                // trust line to **-0.35248615830377**: a non-issuer minting
                // 0.35 RLUSD it never had. rippled's iteration 0 delivers
                // exactly 0.64751384169623 — the balance to the last digit.
                //
                // Clamping here rather than in `b_cap_xrp` above lands the fill
                // ON the funded amount instead of on whatever the XRP-side
                // conversion rounds to, and it reuses the same re-derivation
                // the `out_cap` clamp does. The loop then re-enters, `live_head`
                // finds the maker at zero and reaps BOTH offers — which is
                // rippled's `Removing became unfunded offer 66B29DEB` — and
                // walks on to the next maker's offer for the remainder.
                // Finding 137: leg-B funding is capped per group member above
                // (`ownerFunds`, floored in), so the slice never exceeds what
                // the makers hold; a funds-bound member's XRP is already whole.
                let b_funds_bound = false;
                // DX_XRP: the bridged mid-leg is XRP and has to land on whole
                // drops. Every value-divergent BRIDGED crossing found so far
                // carries the same ±1-drop footprint, so measure whether this
                // truncation is the one throwing it away — before touching it.
                if std::env::var("DX_XRP").is_ok() {
                    let trunc = (me_rescale(xrp, 0, false), 0);
                    let up = (me_rescale(xrp, 0, true), 0);
                    eprintln!(
                        "DX_XRP xrp_exact={xrp:?} trunc={trunc:?} ceil={up:?} fractional={}",
                        me_cmp(trunc, up).is_lt(),
                    );
                }
                // Whole drops for the mid-leg. The ceil is the calibrated
                // default — a BOOK maker charges for the whole drop
                // (#105663160 below), and an OUT-limited pass sizes by
                // `ceil_out`, which rounds the in side UP for pool legs too
                // (#106674447 2049BE47 buys exactly 1.0 RLUSD; flooring its
                // pool mid broke six nodes and win98). ONLY the IN-EXHAUSTED
                // pool slice floors: rippled's in-limited fwd rounds the swap
                // output DOWN and the pool keeps the fraction (F51,
                // #106688646: 1642 drops for the …911 net, where the ceil
                // said 1643 and pulled a phantom drop out of the pool).
                //
                // F62 (#106696774 12AF1556, the 183B@108 family — XAH→RLUSD
                // tfIoC through the XRP bridge, hot key 61C1E7D1): when the
                // leg-B BOOK maker's FUNDS are the binding limit, rippled's
                // BookStep::forEachOffer sizes the offer with
                // `limitOut(ofrAmt, stpAmt.out, /*roundUp*/ false)` — "we can
                // prevent order book blocking by (strictly) rounding down the
                // ceil_out() result" (fixReducedOffersV1, BookStep.cpp:822-829)
                // — so its in, the mid-leg XRP, FLOORS: 0.32275 RLUSD of funds
                // at 348573/0.47025 is 239238.59 drops, and mainnet pays the
                // maker 239238 (FFI trace: `accountSendIOU … : 239238/XRP`);
                // the ceil paid 239239 and bought one drop's worth of XAH more
                // on leg A (…327795253 for …424787519). The remaining-out clamp
                // (`limitStepOut`, :705-708) keeps roundUp=true — the 2049BE47
                // calibration above stands.
                // #106708835 74C9F462 (finding 93): the SAME floor applies to a
                // BOOK leg A when the slice exhausts the taker's in — rippled's
                // forward pass is `limitStepIn` → `ceilInStrict(…, roundUp =
                // false)` → `divRoundStrict(limit, rate, XRP, false)` for any
                // offer type (BookStep.cpp limitStepIn, fixReducedOffersV2).
                // 100 EUR into the EUR/XRP maker at 86946030.x drops: mainnet
                // pays 86946030 (FFI: `accountSendIOU … : 86946030/XRP`); the
                // ceil paid 86946031 and bought 5.4e-10 ETH more from the pool.
                let mut xrp = (me_rescale(xrp, 0, !(in_exhausted || b_funds_bound)), 0);
                // ...and REPRICE leg A for it. `gets_in` above was computed
                // from the FRACTIONAL xrp; rounding the mid-leg up to whole
                // drops without redoing that leaves leg A buying a whole drop
                // and paying for a fraction less of one.
                //
                // That stale price is the entire residual left after the ceil
                // landed. On #105663160 893234589E652228 the leg A offer
                // A8B6AE1A99 is 14939.63236543909 XAH for 210947609 drops, so
                // 277768 drops cost 19.67195467422096 XAH — mainnet's number.
                // We wrote 19.67191855819117, which is what 277767.49 drops
                // cost. All four bridged residuals are exactly this, short by
                // 0.51, 0.65, 0.71 and 0.98 drops' worth: the fraction the
                // rescale rounded away.
                let gets_in = if in_exhausted {
                    // Gross-primary: rippled charges the whole remaining in
                    // however the drop rounding lands — its in-limited
                    // iteration's `in` is the remainder verbatim.
                    gets_in
                } else {
                    let repriced = rp_a(xrp, a_price(xrp), sandbox);
                    // The earlier clamp to `rem_gets` still binds — a sub-drop
                    // reprice must not push the pass past what the taker has.
                    if me_cmp(repriced, rem_gets).is_gt() {
                        // Finding 272 — the whole drop the OUT side ceiled to
                        // costs more than the taker has left, so rippled's
                        // FORWARD pass is in-limited and leg A yields
                        // `floor(in / rate)` drops (F93's `limitStepIn` →
                        // `ceilInStrict(…, roundUp = false)`; a pool's
                        // `swapAssetIn` output rounds down the same way).
                        // Clamping `gets_in` to the remainder while keeping
                        // the ceiled drop bought a drop the taker could not
                        // pay for. #106913721 50CED920F580 (r3rhWeE3, buys
                        // 8.5129e-11 ETH with 1.8895e-7 EUR, both legs pools):
                        // the out side ceils 0.157 drops to ONE; forward,
                        // 1.8895e-7 EUR is 0.158 drops → 0 → "Non-limiting
                        // step found dry" — the bridge is DRY and rippled
                        // fills through the direct EUR/ETH pool for
                        // 1.879821157782992e-7 EUR. We charged the whole
                        // 1.8895e-7 for one bridged drop.
                        let fwd = (me_rescale(urp_a(rem_gets, a_unprice(rem_gets), sandbox), 0, false), 0);
                        if std::env::var("DX_BRIDGE").is_ok() {
                            eprintln!("DX_BRIDGE F272 in-limited forward: ceiled xrp={xrp:?} costs {repriced:?} > rem_gets={rem_gets:?}; forward floor={fwd:?}");
                        }
                        if me_is_zero(fwd) {
                            break 'attempt;
                        }
                        xrp = fwd;
                        pays_out = rp_b(xrp, b_price(xrp), sandbox);
                        rem_gets
                    } else {
                        repriced
                    }
                };
                // The IN-EXHAUSTED slice's leg B consumes the WHOLE-drop mid,
                // not the fractional value it was first priced from (F51's
                // rider on #106688646: 1642 drops at the filed rate is
                // 0.002271007836142991 where the fractional 1642.578… priced
                // 0.002271807732519948). Scoped to the exhausting slice: an
                // out-side clamp fixed `pays_out` canonically, and every
                // other pass keeps its calibrated pre-F51 pricing.
                if in_exhausted && !out_clamped {
                    pays_out = rp_b(xrp, b_price(xrp), sandbox);
                }
                if std::env::var("DX_BRIDGE").is_ok() {
                    eprintln!("DX_BRIDGE slice xrp={xrp:?} gets_in={gets_in:?} pays_out={pays_out:?} a_amm={a_use_amm} b_amm={b_use_amm} rem_g={rem_gets:?} rem_p={rem_pays:?}");
                }
                if me_is_zero(xrp) || me_is_zero(gets_in) || me_is_zero(pays_out) {
                    break 'attempt;
                }
                // Leg A: taker sells gets for XRP (XRP rides in-flight via the
                // taker and nets out of their mutation set). The taker pays the
                // input transfer fee on top of what leg A's maker received and
                // the issuer destroys it — as ONE debit of the gross, per
                // `move_leg_gross`. An exhausting slice debits the remaining
                // gross budget VERBATIM (F51) — re-grossing its divided net
                // can land an ulp off the remainder.
                // F237: the leg-A members this slice takes, in book order —
                // every whole member at its own amounts, the member the slice
                // ends in with the residual of the slice's in (rippled's
                // `limitStepIn` on the last offer of the pass).
                let a_plan: Vec<(usize, Me, Me)> = if a_group.len() >= 2 {
                    let r = a_qbook.map(|(r, _)| r).unwrap_or((1, 0));
                    let mut rem = xrp;
                    let mut dealt = (0u128, 0i32);
                    let mut dealt_gross = (0u128, 0i32);
                    let mut plan = Vec::new();
                    let n = a_group.len();
                    for (idx, m) in a_group.iter().enumerate() {
                        if me_is_zero(rem) {
                            break;
                        }
                        let take = if me_cmp(rem, m.5).is_ge() { m.5 } else { rem };
                        let ends_here = me_cmp(rem, m.5).is_le() || idx + 1 == n;
                        let in_m = if ends_here {
                            // An exhausting pass ends in an offer whose in is
                            // what is LEFT of the gross budget after the whole
                            // members' own gross, divided back to net —
                            // rippled's `limitStepIn` on that offer — not the
                            // round's rounded net total less the others.
                            // #106858065 iteration 5: 1.35111711772478 −
                            // 1.063238469 = 0.28787871772478 gross →
                            // 0.2874474775085172 net; the total-first route
                            // lands on …170.
                            let exhausting = in_exhausted && exhaust_gross.is_some();
                            if exhausting {
                                let (neg, left_g) = stamount_signed_add(false, exhaust_gross.unwrap_or((0, 0)), true, dealt_gross);
                                let lg = if neg { (0, 0) } else { left_g };
                                match fee_rate {
                                    None => lg,
                                    Some(fr) => mul_ratio(lg, 1_000_000_000, fr as u128, false),
                                }
                            } else if m.6 && me_cmp(take, m.5).is_ge() {
                                m.4
                            } else {
                                // Finding 250 (#106891330 9C0074184E52 and #106891531
                                // B8703A147B03 — rnCEEqDn's XAH→XRP→RLUSD IoC sells): an
                                // OUT-limited pass ends in `limitStepOut`, so the ending
                                // member's in is ITS OWN ceil_out at the page rate
                                // (457838 drops → 47.74616748357495), and the pass's in is
                                // the sixteen-digit FOLD of the members (…8685 → …868):
                                // the fold's lost digit is the TAKER's, never the maker's.
                                // Handing the ending member `total − Σprev` moved that
                                // digit onto the maker's line and the offer's TakerPays —
                                // one ulp down on zz301 (fold rounded down), one ulp up on
                                // zz302 (fold rounded up). The members' fold below is the
                                // pass's in either way.
                                mul_round16_up(take, r)
                            }
                        } else if m.6 {
                            m.4
                        } else {
                            mul_round16_down(m.5, r) // F249: funds cap rounds down
                        };
                        plan.push((idx, take, in_m));
                        dealt = stamount_signed_add(false, dealt, false, in_m).1;
                        dealt_gross = stamount_signed_add(false, dealt_gross, false, gross_in(fee_rate, in_m)).1;
                        rem = me_sub(rem, take);
                    }
                    plan
                } else {
                    Vec::new()
                };
                // The round's net in is what the members actually cost.
                let gets_in = if a_plan.is_empty() {
                    gets_in
                } else {
                    let mut t = (0u128, 0i32);
                    for (_, _, in_m) in &a_plan {
                        t = stamount_signed_add(false, t, false, *in_m).1;
                    }
                    t
                };
                let a_gross = match (in_exhausted, gets_gross_cap) {
                    (true, Some(cap)) => exhaust_gross.unwrap_or(rem_from_fold(cap, &saved_ins)), // F197, F226
                    // F237: the pass's in is the fold of each member's own
                    // gross (`stpAmt.in = mulRatio(ofrAmt.in, rate, up)`).
                    _ if !a_plan.is_empty() => {
                        let mut t = (0u128, 0i32);
                        for (_, _, in_m) in &a_plan {
                            t = stamount_signed_add(false, t, false, gross_in(fee_rate, *in_m)).1;
                        }
                        t
                    }
                    _ => gross_in(fee_rate, gets_in),
                };
                in_gross_spent = stamount_signed_add(false, in_gross_spent, false, a_gross).1;
                saved_ins.push(a_gross);
                out_sum = stamount_signed_add(false, out_sum, false, pays_out).1;
                match (&a_book, &a_fill) {
                    (Some((_, akey, aoffer, amaker, a_gives0, a_wants0)), _) if a_plan.is_empty() => {
                        if std::env::var("DX_WALK").is_ok() {
                            eprintln!("DX_FILL legA book okey={} maker={} in={gets_in:?} out={xrp:?} gives0={a_gives0:?} wants0={a_wants0:?}",
                                hex::encode(akey.0), hex::encode(amaker));
                        }
                        settle_fill(sandbox, akey, aoffer, amaker, taker, taker,
                                    &xrp_leg, gets_leg, xrp, gets_in, a_gross, xrp, *a_gives0, *a_wants0);
                        if me_is_zero(available(sandbox, amaker, &xrp_leg)) {
                            drained_next.insert((*amaker, xrp_leg.cur));
                        }
                    }
                    (Some(_), _) => {
                        let mut dealt_gross = (0u128, 0i32);
                        let last = a_plan.len() - 1;
                        let n = a_group.len();
                        // Finding 250, the taker's side: rippled debits the taker ONCE
                        // per iteration — the DirectStep before the book is asked for
                        // the pass's folded `stpAmt.in` (narration: `DirectStepI::rev
                        // outReq 152.8730837417868`, one directSendNoFeeIOU) — while
                        // every maker is credited its own `ofrAmt.in`. Debiting the
                        // taker member by member rounds its line at each step:
                        // 99904.37463029779 − 105.1269162582119 − 47.74616748357495
                        // lands on …601 where the single fold debit lands on …600
                        // (#106891330). A member that IS the taker keeps the old
                        // per-member path (`move_leg_gross` skips sender == receiver).
                        let fold_debit = !gets_leg.xrp
                            && !a_plan.iter().any(|(i, _, _)| a_group[*i].2 == *taker);
                        for (pi, (idx, take, in_m)) in a_plan.iter().enumerate() {
                            let (akey, aoffer, amaker, a_gives0, a_wants0, ..) = &a_group[*idx];
                            let gross_m = if pi == last {
                                let (neg, left) = stamount_signed_add(false, a_gross, true, dealt_gross);
                                if !neg && !me_is_zero(left) { left } else { gross_in(fee_rate, *in_m) }
                            } else {
                                gross_in(fee_rate, *in_m)
                            };
                            if std::env::var("DX_WALK").is_ok() {
                                eprintln!("DX_FILL legA book okey={} maker={} in={in_m:?} out={take:?} gross={gross_m:?} fold_debit={fold_debit} gives0={a_gives0:?} wants0={a_wants0:?} member={idx}/{n}",
                                    hex::encode(akey.0), hex::encode(amaker));
                            }
                            // A zero pay_gross credits the maker and leaves the taker
                            // alone (`move_leg_gross`: gross ≠ net, gross zero).
                            settle_fill(sandbox, akey, aoffer, amaker, taker, taker,
                                        &xrp_leg, gets_leg, *take, *in_m,
                                        if fold_debit { (0, 0) } else { gross_m },
                                        *take, *a_gives0, *a_wants0);
                            if me_is_zero(available(sandbox, amaker, &xrp_leg)) {
                                drained_next.insert((*amaker, xrp_leg.cur));
                            }
                            dealt_gross = stamount_signed_add(false, dealt_gross, false, gross_m).1;
                        }
                        if fold_debit && !me_is_zero(a_gross) && !passthrough(taker, gets_leg, PassRole::In) {
                            line_adjust(sandbox, taker, gets_leg, a_gross, false);
                        }
                    }
                    (None, Some(_)) => {
                        if std::env::var("DX_AMM").is_ok() {
                            eprintln!(
                                "DX_AMM legA slice settle gets_in={gets_in:?} a_gross={a_gross:?} xrp={xrp:?} in_exhausted={in_exhausted} exhaust_gross={exhaust_gross:?} saved_ins={saved_ins:?} taker_avail={:?}",
                                available(sandbox, taker, gets_leg)
                            );
                        }
                        crate::tx::amm_swap::apply_slice(
                            sandbox, amm_a.as_ref().unwrap(), taker, taker, &xrp_leg, gets_leg, gets_in, a_gross, xrp,
                        );
                        amm_used = true;
                    }
                    _ => break 'attempt,
                }
                // Leg B: taker sells that XRP for the pays side. Its input is
                // the XRP middle, which carries no issuer rate.
                match (&b_book, &b_fill) {
                    (Some(_), _) => {
                        // Finding 137: deal the pass's XRP through the same-
                        // quality group in directory order; the totals equal
                        // `b_price(xrp)` by construction (same walk).
                        let r = b_qbook.map(|(r, _)| r).unwrap_or((1, 0));
                        let mut rem = xrp;
                        let mut dealt_out = (0u128, 0i32);
                        let n = b_group.len();
                        for (idx, m) in b_group.iter().enumerate() {
                            if me_is_zero(rem) {
                                break;
                            }
                            let (bkey, boffer, bmaker, b_gives0, b_wants0, deliverable, xrp_cap, orate, funded, funded_raw) = m;
                            let take = if me_cmp(rem, *xrp_cap).is_ge() { *xrp_cap } else { rem };
                            // The member the slice ENDS in delivers the
                            // slice's remaining out: `pays_out` already
                            // carries the pass's rounding — floor(in / rate)
                            // when the XRP was primary (`ceil_in`), the out
                            // limit itself when the out was (`limitStepOut`
                            // keeps `limit` as the out and derives the in).
                            let ends_here = me_cmp(rem, *xrp_cap).is_le() || idx + 1 == n;
                            let out_m = if ends_here {
                                let left = me_sub(pays_out, dealt_out);
                                if me_cmp(left, (0, 0)).is_gt() { left } else { *deliverable }
                            } else {
                                *deliverable
                            };
                            let _ = r;
                            if me_is_zero(take) || me_is_zero(out_m) {
                                break;
                            }
                            if std::env::var("DX_WALK").is_ok() {
                                eprintln!("DX_FILL legB book okey={} maker={} in={take:?} out={out_m:?} gives0={b_gives0:?} wants0={b_wants0:?} member={idx}/{n}",
                                    hex::encode(bkey.0), hex::encode(bmaker));
                            }
                            if bmaker != taker {
                                fee_judged = true;
                            }
                            let b_give_gross = owner_gives(*orate, out_m, *funded, *funded_raw);
                            settle_fill(sandbox, bkey, boffer, bmaker, taker, beneficiary,
                                        pays_leg, &xrp_leg, out_m, take, take, b_give_gross, *b_gives0, *b_wants0);
                            if me_is_zero(available(sandbox, bmaker, pays_leg)) {
                                drained_next.insert((*bmaker, pays_leg.cur));
                            }
                            dealt_out = stamount_signed_add(false, dealt_out, false, out_m).1;
                            rem = me_sub(rem, take);
                        }
                    }
                    (None, Some(_)) => {
                        crate::tx::amm_swap::apply_slice(
                            sandbox, amm_b.as_ref().unwrap(), taker, beneficiary, pays_leg, &xrp_leg, xrp, xrp, pays_out,
                        );
                        amm_used = true;
                    }
                    _ => break 'attempt,
                }
                rem_gets = stamount_signed_add(false, rem_gets, true, gets_in).1;
                // finding 173 (bridged leg): a crossing's remainingOut is a
                // 16-digit IOUAmount (#106781871 825A156A: 1.84386153980520|36
                // → the maker's last give is 0.528031539805204, not …2036).
                rem_pays = if threshold != u64::MAX && !pays_leg.xrp {
                    saved_outs.push(pays_out);
                    rem_from_fold(entry_pays, &saved_outs) // finding 202
                } else {
                    me_sub(rem_pays, pays_out)
                };
                if in_exhausted {
                    // The gross budget is spent; the net chain's leftover is
                    // division dust rippled never sees (see the walk's rule).
                    rem_gets = (0, 0);
                }
                crossed += 1;
                fill = Some((gets_in, pays_out));
                // One bump per ITERATION, however many of the two legs the pools
                // carried — `ammContext.update()` is `if (ammUsed_) ++ammIters_`.
                if amm_used {
                    amm_iters += 1;
                    // The flow-wide AMMContext counts this iteration too (F107).
                    crate::tx::amm_swap::amm_ctx_walk_iteration();
                }
            }
            }
            // The judge — `q < limitQuality` rejects the pass outright.
            // rippled rejects when `q < limitQuality` UNLESS `limitOut`
            // actually reduced the output and the miss is within 1e-7
            // relative — "limitOut() finds output to generate exact requested
            // limitQuality. But the actual limit quality might be slightly off
            // due to the round off" (StrandFlow.h:714-718). The tolerance is
            // GATED on `adjustedRemOut`: an unadjusted pass is judged exactly,
            // which is what keeps #106137477 resting on its 1.3e-5 miss.
            let jthr = if fee_judged { thr_judge } else { threshold };
            let accepted = match fill {
                None => false,
                Some((gin, pout)) => {
                    jthr == u64::MAX
                        || rate_of_me(gin, pout).is_some_and(|q| {
                            q <= jthr
                                || (adjusted && {
                                    // `withinRelativeDistance(q, limitQuality, 1e-7)`
                                    // (AMMHelpers.h:112-121):
                                    //   ((min.rate() - max.rate()) / min.rate()) < dist
                                    // A HIGHER Quality is better while `rate()` is its
                                    // inverse, so `min` quality is the LARGER rate — the
                                    // worse one, which here is the realised `q`. The
                                    // denominator is therefore the larger rate, not the
                                    // threshold, and the comparison is STRICTLY less.
                                    let (a, b) = (rate_me(q), rate_me(jthr));
                                    me_cmp(
                                        me_muldiv(me_sub(a, b), (10_000_000, 0), a, false),
                                        (1, 0),
                                    )
                                    .is_lt()
                                })
                        })
                }
            };
            if std::env::var("DX_BRIDGE").is_ok() {
                eprintln!("DX_CAND want_direct={want_direct} fill={fill:?} accepted={accepted}");
            }
            if accepted {
                filled = true;
                break;
            }
            // Finding 215: a strand that ran and produced nothing is not
            // pushed to the next iteration — dead. The direct strand is
            // spared when its pool was refused only by a rival's bound
            // (finding 211 re-runs the round with it admitted).
            if want_direct {
                if !pool_bq_blocked {
                    direct_alive = false;
                }
            } else {
                bridge_alive = false;
            }
            // DX_RM — hunt the known `ofrsToRm` deviation.
            //
            // rippled banks a failed strand's offer removals: `setUnion(ofrsToRm,
            // f.ofrsToRm)` runs BEFORE the `!f.success` check, commented "rm bad
            // offers even if the strand fails" (StrandFlow.h:717-722). Our
            // rollback undoes them, resurrecting an offer rippled would have
            // deleted. Report any attempt whose rejection discards a removal, so
            // a ledger that distinguishes the two can be found by measurement.
            if std::env::var("DX_RM").is_ok() {
                use crate::ledger::sandbox::SandboxEntry;
                let after = sandbox.snapshot();
                let dropped: Vec<String> = after
                    .iter()
                    .filter(|(k, v)| {
                        matches!(v, SandboxEntry::Deleted)
                            && !matches!(snap.get(*k), Some(SandboxEntry::Deleted))
                    })
                    .map(|(k, _)| hex::encode_upper(&k.0[..8]))
                    .collect();
                // ★ The sharp signal. `live_head(mutate)` deletes the TAKER'S
                // OWN offers as it walks (rippled's `limitSelfCrossQuality`)
                // and records them in `stale` — which is a plain Vec OUTSIDE
                // the sandbox, so the rollback undoes the DELETION while the
                // key stays marked stale. The offer is resurrected in the
                // ledger and never revisited. Deletions with `had_fill=true`
                // are mostly offers the fill CONSUMED, which rippled discards
                // too (it drops the failed strand's sandbox and carries out
                // only `ofrsToRm`), so they are not the deviation.
                if stale.len() > st0 {
                    eprintln!(
                        "DX_RM STALE-RESURRECTED want_direct={want_direct} had_fill={} \
reaped={} deleted={}",
                        fill.is_some(),
                        stale.len() - st0,
                        dropped.len()
                    );
                } else if !dropped.is_empty() {
                    eprintln!(
                        "DX_RM ROLLBACK-DROPS-REMOVAL want_direct={want_direct} \
had_fill={} n={} keys={:?}",
                        fill.is_some(),
                        dropped.len(),
                        dropped
                    );
                }
            }
            // Rejected: undo this candidate and try the next one — but the
            // REMOVALS STAY. rippled banks a failed strand's offer removals:
            // `setUnion(ofrsToRm, f.ofrsToRm)` runs BEFORE the `!f.success`
            // check, "rm bad offers even if the strand fails"
            // (StrandFlow.h:717-722). This file already re-applies `stale`
            // after the tx-level FillOrKill/IOC rollbacks for exactly that
            // reason; the candidate rollback has to do the same or a
            // self-offer that `live_head` reaped comes back in the ledger
            // while its key stays marked stale — deleted from our bookkeeping,
            // alive in the state, and never revisited.
            sandbox.restore_snapshot(snap);
            drained_next.clear(); // finding 153: a rolled-back round drained nobody
            // Re-apply the failed candidate's DEAD-offer reaps (rippled banks
            // ofrsToRm even when the strand fails) — but NOT its SELF-cross
            // deletions: limitSelfCrossQuality removes the taker's own offers
            // INSIDE the strand's sandbox, so they roll back with it.
            // #106453801: 2D468DC2's rejected bridge leg had reaped the
            // taker's own A20C602E; mainnet still holds it until EA6D14A1
            // places on that book ten txs later and self-crosses it there —
            // our banked reap mis-attributed the deletion (8v6 + 4v6 mirror).
            // Skipped keys leave `stale` so the later tx can revisit them.
            let mut keep = Vec::new();
            for okey in stale.drain(st0..) {
                // Finding 275: a "became unfunded" removal belongs to the
                // trial's sandbox and is discarded with a rejected trial
                // (rippled applies only the winning strand's sandbox; the
                // permanent `permRmOffer` set carries found-unfunded, expired
                // and domain removals). Re-deleting it here is what kept
                // rMsXVzCug7's DBABF24D and its page 4327BA72 gone on
                // #106914017 43DA5E1B21C5 while mainnet keeps both.
                if soft_stale_contains(&okey) {
                    continue;
                }
                let Some(off) = json_at(sandbox, &okey) else { continue };
                let Some(mk) = off.get("Account").and_then(|v| v.as_str()).and_then(decode20)
                else {
                    continue;
                };
                // Finding 139: self-offers reaped by the direct pass are in
                // rippled's `ofrsToRm` and go even when that pass loses.
                delete_maker_offer(sandbox, &okey, &off, &mk);
                keep.push(okey);
            }
            stale.extend(keep);
            rem_pays = rp0; rem_gets = rg0; crossed = cr0;
            di = di0; ai = ai0; bi = bi0; amm_iters = it0;
            in_gross_spent = igs0; out_sum = os0;
            saved_outs.truncate(so0);
            saved_ins.truncate(si0);
            amm_used = false;
        }
        if !filled {
            // Finding 211: every candidate strand produced nothing while the
            // pool was refused only by a rival's bound — rippled's `flow()`
            // runs the next active strand. Re-run the round with the pool
            // admitted by its own book's tip.
            if pool_bq_blocked && !pool_unblocked {
                pool_unblocked = true;
                retry_multi = multi_now;
                continue;
            }
            break;
        }
    }
    // Finding 144 (#106742463 1E7ED524888A, rM2gGZdJ tfSell 2,001,000 XRPS for
    // CNY through both pools, eight iterations): the eight ins sum, rounded at
    // each step, to 1800041.456967373 and the residual is 200958.543032627 —
    // the running subtraction left us at 200958.5430326276. tfSell subtracts
    // the non-gateway in (`divideRound(actualIn, xferRate, up)`), a buy
    // subtracts the out sum; the placement's rate arithmetic then follows.
    // Finding 160: `divideRound(actualAmountIn, gatewayXferRate, asset,
    // true)` is STAmount `divRound` — the lossy ceiling — not `mulRatio`.
    if crossed > 0 {
        if !gets_leg.xrp {
            sell_in_fold_set(fold16_multiset(&saved_ins)); // finding 336
        }
        if !gets_leg.xrp && !me_is_zero(rem_gets) {
            let spent = match fee_rate {
                Some(r) => div_round16_up(in_gross_spent, (r as u128, -9)),
                None => in_gross_spent,
            };
            let (neg, v) = stamount_signed_add(false, entry_gets, true, spent);
            rem_gets = if neg { (0, 0) } else { v };
        }
        // Finding 310 (fuzz #6 off 107009438, 24038BE2F358 with TakerGets
        // doubled — r3rhWeE3 buying 27954.62 EUR with ETH over the book and
        // an XRP bridge, 139 iterations): a buy's residual is `afterCross.out
        // -= result.actualAmountOut`, and actualAmountOut is flow()'s
        // `sum(savedOuts)` — the ITERATIONS' outs accumulated in the
        // multiset's SORTED order (StrandFlow.h:642-647, 792-794), which
        // finding 202 already keeps in `saved_outs`. The per-fill chain
        // `out_sum` folds the same amounts in consumption order and lands
        // 14311.68529682502 where rippled's fold is 14311.685296825: the
        // resting offer two ulp off on both sides (the in is re-derived from
        // the out). Sorted fold when every round recorded its out; the chain
        // stays for a walk that filled without recording (the F278 lesson).
        if !pays_leg.xrp && !me_is_zero(rem_pays) {
            let lists_agree = !saved_outs.is_empty() && {
                let fold = fold16_multiset(&saved_outs);
                let (_, diff) = stamount_signed_add(false, fold, true, out_sum);
                let tol = me_muldiv(out_sum, (1, 0), (100_000_000_000_000, 0), false); // 1e-14 relative
                me_cmp(diff, tol).is_le()
            };
            let taken = if lists_agree { fold16_multiset(&saved_outs) } else { out_sum };
            let (neg, v) = stamount_signed_add(false, entry_pays, true, taken);
            rem_pays = if neg { (0, 0) } else { v };
        }
    }
    Some((rem_pays, rem_gets, crossed))
}

/// Walk the inverse book from best quality and cross while the maker's rate is
/// within `threshold`. Returns (remaining pays, remaining gets, crossed count).
///
/// `taker` funds the gets side and owns any self-crossed offers; the acquired
/// pays side is credited to `beneficiary`. For OfferCreate they are the same
/// account, but a Payment's strand output belongs to the DESTINATION — routing
/// it through the sender would materialize an intermediate trust line that
/// rippled never creates (and, when the destination is the issuer, the IOU is
/// redeemed rather than held).
/// `sell` selects tfSell semantics: the taker sells the ENTIRE gets side
/// (`rem_gets`), accepting more of the pays side than requested. The binding
/// constraint becomes `rem_gets` alone — `rem_pays` (the minimum to acquire)
/// stops bounding each fill and no longer terminates the walk once reached.
/// `offer_crossing` distinguishes rippled's FlowCross from Flow, and decides
/// BOTH structural questions at once:
///
///  * **Autobridging.** Only offer crossing synthesizes the XRP bridge
///    (`flow()` builds the direct and bridged strands itself). A payment's
///    strands come from its explicit Paths plus the default path, so a
///    payment reaches a book only where its path names one — it never routes
///    through an XRP leg the transaction did not ask for.
///  * **The AMM offer generator** (`AMMContext::multiPath`, set from the
///    strand count at `Flow.cpp:106` `setMultiPath(strands.size() > 1)`).
///    Bridged crossing is two strands, so the pool competes with Fibonacci
///    slices; every other walk is single-strand and sizes the AMM by
///    `changeSpotPriceQuality`/`maxOffer` instead. That correspondence is
///    exact here: `cross_bridged` runs iff multiPath would be true.
///
/// The one case this does not model is a payment carrying two or more
/// explicit Paths, which rippled would treat as multi-path; we walk only the
/// first path, so such a payment stays on the single-strand generator.
#[allow(clippy::too_many_arguments)]
pub(crate) fn cross_engine_to(
    taker: &[u8; 20],
    beneficiary: &[u8; 20],
    rem_pays: Me,
    rem_gets: Me,
    pays_leg: &Leg,
    gets_leg: &Leg,
    threshold: u64,
    threshold_self: u64,
    sell: bool,
    offer_crossing: bool,
    single_pass: bool,
    amm_fib: Option<&mut AmmFib>,
    domain: Option<&Hash256>,
    sandbox: &mut Sandbox,
    stale: &mut Vec<Hash256>,
) -> (Me, Me, u32) {
    let (rp, rg, c, _gross) = cross_engine_to_net(
        taker, beneficiary, rem_pays, rem_gets, pays_leg, gets_leg, threshold, threshold_self,
        sell, offer_crossing, single_pass, amm_fib, domain, None, None, sandbox, stale,
    );
    (rp, rg, c)
}

pub(crate) fn cross_engine_to_net(
    taker: &[u8; 20],
    beneficiary: &[u8; 20],
    mut rem_pays: Me,
    mut rem_gets: Me,
    pays_leg: &Leg,
    gets_leg: &Leg,
    threshold: u64,
    // rippled's true `limitQuality` (transfer-rate inflated): self-cross gate only.
    threshold_self: u64,
    sell: bool,
    offer_crossing: bool,
    // Stop after the first book level that moves value — one PASS, in rippled's
    // sense. `flow()` runs a strand for a single quality level per BookStep and
    // then re-enters, which is what lets the outer strand loop interleave two
    // strands by marginal quality instead of draining the better one first
    // (StrandFlow.h:640-756). Only the multi-strand payment loop asks for this;
    // every other caller walks the whole book as before.
    single_pass: bool,
    // Flow-wide AMM fib state; Some only for a multi-strand payment.
    mut amm_fib: Option<&mut AmmFib>,
    domain: Option<&Hash256>,
    // The strand's WANT-side issuer rate and the NET the rev pass sized this
    // walk for. rippled's fwd DirectStep credits the destination the rev
    // cache's srcToDst — NET, once per iteration — and only a partial fill
    // recomputes out/rate (DirectStep.cpp:492 cache; :646 mulRatio nearest).
    // Some ⇒ the beneficiary settlement converts: full delivery of the ask =
    // the cache hit, credited `net_ask` verbatim; anything less divides.
    // Meaningful only for single_pass walks (one settlement per call — the
    // per-iteration shape); every other caller passes None via the wrapper.
    benef_net: Option<(u64, Me)>,
    // The walk's GROSS in-cap (the sender-side line or SendMax bound, in
    // gross units). rippled's in-limited fills are GROSS-PRIMARY — the offer
    // that exhausts remainingIn takes stpIn = the remaining cap VERBATIM and
    // derives the net by division (limitStepIn; the LIMITSTEPIN receipts) —
    // so a balance-bound drain lands the spend line on exactly zero however
    // mulRatio rounds the earlier fills. #106455039 A08513AF is the receipt:
    // a full-balance GBP dump that mainnet drains to 0 and the per-fill
    // mulRatio sum left at 1e-16. Some ⇒ the fill/slice that exhausts
    // rem_gets debits cap − (gross already spent) instead of gross_in.
    gets_gross_cap: Option<Me>,
    sandbox: &mut Sandbox,
    stale: &mut Vec<Hash256>,
) -> (Me, Me, u32, Me) {
    let ask0 = rem_pays;
    let mut in_gross_spent: Me = (0, 0);
    // Finding 226: rippled recomputes `remainingIn = sendMax - sum(savedIns)`
    // after every iteration (StrandFlow.h:745), and `savedIns` is a sorted
    // multiset — the sixteen-digit fold runs in ASCENDING order, exactly as
    // finding 202 already does for `savedOuts`. The insertion-order Σ in
    // `in_gross_spent` can land an ulp away (#106835966 E9F0B9C69653), so
    // the exhausting fill's verbatim remainder folds this multiset instead.
    let mut saved_ins: Vec<Me> = Vec::new();
    // Finding 133 (#106737559 6001F5CA): rippled's DirectStep caps a
    // redeeming source by `PaymentSandbox::balanceHookIOU` —
    // min(the line as the sandbox carries it, origBalance − Σdebits) — where
    // Σdebits is the deferred-credits table: a chronological sixteen-digit
    // sum of this transaction's debits, each iteration's total merged into
    // the outer sandbox as ONE addition. `orig_held` is the line at the
    // crossing's start; `outer_debits` the merged per-iteration totals.
    let orig_held: Me = available(sandbox, taker, gets_leg);
    let mut outer_debits: Me = (0, 0);
    if std::env::var("DX_ENTRY").is_ok() {
        eprintln!(
            "DX_ENTRY rem_pays={rem_pays:?} rem_gets={rem_gets:?} benef_net={benef_net:?} gets_gross_cap={gets_gross_cap:?} single={single_pass} thr={threshold:016x} thr_self={threshold_self:016x}"
        );
    }
    let mut crossed = 0u32;
    // rippled's flowCross runs through flow(): ONE quality level (or one AMM
    // slice) per iteration — the stream's level-change check breaks the pass
    // (BookStep.cpp:720-724) — and each iteration re-derives remainingOut as
    // outReq − the sorted ascending 16-digit fold of savedOuts
    // (StrandFlow.h:639-642), never a full-width running subtraction. Over a
    // 40-level walk the running form drifts: #106455246 5BEBD5DB's last fill
    // asks 322.94295330646129 where rippled's fold-derived remainder is
    // …64600 to the digit ("New flow iter 39: 220679892 322.94295330646"),
    // and the partially-consumed maker's residual splits 13 ulp. CROSSINGS
    // ONLY: single_pass callers run one level and their drivers (payment.rs)
    // already keep StrandFlow's totals.
    let fold_rem = offer_crossing && !single_pass;
    // Per-iteration strand-admission verdict for the beyond-strict self-reap
    // sweep: None = not yet judged this iteration; re-judged only after a
    // fill or slice starts a new iteration (see the sweep arm).
    let mut sweep_admitted: Option<bool> = None;
    let out_req0 = rem_pays;
    let mut saved_level_outs: Vec<Me> = Vec::new();
    let mut level_out_acc: Me = (0, 0);
    // The IN side is re-derived the same way — StrandFlow.h:724
    // `remainingIn = *sendMax - sum(savedIns)`, the ascending 16-digit fold of
    // every iteration's in. #106702066 344657FD (tfSell|IoC, nine iterations):
    // the fold budgets the ninth at 7963.16183528205 where the running
    // remainder reads …206; rippled's last fill pays …205, the maker's
    // residual sits one ulp higher and the taker keeps 1e-11 on its line.
    // Off once the gross budget is declared spent (`in_exhausted`): rippled
    // tracks gross there and a re-derived net crumb would buy a phantom fill.
    // (finding 91)
    let in_req0 = rem_gets;
    let mut saved_level_ins: Vec<Me> = Vec::new();
    let mut level_in_acc: Me = (0, 0);
    // Finding 122 (#106734972 E7CB4646): a level's input total is rippled's
    // `sum(savedIns)` — the level's fills folded SMALLEST TO LARGEST
    // (BookStep::fwdImp keeps them in a flat_multiset) — not a running sum
    // in fill order. Over 39 levels the two differ by an ULP, and the
    // exhausting fill's `remainingIn` (653.9861023930549 on mainnet, ours
    // …550) is exactly that difference.
    let mut level_ins: Vec<Me> = Vec::new();
    let mut in_fold_off = false;
    // Finding 149: the level's CLOB fills in book order —
    // (maker, give, pay, full, ownerGives, out-rate, level q) — for the
    // limiting-pass re-execution at the level boundary (`reexec_level!`).
    // `full` = the fill went through neither `limitStepOut` (`buy_bound`)
    // nor `limitStepIn` (`taker_clamped`): the reverse pass took the whole
    // (funded) offer.
    let mut level_fills: Vec<([u8; 20], Me, Me, bool, Me, Option<u64>, u64)> = Vec::new();
    fn fold16(v: &mut Vec<Me>) -> Me {
        v.sort_by(|a, b| me_cmp(*a, *b));
        let mut t: Me = (0, 0);
        for e in v.iter() {
            t = stamount_signed_add(false, t, false, *e).1;
        }
        t
    }
    // rippled judges a flow ITERATION on the quality it ACTUALLY REALISED, not
    // on the filed rates of the offers it took, and a pass that misses
    // `limitQuality` is thrown away WHOLE — "Path rejected by limitQuality"
    // (StrandFlow.h:720) leaves the strand dry and `Total flow: in: 0 out: 0`.
    // Every offer we take already passed the per-offer `q <= threshold` gate on
    // its FILED rate; what the filed rate cannot see is the taker's transfer fee
    // and the flooring of an integral output, both of which land on the
    // funding-limited tail of the pass.
    //
    // #106347648 622A7DD2 (an IoC repeating every ledger from one bot): the
    // maker is filed at 923.617 drops/SGB against a 920.20 limit, so it crosses
    // — but the taker's whole 0.5156870490053416 SGB buys only 474 drops once
    // the 1.003 gateway takes its cut and the drops floor, realising 919.16 and
    // missing. rippled crosses NOTHING and returns tecKILLED with one mutation;
    // we kept the fill, and IoC's `crossed == 0` test then read it as a success.
    //
    // ⚠ APPROXIMATION: rippled would keep earlier ITERATIONS and reject only
    // the failing one, where we judge the walk's aggregate. The two agree
    // whenever the pass is a single iteration, which is the shape that fails —
    // an aggregate can only miss when the funding-limited tail dominates it,
    // since every other fill is filed at or better than the limit. A specimen
    // where mainnet keeps an early fill and drops a later one is what would
    // justify carrying per-iteration state through the walk.
    let cross_snap = offer_crossing.then(|| sandbox.snapshot());
    // AMM in-fee (see amm_swap::consume_fib): the strand pays the
    // in-issuer's rate ON TOP of the pool's input (rippled BookStep trIn =
    // redeems(prevStepDir) ? rate(book.in) : parity, BookStep.cpp:697).
    // The implied first hop src → SendMax-issuer REDEEMS, so this applies
    // in CROSSINGS too — the old "never in crossing" arm mismatched the
    // CLOB fill sites, which already charge it (#105877543). #106455037
    // 564C4C30 (full-ledger replay): sell 0.00328 BTC.rvYA into the
    // XRP/BTC pool — mainnet debits the taker exactly 1.0015x the pool's
    // receipt. Waived only when the taker IS the in-issuer (then the
    // implied hop doesn't exist and the book is the strand's first step).
    let pay_in_rate = transfer_rate(sandbox, gets_leg).filter(|_| taker != &gets_leg.issuer);
    // The fee-composed judge threshold for CLOB fills of a crossing (see
    // crossing_judge_threshold). Payments and AMM turns keep the raw one.
    let thr_judge = if offer_crossing {
        crossing_judge_threshold(sandbox, pays_leg, gets_leg, taker, threshold)
    } else {
        threshold
    };
    let (entry_pays, entry_gets) = (rem_pays, rem_gets);
    if threshold == 0 {
        return (rem_pays, rem_gets, crossed, in_gross_spent);
    }
    // Strand is exhausted when the gets side is spent (always) or, for a
    // buy, when the wanted pays side is fully acquired.
    let done = |rp: Me, rg: Me| me_is_zero(rg) || (!sell && me_is_zero(rp));
    // rippled settles the TAKER once per PASS, not per fill. In the forward
    // pass the leading DirectStep debits the taker Σ stpAmt.in — the sum
    // BookStep accumulated with per-offer STAmount adds (`result.in +=
    // stpAmt.in`) — and the closing DirectStep credits Σ out the same way.
    // Only the MAKERS are settled per offer (consumeOffer's two
    // `offer.send`s, BookStep.cpp:900-915). Storing the taker's line at
    // every fill instead rounds it to 16 digits N times, and the
    // intermediate roundings do not cancel.
    //
    // #106455075 28881BD5 (full-ledger replay) is the specimen: three fills
    // 3.30620463597954 + 3.30620463597954 + 4356.73862306011 (each fill
    // sized byte-exactly — DX_FILL traced). The aggregated debit is
    // 4363.351032332069 and mainnet's taker line lands 3490.843917749044;
    // per-fill stores shave a .46 tail at TWO intermediates and come out one
    // ulp low. XRP legs stay per-fill: whole drops cannot round.
    //
    // AMM slices inside THIS walk fold into the same accumulator (threaded
    // into `consume`/`consume_fib`): a mixed AMM+CLOB pass is still one
    // debit in rippled. #106455040 0F821DBF is the proof by regression —
    // three CLOB fills + one pool slice; aggregating only the CLOB side
    // makes TWO stores where mainnet's single debit 3338.173228234692
    // needs none, and lands two ulp off. The bridged controller settles per
    // ROUND (each round is a pass) and keeps passing None.
    //
    // .0 = pays_leg, taker receives; .1 = gets_leg GROSS, taker parts with.
    //
    // The settlement boundary is the flow ITERATION = ONE QUALITY LEVEL
    // (or one AMM slice): a BookStep execution stops at the level edge so
    // the pass's marginal quality is well-defined, and `flow()` re-enters
    // for the next level — which is the same fact the `single_pass` comment
    // above records for strand interleaving. Fills at one level therefore
    // share a single taker debit; a new level (or a pool turn, which only
    // happens at level heads) closes the group.
    //
    // Calibrated by exhaustive partition search over four specimens (the
    // full-walk and per-slice-boundary schemes each fix some and break
    // others; per-level satisfies all):
    //   #106455075 28881BD5  CC|C    (same-level pair aggregates)
    //   #106455040 0F821DBF  C|C|C|X (three levels, tail slice)
    //   #106455036 1D61A047  C|X|C|X
    //   #106455038 136FE701  X|C|X   (anchored slice, fill, tail slice)
    let mut taker_accs: (Me, Me) = ((0, 0), (0, 0));
    let mut acc_level: Option<u64> = None;
    // Finding 159 (#106755996 D84E769E7583, rhhh49pF tfIoC 21.88 XRP → CNY):
    // rippled judges `limitQuality` on the ITERATION's totals — the pool
    // slice `tryAMM` took at the level head PLUS every fill `execOffer`
    // made at that level, one `forEachOffer` call (StrandFlow.h "Path
    // rejected by limitQuality", q = Quality(f.out, f.in)). The specimen's
    // slice lands a hair inside the limit (6980735 drops for 67.015056 CNY)
    // and the tip fill a hair outside it (14899265 for 143.032939624, the
    // drop ceiling), and together they are EXACTLY the taker's 21880000 for
    // 210.047995624. Judged on the fill alone we rejected it and crossed the
    // pool only: the maker's offer, line and root untouched, three nodes
    // short. (net in, out) of the current pass; the slice seeds it, a new
    // level with fills of its own resets it.
    let mut pass_tot: (Me, Me) = ((0, 0), (0, 0));
    macro_rules! settle_taker {
        () => {
            if !me_is_zero(taker_accs.0) {
                if std::env::var("DX_SETTLE").is_ok() {
                    eprintln!(
                        "DX_SETTLE pot={:?} ask0={ask0:?} benef_net={benef_net:?} single={single_pass}",
                        taker_accs.0
                    );
                }
                // See `benef_net` at the signature: the destination of a
                // rate-bearing want leg receives NET — the rev-sized net on a
                // full delivery of the ask (the fwd cache hit), out/rate at
                // mulRatio-nearest otherwise.
                let credit = match benef_net {
                    Some((rate, net_ask)) => {
                        // Finding 170: DirectStepI::setCacheLimiting keeps the
                        // REVERSE cache whenever the forward pass would exceed
                        // it — fwdIn > cache.in, srcToDst or out likewise — so
                        // a forward surplus lands on the rev amounts, not only
                        // an exact hit. #106763015 360F1D30 (1e6 drops → GBP
                        // through the pool, issuer rate 1.002): rev asks
                        // 1.678428412228995 for 1.67507825571756; the pool's
                        // forward swap yields 1.678428412229, and rippled
                        // credits the cache's 1.67507825571756 (trace:
                        // DirectStepI::fwd srcToDst 1.675078255717565, credit
                        // 1.67507825571756). We divided and landed one ulp up.
                        if me_cmp(taker_accs.0, ask0).is_ge() {
                            net_ask
                        } else {
                            mul_ratio(taker_accs.0, 1_000_000_000, rate as u128, false)
                        }
                    }
                    None => taker_accs.0,
                };
                if !passthrough(beneficiary, pays_leg, PassRole::Out) {
                    line_adjust(sandbox, beneficiary, pays_leg, credit, true);
                }
            }
            if !me_is_zero(taker_accs.1) && !passthrough(taker, gets_leg, PassRole::In) {
                line_adjust(sandbox, taker, gets_leg, taker_accs.1, false);
            }
            // Finding 133: the iteration's debit total joins the outer table.
            outer_debits = stamount_signed_add(false, outer_debits, false, taker_accs.1).1;
        };
    }
    // Finding 149 — rippled re-runs a LIMITING book pass in reverse with the
    // pass's own 16-digit total as the target (StrandFlow.h:176-184: "Throw
    // out previous results … re-execute the limiting step", `stepOut =
    // r.second`), and that second run derives the pass's LAST offer from the
    // remainder `out − sum(savedOuts)` (BookStep.cpp:1042 `remainingOut =
    // out − result.out`, then the `limitStepOut` branch) instead of from the
    // offer's own amounts. A level whose every offer was consumed in full is
    // limiting whenever the taker asked for more than the level held — every
    // tfSell, whose `out` is the 4999999999999999e80 sentinel — so the last
    // maker delivers `total16 − Σprev`, one ulp short of its TakerGets when
    // the level's ascending fold rounded down, for the same input
    // (`limitStepOut`: `ofrAmt = offer.limitOut(out', roundUp = true)`,
    // `ownerGives = mulRatio(out', trOut, roundUp = false)`).
    //
    // #106743984 12111F1FB0FA (rwKpr5aUr3bV, tfSell|FoK, 1170 XRP → RLUSD):
    // the level's two offers deliver 752.7065985500001 (79F4) and 725 (5FD7);
    // the fold is 1477.70659855, so the re-run asks 5FD7 for
    // 1477.70659855 − 752.7065985500001 = 724.9999999999999 against its whole
    // 500,000,000 drops — mainnet's "accountSendIOU: rLguUzb → rMxCK :
    // 724.9999999999999" (the first run's line 55 sent 725) — and the maker's
    // line lands 745.5000000000001 where we wrote 745.5.
    //
    // A fill trimmed by the taker's out (`buy_bound`) or in (`taker_clamped`)
    // went through `limitStepOut`/`limitStepIn`, whose branch sets
    // `result.out = out` — such a pass is never limiting and the first run
    // stands. XRP outs fold exactly. A pool slice is its own pass
    // (BookStep.cpp:818, finding 133) and never joins a level's fold. The
    // re-run's input is checked against the first run's: a re-priced input
    // (possible only on a funding-clamped or IOU-in offer at the rounding
    // cusp) would leave the offer alive with a dust residual — not modelled,
    // DX_REEXEC names it.
    //
    // Finding 248 (#106889388 2817B7C6DBDD, rww2AZLgG3 500 XRP → XPM, partial):
    // the rule is StrandFlow's, not the crossing's — a PAYMENT hop whose level
    // cannot fill the want is limiting the same way, and rippled re-runs its
    // rev with the level's 16-digit fold (narration: raFN5J 1312.16098265896
    // and rKnEWE 363.3858381502891 whole, then the re-run's rKnEWE
    // 363.385838150289 = 1675.546820809249 − 1312.16098265896). The pass's
    // fold was already the driver's (payment.rs keeps StrandFlow's totals);
    // only the LAST MAKER'S debit stayed at its own TakerGets — one ulp on
    // rKnEWE's line, the offer deleted either way (in exhausted, 1e-13 out
    // left behind). So a single-pass payment hop takes the re-run too.
    macro_rules! reexec_level {
        () => {
            if (fold_rem || (single_pass && !offer_crossing))
                && !pays_leg.xrp
                && level_fills.len() >= 2
                && level_fills.iter().all(|f| f.3)
            {
                let mut all: Vec<Me> = level_fills.iter().map(|f| f.1).collect();
                let total16 = fold16(&mut all);
                let mut prefix: Vec<Me> = level_fills[..level_fills.len() - 1].iter().map(|f| f.1).collect();
                let (neg, rem_last) = stamount_signed_add(false, total16, true, fold16(&mut prefix));
                if let Some((maker_l, give_l, pay_l, _, gg_l, orate_l, q_l)) = level_fills.last().copied() {
                    if !neg && me_cmp(rem_last, give_l).is_lt() {
                        // `ceilOutImpl` (Quality.cpp:70-77): the re-priced
                        // input is `mulRoundStrict(limit, rate, roundUp)`
                        // CLAMPED to the offer's own input — the page rate is
                        // a 16-digit ceiling of the offer's ratio, so the
                        // strict product of a whole offer's out overshoots
                        // its in by a unit (500,000,001 for 5FD7 above).
                        let mut in2 = if gets_leg.xrp {
                            (mul_round_drops_strict(rem_last, rate_me(q_l), true), 0)
                        } else {
                            mul_round16_up(rem_last, rate_me(q_l))
                        };
                        if me_cmp(in2, pay_l).is_gt() {
                            in2 = pay_l;
                        }
                        if std::env::var("DX_REEXEC").is_ok() {
                            eprintln!(
                                "DX_REEXEC n={} total16={total16:?} rem_last={rem_last:?} give={give_l:?} pay={pay_l:?} in2={in2:?} apply={}",
                                level_fills.len(),
                                me_cmp(in2, pay_l).is_eq()
                            );
                        }
                        if me_cmp(in2, pay_l).is_eq() {
                            let gg2 = match orate_l {
                                None => rem_last,
                                Some(r) => mul_ratio(rem_last, r as u128, 1_000_000_000, false),
                            };
                            let (dneg, dgg) = stamount_signed_add(false, gg_l, true, gg2);
                            if !dneg && !me_is_zero(dgg) {
                                line_adjust(sandbox, &maker_l, pays_leg, dgg, true);
                            }
                            let delta = stamount_signed_add(false, give_l, true, rem_last).1;
                            // The pass's out is `out` = total16 — the closing
                            // DirectStep credits exactly that.
                            taker_accs.0 = total16;
                            level_out_acc = total16;
                            rem_pays = stamount_signed_add(false, rem_pays, false, delta).1;
                        }
                    }
                }
            }
            level_fills.clear();
        };
    }
    // AMM for the pair competes with the book at every quality level
    // (rippled BookStep + AMMLiquidity) — EXCEPT in a permissioned-domain
    // book, which no pool participates in: `BookStep::tryAMM` returns early
    // on `book_.domain` ("amm doesn't support domain yet", BookStep.cpp:820).
    // A domain offer therefore crosses domain offers only, and rests in full
    // when none match, however good the pool's price looks (#105761560
    // C9948B9C crossed 1.238909 XRP against the EUROP pool where mainnet
    // moved no value at all).
    let amm = match domain {
        Some(_) => None,
        None => crate::tx::amm_swap::discover(sandbox, gets_leg, pays_leg, taker),
    };
    let inv_base = match domain {
        Some(d) => keylet::book_base_domain(&gets_leg.cur, &pays_leg.cur, &gets_leg.issuer, &pays_leg.issuer, d),
        None => keylet::book_base(&gets_leg.cur, &pays_leg.cur, &gets_leg.issuer, &pays_leg.issuer),
    };
    // IOU↔IOU pairs autobridge through XRP (open books; the direct-pair AMM
    // competes inside the controller).
    if offer_crossing && !pays_leg.xrp && !gets_leg.xrp && domain.is_none() {
        if let Some(r) = cross_bridged(
            taker, beneficiary, rem_pays, rem_gets, pays_leg, gets_leg, threshold, threshold_self,
            sell, &inv_base, &amm, gets_gross_cap, sandbox, stale,
        ) {
            // Bridged crossings are OfferCreate-only; the gross-spend figure
            // is consumed by the payment driver's hop-0 spend measurement
            // alone, so the bridged walk's own accumulator is not surfaced.
            return (r.0, r.1, r.2, in_gross_spent);
        }
    }
    let dirs = book_dir_keys(sandbox, &inv_base); // finding 283: an empty page is no level
    // The book's raw first entry before the walk reaps anything — the
    // quality `BookStep::tip()` anchors the first pass's QualityFunction to
    // (finding 166b; see `consume`'s `raw_tip`).
    let raw_first_q: Option<u64> = dirs.first().map(|dk| u64::from_be_bytes(dk.0[24..32].try_into().unwrap_or_default()));
    // Set once the fill is satisfied but rippled would still have stepped the
    // stream. The stream spans the whole BOOK, not one level: `step` carries no
    // quality test, so it keeps reaping across levels until it reaches a live
    // offer, and only then does `execOffer`'s `checkQualityThreshold` end the
    // walk. See the `done` branch at the end of the maker loop.
    let mut trailing = false;
    // The first level always anchors the pool: rippled's single `tryAMM` fires
    // on the first live tip whatever it is, self-offer included.
    let mut prev_level_crossed = true;
    // Finding 201: the previous level's sweep removed the taker's OWN offer at
    // its tip — rippled's pass is still walking (see the skip below).
    let mut prev_level_self_reaped = false;
    // A self-offer SKIPPED without consumption stays the tip of rippled's book
    // until an EXECUTING pass steps onto it (`limitSelfCrossQuality` removes it
    // then; removals apply between flow iterations, StrandFlow.h:694). Every
    // later pass therefore re-anchors tryAMM on ITS quality — even a pass that
    // then finds nothing and goes dry. #106010546 7E746D30: the 11536 tip is
    // the taker's own; iter 1 anchors the pool there, the pool's moved spot is
    // worse, the next offer (11585.9) fails the 11563.2 threshold, the strand
    // is DRY and 0.5888785811 rests. Our tail turn ran unanchored (maxOffer)
    // and swept the pool instead. Remember the first skipped self-offer's
    // level; a later CLOB consumption clears it (a delivering pass that
    // stepped past the self-offer applied its removal — the tail then really
    // is unanchored).
    let mut self_anchor_q: Option<u64> = None;
    // Reserve pinning: every funding check inside the walk prices a maker's
    // reserve at the OwnerCount of its FIRST peek — rippled's deletions are
    // deferred past the walk and never free reserve units mid-flow
    // (walk_available).
    let mut oc0: std::collections::HashMap<[u8; 20], u64> = Default::default();
    // The first beyond-threshold level the walk stopped at — the residual
    // raw tip rippled's next pass would anchor tryAMM on (see the tail turn).
    let mut residual_q: Option<u64> = None;
    // TRUE once any level activated the strand (tip or pool within the
    // limit) — the moment rippled would have BUILT the offer stream.
    let mut stream_ran = false;
    // Finding 153: makers drained by the CURRENT iteration's fills (a level,
    // or the trailing sweep behind it) — their other offers are "became
    // unfunded", stepped past but not permanently removed.
    let mut drained_level: Drained = Default::default();
    // Finding 339: set when a pool turn that won its iteration was rejected
    // by limitQuality — the flow is over, tail turn included.
    let mut walk_ended_by_pool = false;
    'dirs: for (di, dk) in dirs.clone().into_iter().enumerate() {
        // Finding 201: set when this level's sweep removes the taker's own offer.
        let mut level_self_reaped = false;
        let (level_pays_in, level_gets_in) = (rem_pays, rem_gets);
        let q = u64::from_be_bytes(dk.0[24..32].try_into().unwrap_or_default());
        if trailing {
            if reap_to_live_head(sandbox, &dk, pays_leg, gets_leg, Some(&mut oc0), stale, Some(&drained_level)) {
                break 'dirs;
            }
            continue;
        }
        // Step the offer stream to this level's first LIVE offer before the
        // pool is consulted, reaping the dead ones passed on the way. A level
        // with nothing live never happened as far as the crossing is
        // concerned: it lends no `clobQuality`, so the stream keeps stepping
        // and the pool anchors on the next live level (or, past the last one,
        // on the unanchored tail turn below).
        //
        // Only within the taker's limit, though. An OFFER-CROSSING strand
        // whose best possible quality is already worse than `limitQuality` is
        // dropped before `flow()` is ever called (StrandFlow.h:682-690
        // `qualityUpperBound(sb, *strand) < *limitQuality => continue`, and
        // the same filter in `activateNext`, StrandFlow.h:465), so no stream
        // is built and nothing is reaped — the removals on line 694 are
        // collected from a flow that RAN, "even if the strand fails".
        // #105795013 428E0550 sells RLUSD priced above the whole book: mainnet
        // rests it in 4 nodes and leaves the expired E39542EC alone, for
        // rfPBiFvFeBQ's own later 612F4E95 to clear. A payment carries no
        // `limitQuality` and so no such gate — `threshold` is u64::MAX there
        // and this reads as always-reap, which is what #105795716 needs.
        // ...or when the POOL alone is what activates the strand. rippled
        // filters strands on an optimistic `qualityUpperBound`, and for a book
        // with an AMM that bound is the pool's FEELESS spot — so a strand whose
        // every book level is worse than the limit still gets built, its offer
        // stream still steps, and the dead offers it steps past are still
        // reaped, even though the fee then makes the pool's real offer miss the
        // limit and nothing crosses at all.
        //
        // #105922825 851508DADF49 sells 1.0723 RLUSD for 1 XRP. EVERY offer in
        // the XRP/RLUSD book is worse than its 1.0723e-6 limit — the tip
        // ED7B21F8 is 1.073114e-6 — so on the book alone the strand is skipped
        // and nothing is touched, which is what we did. But the pool's feeless
        // spot is 1.07227e-6, inside the limit by a hair, so mainnet builds the
        // strand, reaps the tip (expired at 838611910 against a parent close of
        // 838611912) together with its now-empty book page, and rests the offer
        // in full: 8 nodes to our 4.
        let strand_active = q <= threshold
            || amm.as_ref().is_some_and(|a| {
                crate::tx::amm_swap::spot_upper_bound(sandbox, a, pays_leg, gets_leg) <= threshold
            });
        stream_ran = stream_ran || strand_active;
        // Finding 191: the beyond-strict sweep's admission is judged ONCE per
        // iteration, AT THE ITERATION'S TIP (qualityUpperBound on the view as
        // the iteration opens) — and every consecutive self-removal with no
        // offer attempted resets the stream's level anchor without re-judging
        // (BookStep.cpp:441-448). So when this iteration's first level sits
        // inside the strict limit, settle the memo HERE with that level's
        // pool-vs-tip verdict; the lazy evaluation below would otherwise judge
        // it at the first beyond-strict level, where an anchored synthetic
        // that composes trIn can fail the inflated limit. #106803506
        // C44893FAAF3C (rsRdjxq24y bids 6.715897 XRP for 9.552183 USD.rvYA):
        // its own three asks sit at 1.41783e-6, 1.42086e-6 and 1.42388e-6
        // USD/drop against a strict limit of 1.42232e-6 (×1.0015 = 1.42446e-6).
        // rippled admits the strand at the raw tip, removes all three and
        // rests the bid; we removed two — at the third level the pool's
        // synthetic anchored there (spot 1.4188e-6 beats it) × 1.0015 missed
        // the inflated limit and the sweep was refused: offer, page,
        // owner-directory entry and OwnerCount unit all one high.
        if offer_crossing
            && q <= threshold
            && sweep_admitted.is_none()
            && threshold_self != 0
            && threshold_self != u64::MAX
        {
            sweep_admitted = Some(
                match amm.as_ref().and_then(|a| {
                    crate::tx::amm_swap::anchored_slice(sandbox, a, pays_leg, gets_leg, q)
                }) {
                    Some((si, so)) => rate_of_me(gross_in(pay_in_rate, si), so)
                        .is_some_and(|ub| ub != 0 && ub <= threshold_self),
                    None => true,
                },
            );
        }
        if strand_active && !reap_to_live_head(sandbox, &dk, pays_leg, gets_leg, Some(&mut oc0), stale, Some(&drained_level)) {
            continue;
        }
        // Finding 163: a beyond-strict level whose first live foreign offer
        // is inside the inflated limit is ATTEMPTED — the pool's turn first
        // (rippled: `tryAMM(offers.tip().quality())` precedes `execOffer`
        // at every level), then the offer, judged on the pass totals.
        let mut attempt_beyond = false;
        if q > threshold {
            if residual_q.is_none() {
                residual_q = Some(q);
            }
            // OFFER CROSSING steps PAST the strict threshold. In the stream
            // loop `limitSelfCrossQuality` runs BEFORE `checkQualityThreshold`
            // (BookStep.cpp:729/770) and both gate on the TRUE limitQuality
            // (`qualityThreshold_`, transfer-rate inflated) — so a level
            // between the strict and inflated thresholds is still VISITED:
            // dead offers are reaped by `step()` on the way and the taker's
            // own offers are perm-removed — "Remove this offer even if no
            // crossing occurs" (BookStep.cpp:441-443). The first LIVE foreign
            // offer ends the walk: its fill would flunk the strand limit and
            // the pass rejects, but a flow that RAN keeps its removals
            // (StrandFlow.h:694).
            //
            // #106455225 8F42D06D: the taker's opposite-side offer from
            // #106455221 rests ONE level beyond strict (dir rate +0.102%,
            // inside the BTC issuer's TransferRate inflation); mainnet
            // deletes offer + book page without trading and rests the new
            // offer. Our strict page gate broke here and left both behind.
            //
            // ⚠ ONLY IF THE STRAND IS ADMITTED: a strand whose quality
            // upper bound misses limitQuality is skipped before flow ever
            // runs — no fills, NO REMOVALS (StrandFlow.h:682-690).
            // #106455051 C925148B is the counter-specimen: same bot, same
            // book, self offer at the TIP inside the same band — mainnet
            // keeps offer and page, oracle: `admitted false / All strands
            // dry`.
            //
            // The ub's composition is ASYMMETRIC (adjustQualityWithFees,
            // BookStep.cpp:513-545): a CLOB tip enters RAW — "assume no
            // fee is charged, or the estimate will no longer be an upper
            // bound" — while a single-path AMM synthetic (made only when
            // the fee-inclusive spot beats the tip, `AMMLiquidity::
            // getOffer` else "higher clob quality") composes trIn. Both
            // oracle receipts, three ledgers apart on the same book:
            //   #225 8F42D06D: pool declines, ub = tip RAW 1.8709e-11
            //     ≤ limit 1.87179e-11 → admitted, self offer removed;
            //   #051 C925148B: synthetic 1.84732e-11 × 1.0015 =
            //     1.85010e-11 > limit 1.84916e-11 → refused, kept.
            // The raw-spot bound cannot decide #051 (spot×trIn passes,
            // synthetic×trIn fails) — the tip-anchored synthetic itself
            // is required, which is exactly `anchored_slice`.
            // Admission is judged ONCE PER ITERATION, at the iteration's
            // tip — and a self-removal with no offer yet attempted RESETS
            // the stream's level anchor (`if (!offerAttempted) ofrQ =
            // std::nullopt`, BookStep.cpp:441-448), so consecutive
            // self-offer levels all ride the FIRST level's admission with
            // no re-judging in between. #106455252 3F75D634: two self
            // offers at 1.86775e-11 and 1.86899e-11 — the pool peek at the
            // second level would refuse (our old per-level re-admission
            // kept the second offer), but rippled removes BOTH inside
            // iteration 0, admitted once at the q1 tip ("FLOWDBG iter 0 …
            // admitted true", then All strands dry). The verdict is
            // re-judged only after a fill or slice — a new iteration.
            // Finding 101 (#106716594 DE0753F0C77B): at this level rippled
            // tries the pool FIRST — `tryAMM(offers.tip().quality())` runs
            // before the level's CLOB offers are visited (BookStep.cpp:837-
            // 846) — and when the anchored pool offer covers the remaining
            // want, execOffer returns false and the tip is never reached:
            // the taker's own resting offer at the tip stays (mainnet
            // OwnerCount 4). Our sweep below self-reaped it (OwnerCount 3,
            // offer + page gone) before the tail took the same pool fill.
            // Skip the sweep when the anchored slice at this level covers
            // what is left; the tail turn then fills exactly as mainnet.
            let amm_covers_want = amm
                .as_ref()
                .and_then(|a| crate::tx::amm_swap::anchored_slice(sandbox, a, pays_leg, gets_leg, q))
                .is_some_and(|(si, so)| {
                    let covers = if sell { me_cmp(si, rem_gets).is_ge() } else { me_cmp(so, rem_pays).is_ge() };
                    // Finding 191: the pool's turn pre-empts the tip only when
                    // its anchored offer is itself INSIDE the limit. Beyond it,
                    // `tryAMM`'s offer fails the quality threshold, nothing is
                    // consumed, `execOffer` steps onto the tip and a self-offer
                    // there is removed. #106803506 C44893FAAF3C: at the third
                    // self-ask's level (1.42388e-6 USD/drop) the XRP/USD.rvYA
                    // pool's synthetic anchored there × 1.0015 = 1.4260e-6
                    // misses the inflated limit 1.42446e-6 — rippled removes
                    // the ask ("Strand found dry in rev") and rests the bid; we
                    // took the pool's coverage as reason to skip the sweep and
                    // left the ask, its page and an OwnerCount unit behind.
                    let inside = rate_of_me(gross_in(pay_in_rate, si), so)
                        .is_some_and(|ub| ub != 0 && ub <= threshold_self);
                    covers && inside
                });
            if amm_covers_want && offer_crossing && q <= threshold_self {
                // Finding 201: `tryAMM` runs ONCE per pass, at the FIRST tip's
                // quality (BookStep::forEachOffer: `if (tryAMM(offers.tip().
                // quality())) do { execOffer(tip) } while (offers.step())`),
                // and `execOffer` removes a self-offer before it looks at any
                // amount (limitSelfCrossQuality). So when the previous level's
                // tip was the taker's own offer and the sweep removed it, the
                // same pass steps straight onto THIS level's tip: a self-offer
                // here is removed too, and no pool offer anchored at this
                // level ever exists to "cover the want". Only the leading
                // self-offers go — the first stranger's offer beyond the net
                // limit ends the pass. #106806465 C94E3A3CD3DA (rsRdjxq24y,
                // 9.533549 USD for 6654796 drops against its own two XRP asks
                // and the USD/XRP pool): pass 1 is the pool slice anchored on
                // the first ask, pass 2 finds the spot already there, removes
                // both asks and runs dry ("Strand found dry in rev"); we
                // removed the first, saw the pool cover the rest at the
                // second's level, and left it — offer, page, OwnerCount.
                if prev_level_self_reaped {
                    if let Some(page) = json_at(sandbox, &dk) {
                        let entries: Vec<String> = page
                            .get("Indexes")
                            .and_then(|v| v.as_array())
                            .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                            .unwrap_or_default();
                        for ent in entries {
                            let Some(okey) = hex::decode(&ent)
                                .ok()
                                .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                                .map(xrpl_core::types::Hash256)
                            else { continue };
                            let Some(offer) = json_at(sandbox, &okey) else { continue };
                            if offer.get("LedgerEntryType").and_then(|v| v.as_str()) != Some("Offer") {
                                continue;
                            }
                            let Some(maker) = offer.get("Account").and_then(|v| v.as_str()).and_then(decode20)
                            else { continue };
                            if &maker != taker {
                                break;
                            }
                            if std::env::var("DX_WALK").is_ok() {
                                eprintln!("DX_WALK selfreap (pass walking on) q={q:016x} okey={}", hex::encode(okey.0));
                            }
                            delete_maker_offer(sandbox, &okey, &offer, &maker);
                            stale.push(okey);
                            level_self_reaped = true;
                        }
                    }
                    prev_level_self_reaped = level_self_reaped;
                }
                if std::env::var("DX_WALK").is_ok() {
                    eprintln!("DX_WALK level {q:016x}: anchored pool covers the want — sweep skipped");
                }
                break 'dirs;
            }
            if offer_crossing && threshold_self != 0
                && threshold_self != u64::MAX && q <= threshold_self
                && *sweep_admitted.get_or_insert_with(|| {
                    match amm.as_ref().and_then(|a| {
                        crate::tx::amm_swap::anchored_slice(sandbox, a, pays_leg, gets_leg, q)
                    }) {
                        Some((si, so)) => rate_of_me(gross_in(pay_in_rate, si), so)
                            .is_some_and(|ub| ub != 0 && ub <= threshold_self),
                        None => true,
                    }
                })
            {
                let mut page_key_h = dk;
                'sweep: for _ in 0..10_000 {
                    let Some(page) = json_at(sandbox, &page_key_h) else { break };
                    let entries: Vec<String> = page
                        .get("Indexes")
                        .and_then(|v| v.as_array())
                        .map(|a| {
                            a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()
                        })
                        .unwrap_or_default();
                    for ent in entries {
                        let Some(okey) = hex::decode(&ent)
                            .ok()
                            .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                            .map(xrpl_core::types::Hash256)
                        else { continue };
                        let Some(offer) = json_at(sandbox, &okey) else { continue };
                        if offer.get("LedgerEntryType").and_then(|v| v.as_str())
                            != Some("Offer")
                        {
                            continue;
                        }
                        let Some(maker) =
                            offer.get("Account").and_then(|v| v.as_str()).and_then(decode20)
                        else { continue };
                        if &maker == taker {
                            if std::env::var("DX_WALK").is_ok() {
                                eprintln!(
                                    "DX_WALK selfreap q={q:016x} okey={}",
                                    hex::encode(okey.0)
                                );
                            }
                            delete_maker_offer(sandbox, &okey, &offer, &maker);
                            stale.push(okey);
                            level_self_reaped = true;
                            continue;
                        }
                        if reap_if_dead(
                            sandbox, &okey, &offer, &maker, pays_leg, gets_leg,
                            Some(&mut oc0), stale, Some(&drained_level),
                        ) {
                            continue;
                        }
                        // Finding 163 (#106771950 B1283A3C1288, again at
                        // #106772087 and #106772093 — rBTwLga3i2 buying 1M
                        // XRP with 1,380,000.5 USD.Bitstamp): the tip is
                        // rsRdjxq2's 2208-drop dust offer FILED at
                        // 1.3800013e-6 USD/drop, a hair beyond the strict
                        // 1.3800005e-6 limit but inside the 1.0015-inflated
                        // one, while its OWN amounts (0.0030459516 USD for
                        // 2208 drops) price at 1.3795e-6 — inside strict.
                        // rippled gates the level on the filed quality
                        // against the inflated `qualityThreshold_`, attempts
                        // the offer, consumes it WHOLE at its own amounts,
                        // and the strand check passes: net 1.3795e-6 ≤ the
                        // limit. Mainnet moves 2208 drops and two USD lines
                        // and rests 1380000.496952959 for 999999997792; we
                        // ended the walk here, crossed nothing and rested the
                        // full offer. A live foreign offer on this level is
                        // ATTEMPTED like any other: the pass judge decides
                        // (a PARTIAL fill priced at the filed rate still
                        // misses the limit and ends the pass, as before).
                        attempt_beyond = true;
                        break 'sweep;
                    }
                    let next = page.get("IndexNext").map(dirnum).unwrap_or(0);
                    if next == 0 {
                        break;
                    }
                    page_key_h = keylet::dir_page_key(&dk, next);
                }
                if !attempt_beyond {
                    continue;
                }
                if std::env::var("DX_BOOK").is_ok() {
                    eprintln!("DX_BOOK level {q:016x} beyond strict, inside inflated — attempting its live tip (F163)");
                }
            } else {
            // rippled's offer stream has no quality gate for STEPPING: once
            // the strand was BUILT, rev keeps stepping past DEAD offers on
            // levels beyond the limit — reaping them — until a LIVE offer
            // stops it (`checkQualityThreshold` ends the walk at execution,
            // not at step). #106091383 6DCDD907: after the 1914.82 RLUSD
            // fill, mainnet reaps the expired offers on the beyond-limit
            // 4F03CA62 level (3 deletions + the owner root we were missing)
            // before the live beyond-limit tip ends the walk. A strand never
            // built reaps nothing — #105795013 rests in 4 nodes and leaves
            // the expired E39542EC alone.
            if stream_ran {
                if reap_to_live_head(sandbox, &dk, pays_leg, gets_leg, Some(&mut oc0), stale, Some(&drained_level)) {
                    break 'dirs;
                }
                continue;
            }
            break;
            }
        }
        // AMM turn: consume pool liquidity while its spot quality strictly
        // beats this book level (anchored so the book resumes at `q`).
        //
        // ONE turn per PASS, not per level. rippled calls `tryAMM` exactly once
        // per `forEachOffer`, anchored on the first live tip
        // (BookStep.cpp:855-865), and a pass ends only when an offer is really
        // CONSUMED — the strand then re-runs and the pool gets another turn. An
        // offer merely REMOVED never ends the pass: `limitSelfCrossQuality`
        // returns before anything is consumed and the walk keeps stepping
        // inside the same `forEachOffer`, with no second `tryAMM`.
        //
        // #105945386 7EF34E79F13A: the two levels ahead of the pool hold
        // nothing but the taker's OWN offers, so re-anchoring on each of them
        // took three slices (182925 + 113464 + 422213 drops) that bought the
        // order outright. rippled takes ONE slice of 182925 and then flows the
        // remaining 535677 as a single pass costing 46.96292384379671 SPEPE —
        // one unit past its own limit — which the achieved-quality check then
        // rejects, leaving exactly that remainder to rest.
        //
        // ...AND ONLY ON A LEVEL THE TAKER COULD ACTUALLY TRADE. `tryAMM` is
        // handed `offers.tip().quality()`, and a tip beyond the limit is not a
        // tip the stream ever reaches — rippled then calls it with NO clob
        // quality at all, which is `maxOffer`, and `limitOut` trims that to the
        // limit instead. Anchoring to an unreachable level sizes the slice off
        // a price the taker rejected.
        //
        // #106295504 E9F363D7 (and #106297489 3BEC441E, the same market maker
        // hours later): tfSell|tfPassive, 1250 XRP for 16.604535 SOL, so a
        // limit of 75280230.658627. The book's tip is 75323299.971751 — WORSE —
        // and the XRP/SOL pool sits between them at 75152490.428151. rippled
        // builds maxOffer, trims it, flows 133055 drops realising
        // 75280687.18924356, misses its own limit by 6.06e-6 (past the 1e-7
        // forgiveness) and REJECTS the pass: `Total flow: in: 0 out: 0`, the
        // offer rests whole. Anchored to that unreachable tip we sized 128056
        // drops instead, whose realised quality CLEARS the limit — so we
        // crossed a pool mainnet never touched, three extra mutations.
        // The break below then falls through to the unanchored tail turn, which
        // is exactly the call rippled makes.
        if let Some(a) = amm.as_ref().filter(|_| prev_level_crossed && (q <= threshold || attempt_beyond)) {
            if std::env::var("DX_AMM").is_ok() {
                eprintln!("DX_AMM site=direct-walk q={q:x}");
            }
            // A turn happens at a level head: close the open level's debit
            // (harmless when the turn declines — the level was ending
            // anyway). The slice itself settles per-slice inside consume.
            settle_taker!();
            taker_accs = ((0, 0), (0, 0));
            acc_level = None;
            drained_level.clear();
            // Finding 208 (#106822626 6648A9506CFC, rLwycuCDDt tfSell 227.93
            // RLUSD holding 159.3804149074318): rippled's DirectStepI rev pass
            // bounds the taker's in by `balanceHookIOU` = min(live line,
            // original − Σdebits). The walk's `rem_gets` is the second figure
            // (the fold of the spends); the LINE, adjusted sequentially at 16
            // digits, can sit an ulp under it — 159.3804149074318 −
            // 27.56231189237938 is 131.81810301505242 and keeps …524, losing
            // 2e-14. The CLOB fill already takes the line (finding 174); the
            // pool turn sized its exhausting slice at the fold's
            // 74.92888707773091 against a line holding …089 and left it at
            // −2e-14 where mainnet closes it at exact zero. Bound the turn by
            // the line, and a turn that drains the line ends the walk — every
            // later rev pass finds the source dry.
            // The crossing walk only: the offer flow's sizing walks and the
            // payment engine's hops run this walk in payment mode with a
            // budget that is not a line the taker holds.
            let rg_turn = if offer_crossing && pay_in_rate.is_none() { line_bound_gross(sandbox, taker, gets_leg, rem_gets) } else { rem_gets };
            let line_bound = me_cmp(rg_turn, rem_gets).is_lt();
            if line_bound && std::env::var("DX_AMM").is_ok() {
                eprintln!("DX_AMM F208 line-bound rem_gets={rem_gets:?} -> {rg_turn:?}");
            }
            let (rp, rg, used) = amm_turn(
                amm_fib.as_deref_mut(), sandbox, a, taker, beneficiary,
                benef_net.map(|(r, na)| (r, na, ask0)),
                // Finding 194: on a FEE-LESS in-leg the remaining gross cap IS
                // rippled's `remainingIn` — SendMax less the ascending 16-digit
                // fold of the saved per-iteration ins — which `rem_gets` already
                // carries; the running `in_gross_spent` chain folds in fill
                // order and can sit an ulp apart. #106804619 91FE04938B23
                // (tfSell|tfIoC, 50M FUZZY, five iterations): the exhausting
                // pool slice was sized at 14120619.07956684 but the taker's
                // line was debited the chain's …685 — one ulp high.
                gets_gross_cap.map(|c| if pay_in_rate.is_none() { rg_turn } else { me_sub(c, in_gross_spent) }), rem_pays, rg_turn,
                pays_leg, gets_leg, threshold, threshold_self, sell, Some(q), pay_in_rate,
                None,
            );
            if !used && crate::tx::amm_swap::take_turn_rejected() {
                // Finding 339: the pool won the turn and its slice was
                // "Path rejected by limitQuality" — rippled breaks out of
                // flow(); the level's offers are never visited.
                if std::env::var("DX_AMM").is_ok() {
                    eprintln!("DX_AMM pool took the iteration and yielded nothing usable (limit reject or dry swap) → walk ends (F339/F341)");
                }
                walk_ended_by_pool = true;
                break 'dirs;
            }
            let line_drained = line_bound && used && me_is_zero(rg);
            // Re-express the turn's remainder against the walk's own budget:
            // the slice took rg_turn − rg.
            let rg = if line_bound { me_sub(rem_gets, me_sub(rg_turn, rg)) } else { rg };
            // Finding 159: the slice opens this pass's totals — but only when
            // the level's offers can join the same iteration.
            //
            // Finding 163: `execOffer` anchors an iteration on its FIRST
            // offer's quality (`ofrQ`, BookStep.cpp:712-720), and the AMM
            // offer's quality is `Quality{amounts}` of the slice itself
            // (AMMLiquidity.cpp:211). An anchored slice is sized to the tip's
            // quality, so with two IOUs the 16-digit rates coincide and the
            // tip follows in the same iteration (q200: 6980735 drops for
            // 67.015056 CNY encodes to the tip's 104166.6666666667). With
            // XRP on one side the whole-drop rounding leaves them apart, the
            // tip returns false, and the slice is alone: the next iteration's
            // `tryAMM` declines ("higher clob quality") and the tip is judged
            // by ITSELF — q120 (#106734370): the 5 XRP tip fill "rejected by
            // limitQuality" after the 99.673705 XRP slice went through.
            let turn_same_level = used && rate_of_me(me_sub(rem_gets, rg), me_sub(rem_pays, rp)) == Some(q);
            pass_tot = match used {
                true => {
                    let (si, so) = (me_sub(rem_gets, rg), me_sub(rem_pays, rp));
                    let same_iteration = turn_same_level;
                    if std::env::var("DX_AMM").is_ok() {
                        eprintln!(
                            "DX_AMM slice q={:?} level q={q:016x} same_iteration={same_iteration}",
                            rate_of_me(si, so).map(|r| format!("{r:016x}"))
                        );
                    }
                    if same_iteration { (si, so) } else { ((0, 0), (0, 0)) }
                }
                false => ((0, 0), (0, 0)),
            };
            if used {
                // Mirror of the slice settlement's own gross (settle_slice):
                // exhausting rem_gets takes the remaining cap, else gross_in.
                let slice_net = me_sub(rem_gets, rg);
                let g = match gets_gross_cap {
                    // Finding 274: the exhausting slice's bookkeeping in is
                    // rippled's `remainingIn` — `sendMax − sum(savedIns)`, the
                    // sixteen-digit sorted-multiset fold of the ITERATIONS'
                    // ins (one book level or one pool slice each), not the
                    // walk's exact running total. The two part by an ULP as
                    // soon as a level held two offers (rippled folds their sum
                    // as one entry, the per-fill list folds two), and that ULP
                    // is what the FillOrKill judge at the tail reads.
                    // #106913895 24DB4E147B09: rippled's last iteration is
                    // in-limited to 31.09117340575 and the closing fold lands
                    // 1e-11 short of TakerGets → tecPATH_PARTIAL → tecKILLED;
                    // the running total sized ours to …576 and the fold closed
                    // exactly. Fee-free crossings only: with a gateway rate
                    // the gross per-fill fold of Finding 236 stands.
                    Some(cap) if me_is_zero(rg) && fold_rem && pay_in_rate.is_none() => {
                        let mut sl = saved_level_ins.clone();
                        if !level_ins.is_empty() {
                            let mut li = level_ins.clone();
                            sl.push(fold16(&mut li));
                        }
                        rem_from_fold(cap, &sl)
                    }
                    Some(cap) if me_is_zero(rg) => me_sub(cap, in_gross_spent),
                    _ => gross_in(pay_in_rate, slice_net),
                };
                in_gross_spent = stamount_signed_add(false, in_gross_spent, false, g).1;
                saved_ins.push(g);
                // Finding 133: a pool slice is its own iteration.
                outer_debits = stamount_signed_add(false, outer_debits, false, g).1;
            }
            // An AMM slice is its own flow iteration (BookStep.cpp:818):
            // bank the pending level entry, then the slice's out, and
            // re-derive from the fold.
            if fold_rem && used {
                if !me_is_zero(level_out_acc) {
                    saved_level_outs.push(level_out_acc);
                    level_out_acc = (0, 0);
                }
                let slice_out = me_sub(rem_pays, rp);
                if !me_is_zero(slice_out) {
                    saved_level_outs.push(slice_out);
                }
                rem_pays = if offer_crossing && !pays_leg.xrp {
                    // finding 173: 16-digit remainingOut (see the per-fill fold)
                    let (neg, m) = stamount_signed_add(false, out_req0, true, fold16(&mut saved_level_outs));
                    if neg { (0, 0) } else { m }
                } else {
                    me_sub(out_req0, fold16(&mut saved_level_outs))
                };
                if !level_ins.is_empty() {
                    saved_level_ins.push(fold16(&mut level_ins));
                    level_ins.clear();
                    level_in_acc = (0, 0);
                }
                let slice_in = me_sub(rem_gets, rg);
                if !me_is_zero(slice_in) {
                    saved_level_ins.push(slice_in);
                }
            } else {
                rem_pays = rp;
            }
            if used {
                // Finding 232: a pool turn whose slice sits off this level's
                // quality ends the iteration BEFORE the level's own offers are
                // reached (`*ofrQ != offer.quality()`), so the next iteration
                // opens with its tip right HERE, still inside the strict limit
                // — and Finding 191's rule says the beyond-strict sweep is
                // judged once, at that tip, on the post-turn pool. Judging it
                // lazily at the first beyond-strict level instead composes the
                // anchored synthetic THERE with trIn, which can miss the
                // inflated limit and refuse a sweep rippled performs.
                // #106848591 85AFE71190C6 (rLtCVnojyd sells 0.00378849264 BTC
                // for 206.4 XRP): the pool turns first at the taker's own
                // 4A068493 level (slice 4A0683F4 ≠ level, iteration ends),
                // the next iteration's tip is that same self-offer — pool now
                // AT the level, no synthetic, sweep admitted — and rippled
                // steps on to remove the second self-offer 9723F6B9 on the
                // beyond-strict 4A0685AD level (inside the inflated limit,
                // BookStep.cpp:439 limitSelfCrossQuality). We judged at
                // 4A0685AD, where the anchored synthetic × trIn failed, and
                // left the offer, its page and one OwnerCount unit behind.
                // A same-level slice keeps the iteration going through this
                // level's offers, so the next tip is a later level and the
                // lazy judgement there is the right one.
                sweep_admitted = (!turn_same_level && q <= threshold).then(|| {
                    let admitted = match crate::tx::amm_swap::anchored_slice(sandbox, a, pays_leg, gets_leg, q) {
                        Some((si, so)) => rate_of_me(gross_in(pay_in_rate, si), so)
                            .is_some_and(|ub| ub != 0 && ub <= threshold_self),
                        None => true,
                    };
                    if std::env::var("DX_BOOK").is_ok() {
                        eprintln!("DX_BOOK F232 post-turn tip stays at {q:016x}: sweep admitted={admitted}");
                    }
                    admitted
                });
            }
            rem_gets = if fold_rem && used && !in_fold_off {
                stamount_signed_add(false, in_req0, true, fold16(&mut saved_level_ins)).1
            } else {
                rg
            };
            if line_drained {
                rem_gets = (0, 0);
                in_fold_off = true;
            }
            crossed += used as u32;
            if done(rem_pays, rem_gets) {
                // Finding 285 (#106983955 D4DD62F77155, rDsxqzXU paying itself
                // 999999999999999 XRP for USD.rKiCet8 from a 29.99 USD line):
                // the pool's slice at the tip's quality takes everything the
                // taker HOLDS, but rippled's rev pass is sized by the strand's
                // WANT (finding 114): it consumes r4L6ZLHk's tip whole in the
                // sandbox, steps on, and permRmOffers rGSooBxyk's EXPIRED
                // 657585B0C18C on the next level — offer, its emptied page
                // 06725EA8BE24, the owner's count — before the DirectStep
                // limits the strand to the 29.99. Finding 244 withdrew the
                // stepping for a pool-served pass whose slice met the whole
                // want (#106873753); the rule is the WANT: with output still
                // wanted the stream steps onto the book exactly as after a
                // CLOB-served pass. Mainnet 8 mutations, ours 4.
                // ...and only when the FLOW will iterate again: rippled's loop
                // runs while remainingIn (the SendMax budget) and remainingOut
                // are both positive. #106983955's SendMax is 1e15 USD against
                // a 29.99 line, so iteration 1's rev pass steps the book before
                // the DirectStep finds nothing to spend; #106989105 CFDEA6E1A25E
                // spends its whole 5000000-drop SendMax in iteration 0 and the
                // flow ends there — rippled reaps nothing (finding 287).
                // No known budget (#106889388's in-exhausted partial payment
                // spends its whole SendMax): the flow does not iterate, so the
                // stream does not step.
                let budget_left = match gets_gross_cap {
                    Some(cap) => !me_is_zero(rem_from_fold(cap, &saved_ins)),
                    None => !offer_crossing && crate::tx::amm_swap::flow_funds_bound(),
                };
                // Finding 290 (#106992486 1E418A4F5724, rDireAucG's partial
                // self-payment of a sentinel XRP amount for 226662 ATM through
                // the ATM/XRP pool): ...and only when the pool's offer sat AT
                // this level's quality. `forEachOffer` runs `execOffer` on the
                // CLOB tip right after the AMM offer, and its first test is
                // `*ofrQ != offer.quality() → return false` (BookStep.cpp:
                // 757-760): `ofrQ` is the AMM offer's quality, so a pool
                // offer priced off the tip — the spot-priced maxOffer here,
                // 459164192.94 ATM for 2395603301 drops against a 540711e7
                // tip — ends the pass at the AMM with the tip untouched and
                // nothing stepped (rippled: no "Removing", 4 mutations). Only
                // the anchored offer (changeSpotPriceQuality, quality == the
                // tip's — finding 285's specimen) lets the stream consume the
                // tip and step past it (`pool_offer_at_tip`, set by the
                // consumption that chose `changeSpotPriceQuality`'s offer;
                // the realised slice rate is NOT the test — finding 285's
                // funds-clamped slice lands off the level's encoded rate).
                // We stepped on the budget alone,
                // consumed c43ce18c's tip whole in the scan and reaped
                // fbda64e9's expired FC1110C8 with its page: 8 mutations.
                // Finding 290, the rule as rippled's next iteration runs it:
                // the pool is asked AGAIN on its post-slice balances. An offer
                // (#106992486: changeSpotPriceQuality succeeds, 458941973.19
                // ATM for 2394399550 drops) means `tryAMM` executes it and
                // `execOffer(tip)` fails `*ofrQ != offer.quality()` — the
                // pass ends at the pool, nothing stepped, 4 mutations. No
                // offer (#106983955: "changeSpotPrice calc failed") means the
                // CLOB tip is consumed by the want and the stream steps past
                // it — finding 285's reap of the expired next level.
                let pool_again = amm
                    .as_ref()
                    .is_some_and(|a| crate::tx::amm_swap::pool_would_offer_again(sandbox, a, pays_leg, gets_leg, q));
                if std::env::var("DX_REV").is_ok() {
                    eprintln!("DX_REV F285-site used={used} pool_again={pool_again} rem_pays={rem_pays:?} rem_gets={rem_gets:?} budget_left={budget_left}");
                }
                if used && !pool_again && !me_is_zero(rem_pays) && budget_left {
                    rev_extent_reap(
                        sandbox, &dirs, di, if sell { None } else { Some(rem_pays) },
                        if sell && !offer_crossing { Some(rem_gets) } else { None }, taker,
                        beneficiary, pays_leg, gets_leg, offer_crossing, &mut oc0, stale,
                    );
                }
                break 'dirs;
            }
            // ONE AMM CONSUMPTION PER PAYMENT-ENGINE ITERATION. "At any payment
            // engine iteration, AMM offer can only be consumed once"
            // (BookStep.cpp:818) — so when a payment wants more pool liquidity
            // than one AMM offer gives, rippled ENDS the pass and `flow()`
            // re-enters the strand for the next one. Each iteration writes the
            // maker's residual, so N iterations are N roundings; taking fib
            // slices inside a single pass rounds once and lands elsewhere.
            //
            // #105795329 ED4F899F is the specimen: two rounds of 220.414... and
            // 144.460... spend 193488035 drops + 10 fee, which is mainnet's
            // spend to the drop, and the transaction goes 4 hits to 1.
            //
            // PAYMENTS ONLY. The boundary is only meaningful because
            // `apply_path_payment`'s round loop re-enters the strand with what
            // is left, exactly as `flow()`'s driver does. FlowCross has no such
            // loop, so returning here would abandon the rest of the book rather
            // than come back to it — measured, and it moves the XRP side of an
            // offer-crossing pass that is byte-exact today.
            //
            // Finding 180 (#106770629 FF3E66E6): NOT when the slice was
            // anchored at this level's own quality (`same_iteration`, i.e.
            // `pass_tot` holds it). rippled's forEachOffer runs tryAMM on the
            // funded tip's quality and then every offer AT that quality in the
            // same pass (`ofrQ` is the AMM offer's quality, the tip's), so the
            // pool's 28.0574113498 USDC and rLtCVnoj's 1.538480007399999 reach
            // the RLUSD book as ONE 29.5958913572 and its maker is debited
            // once (7879.338142785851 − 29.59331668965259 = …198); two rounds
            // debited it twice and landed one ulp up (…199). The Fibonacci
            // case above keeps its return — each slice is its own iteration.
            if used && !offer_crossing && me_is_zero(pass_tot.0) {
                settle_taker!();
                return (rem_pays, rem_gets, crossed, in_gross_spent);
            }
        }
        // Set when this level CONSUMES an offer, which is what ends a pass and
        // earns the pool its next turn. Removals leave it false.
        let mut level_crossed = false;
        if std::env::var("DX_BOOK").is_ok() {
            eprintln!("DX_BOOK dir q={q:016x} threshold={threshold:016x} cross={} attempt_beyond={attempt_beyond}", q <= threshold);
        }
        if std::env::var("DX_REV").is_ok() {
            eprintln!("DX_REV level-entry site q={q:016x} rem_pays={rem_pays:?} rem_gets={rem_gets:?} sell={sell}");
        }
        // Finding 114: rippled's rev pass steps this level by the WANT, not by
        // the taker's funds — reap what that stepping reaches before the funded
        // walk below sizes the fills (`rev_extent_reap`).
        //
        // Finding 289 (#106991212 0B722FF6EA7F, r9tcGwSyYP paying itself
        // 0.071 RLUSD for 50000 drops, XRP → XUSD → USDC.axl → RLUSD, the
        // first two hops pool-served): the last hop's fwd pass carries
        // 0.0710127 USDC.axl onto the RLUSD book, where rpkHXWZu's head
        // offer wants 97.3 — `fwdImp` fills a sliver of it and its stream
        // never steps (`remainingIn` is spent). An in-driven walk here passed
        // NO cap (`sell` → None, finding 239's sell-rev rule), consumed the
        // head whole and stepped across three levels reaping rDeXHakZ's dead
        // 9D93A8D8, 2D5A2C4F, DD06C71B with their pages: 17 mutations against
        // mainnet's 9. A payment's in-driven pass is capped by its carry.
        rev_extent_reap(
            sandbox, &dirs, di, if sell { None } else { Some(rem_pays) },
            if sell && !offer_crossing { Some(rem_gets) } else { None }, taker, beneficiary,
            pays_leg, gets_leg, offer_crossing, &mut oc0, stale,
        );
        let mut page_key_h = dk;
        for _ in 0..10_000 {
            let Some(page) = json_at(sandbox, &page_key_h) else { break };
            if std::env::var("DX_WALK").is_ok() {
                eprintln!("DX_WALK page={} json={}", hex::encode(page_key_h.0), page);
            }
            let entries: Vec<String> = page
                .get("Indexes")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
                .unwrap_or_default();
            for ent in entries {
                let Some(okey) = hex::decode(&ent)
                    .ok()
                    .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                    .map(xrpl_core::types::Hash256)
                else { continue };
                if std::env::var("DX_WALK").is_ok() {
                    let o = json_at(sandbox, &okey);
                    eprintln!(
                        "DX_WALK entry={} loaded={} type={:?}",
                        &ent[..16],
                        o.is_some(),
                        o.as_ref().and_then(|v| v.get("LedgerEntryType").and_then(|t| t.as_str())).unwrap_or("-"),
                    );
                }
                let Some(offer) = json_at(sandbox, &okey) else { continue };
                if offer.get("LedgerEntryType").and_then(|v| v.as_str()) != Some("Offer") {
                    continue;
                }
                let Some(maker) = offer.get("Account").and_then(|v| v.as_str()).and_then(decode20)
                else { continue };
                if trailing {
                    if reap_if_dead(sandbox, &okey, &offer, &maker, pays_leg, gets_leg, Some(&mut oc0), stale, Some(&drained_level)) {
                        continue;
                    }
                    break 'dirs;
                }
                if offer_crossing && &maker == taker {
                    // Self-crossing: rippled cancels the older own offer.
                    //
                    // ⚠ OFFER CROSSING ONLY. A PAYMENT consumes the payer's own
                    // offer like anyone else's: `BookPaymentStep::
                    // limitSelfCrossQuality` is `{ return false; }` under the
                    // comment "Never limit self cross quality on a payment"
                    // (BookStep.cpp:295-308); the removal lives solely in
                    // `BookOfferCrossingStep`.
                    //
                    // #106137720 `F2C989D4843A`: a circular-arb Payment
                    // (Account == Destination) sells CNY for XRP with
                    // tfPartialPayment. The CNY→XRP book holds exactly ONE
                    // offer and the payer owns it — 960 852 drops against a
                    // DeliverMin of 1 937 153 — so mainnet crosses it, falls
                    // short and returns tecPATH_PARTIAL. Cancelling it
                    // unconditionally emptied the book and gave tecPATH_DRY.
                    delete_maker_offer(sandbox, &okey, &offer, &maker);
                    stale.push(okey);
                    // Finding 201: this removal is rippled's `execOffer` on the
                    // tip after `tryAMM` — the pass walks on to the next level.
                    level_self_reaped = true;
                    if self_anchor_q.is_none() {
                        self_anchor_q = Some(q);
                    }
                    continue;
                }
                // Expired offers are never crossed — the stream collects them
                // as removable and they are deleted (`hasExpired`: expiry is
                // reached once parentCloseTime >= Expiration, so the base
                // ledger's close time is the one to test).
                // #105776250 CD408C1D crosses a book whose head expired 17s
                // before the parent closed; mainnet deletes it and kills the
                // offer, we consumed it.
                if let Some(exp) = offer.get("Expiration").and_then(|v| v.as_u64()) {
                    if exp != 0 && sandbox.base().header.close_time as u64 >= exp {
                        delete_maker_offer(sandbox, &okey, &offer, &maker);
                        stale.push(okey);
                        continue;
                    }
                }
                let (Some(m_gives0), Some(m_wants0)) = (
                    offer.get("TakerGets").and_then(keylet::amount_mant_exp),
                    offer.get("TakerPays").and_then(keylet::amount_mant_exp),
                ) else { continue };
                if m_gives0.0 == 0 || m_wants0.0 == 0 {
                    delete_maker_offer(sandbox, &okey, &offer, &maker);
                    stale.push(okey);
                    continue;
                }
                // Finding 116 (#106732842 7BD990E595DF): the taker's limit is
                // judged by the LEVEL's quality, never by the offer's own
                // recomputed rate. `execOffer` asks
                // `checkQualityThreshold(offer.quality())` (BookStep.cpp:763)
                // and `offer.quality()` is the directory's — the stream builds
                // every offer as `TOffer(entry, tip_.quality())`
                // (OfferStream.cpp:232). The specimen's maker 16DAB624 sits on
                // a page that TIES the taker's limit (2932794955540523e-10)
                // while its own 5254632/17.91680659458702 encodes one ULP
                // worse; it is underfunded (12.709 of 17.917 "666"), so the
                // funds-limited fill floors to 3727433 drops and realises a
                // rate inside the limit — mainnet crosses it, deletes it and
                // rests the taker's 7.009 remainder. An own-rate pre-screen
                // here skipped it and rested the taker's full offer.
                //
                // The pre-screen was added for #105787531 BB6660FA — same
                // tie, fully funded — where mainnet leaves the maker untouched.
                // That outcome is the achieved-quality judge's below: a fill
                // that takes the WHOLE offer moves its own amounts verbatim,
                // realises exactly the own rate, one ULP over the limit, and
                // rippled rejects the pass ("Path rejected by limitQuality").
                // Both specimens fall out of the judge alone.
                let funded_raw = walk_available(sandbox, &maker, pays_leg, Some(&mut oc0));
                // Finding 112: rippled's stream removes a dust remainder whose
                // recomputed quality is worse than its directory's, unexecuted.
                if small_increased_q_offer(q, m_wants0, m_gives0, funded_raw, &maker, pays_leg, gets_leg) {
                    // Finding 277 (see `live_head`): "became tiny" — the owner's
                    // funds moved in this transaction — is the strand's own
                    // removal, discarded with a rejected trial or a kill; only
                    // "found tiny" is `permRmOffer`ed.
                    let became = deferred_load(sandbox).contains_key(&deferred_key(&maker, pays_leg));
                    if std::env::var("DX_WALK").is_ok() {
                        eprintln!("DX_WALK rm-small-increased-q okey={} q={q:x} became={became}", hex::encode(okey.0));
                    }
                    delete_maker_offer(sandbox, &okey, &offer, &maker);
                    stale.push(okey);
                    if became {
                        soft_stale_mark(&okey);
                    }
                    continue;
                }
                if std::env::var("DX_WALK").is_ok() {
                    eprintln!(
                        "DX_WALK maker={} okey={} gives0={m_gives0:?} wants0={m_wants0:?} funded={funded_raw:?} rem_pays={rem_pays:?} rem_gets={rem_gets:?}",
                        hex::encode(maker),
                        hex::encode(okey.0),
                    );
                }
                if me_is_zero(funded_raw) {
                    // Unfunded offers found during the walk are removed —
                    // permanently unless THIS iteration drained the owner
                    // (finding 153: "became unfunded").
                    delete_maker_offer(sandbox, &okey, &offer, &maker);
                    stale.push(okey);
                    if drained_level.contains(&(maker, pays_leg.cur)) {
                        soft_stale_mark(&okey);
                    }
                    continue;
                }
                // Sizing sees the DELIVERABLE funds (F55); the reap above
                // judged the raw balance.
                // CROSSING ONLY: a payment strand's next hop charges the
                // out-fee itself (rippleSend at the following DirectStep) —
                // charging it here too double-debited the makers and broke
                // soak-98 at #106674462, 25-ledger cascade (the second-site
                // law: two sites enforcing one fee is the nastier case). An
                // offer crossing's strand ENDS at the taker, so the walk is
                // the only site — C3ECD3's drained-to-zero maker pins it.
                let w_orate = if offer_crossing {
                    maker_out_rate(sandbox, pays_leg, &maker, beneficiary)
                } else {
                    None
                };
                let funded = match w_orate {
                    Some(r) => mul_ratio(funded_raw, 1_000_000_000, r as u128, false),
                    None => funded_raw,
                };
                // `step` applies the tiny-offer test to every offer it reaches,
                // not just the ones ahead of the head (OfferStream.cpp:302).
                if is_dust_offer(sandbox, &maker, m_wants0, m_gives0, pays_leg, gets_leg) {
                    delete_maker_offer(sandbox, &okey, &offer, &maker);
                    stale.push(okey);
                    continue;
                }
                let m_gives = if me_cmp(funded, m_gives0).is_lt() { funded } else { m_gives0 };
                // A sell takes the whole maker offer (bounded only by rem_gets
                // below); a buy stops at the wanted rem_pays.
                let buy_bound = !sell && me_cmp(rem_pays, m_gives).is_lt();
                let mut give = if buy_bound { rem_pays } else { m_gives };
                // Track whether the TAKER's own side bounds this fill. The
                // achieved-quality re-check below only rejects (IoC/FoK style)
                // when it does — a taker whose partial buy or gets-side clamp
                // floors the output worse than its limit. A maker that is simply
                // UNDERFUNDED at the book quality is crossed to its funded amount
                // and the taker rests the remainder; rippled does not re-reject
                // that, so the ≤1e-7 round-up on `pay` must not strand the whole
                // offer (#105672435 B409D45C: best maker 499CA86D is funded only
                // 22.283542 of 22.928591 at the taker's EXACT limit q=0x5a091beb…
                // — we rested full, mainnet crossed it and rested 0.645).
                let mut taker_clamped = buy_bound;
                // Finding 174: when the line-bound below sizes the fill, the
                // taker's GROSS is that bound verbatim — DirectStepI::rev
                // "Limiting … in: maxSrcToDst" — not the net re-grossed
                // (#106782303 74294420: the line held 0.001900570613249341
                // BTC at rate 1.002; the walk's gross budget remainder read
                // …342, one ulp over, and we drove the line to −1e-18).
                let mut bound_gross: Option<Me> = None;
                // Set when the RATED in-clamp below sizes this fill off the
                // remaining GROSS budget: the settlement then debits that
                // remainder verbatim and the walk's net residual is spent
                // round-down dust, not liquidity still owed.
                let mut in_exhausted = false;
                if pays_leg.xrp {
                    give = (me_rescale(give, 0, false), 0);
                }
                // Price the fill through the offer's ENCODED quality, not its
                // raw TakerPays/TakerGets ratio. `Quality::ceil_out` is
                //   result.in = mulRound(limit, quality.rate(), asset, roundUp)
                // (Quality.cpp ceilOutImpl, and `ceil_out` always passes
                // roundUp=true), and `quality.rate()` is the 16-digit rate the
                // BookDirectory encodes — which is what `q` already carries.
                //
                // The two differ in the last digit, and that digit decides
                // whether the achieved-quality judge below fires.
                // #105924683 E7399DA36A79: maker 3B4AD7E0 is 709289 drops for
                // 61 SPEPE, and the fill takes 418487 drops.
                //   raw 418487*61/709289 = 35.9905581504859091…, ceil ->
                //                          35.99055815048591  <- what we had
                //   encoded rate 0.00008600161570248517 (ceil of the raw
                //     ratio's …51647…, and the value `book_offers` reports)
                //   mulRound(418487, rate, up) = 35.99055815048592 <- rippled
                // One ulp, and it is load-bearing: at …591 the achieved rate
                // TIES the taker's limit and the pass is kept; at …592 it is
                // 3 units worse and rippled discards the whole pass —
                //   Path rejected by limitQuality
                //     limit: 5773207684604483397  path q: 5773207684604483400
                // then rests the remainder. We crossed it: 9 muts against 7.
                // A fill that takes the WHOLE offer transfers the offer's own
                // amounts verbatim — rippled starts every fill from
                // `auto ofrAmt = offer.amount()` (BookStep.cpp:769) and only
                // re-prices through the quality when a limit actually BINDS
                // (`limitStepIn`/`limitStepOut`, :635-679, both guarded by
                // `if (limit < stpAmt.…)`).
                //
                // Pricing an unbound fill through the BookDirectory rate instead
                // is wrong whenever an offer's own ratio has drifted from the
                // page it sits on, and it drifts as soon as the offer is
                // partially consumed. #105828322 17A866423C61, maker 8101994315B3
                // offering 179.501643 RLUSD for 164467776 drops:
                //   own ratio 916246.6329068642 -> 164467776   <- mainnet
                //   page rate 916246.7164381367 -> 164467790.99 -> 164467790
                // 14 drops overpaid on a fully-consumed offer. rippled uses that
                // same page rate for strand ADMISSION — its FLOWDBG prints
                // `strandQ 916246.7164381367` — which is why the quality is
                // right and the payment is not.
                let full_offer = !buy_bound && me_cmp(funded, m_gives0).is_ge();
                let mut pay = if full_offer {
                    m_wants0
                } else if buy_bound {
                    // Taker-out-limited partial: limitStepOut →
                    // offer.limitOut(…, roundUp = TRUE) (BookStep.cpp:675),
                    // the lossy ceil calibrated on #105924683.
                    mul_round16_up(give, rate_me(q))
                } else {
                    // Maker-FUNDS-limited partial: the funds clamp calls
                    // offer.limitOut(…, roundUp = FALSE) (BookStep.cpp:790)
                    // — the in rounds DOWN. #106455040 530B9F6E via the
                    // full-ledger replay: maker rQ3fNyLjb's XRP runs out at
                    // 998199991 drops and mainnet prices the CNY in at
                    // 9441.640416087924 (floor of …92422…), one ulp under
                    // our ceil.
                    mul_round16_down(give, rate_me(q))
                };
                if gets_leg.xrp {
                    // Whole drops FLOOR, they do not ceil. Observed twice in
                    // libxrpl's own trace (XRPL_FFI_TRACE):
                    //
                    //   #105672435 B409D45C — maker 499CA86D funded 22.283542
                    //   of 22.928591 against TakerPays 5878826. Exact input is
                    //   5713437.2575…; rippled charges `New flow iter: 0
                    //   5713437 22.283542`. Ceiling to 5713438 makes the fill's
                    //   ACHIEVED quality worse than the taker's limit, which is
                    //   what forced the achieved-quality re-check below to be
                    //   narrowed to taker-clamped fills to avoid stranding it.
                    //
                    //   #105814446 2162E284EAB3 — the same drop. Our carry
                    //   23.19788237285018 already equals mainnet's total from
                    //   the first two offers exactly, but we spend the whole
                    //   3061631 SendMax getting there while rippled has ONE
                    //   drop left, which it spends on offer D9D7D788 for
                    //   3e-13 CNY (TakerPays 60930000 -> 60929999) to land the
                    //   full Amount. We stopped 3.1e-13 short.
                    //
                    // The direction follows WHICH SIDE bounds the fill, which
                    // is rippled's rev/fwd split. When the taker's remaining
                    // want bounds it, the input is computed FROM that output
                    // (`rev`) and must round UP so the taker pays enough — that
                    // is how the CNY dust fill costs a whole drop for 3e-13.
                    // When the MAKER's funding bounds it, the output is what is
                    // fixed and the input follows it (`fwd`), rounding DOWN —
                    // B409D45C's 5713437.2575 becomes 5713437, not 5713438.
                    //
                    // Rounding up in both directions overcharges the
                    // owner-limited fill by a drop, and that drop is
                    // load-bearing: it is the difference between reaching the
                    // last offer and stopping short of it.
                    // ...and when the TAKER's remaining want bounds the fill,
                    // that is `limitOut`, which goes through `ceilOutStrict`
                    // rather than `ceilOut` — so the drops come from the STRICT
                    // canonicaliser on the exact product, not from ceiling an
                    // already-16-digit-rounded value. The two disagree by one
                    // drop whenever the product's tail sits below a tenth of a
                    // drop, and #105924683 7CB7E834 is that drop.
                    //
                    // The maker-funding-limited branch keeps the legacy form:
                    // its direction is calibrated by #105672435 B409D45C and
                    // #105814446 2162E284EAB3, and the strict rule would round
                    // B409D45C's 5713437.2575 up to 5713438 where mainnet
                    // charges 5713437.
                    pay = if buy_bound {
                        (mul_round_drops_strict(give, rate_me(q), true), 0)
                    } else {
                        (me_rescale(pay, 0, buy_bound), 0)
                    };
                }
                // CLAMP IN — `ceilOutImpl` ends with exactly this, and it is a
                // named step in rippled's source, not a rounding artefact:
                //     Amounts result(MulRoundFunc(limit, quality.rate(), …), limit);
                //     // Clamp in
                //     if (result.in > amount.in)
                //         result.in = amount.in;
                // (Quality.cpp). An out-limited fill is priced through the
                // offer's QUALITY, and the filed 16-digit rate can price the
                // taker's slightly-smaller `out` at MORE input than the whole
                // offer asks for. The taker can never be charged more than the
                // offer's own TakerPays.
                //
                // #106297387 2B053E4F: hop 0 needs 1537.679915688961 XLM of an
                // offer holding 1537.679915688963 for 244393959 drops.
                //   own ratio  x 158936.82196564192 -> 244393958.99999968 -> 244393959
                //   filed rate x 158936.8226130111  -> 244393959.99544    -> 244393960
                // We charged the filed-rate ceiling; rippled clamps to 244393959,
                // which is the whole TakerPays — so the residual pays side is
                // ZERO and the offer dies. That one clamp is BOTH divergences:
                // a conserved 1-drop overpay (maker +1, sender −1) and the
                // offer surviving as Modified where mainnet Deletes it, taking
                // its book page D58F81E8 and owner-dir entry 171D3DDD with it.
                // Finding 124 (#106735594 982E2CDBD610): `ceilOutImpl`'s "Clamp
                // in" bounds the out-limited input by the OFFER's input — and
                // for an underfunded maker that offer is the funds-limited one,
                // whose input rounds DOWN (`limitOut(…, roundUp=false)` at the
                // funds clamp, BookStep.cpp). rapido's payment wants
                // 2.065196669826816 "666" from rJ4EpEPT's offer funded
                // 2.06519666982682: the want's ceiling is 605278 drops, the
                // funds' floor 605277, and mainnet takes 605277 — the maker's
                // root and residual offer were one drop off in ours.
                let in_cap = if me_cmp(funded, m_gives0).is_lt() {
                    // ceilOutImpl clamps the funds-priced in to the offer's OWN
                    // TakerPays — `if (result.in > amount.in) result.in =
                    // amount.in` (Quality.cpp:92-93). Finding 169c (#106759499
                    // 09D0874A): rHT6EWF9's offer asks 2555012 drops for
                    // 60402.23376675009 FUZZY but holds 60402.23376674909, 1e-9
                    // short; the funds-limited in prices at floor(60402.2337…
                    // × 42.3) = 2555014 and rippled clamps it to 2555012, taking
                    // the whole balance (line → 0 and deleted). We let 2555014
                    // stand, the taker's 2555012 SendMax then re-priced the fill
                    // as in-limited and left 5.9e-11 on the maker's line.
                    let c = mul_round16_down(m_gives, rate_me(q));
                    let c = if gets_leg.xrp { (me_rescale(c, 0, false), 0) } else { c };
                    if me_cmp(c, m_wants0).is_gt() { m_wants0 } else { c }
                } else {
                    m_wants0
                };
                if me_cmp(pay, in_cap).is_gt() {
                    pay = in_cap;
                }
                // DX_PRICE: what the out-limited pricing actually produced,
                // printed BEFORE the clamp test so a fill that does not reach
                // the clamp still says why.
                if std::env::var("DX_CLAMP").is_ok() {
                    eprintln!(
                        "DX_PRICE q={q:016x} give={give:?} full_offer={full_offer} buy_bound={buy_bound} sell={sell} pay={pay:?} rem_gets={rem_gets:?} gets_xrp={}",
                        gets_leg.xrp
                    );
                }
                if me_cmp(pay, rem_gets).is_gt() {
                    pay = rem_gets;
                    taker_clamped = true;
                    // Finding 30 (#106629200 9264210055): the FUNDS-exhausting
                    // fill sizes from the gross-cap chain (STAmount adds — the
                    // stored line's own arithmetic), not the rem_gets me_sub
                    // chain; the two drift ±1 ulp apart over multi-fill
                    // crossings and rippled re-reads the line per iteration.
                    // UNRATED: `pay` takes the remainder verbatim. RATED
                    // (F50, #106679738 DA3C22D8): the remainder is GROSS and
                    // the maker's net is its DIVISION, rounded down —
                    // rippled's in-limited fill is gross-primary end to end:
                    // `stpAmt.in = limit; inLmt = mulRatio(stpAmt.in,
                    // QUALITY_ONE, transferRateIn, roundUp=false)`
                    // (BookStep.cpp limitStepIn). Tracking the net budget
                    // instead re-rounds once too often: sendMax 6.892359…225
                    // grosses to 6.902697718337578, the AMM leg takes
                    // 3.567913642620374, and mainnet's book fill is the
                    // remainder over the rate = 3.329789391629759 where the
                    // net chain said …760 — the class-B line-ULP family.
                    if !gets_leg.xrp {
                        if let Some(cap) = gets_gross_cap {
                            // Finding 118 (#106733048 E4014705, #106732165
                            // 185A4B50): the remainder is an STAmount.
                            // rippled's `remainingIn = sendMax − sum(savedIns)`
                            // (StrandFlow.h flow()) is IOUAmount arithmetic —
                            // sixteen significant digits, nearest, half-even —
                            // and the in-limited fill derives its output from
                            // THAT. An exact 17-digit difference fed the
                            // derivation one digit rippled never had:
                            // 8267788.778091 − 109292.8270744682 is
                            // 8158495.951016531|8 → rippled 8158495.951016532,
                            // out (rate 1) 8158495.951016532; ours kept …5318
                            // and the floor to 16 digits gave …6531 — the
                            // taker's LHT line one ULP short. 200.4 −
                            // 0.2538819407514244 → 200.1461180592486 / 1.002 →
                            // 199.7466248096293 the same way (ours …292).
                            // Offer crossing only: finding 81b pinned the payment
                            // walk's remainders EXACT (#106674444).
                            let verb = if offer_crossing {
                                rem_from_fold(cap, &saved_ins) // F226
                            } else {
                                me_sub(cap, in_gross_spent)
                            };
                            if !me_is_zero(verb) {
                                match transfer_rate(sandbox, gets_leg)
                                    .filter(|_| taker != &gets_leg.issuer)
                                {
                                    // rippled caps the pass by BOTH the line it
                                    // re-reads (the DirectStep's maxSrcToDst) and
                                    // flow()'s remainingIn — the fold — and the
                                    // smaller wins (StrandFlow.h:125 "exceeded
                                    // maxIn"). Unrated, `pay` IS that fold
                                    // (finding 91): the verbatim line remainder
                                    // only ever lowers it. Outside a crossing the
                                    // fold is off and the line chain rules as
                                    // before (finding 30).
                                    None => {
                                        // Finding 122 (#106734208 FDD69EE8, 64
                                        // levels with the budget binding): the
                                        // budget's remainder is the sorted
                                        // fold `rem_gets` carries (finding
                                        // 118), 2066.665195811112 on mainnet;
                                        // the running gross-spend chain said
                                        // …110. A balance-bound fill is capped
                                        // by the line itself below.
                                        if !fold_rem {
                                            pay = verb;
                                        }
                                    }
                                    Some(r) => {
                                        pay = mul_ratio(verb, 1_000_000_000, r as u128, false);
                                        in_exhausted = true;
                                        crate::tx::amm_swap::mark_in_limited();
                                    }
                                }
                            }
                        }
                    }
                    // The IN-limited mirror of the out-limited pricing above.
                    // `Quality::ceil_in` is
                    //   result.out = divRound(limit, quality.rate(), asset, roundUp)
                    // with roundUp always true (Quality.cpp `ceilInImpl`;
                    // `ceil_in` passes /* roundUp */ true) — the input divided
                    // by the offer's ENCODED 16-digit rate, rounded UP, not the
                    // raw TakerGets/TakerPays ratio rounded down.
                    //
                    // Left on the raw ratio by 9426fbe for want of a failing
                    // ledger; #105843839 02A79DBAD8BD is it. That payment
                    // ripples RLUSD -> CNY -> USD -> XRP and every hop is
                    // liquidity-bound, so every hop takes this branch and each
                    // one landed an ulp short:
                    //   hop 0  rippled 193.0651944        ours 193.0651944000001
                    //   hop 1  rippled 28.55994           ours 28.55993999999999
                    //   hop 2  rippled 25940000 drops     ours 25939999
                    // One drop at the end, and it is the difference between
                    // consuming offer 7C982E04 outright (mainnet Deletes it)
                    // and leaving it resting: 11 mutations against 13.
                    //
                    // ⚠ KNOWN GAP, no failing ledger: this rounds up to 16
                    // SIGNIFICANT DIGITS and the XRP rescale below then FLOORS
                    // to whole drops, where rippled's `divRound` with an XRP
                    // asset rounds up to whole DROPS directly. #105843839 is
                    // unaffected — its 16-digit ceil already crosses the drop
                    // boundary — but a fill landing at e.g. 348830.16 drops
                    // gives 348830 here and 348831 in rippled. Do not "fix" it
                    // on inference: the floor direction in this branch is
                    // calibrated by d6f7589 against #105672435 B409D45C and
                    // #105814446 2162E284EAB3.
                    // ROUNDS DOWN. This is the INPUT-LIMITED branch, and it is
                    // BookStep.cpp:653 verbatim — not inference:
                    //   ofrAmt = offer.limitIn(ofrAmt, inLmt, /* roundUp */ false);
                    // with rippled's own rationale above it: "we can prevent
                    // order book blocking by (strictly) rounding down the
                    // ceil_in() result. By rounding down we guarantee that the
                    // quality of an offer left in the ledger is as good or
                    // better than the quality of the containing order book
                    // page. This adjustment changes transaction outcomes, so
                    // it must be made under an amendment."
                    //
                    // #105795073 1F30308A is the specimen: STX -> XRP (one AMM
                    // slice) -> EVR against a 1.002 issuer. 18899558 drops at
                    // the filed rate is 239.835773801400255.., and the EVR the
                    // taker receives decides the destination's credit:
                    //   floor 239.8357738014002 /1.002 -> 239.3570596820361  <- mainnet
                    //   ceil  239.8357738014003 /1.002 -> 239.3570596820362  <- ours
                    // Finding 122 (#106734972 E7CB4646): when the taker's own
                    // funds bind, the exhausting fill takes what the LINE still
                    // holds — rippled's DirectStep limits the iteration to
                    // `maxSrcToDst`, the balance as the ledger carries it after
                    // every earlier iteration's 16-digit debit — not the
                    // budget's folded remainder. A 39-level sale of the whole
                    // balance: the sorted fold leaves 653.9861023930550, the
                    // line 653.9861023930549 (sequential half-even debits, the
                    // figure mainnet took); two lines landed one ULP off.
                    // Finding 169b: this line-bound is rippled's
                    // PaymentSandbox::balanceHookIOU — min(live, origBalance −
                    // Σdebits) with the debits a 16-digit half-even fold — and
                    // it governs a PAYMENT's sender exactly as it governs a
                    // crossing's taker (DirectStepI::rev/fwd maxSrcToDst).
                    // #106777783 6EF9AF7D (tfPartialPayment FUZZY→XRP sweep):
                    // four sends fold to 357111.1171553637, 407362.75151027 −
                    // that = 50251.6343549063 while the line reads …632;
                    // rippled's trace shows the last DirectStepI::rev bounded
                    // at 50251.6343549063 and the line keeps 2e-11. The exact
                    // remainder rule (finding 81b) drained it to zero
                    // (#106773978 −3e-9 the same way). Only the sender's own
                    // SendMax hop is bounded: a later hop spends a carry the
                    // chain parks on the sender's line (finding 98), which
                    // rippled's strand never touches — #106735554 9BCDD090's
                    // last hop divided a parked carry by the issuer rate.
                    if !gets_leg.xrp && (offer_crossing || crate::tx::amm_swap::sender_hop()) {
                        let held = available(sandbox, taker, gets_leg);
                        let live_gross = if me_cmp(held, taker_accs.1).is_gt() {
                            stamount_signed_add(false, held, true, taker_accs.1).1
                        } else {
                            (0, 0)
                        };
                        // Finding 133 (#106737559 6001F5CA): `balanceHookIOU` is
                        // min(amount, origBalance − Σdebits) — the line as carried
                        // AND the original balance less the chronological table.
                        // A tfSell of 3494.2683829543 RLUSD over eleven
                        // iterations (seven levels, four pool slices): the line
                        // after ten per-iteration debits reads 195.5222760261612
                        // and the sorted fold 195.522276026161, but the table
                        // sums the ten debits in order to 3298.74610692814 and
                        // the cap is 195.52227602616 — the figure mainnet's last
                        // fill takes (the maker's residual …0400, ours …0390).
                        let deferred_gross = {
                            let acc = stamount_signed_add(false, outer_debits, false, taker_accs.1).1;
                            if me_cmp(orig_held, acc).is_gt() {
                                stamount_signed_add(false, orig_held, true, acc).1
                            } else {
                                (0, 0)
                            }
                        };
                        let live_gross = if me_cmp(deferred_gross, live_gross).is_lt() {
                            deferred_gross
                        } else {
                            live_gross
                        };
                        let live = match transfer_rate(sandbox, gets_leg)
                            .filter(|_| taker != &gets_leg.issuer)
                        {
                            Some(r) => mul_ratio(live_gross, 1_000_000_000, r as u128, false),
                            None => live_gross,
                        };
                        if !me_is_zero(live) && me_cmp(live, pay).is_lt() {
                            if std::env::var("DX_CLAMP").is_ok() {
                                eprintln!("DX_CLAMP line-bound pay={pay:?} -> live={live:?} held={held:?} accs={:?}", taker_accs.1);
                            }
                            pay = live;
                            bound_gross = Some(live_gross); // finding 174
                            crate::tx::amm_swap::mark_in_limited();
                        }
                    }
                    give = me_muldiv(pay, (1u128, 0i32), rate_me(q), false);
                    // Finding 231: `Quality::ceilIn` derives the output from
                    // the limited input at the offer's stored rate and then
                    // CLAMPS it to the offer's own output (Quality.cpp
                    // ceilInImpl: "if (result.out > amount.out) result.out =
                    // amount.out") — a rate rounded to sixteen digits can
                    // otherwise hand out more than the offer holds.
                    // #106847596 7212BA04A61F (rapido5rxP, RLUSD → CNY → XRP):
                    // the CNY offer C499497938D8 holds 13.17986826120811 for
                    // 1.990916655771713; in-limited at 1.990916655771711 the
                    // rate gives 13.17986826120872 — mainnet's maker parts with
                    // …811, ours with …872, the line a byte off.
                    if me_cmp(give, m_gives).is_gt() {
                        give = m_gives;
                    }
                    // DX_CLAMP: does a given fill actually REACH this branch?
                    // The 2026-08-08 ceil attempt assumed the twelve one-drop
                    // residuals came from here and regressed two calibrated
                    // ledgers. Establish it before touching the rounding again.
                    if std::env::var("DX_CLAMP").is_ok() {
                        let after = if pays_leg.xrp { (me_rescale(give, 0, false), 0) } else { give };
                        eprintln!(
                            "DX_CLAMP q={q:016x} pay={pay:?} give_exact={give:?} give_after={after:?} xrp_in={} lost={}",
                            pays_leg.xrp,
                            pays_leg.xrp && me_cmp(after, give).is_lt(),
                        );
                    }
                    if pays_leg.xrp {
                        // ⛔ FLIPPING THIS TO CEIL WAS TRIED 2026-08-08 AND
                        // REVERTED — and this time it was MEASURED, not
                        // inferred, so the warning above is now backed by data.
                        //
                        // The motive looked strong: DX_VALCHECK found the
                        // residual offer's TakerPays exactly ONE DROP HIGH on
                        // twelve fixtures (70135729 vs 70135728, 9233546767 vs
                        // 9233546766, 8770441575 vs 8770441574, and nine more),
                        // which is precisely what a fill one drop short leaves
                        // behind. `Quality::ceil_in` really is `divRound(…,
                        // asset, roundUp=true)`.
                        //
                        // It regresses anyway, on TWO independent signals:
                        //   • #105284280 dropped 78/78 -> 77/78 — a KEY-level
                        //     regression, the strongest evidence this repo has.
                        //   • #105091578 went from 0 value hits to TWENTY-ONE,
                        //     on a ledger that was previously perfect.
                        // Trading twelve one-drop residuals for twenty-one
                        // fresh divergences plus a broken match is not a fix.
                        //
                        // So the twelve are NOT this site, or the direction is
                        // conditional the way the `pay` rescale above is
                        // (`buy_bound` — which side bounds the fill). Whoever
                        // picks this up next: find which of the twelve reach
                        // THIS branch at all before touching the rounding again.
                        give = (me_rescale(give, 0, false), 0);
                    }
                    if me_is_zero(give) {
                        break 'dirs;
                    }
                }
                // The book gate above compares ENCODED qualities, where the
                // taker's limit and a maker can tie at 16 digits while the
                // maker is really a hair worse. What actually decides it is
                // the quality the fill ACHIEVES: once the fill is clamped to
                // the taker's remaining input and the output floored to whole
                // drops, the realised rate can land well outside the limit.
                // rippled re-checks exactly that and drops the whole path,
                // forgiving only a 1e-7 relative round-off (StrandFlow.h:720
                // "Path rejected by limitQuality").
                //
                // #105780948 101AD681: an IoC offer ties with the book head at
                // 0x5503BD5CE357AF28, but it is 2.1e-9 XMusic short of buying
                // the full 4621775 drops, so the fill floors to 4621774 and
                // realises 2.16e-7 worse than its limit. Mainnet crosses
                // nothing and returns tecKILLED; we filled it.
                // rippled judges the pass it actually flowed and discards it
                // outright when the realised quality misses the limit:
                //
                //   if (limitQuality && q < *limitQuality &&
                //       (!adjustedRemOut ||
                //        !withinRelativeDistance(q, *limitQuality, Number(1,-7))))
                //
                // StrandFlow.h:717-722. The 1e-7 forgiveness applies ONLY when
                // `limitOut()` had already REDUCED the requested output to hit
                // the limit (`adjustedRemOut`, :643-651); otherwise the
                // comparison is exact. Observed on #105945386 7EF34E79F13A,
                // where rippled prices the whole 46.96292384379671 -> 535677
                // fill and throws the pass away over ONE unit —
                //   Path rejected by limitQuality
                //     limit: 5773374545669852371  path q: 5773374545669852372
                // then rests exactly that remainder.
                //
                // This used to run only on taker-clamped fills, because the
                // input ceil overcharged an owner-limited fill by a drop and
                // the check then stranded #105672435 B409D45C. With the input
                // rounding following rev/fwd correctly that overcharge is gone,
                // so the check can be what rippled's is: always, and exact.
                // Finding 159: a fill that opens a new level without a pool
                // turn opens a new iteration — nothing carries over.
                if acc_level.is_some_and(|l| l != q) {
                    pass_tot = ((0, 0), (0, 0));
                }
                let tot_in = stamount_signed_add(false, pass_tot.0, false, pay).1;
                let tot_out = stamount_signed_add(false, pass_tot.1, false, give).1;
                if thr_judge != u64::MAX && !me_is_zero(give) && !me_is_zero(pay) {
                    if std::env::var("DX_JUDGE").is_ok() {
                        eprintln!("DX_JUDGE give={give:?} pay={pay:?} tot_in={tot_in:?} tot_out={tot_out:?} ach={:?} thr={thr_judge} reject={}",
                            rate_of_me(tot_in, tot_out),
                            rate_of_me(tot_in, tot_out).is_some_and(|a| a > thr_judge));
                    }
                    if let Some(ach) = rate_of_me(tot_in, tot_out) {
                        if ach > thr_judge {
                            // A rejected pass ends the crossing outright —
                            // rippled logs "All strands dry" and its Total flow
                            // is whatever the ACCEPTED passes delivered. Falling
                            // through to the unanchored tail turn instead lets
                            // the pool supply the very amount the book was just
                            // refused, at a better rate, which is how
                            // #105945386 still bought its remainder (46.91474
                            // SPEPE for the same 535677 drops) after the check
                            // had correctly rejected 46.96292384379671.
                            settle_taker!();
                            return (rem_pays, rem_gets, crossed, in_gross_spent);
                        }
                    }
                }
                // A fill at a NEW quality level ends the previous iteration:
                // settle its taker debit before this level starts
                // accumulating (see the boundary note at `taker_accs`).
                if acc_level != Some(q) {
                    settle_taker!();
                    taker_accs = ((0, 0), (0, 0));
                    acc_level = Some(q);
                    drained_level.clear();
                }
                // Finding 159: the accepted fill joins the pass's totals.
                pass_tot = (tot_in, tot_out);
                // Maker debited per fill; the taker's credit accumulates for
                // the per-level settlement (see `taker_accs` above). The
                // IOU split is exactly `move_leg`'s own two `line_adjust`s
                // pulled apart in time.
                if pays_leg.xrp {
                    move_leg(sandbox, &maker, beneficiary, pays_leg, give);
                } else {
                    // The maker parts with ownerGives (F55): give × outRate
                    // rounded DOWN, or the raw funds VERBATIM on the
                    // funding-clamped fill; the issuer destroys the surplus.
                    let gg = owner_gives(w_orate, give, funded, funded_raw);
                    line_adjust(sandbox, &maker, pays_leg, gg, false);
                    taker_accs.0 = stamount_signed_add(false, taker_accs.0, false, give).1;
                }
                if me_is_zero(available(sandbox, &maker, pays_leg)) {
                    drained_level.insert((maker, pays_leg.cur));
                }
                // The taker pays the INPUT issuer's rate on top of what the
                // maker receives, and the issuer destroys the difference:
                //   trIn = redeems(prevStepDir) ? rate(book_.in, strandDst_) : parity
                //   stpAmt.in = mulRatio(ofrAmt.in, ofrInRate, QUALITY_ONE, roundUp)
                // (BookStep.cpp:352, :770). Same rule `94a028e` applied to the
                // bridged walk, on the DIRECT walk.
                //
                // ⚠ ADDITIVE ONLY — sizing is untouched, and must be. Three
                // attempts on 2026-08-11 divided a budget by this rate instead
                // (call site, direct walk, both bridged clamps) and every one
                // re-sized fills that were already correct; one regressed
                // #105887283 to 87/88 at KEY level. TakerGets bounds the NET.
                //
                // #105877543 435A9AEB is the specimen this walk was missing
                // when the earlier attempt was reverted for want of one: a
                // tfSell|tfIoC selling 446 SOLO direct to XRP, issuer rate
                // 1.0001. Mainnet debits the taker 446.0446 and credits the
                // maker 446; we debited 446 flat, leaving the taker 0.0446 rich.
                //
                // Charged as ONE debit of the gross rather than a net debit
                // followed by a fee adjustment — see `move_leg_gross`.
                //
                // Finding 171 (#106758320 A092BA66, tfSell|tfIoC selling
                // 18.5185185185186 BST at rate 1.08 into the ISSUER's own
                // offer): the in-side rate is waived only when the offer's
                // owner is the strand source — alice paying alice
                // (BookOfferCrossingStep::getOfrInRate) — never because the
                // owner is the issuer. The taker's DirectStep still hands the
                // issuer the gross; the issuer→owner send is the no-op.
                // Mainnet debits the taker 20.0000 and the issuer's offer
                // 18.5185185; the old `maker != issuer` clause debited 18.5185.
                {
                    let r = transfer_rate(sandbox, gets_leg)
                        .filter(|_| taker != &gets_leg.issuer);
                    if gets_leg.xrp {
                        // F75 — the XRP fill is debited on the spot, but it is
                        // still part of the walk's GROSS spend: the tail pool
                        // slice sizes its verbatim debit as cap − in_gross_spent
                        // (see the `direct-tail` turn), and a stale accumulator
                        // hands it a cap the taker no longer holds. #106700231
                        // 4CEDDA54: slice 41,089,108 + fills 5,966,854 + 546,200
                        // left a 5,181,445-drop tail; with the fills unrecorded
                        // the tail asked for 11,694,499, the debit was dropped,
                        // and the taker kept 5,181,445 drops the pool received.
                        let g = gross_in(r, pay);
                        move_leg_gross(sandbox, taker, &maker, gets_leg, pay, g);
                        in_gross_spent = stamount_signed_add(false, in_gross_spent, false, g).1;
                        saved_ins.push(g);
                    } else {
                        // Maker credited the NET per fill; the taker's GROSS
                        // debit accumulates (rippled grosses per offer —
                        // `stpAmt.in = mulRatio(ofrAmt.in, trIn, …)` — and
                        // sums the grossed values). The fill that EXHAUSTS the
                        // walk's net avail is gross-primary: it takes the
                        // remaining gross cap verbatim (see `gets_gross_cap`).
                        let g = match gets_gross_cap {
                            _ if bound_gross.is_some() => bound_gross.unwrap_or(pay), // finding 174
                            Some(cap) if in_exhausted || !me_cmp(pay, rem_gets).is_lt() => {
                                let verb = if offer_crossing { rem_from_fold(cap, &saved_ins) } else { me_sub(cap, in_gross_spent) }; // F118, F226 (offer crossing only)
                                // Unrated in a crossing, `pay` is flow()'s
                                // folded remainingIn (finding 91); when that is
                                // the binding limit rippled debits it — the line
                                // keeps the difference (#106702066 344657FD:
                                // 1e-11 left on the taker's line).
                                if fold_rem && r.is_none() && me_cmp(pay, verb).is_lt() {
                                    pay
                                } else {
                                    verb
                                }
                            }
                            _ => gross_in(r, pay),
                        };
                        // Finding 177 (#106735554 9BCDD090, #106733664 37F54060):
                        // a carry hop spends what the chain PARKED on the
                        // sender's line (finding 98) — a line rippled's strand
                        // never touches, the carry riding the intermediaries'
                        // lines instead. Re-grossing the net take-back lands a
                        // hair over the park and strands a −1e-16 line the
                        // sender never had (OwnerCount one high). The take-back
                        // is capped at the holding: the line returns to where
                        // it stood and is reaped as before the park.
                        let g = if !offer_crossing && !crate::tx::amm_swap::sender_hop() && !gets_leg.xrp {
                            let held = crate::tx::amm_swap::holds(sandbox, taker, gets_leg);
                            if !me_is_zero(held) && me_cmp(g, held).is_gt() { held } else { g }
                        } else {
                            g
                        };
                        in_gross_spent = stamount_signed_add(false, in_gross_spent, false, g).1;
                        saved_ins.push(g);
                        // Finding 260 (#106913409 993BFC235125, r9nKwYtEbe's partial
                        // RNTB→XRP self-payment): the taker crossing its OWN offer.
                        // rippled's `accountSendIOU` returns before touching
                        // anything when sender == receiver (TokenHelpers.cpp:1451),
                        // fee included — the line never moves, while the strand's
                        // actualIn still counts against remainingIn. We credited
                        // the maker per fill and debited the taker once at pass
                        // end — the same line, two half-even 16-digit adds — and
                        // the 2e-9 they left made the driver's balance delta
                        // disagree with the walk's exact spend, so it took the
                        // delta: rem_in stood, the offer was crossed again for the
                        // want remainder (offer residual 6218711 for mainnet's
                        // 7264340) and the line rested 2 ulp low. The flow
                        // bookkeeping above (in_gross_spent, saved_ins) is kept;
                        // only the ledger movement is the no-op.
                        if &maker != taker {
                            line_adjust(sandbox, &maker, gets_leg, pay, true);
                            taker_accs.1 = stamount_signed_add(false, taker_accs.1, false, g).1;
                        } else {
                            // Finding 294: the owner credit is still real in
                            // rippled (`consumeOffer`'s issuer→owner send); a
                            // caller that restores the sender's line after the
                            // walk re-applies it — see `take_self_maker_credits`.
                            SELF_MAKER_CREDITS.with(|c| c.borrow_mut().push(pay));
                        }
                    }
                }
                if std::env::var("DX_FILL").is_ok() {
                    eprintln!("DX_FILL give={give:?} pay={pay:?} rem_pays={rem_pays:?} rem_gets={rem_gets:?}");
                }
                // Finding 173 (#106769838 3F05F579): rippled's remainingOut is
                // an IOUAmount — `remainingOut = out − sum(savedOuts)` in the
                // BookStep and `remainingOut -= best.out` in StrandFlow — so it
                // carries 16 digits, half-even. 499.998999 − 31.85618977563462
                // is 468.1428092243654 to rippled and 468.14280922436538
                // exactly; the second maker's in then priced one ulp apart
                // (…4660 vs …4659). Offer crossing only, as finding 118's
                // in-side fold; a payment keeps finding 81b's exact remainder.
                // Finding 204: a sell-mode PAYMENT hop is rippled's input-driven
                // forward pass — the fill runs past the want, and the surplus
                // is the next hop's carry (see the payment engine's `excess`).
                if sell && !offer_crossing && me_cmp(give, rem_pays).is_gt() {
                    crate::tx::amm_swap::add_fwd_excess(me_sub(give, rem_pays));
                }
                rem_pays = if offer_crossing && !pays_leg.xrp {
                    let (neg, m) = stamount_signed_add(false, rem_pays, true, give);
                    if neg { (0, 0) } else { m }
                } else {
                    me_sub(rem_pays, give)
                };
                // Finding 118: the remaining-in budget is an STAmount (see the
                // gross-cap remainder above) — subtract as rippled does. Offer
                // crossing only: finding 81b pinned the payment walk's
                // remainders EXACT (#106674444).
                rem_gets = if offer_crossing {
                    stamount_signed_add(false, rem_gets, true, pay).1
                } else {
                    me_sub(rem_gets, pay)
                };
                if in_exhausted {
                    // The gross budget is spent to the last unit; the net
                    // chain's leftover is the division's round-down dust,
                    // which rippled — tracking gross — never sees. Chasing
                    // it would buy a phantom ulp from the next offer.
                    rem_gets = (0, 0);
                    in_fold_off = true;
                }
                if fold_rem {
                    // The iteration's actualOut accumulates STAmount-style
                    // (one 16-digit add per fill on the level).
                    level_out_acc = stamount_signed_add(false, level_out_acc, false, give).1;
                    level_ins.push(pay);
                    level_in_acc = stamount_signed_add(false, level_in_acc, false, pay).1;
                }
                // Finding 149: the level's fill record (see `reexec_level!`).
                level_fills.push((
                    maker,
                    give,
                    pay,
                    !buy_bound && !taker_clamped,
                    if pays_leg.xrp { give } else { owner_gives(w_orate, give, funded, funded_raw) },
                    w_orate,
                    q,
                ));
                crossed += 1;
                level_crossed = true;
                self_anchor_q = None;
                sweep_admitted = None;
                // `TOffer::fully_consumed()` is `amount().in == 0 || amount().out
                // == 0` — EITHER side, not just the gets side we were testing.
                // An out-limited fill clamped to the offer's whole TakerPays
                // drives the pays residual to zero while a dust remainder still
                // sits on the gets side, and rippled removes that offer.
                // #106297387 2B053E4F leaves TakerGets 2e-12 against TakerPays
                // 0, and mainnet Deletes it.
                let res_gets = offer_residual(m_gives0, give, pays_leg.xrp);
                let res_pays = offer_residual(m_wants0, pay, gets_leg.xrp);
                let consumed = me_cmp(give, m_gives0).is_ge()
                    || me_cmp(give, funded).is_ge()
                    || me_is_zero(res_gets)
                    || me_is_zero(res_pays);
                if consumed {
                    delete_maker_offer(sandbox, &okey, &offer, &maker);
                } else if me_is_zero(give) && me_is_zero(pay) {
                    // Finding 40, autobridge twin: zero fill = examined, not
                    // moved — no rewrite, no phantom threading stamp.
                } else {
                    let mut off2 = offer.clone();
                    off2["TakerGets"] = me_amount_json(&offer["TakerGets"], res_gets);
                    off2["TakerPays"] = me_amount_json(&offer["TakerPays"], res_pays);
                    put_json(sandbox, okey, &off2);
                }
                // What the walk actually TOOK from this offer. `DX_WALK` above
                // prints each offer as ENCOUNTERED; this prints the fill, which
                // is what a divergence in walk DEPTH turns on — "deleted here,
                // modified there" is the boundary offer where two walks part.
                if std::env::var("DX_WALK").is_ok() {
                    eprintln!(
                        "DX_FILL okey={} maker={} give={give:?} pay={pay:?} gives0={m_gives0:?} wants0={m_wants0:?} funded={funded:?} consumed={consumed} rem_pays={rem_pays:?} rem_gets={rem_gets:?}",
                        hex::encode(okey.0),
                        hex::encode(maker),
                    );
                }
                if done(rem_pays, rem_gets) {
                    // Finding 291 (#107044846 21AFDEFB and nine siblings, 107044848-857,
                    // rGH4WSUU's Fill-or-Kill RLUSD buys): rippled's remainingOut is
                    // `outReq - sum(savedOuts)` RE-DERIVED at every iteration
                    // boundary (StrandFlow.h:791) from the ASCENDING multiset —
                    // never the running chain. Four iterations (24.33333333333333,
                    // 20.20166157769699, 1.041989285030025, 0.08777380393965)
                    // decrement the chain to exactly zero, but the sorted fold is
                    // 45.66475799999999 against 45.664758 wanted — a 1e-14 crumb —
                    // so rippled runs a FIFTH iteration for it: the tip prices the
                    // crumb at one drop (`in: 1 out: 1e-14`), the strand's realised
                    // quality misses limitQuality ("Path rejected by limitQuality
                    // limit: 6492916584215336950 path q: 7134701809754865664"),
                    // "All strands dry", Total flow out 45.66475799999999 ≠ outReq
                    // → the Fill-or-Kill is tecKILLED with 3 mutations. We believed
                    // the chain, filled, and reported tesSUCCESS with 19. So: bank
                    // this iteration and re-derive BEFORE believing `done`. A crumb
                    // that survives the fold is a real want; when the taker pays in
                    // drops the crumb's one-drop price can never meet the limit (a
                    // crumb is at most an ulp of the sum: crumb × limit < 1 drop
                    // unless TakerGets ≥ 1e9 XRP), so the crossing ends with the
                    // crumb outstanding and the verdict follows from it. An IOU-in
                    // crumb prices to a representable sliver rippled would judge on
                    // its merits and usually fill — not modelled here (the running
                    // zero stands), narrated so a receipt can name it.
                    let mut folded_crumb = false;
                    if fold_rem && !me_is_zero(level_out_acc) {
                        saved_level_outs.push(level_out_acc);
                        level_out_acc = (0, 0);
                        let rem_pays_fold = if offer_crossing && !pays_leg.xrp {
                            let (neg, m) = stamount_signed_add(false, out_req0, true, fold16(&mut saved_level_outs));
                            if neg { (0, 0) } else { m }
                        } else {
                            me_sub(out_req0, fold16(&mut saved_level_outs))
                        };
                        if !level_ins.is_empty() {
                            saved_level_ins.push(fold16(&mut level_ins));
                            level_ins.clear();
                            level_in_acc = (0, 0);
                        }
                        let rem_gets_fold = if !in_fold_off {
                            stamount_signed_add(false, in_req0, true, fold16(&mut saved_level_ins)).1
                        } else {
                            rem_gets
                        };
                        if !done(rem_pays_fold, rem_gets_fold) {
                            // The crumb iteration: rejected by limitQuality when
                            // even one drop over-prices it.
                            let one_drop_rejects = gets_leg.xrp
                                && rate_of_me((1, 0), rem_pays_fold).is_some_and(|q| q > thr_judge);
                            if std::env::var("DX_FOLD").is_ok() {
                                eprintln!(
                                    "DX_FOLD F291 crumb after fold: rem_pays {rem_pays:?} -> {rem_pays_fold:?} rem_gets {rem_gets:?} -> {rem_gets_fold:?} xrp_in={} one_drop_rejects={one_drop_rejects}",
                                    gets_leg.xrp
                                );
                            }
                            if one_drop_rejects {
                                rem_pays = rem_pays_fold;
                                rem_gets = rem_gets_fold;
                                folded_crumb = true;
                            }
                        } else {
                            rem_pays = rem_pays_fold;
                            rem_gets = rem_gets_fold;
                        }
                    }
                    let _ = folded_crumb;
                    // rippled does not stop at a satisfied fill. Its reverse
                    // pass returns TRUE from the offer callback whenever the
                    // step's output fits inside what is still wanted —
                    // "return true b/c even if the payment is satisfied, we
                    // need to consume the offer" (BookStep.cpp:1036) — so
                    // `while (offers.step())` runs once more and reaps the
                    // dead offers sitting behind the one just consumed.
                    // Only the `limitStepOut` branch, where the offer had to
                    // be trimmed to the REMAINING OUTPUT, returns
                    // `offer.fullyConsumed()` (BookStep.cpp:1062) and ends the
                    // walk — that is exactly our `buy_bound` fill.
                    //
                    // #105778999 6B2A11B3: a tfPartialPayment with a sentinel
                    // Amount, so nothing ever trims to remaining output. We
                    // spent all 140 XRP against the page's first offer
                    // (FFF5869C, the only funded one) and stopped; mainnet
                    // consumed the same offer for the same value, stepped, and
                    // reaped the three unfunded spam offers behind it —
                    // 3 offers Deleted, 2 maker roots + 2 owner dirs + the
                    // book page Modified, and no RippleState among them.
                    // 5v15 with those 8 missing and nothing extra.
                    // …and `offer.fullyConsumed()` is that branch's CONTINUE
                    // flag: a fill trimmed to the remaining output that ALSO
                    // exhausts the offer keeps the stream stepping — mainnet
                    // reaps the dead level behind it. #106030404 50E1F824:
                    // the tip covers the full 28.59217928509999 want with its
                    // whole 26366653-drop side (consumed), and rippled steps
                    // on to reap rGodbj1's zero-funded offer one level back
                    // (offer + page deleted, root + dir modified, 7v11 for
                    // us). Only a trimmed fill that leaves the offer alive
                    // ends the walk here.
                    // Finding 289 (#106991212 0B722FF6EA7F): the IN side too.
                    // `fwdImp`'s callback consumes an offer whole while
                    // `stpAmt.in <= remainingIn` ("consume the offer even if
                    // stepAmt.in == remainingIn", processMore = true) and
                    // stops — `limitStepIn`, processMore = false — the moment
                    // an offer had to be trimmed to the remaining input. The
                    // last hop of that self-payment carried 0.0710127
                    // USDC.axl onto rpkHXWZu's 97.3 head: a sliver filled,
                    // the offer alive, and rippled's stream never stepped;
                    // ours trailed on and reaped rDeXHakZ's three dead
                    // offers behind it. A fill clamped by EITHER of the
                    // taker's sides that leaves the offer standing ends the
                    // walk.
                    if taker_clamped && !consumed {
                        break 'dirs;
                    }
                    // Finding 149: the pass that satisfied the taker is still
                    // re-run when it was limiting (a sell whose budget ends
                    // exactly on a full fill).
                    reexec_level!();
                    trailing = true;
                    continue;
                }
            }
            let next = page.get("IndexNext").map(dirnum).unwrap_or(0);
            if next == 0 {
                break;
            }
            page_key_h = keylet::dir_page_key(&dk, next);
        }
        if single_pass && (rem_pays != level_pays_in || rem_gets != level_gets_in) {
            // The pass is over — but rippled's stream keeps stepping and
            // REAPS the dead offers it lands on before it stops
            // (BookStep.cpp:1062 returns fullyConsumed; #106030404 50E1F824:
            // the level behind the consumed tip holds only rGodbj1's
            // zero-funded offer, and mainnet deletes offer + page and
            // modifies root + owner dir within the SAME iteration). Sweep in
            // trailing mode — the 'dirs trailing branch reaps to the first
            // LIVE offer and breaks — then return below, before the tail AMM
            // turn (a single pass must not take pool liquidity the level
            // boundary already excluded).
            trailing = true;
            continue;
        }
        // Finding 149: re-run a limiting level before banking it.
        reexec_level!();
        // Level boundary = iteration boundary: bank the level's actualOut and
        // re-derive the remainder from the fold (StrandFlow.h:639-642).
        if fold_rem && !me_is_zero(level_out_acc) {
            saved_level_outs.push(level_out_acc);
            level_out_acc = (0, 0);
            if std::env::var("DX_FOLD").is_ok() { eprintln!("DX_FOLD level-boundary at line {}: banked={saved_level_outs:?}", 8624); }
            rem_pays = if offer_crossing && !pays_leg.xrp {
                // finding 173: 16-digit remainingOut (see the per-fill fold)
                let (neg, m) = stamount_signed_add(false, out_req0, true, fold16(&mut saved_level_outs));
                if neg { (0, 0) } else { m }
            } else {
                me_sub(out_req0, fold16(&mut saved_level_outs))
            };
            if !level_ins.is_empty() {
                saved_level_ins.push(fold16(&mut level_ins));
                level_ins.clear();
                level_in_acc = (0, 0);
            }
            if !in_fold_off {
                rem_gets = stamount_signed_add(false, in_req0, true, fold16(&mut saved_level_ins)).1;
            }
        }
        prev_level_crossed = level_crossed;
        prev_level_self_reaped = level_self_reaped;
    }
    // Finding 149: a level left through a `break` still gets its re-run.
    reexec_level!();
    // A single pass whose level boundary tripped exits before the tail turn.
    if single_pass && trailing {
        settle_taker!();
        return (rem_pays, rem_gets, crossed, in_gross_spent);
    }
    // Final AMM turn once the book is exhausted (maxOffer sizing).
    if std::env::var("DX_AMM").is_ok() {
        eprintln!(
            "DX_AMM tail-gate amm={} rem_pays={rem_pays:?} rem_gets={rem_gets:?} crossed={crossed} trailing={trailing} single={single_pass}",
            amm.is_some()
        );
    }
    if let Some(a) = amm.as_ref().filter(|_| !walk_ended_by_pool) {
        // For a CROSSING with no remembered anchor, the strand must first be
        // ADMITTED. rippled's next pass anchors tryAMM on the residual raw
        // tip; when that tip sits WITHIN the inflated limitQuality
        // (`threshold_self`), the anchored AMM offer's quality IS the tip,
        // and grossed by trIn it misses the limit exactly because the tip is
        // beyond the NET threshold — which is why the walk stopped there.
        // #106225714 0FE0E3C5: tip 1.02905e-6 ∈ (net 1.0290100e-6, gross
        // 1.0305435e-6] → `ub strand 0 = 1.030594e-6`, `admitted false`,
        // the remainder rests. A tip beyond even the INFLATED limit — or no
        // tip at all — is the maxOffer branch: ub = spot × trIn, which is
        // the same comparison consume()'s fee-inclusive spot gate makes
        // (#106211626 D322E925 fills exactly there; #106295504's receipt is
        // the same branch). The interval is empty without a gets-side
        // transfer rate, so unrated crossings are untouched. Payments carry
        // no limitQuality and skip this.
        let tail_admitted = !(offer_crossing
            && threshold_self != 0
            && threshold_self != u64::MAX
            && self_anchor_q.is_none())
            || match residual_q {
                Some(q) => {
                    !(q > threshold && q <= threshold_self) || {
                        // Finding 99: a tip inside (net, gross] blocks the
                        // strand only when the tip IS the CLOB offer. When the
                        // pool's spot beats that tip, `tip()` anchors the AMM
                        // offer on the LOB quality and it comes out strictly
                        // better (BookStep.cpp:945-948, "AMM quality is
                        // better"), so the tip is OfferType::Amm — its
                        // `qualityUpperBound` WAIVES the transfer fee and a
                        // tip within the inflated limit is admitted as is.
                        // #106714102 A1B242D893E7: 2.376631 USD.Bitstamp for
                        // 1759848 drops, LOB tip 1.35089e-6 between the net
                        // 1.350475e-6 and the gross 1.3525e-6; rippled's trace
                        // "AMMLiquidity::getOffer, created 15.362… USD /
                        // 11382615 XRP" then fills the whole want through the
                        // pool (in 2.372382758599013). We rested the offer.
                        //
                        // Revised the same day (#106715477 / #106715482, same
                        // account and book, mainnet RESTS): the spot beating
                        // the tip is not the test — the ANCHORED offer's own
                        // quality is what `qualityUpperBound` hands the
                        // strand admission, judged against the taker's NET
                        // limit (ActiveStrands drops a strand whose bound is
                        // worse than limitQuality). Between spot and tip, it
                        // clears the limit for the first specimen only.
                        crate::tx::amm_swap::anchored_offer_quality(sandbox, a, pays_leg, gets_leg, q)
                            .is_some_and(|aq| aq <= threshold)
                    }
                }
                None => true,
            };
        if std::env::var("DX_AMM").is_ok() {
            eprintln!(
                "DX_AMM tail admitted={tail_admitted} done={} residual_q={residual_q:?} thr={threshold:x} thr_self={threshold_self:x} self_anchor={self_anchor_q:?}",
                done(rem_pays, rem_gets)
            );
        }
        // Finding 198: rippled's flow() keeps ITERATING a single-path pool —
        // each pass is one `getOffer` (maxOffer: 99% of the pool's out at
        // the CURRENT balances) and the next pass starts from the moved pool
        // — until the taker's in is spent, the want is met, or a pass misses
        // limitQuality (`limitOut` sizes it to the limit, the realised
        // quality is judged, "Path rejected by limitQuality" → dry). The
        // tail turn ran ONCE. #106810920 19E5FD025B79 (r3TzYjBQEX,
        // tfSell|tfIoC, 1 XRP into the XRP/SIRR pool holding 6 drops against
        // 1e14 SIRR — twelve receipts from the same bot in an hour): rippled
        // takes maxOffer twice — 594 drops (6 → 600) then 59,400 (600 →
        // 60,000) — and rejects the third pass (limitOut 3,684,250,433.7
        // SIRR for 35,001 drops misses the limit by 1e-5, "All strands
        // dry"); we took the first slice and stopped, four objects short
        // every time. `consume` already sizes and judges one pass exactly
        // that way; only the loop was missing.
        // Offer crossing only: a payment's rounds are driven by the payment
        // engine (one walk per round, `amm_ctx_driver_owned`), which is
        // where rippled's iteration lives for it; iterating here as well
        // double-steps its fib sequence (six payment vectors, q110b/q112/
        // q133/q134/q178 and s439 when tried).
        let mut tail_iters = 0u32;
        while tail_admitted && !done(rem_pays, rem_gets) && tail_iters < 64 && (offer_crossing || tail_iters == 0) {
            tail_iters += 1;
            if std::env::var("DX_AMM").is_ok() {
                eprintln!("DX_AMM site=direct-tail iter={tail_iters}");
            }
            // Tail turn = past the last level: close the open group first
            // (see the level-boundary note at `taker_accs`).
            settle_taker!();
            taker_accs = ((0, 0), (0, 0));
            acc_level = None;
            drained_level.clear();
            // Finding 208 (#106822626 6648A9506CFC, rLwycuCDDt tfSell 227.93
            // RLUSD holding 159.3804149074318): rippled's DirectStepI rev pass
            // bounds the taker's in by `balanceHookIOU` = min(live line,
            // original − Σdebits). The walk's `rem_gets` is the second figure
            // (the fold of the spends); the LINE, adjusted sequentially at 16
            // digits, can sit an ulp under it — 159.3804149074318 −
            // 27.56231189237938 is 131.81810301505242 and keeps …524, losing
            // 2e-14. The CLOB fill already takes the line (finding 174); the
            // pool turn sized its exhausting slice at the fold's
            // 74.92888707773091 against a line holding …089 and left it at
            // −2e-14 where mainnet closes it at exact zero. Bound the turn by
            // the line, and a turn that drains the line ends the walk — every
            // later rev pass finds the source dry.
            // The crossing walk only: the offer flow's sizing walks and the
            // payment engine's hops run this walk in payment mode with a
            // budget that is not a line the taker holds.
            let rg_turn = if offer_crossing && pay_in_rate.is_none() { line_bound_gross(sandbox, taker, gets_leg, rem_gets) } else { rem_gets };
            let line_bound = me_cmp(rg_turn, rem_gets).is_lt();
            if line_bound && std::env::var("DX_AMM").is_ok() {
                eprintln!("DX_AMM F208 line-bound rem_gets={rem_gets:?} -> {rg_turn:?}");
            }
            let (rp, rg, used) = amm_turn(
                amm_fib.as_deref_mut(), sandbox, a, taker, beneficiary,
                benef_net.map(|(r, na)| (r, na, ask0)),
                // Finding 194: on a FEE-LESS in-leg the remaining gross cap IS
                // rippled's `remainingIn` — SendMax less the ascending 16-digit
                // fold of the saved per-iteration ins — which `rem_gets` already
                // carries; the running `in_gross_spent` chain folds in fill
                // order and can sit an ulp apart. #106804619 91FE04938B23
                // (tfSell|tfIoC, 50M FUZZY, five iterations): the exhausting
                // pool slice was sized at 14120619.07956684 but the taker's
                // line was debited the chain's …685 — one ulp high.
                gets_gross_cap.map(|c| if pay_in_rate.is_none() { rg_turn } else { me_sub(c, in_gross_spent) }), rem_pays, rg_turn,
                pays_leg, gets_leg, threshold, threshold_self, sell,
                // A remembered self-offer within the limit is still the tip
                // rippled's tail pass anchors on (see self_anchor_q above);
                // beyond the limit rippled anchors nothing (#106295504).
                // Finding 120 (#106734370 895B4F980691): rippled anchors this
                // pass's `tryAMM` on the residual tip whenever that tip is inside
                // its TRUE threshold — `BookOfferCrossingStep::qualityThreshold(
                // lobQuality)` returns nullopt (the unanchored max offer) only
                // when `qualityThreshold_ > lobQuality`, i.e. the tip is WORSE
                // than the transfer-rate-inflated limit (BookStep.cpp). A tip
                // between the net limit and the inflated one is not crossable
                // itself (the strand's realised quality misses limitQuality) but
                // it still shapes the pool's offer. The specimen buys
                // 0.00389351611 BTC for 220.3 XRP against a BTC/XRP pool with
                // the CLOB tip 4A06477A one hair past the net limit 4A064769 and
                // inside the inflated 4A0649D3: mainnet takes the tip-anchored
                // slice — 99.673705 XRP for 0.001760274370140327 BTC, the figure
                // our own anchored peek computed — and rests 120.626295; our
                // unanchored tail took the max offer, 175.917309 XRP, and rested
                // 44.382691.
                // Finding 228: the threshold→nullopt override belongs to
                // BookOfferCrossingStep alone (BookStep.cpp:476-481); a
                // PAYMENT step's `qualityThreshold(lob)` IS the lob, so
                // `tryAMM(offers.tip().quality())` anchors the pool on the
                // raw tip even when that tip sits beyond limitQuality and is
                // never crossed. #106842607 DB75971543DE (rPGurZ522z,
                // tfPartialPayment|tfLimitQuality CNY.rKiCet8 → USD.rKiCet8
                // through the pool, tip 0.664 a hair past the limit
                // 0.66399): rippled's iteration 0 is the tip-anchored offer
                // 0.001862248447319548 CNY → 0.000280601767372 USD and
                // iteration 1 is rejected by limitQuality; our unanchored
                // tail consumed the whole trimmed ask, 0.0003725117087328301
                // USD, and four lines closed off.
                self_anchor_q
                    .filter(|qs| *qs <= threshold)
                    .or(residual_q.filter(|q| !offer_crossing || *q <= threshold_self)),
                pay_in_rate,
                if crossed == 0 { raw_first_q } else { residual_q },
            );
            // Finding 341: a tail turn that took the iteration and yielded
            // nothing ends nothing further — the walk is at its end already;
            // consume the flag so it cannot leak into a later walk.
            let _ = crate::tx::amm_swap::take_turn_rejected();
            let line_drained = line_bound && used && me_is_zero(rg);
            // Re-express the turn's remainder against the walk's own budget:
            // the slice took rg_turn − rg.
            let rg = if line_bound { me_sub(rem_gets, me_sub(rg_turn, rg)) } else { rg };
            if used {
                let slice_net = me_sub(rem_gets, rg);
                let g = match gets_gross_cap {
                    // Finding 274: the exhausting slice's bookkeeping in is
                    // rippled's `remainingIn` — `sendMax − sum(savedIns)`, the
                    // sixteen-digit sorted-multiset fold of the ITERATIONS'
                    // ins (one book level or one pool slice each), not the
                    // walk's exact running total. The two part by an ULP as
                    // soon as a level held two offers (rippled folds their sum
                    // as one entry, the per-fill list folds two), and that ULP
                    // is what the FillOrKill judge at the tail reads.
                    // #106913895 24DB4E147B09: rippled's last iteration is
                    // in-limited to 31.09117340575 and the closing fold lands
                    // 1e-11 short of TakerGets → tecPATH_PARTIAL → tecKILLED;
                    // the running total sized ours to …576 and the fold closed
                    // exactly. Fee-free crossings only: with a gateway rate
                    // the gross per-fill fold of Finding 236 stands.
                    Some(cap) if me_is_zero(rg) && fold_rem && pay_in_rate.is_none() => {
                        let mut sl = saved_level_ins.clone();
                        if !level_ins.is_empty() {
                            let mut li = level_ins.clone();
                            sl.push(fold16(&mut li));
                        }
                        rem_from_fold(cap, &sl)
                    }
                    Some(cap) if me_is_zero(rg) => me_sub(cap, in_gross_spent),
                    _ => gross_in(pay_in_rate, slice_net),
                };
                in_gross_spent = stamount_signed_add(false, in_gross_spent, false, g).1;
                saved_ins.push(g);
                // Finding 133: a pool slice is its own iteration.
                outer_debits = stamount_signed_add(false, outer_debits, false, g).1;
            }
            // Tail slice = its own iteration too (see the level-head turn).
            if fold_rem && used {
                if !me_is_zero(level_out_acc) {
                    saved_level_outs.push(level_out_acc);
                    level_out_acc = (0, 0);
                }
                let slice_out = me_sub(rem_pays, rp);
                if !me_is_zero(slice_out) {
                    saved_level_outs.push(slice_out);
                }
                rem_pays = if offer_crossing && !pays_leg.xrp {
                    // finding 173: 16-digit remainingOut (see the per-fill fold)
                    let (neg, m) = stamount_signed_add(false, out_req0, true, fold16(&mut saved_level_outs));
                    if neg { (0, 0) } else { m }
                } else {
                    me_sub(out_req0, fold16(&mut saved_level_outs))
                };
                if !level_ins.is_empty() {
                    saved_level_ins.push(fold16(&mut level_ins));
                    level_ins.clear();
                    level_in_acc = (0, 0);
                }
                let slice_in = me_sub(rem_gets, rg);
                if !me_is_zero(slice_in) {
                    saved_level_ins.push(slice_in);
                }
            } else {
                rem_pays = rp;
            }
            if used {
                sweep_admitted = None;
            }
            rem_gets = if fold_rem && used && !in_fold_off {
                stamount_signed_add(false, in_req0, true, fold16(&mut saved_level_ins)).1
            } else {
                rg
            };
            if line_drained {
                rem_gets = (0, 0);
                in_fold_off = true;
            }
            crossed += used as u32;
            if !used {
                break;
            }
        }
    }
    // The judge. Realised quality is measured on the NET spent, against the NET
    // threshold — rippled measures the GROSS against a transfer-rate inflated
    // `limitQuality` (OfferCreate.cpp:378-392), and since both sides scale by
    // the same rate the comparison is identical. That is also why substituting
    // the inflated limit as our crossing threshold was wrong: it inflates one
    // side of a comparison whose other side is net.
    if let Some(snap) = cross_snap {
        let spent = me_sub(entry_gets, rem_gets);
        let got = me_sub(entry_pays, rem_pays);
        // A miss inside 1e-7 relative is FORGIVEN, exactly as the bridged judge
        // forgives it: "limitOut() finds output to generate exact requested
        // limitQuality. But the actual limit quality might be slightly off due
        // to the round off" (StrandFlow.h:718), compared through
        // `withinRelativeDistance` (AMMHelpers.h:112-121) against the LARGER
        // rate — the worse one, which is the realised `q`.
        //
        // ⚠ Judging exactly cost four transactions and six value hits at v104:
        // #105035381 2C4DF181 is a tfSell whose pass misses by 1.66e-8 and which
        // mainnet FILLS; we killed it (3 muts against 6). #105717461, #105798519
        // and #105843839 are the same marginal shape. The specimen this judge
        // exists for misses by 4.1e-3 — five orders out — so the tolerance costs
        // it nothing.
        //
        // rippled gates the forgiveness on `limitOut` having actually reduced
        // the output, which the aggregate has no way to know. Applying it
        // unconditionally is the looser reading; the nearest specimen either way
        // is #106137477, resting on a 1.3e-5 miss that stays rejected regardless.
        let missed = crossed > 0
            && threshold != u64::MAX
            && !me_is_zero(got)
            && rate_of_me(spent, got).is_some_and(|q| {
                q > threshold && {
                    let (a, b) = (rate_me(q), rate_me(threshold));
                    !me_cmp(me_muldiv(me_sub(a, b), (10_000_000, 0), a, false), (1, 0)).is_lt()
                }
            });
        if missed {
            if std::env::var("DX_FOK").is_ok() {
                eprintln!(
                    "DX_PASS rejected by limitQuality: spent={spent:?} got={got:?} q={:?} threshold={threshold:016x}",
                    rate_of_me(spent, got));
            }
            sandbox.restore_snapshot(snap);
            // A rejected pass still leaves the stale-offer cleanup standing —
            // rippled applies its `removableOffers` to the cancel sandbox too
            // (OfferCreate.cpp:460), so the reap must survive the rollback that
            // just restored them.
            for okey in stale.iter().filter(|k| !soft_stale_contains(k)) {
                let Some(off) = json_at(sandbox, okey) else { continue };
                let Some(maker) = off.get("Account").and_then(|v| v.as_str()).and_then(decode20)
                else {
                    continue;
                };
                delete_maker_offer(sandbox, okey, &off, &maker);
            }
            return (entry_pays, entry_gets, 0, in_gross_spent);
        }
    }
    // Per-pass taker settlement — AFTER the judge: a rolled-back pass never
    // sees these writes (the snapshot restore above returns without them).
    settle_taker!();
    // Finding 236 (#106854857 8430289C4DF6): what an OFFER CROSSING rests on
    // the in side is TakerGets less the crossed amount with the gateway fee
    // divided back out ONCE — OfferCreate.cpp:490-517, `nonGatewayAmountIn =
    // divideRound(result.actualAmountIn, gatewayXferRate, roundUp = true)`,
    // `afterCross.in -= nonGatewayAmountIn` — where `actualAmountIn` is the
    // sorted-multiset fold of the iterations' GROSS ins (Finding 226). The
    // walk's running remainder folds each fill's NET share instead, and the
    // two can disagree by an ULP. rNsoJDBYBe sells 1108501.353514 SGB
    // (rctArjqVv, TransferRate 1.003) across five iterations — four fills and
    // a pool turn, 318465.046634136 gross; 318465.046634136 / 1.003 =
    // 317512.5091068155|5 rounds UP to …156 and mainnet rests
    // 790988.8444071844, where our per-fill net fold rested …845. The
    // bridged walk already rests it this way (its tail); the direct walk
    // did not. Payments keep the walk's remainder — theirs is never rested.
    //
    // Finding 274: the fold decides even when the walk's running remainder
    // is EXACTLY zero. The drain law hands the exhausting fill the remainder
    // verbatim, so the running figure lands on zero whenever the in side is
    // spent — but rippled's `remainingIn = *sendMax - sum(savedIns)`
    // (StrandFlow.h:745) is the sixteen-digit fold of the iterations' ins,
    // and a FillOrKill sell is judged on THAT (:829-841: "remainingIn must
    // be zero (all funds must be consumed) or else we kill the offer" →
    // tecPATH_PARTIAL → tecKILLED). #106913895 24DB4E147B09 (rGnhJjLF,
    // tfSell|tfFillOrKill 77110.18662517994 RLUSD → XRP, sixty iterations
    // agreeing with ours to the digit): the fold sums to 77110.18662517993,
    // 1e-11 short, and mainnet kills the offer with one mutation; we read
    // the drained remainder as zero and settled 163. Non-FoK sells rest
    // nothing different: a 1e-11 `afterCross.in` re-derives an out of zero
    // drops and the offer is "fully crossed" either way.
    if offer_crossing && crossed > 0 && !gets_leg.xrp {
        // Finding 274 (see the pool-slice bookkeeping above): fee-free, the
        // fold runs over the ITERATIONS' ins — `saved_level_ins`, one entry
        // per book level or pool slice — which is rippled's `savedIns`.
        //
        // Finding 278: not once the walk has switched its in-fold OFF — an
        // in-exhausting fill (the drain law, Finding 30) closes the in side
        // by construction and stops folding levels, so `saved_level_ins` is
        // then INCOMPLETE and Finding 274's per-iteration fold under-counts.
        // #106980883 ADC78C340C2E (rpiFwLYi, tfPassive, underfunded — 283.46
        // of 514.31 RLUSD spendable): three fills at one level exhaust the
        // taker; the level list held one entry (22.0), the fold rested
        // 261.46 and we placed an offer mainnet never placed — its page and
        // the next transaction's kill cascaded from it. Finding 236's
        // per-fill gross fold is the right figure for an exhausted walk.
        // The two lists must account for the same total (they differ only in
        // grouping and by the ULPs the grouping moves); when the level list
        // is short of the fills — a path that fills without recording its
        // level — it is not rippled's savedIns and the per-fill fold stands.
        let fill_fold = fold16_multiset(&saved_ins);
        let level_fold = fold16_multiset(&saved_level_ins);
        let lists_agree = {
            let (_, diff) = stamount_signed_add(false, level_fold, true, fill_fold);
            let tol = me_muldiv(fill_fold, (1, 0), (100_000_000_000_000, 0), false); // 1e-14 relative
            me_cmp(diff, tol).is_le()
        };
        let per_iteration = fold_rem && !in_fold_off && pay_in_rate.is_none() && !saved_level_ins.is_empty() && lists_agree;
        let gross = if per_iteration { level_fold } else { fill_fold };
        sell_in_fold_set(gross); // finding 336
        if std::env::var("DX_PLACE").is_ok() {
            eprintln!("DX_PLACE F274 per_iteration={per_iteration} n_iter={} n_fills={} fold={gross:?} entry_gets={entry_gets:?} level_fold={level_fold:?} fill_fold={fill_fold:?} saved_level_ins={saved_level_ins:?} saved_ins={saved_ins:?}", saved_level_ins.len(), saved_ins.len());
        }
        let spent = match pay_in_rate {
            Some(r) => div_round16_up(gross, (r as u128, -9)),
            None => gross,
        };
        let (neg, v) = stamount_signed_add(false, entry_gets, true, spent);
        let rested = if neg { (0, 0) } else { v };
        if std::env::var("DX_PLACE").is_ok() && me_cmp(rested, rem_gets) != std::cmp::Ordering::Equal {
            eprintln!("DX_PLACE F236 rem_gets {rem_gets:?} -> {rested:?} (gross fold {gross:?}, rate {pay_in_rate:?})");
        }
        rem_gets = rested;
    }
    (rem_pays, rem_gets, crossed, in_gross_spent)
}

/// One AMM turn. With no fib state this is the single-path `maxOffer` sizing
/// `consume` has always done. With fib state — a multi-strand payment, where
/// rippled's `multiPath()` is true — the pool offers ONE fib slice off its
/// initial balances and the flow-wide counter advances only when the slice is
/// actually taken, mirroring `ammContext.update()`.
#[allow(clippy::too_many_arguments)]
fn amm_turn(
    fib: Option<&mut AmmFib>,
    sandbox: &mut Sandbox,
    a: &crate::tx::amm_swap::Amm,
    taker: &[u8; 20],
    beneficiary: &[u8; 20],
    // See `settle_slice`: the strand-tail net-credit rule.
    benef_net: Option<(u64, Me, Me)>,
    // Remaining GROSS in-cap (see `gets_gross_cap` on the walk): a slice
    // that exhausts rem_gets debits this verbatim.
    in_gross_cap: Option<Me>,
    rem_pays: Me,
    rem_gets: Me,
    pays_leg: &Leg,
    gets_leg: &Leg,
    threshold: u64,
    threshold_gross: u64,
    sell: bool,
    clob: Option<u64>,
    // Payment-mode IN-side transfer rate (see consume_fib). Crossing = None.
    in_gross_rate: Option<u64>,
    // See `consume`'s `raw_tip` (finding 166b). Fib turns ignore it.
    raw_tip: Option<u64>,
) -> (Me, Me, bool) {
    // Finding 273 — `AMMLiquidity::getOffer` answers nullopt once
    // `ammContext.maxItersReached()` (kMaxIterations = 30), and the counter
    // advances once per flow iteration whose winning pass used the pool
    // (`setAMMUsed` → `update`). The offer walk IS the flow: every slice it
    // takes is one such iteration, so it must count here and stop here.
    // Finding 107 gated only `discover`, which the walk calls ONCE — the
    // 31st slice and every one after it went through.
    // #106913859 7547D84BE6EA (rGnhJjLF, tfSell|tfFillOrKill 74718.06 RLUSD
    // → XRP): rippled's trace uses the pool on iterations 2…84 — thirty
    // times — and never logs AMMLiquidity again; its book-only tail crosses
    // 51583913507 drops. We took 47 slices and crossed 51635920469, 52 XRP
    // more, 77 objects off. #106913895 24DB4E147B09 (same bot, 36 ledgers
    // on) is tecKILLED on mainnet for want of that liquidity; we filled it.
    if crate::tx::amm_swap::amm_ctx_exhausted() {
        if std::env::var("DX_AMM").is_ok() {
            eprintln!("DX_AMM turn refused: {} pool iterations spent (F273)", crate::tx::amm_swap::amm_ctx_iters());
        }
        return (rem_pays, rem_gets, false);
    }
    let Some(f) = fib else {
        let r = crate::tx::amm_swap::consume(
            sandbox, a, taker, beneficiary, benef_net, in_gross_cap, rem_pays, rem_gets, pays_leg, gets_leg, threshold, threshold_gross, sell, clob,
            in_gross_rate, false, raw_tip,
        );
        // `AMMOffer::consume` → `setAMMUsed()`: single-path offers count
        // toward the flow's 30 AMM iterations too (finding 107) — and in
        // the offer walk each taken slice IS the iteration (finding 273):
        // `amm_ctx_walk_iteration` marks and, unless a strand driver owns
        // the count, advances it.
        if r.2 {
            crate::tx::amm_swap::amm_ctx_walk_iteration();
        }
        return r;
    };
    let init = match f.init.get(&a.account) {
        Some(v) => *v,
        None => {
            let v = crate::tx::amm_swap::pool_balances(sandbox, a, pays_leg, gets_leg);
            f.init.insert(a.account, v);
            v
        }
    };
    let r = crate::tx::amm_swap::consume_fib(
        sandbox, a, taker, beneficiary, benef_net, in_gross_cap, rem_pays, rem_gets, pays_leg, gets_leg, threshold, sell,
        init, f.iters, clob.map(rate_me), in_gross_rate, None,
    );
    if r.2 {
        f.used = true;
        crate::tx::amm_swap::amm_ctx_mark_used();
    }
    r
}

/// The transaction's DomainID (XLS-80) as a key, when it carries one.
pub(crate) fn tx_domain(tx: &TxFields) -> Option<Hash256> {
    tx.fields
        .get("DomainID")
        .and_then(|v| v.as_str())
        .and_then(|s| hex::decode(s).ok())
        .filter(|b| b.len() == 32)
        .map(|b| {
            let mut d = [0u8; 32];
            d.copy_from_slice(&b);
            Hash256(d)
        })
}

/// Cross with the taker as its own beneficiary (OfferCreate semantics).
pub(crate) fn cross_engine(
    taker: &[u8; 20],
    rem_pays: Me,
    rem_gets: Me,
    pays_leg: &Leg,
    gets_leg: &Leg,
    threshold: u64,
    threshold_self: u64,
    sell: bool,
    domain: Option<&Hash256>,
    sandbox: &mut Sandbox,
    stale: &mut Vec<Hash256>,
) -> (Me, Me, u32) {
    // FlowCross always builds both the direct and the XRP-bridged strand, so
    // offer crossing is multi-path by construction.
    cross_engine_to(taker, taker, rem_pays, rem_gets, pays_leg, gets_leg, threshold, threshold_self, sell, true, false, None, domain, sandbox, stale)
}

/// `checkAcceptAsset` of an issued currency (the comment above its call in `preclaim`): whether `account` may take it.
pub(crate) fn accepts(sandbox: &Sandbox, account: &[u8; 20], pays: &Leg) -> TxResult {
    if pays.xrp || pays.issuer == *account {
        return TxResult::Success;
    }
    const LSF_REQUIRE_AUTH: u64 = 0x0004_0000; // AccountRoot
    const LSF_LOW_AUTH: u64 = 0x0004_0000; // RippleState
    const LSF_HIGH_AUTH: u64 = 0x0008_0000; // RippleState
    let Some(iss) = json_at(sandbox, &keylet::account_root_key(&pays.issuer)) else {
        return TxResult::NoIssuer;
    };
    // fixCleanup3_4_0 (OfferCreate.cpp:314-322): an issuer with
    // lsfDisallowIncomingTrustline can only pay a taker who already
    // holds a line — tecNO_LINE.
    const LSF_DISALLOW_INCOMING_TRUSTLINE: u64 = 0x2000_0000;
    if crate::ledger::amendments::fix_cleanup_3_4_0(sandbox)
        && iss["Flags"].as_u64().unwrap_or(0) & LSF_DISALLOW_INCOMING_TRUSTLINE != 0
        && !sandbox.exists(&keylet::ripple_state_key(account, &pays.issuer, &pays.cur))
    {
        return TxResult::NoLine;
    }
    if iss["Flags"].as_u64().unwrap_or(0) & LSF_REQUIRE_AUTH != 0 {
        let lkey = keylet::ripple_state_key(account, &pays.issuer, &pays.cur);
        let Some(line) = json_at(sandbox, &lkey) else {
            return TxResult::NoLine;
        };
        let auth_bit = if pays.issuer < (*account) { LSF_LOW_AUTH } else { LSF_HIGH_AUTH };
        if line["Flags"].as_u64().unwrap_or(0) & auth_bit == 0 {
            return TxResult::NoAuth;
        }
    }
    // ── fixCleanup3_5_0, P8 (OfferCreate.cpp:351-367; 9660c6069) ──
    // "can't acquire an LPToken without authorization for the AMM's
    // assets": an issuer with sfAMMID, and the taker must pass
    // `checkLPTokenAuthorization`. rippled answers terNO_LINE /
    // terNO_AUTH under tapRETRY and the tec otherwise; the passes
    // retry a preclaim tec under tapRETRY all the same
    // (`ledger::close::apply_in_passes`), so the tec is returned here,
    // as for the RequireAuth refusals above.
    if crate::ledger::amendments::fix_cleanup_3_5_0_released(sandbox) && iss.get("AMMID").is_some() {
        let ter = crate::tx::lptoken_auth::check_lp_token_authorization(sandbox, account, &pays.cur, &pays.issuer);
        if ter != TxResult::Success {
            return ter;
        }
    }
    // Finding 381 (campaign 17 7-14 / 8b-6): checkAcceptAsset's
    // last test — a line deep-frozen by EITHER side refuses the
    // asset, tecFROZEN (OfferCreate.cpp:349-356).
    const LSF_LOW_DEEP_FREEZE: u64 = 0x0200_0000;
    const LSF_HIGH_DEEP_FREEZE: u64 = 0x0400_0000;
    if json_at(sandbox, &keylet::ripple_state_key(account, &pays.issuer, &pays.cur))
        .is_some_and(|l| l["Flags"].as_u64().unwrap_or(0) & (LSF_LOW_DEEP_FREEZE | LSF_HIGH_DEEP_FREEZE) != 0)
    {
        return TxResult::Frozen;
    }
    TxResult::Success
}

/// Whether who creates an offer belongs to the domain it names.
pub(crate) fn in_domain(tx: &TxFields, sandbox: &Sandbox) -> TxResult {
    // Finding 333 (CreateOffer.cpp:221-227): a DomainID names a domain the
    // creator must belong to — owner, or holder of an accepted unexpired
    // credential the domain lists — else tecNO_PERMISSION, judged LAST.
    if let Some(d) = tx_domain(tx) {
        if crate::ledger::amendments::fix_cleanup_3_4_0(sandbox) {
            // fixCleanup3_4_0 (OfferCreate.cpp:245-262): the domain must
            // exist (tecNO_PERMISSION); its owner is always in it; anyone
            // else passes `validDomain`, tecEXPIRED suppressed here so
            // do_apply can delete the expired credentials, tecNO_AUTH
            // mapped to tecNO_PERMISSION.
            match crate::tx::misc::domain_owner(sandbox, &d) {
                None => return TxResult::NoPermission,
                Some(o) if o == tx.account => {}
                Some(_) => match crate::tx::misc::valid_domain(sandbox, &d, &tx.account) {
                    TxResult::Success | TxResult::Expired => {}
                    _ => return TxResult::NoPermission,
                },
            }
        } else if !crate::tx::misc::account_in_domain(sandbox, &tx.account, &d) {
            return TxResult::NoPermission;
        }
    }
    TxResult::Success
}

/// The domain once more, when the offer is placed.
pub(crate) fn verified_domain(tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
    // fixCleanup3_4_0 (OfferCreate.cpp:1032-1045): re-verify the domain on
    // the mutable view and delete the creator's expired credentials —
    // tecEXPIRED when only expired ones were found (the deletions stand),
    // tecNO_PERMISSION when none. The owner needs no credential.
    if let Some(d) = tx_domain(tx) {
        if crate::ledger::amendments::fix_cleanup_3_4_0(sandbox)
            && crate::tx::misc::domain_owner(sandbox, &d) != Some(tx.account)
        {
            let r = crate::tx::misc::verify_valid_domain(sandbox, &tx.account, &d);
            if r != TxResult::Success {
                return r;
            }
        }
    }
    TxResult::Success
}

pub struct OfferCreateTransactor;

impl Transactor for OfferCreateTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        // Finding 334: tfHybrid without a DomainID is temINVALID_FLAG
        // (CreateOffer.cpp:76-77).
        if tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0) & 0x0010_0000 != 0
            && tx.fields.get("DomainID").is_none()
        {
            return TxResult::InvalidFlag;
        }
        if tx.tx_type != "OfferCreate" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if tx.fields.get("TakerPays").is_none() || tx.fields.get("TakerGets").is_none() {
            return TxResult::Malformed;
        }
        // Finding 302 (differential fuzz of #107009438, 38 mutants):
        // tfImmediateOrCancel and tfFillOrKill together are malformed
        // (CreateOffer.cpp:82-85) — we crossed as FoK and answered tecKILLED.
        let flags = tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);
        if flags & 0x0002_0000 != 0 && flags & 0x0004_0000 != 0 {
            return TxResult::InvalidFlag;
        }
        TxResult::Success
    }

    /// An offer with a token is another matter where tokens trade.
    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        if !crate::tx::alphanet::token_offers::names_one(tx) {
            return self.preflight(tx);
        }
        if crate::flow::tokens::enabled(rules) { crate::tx::alphanet::token_offers::preflight(tx) } else { TxResult::Disabled }
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        if crate::tx::alphanet::token_offers::names_one(tx) {
            return crate::tx::alphanet::token_offers::preclaim(tx, sandbox);
        }
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) {
            return TxResult::NoAccount;
        }

        // Finding 381 (campaign 17 8-2 / 8-3 / 8-4 / 8b-2 / 8b-3): the first
        // test after the account is checkGlobalFrozen on the TakerPays asset,
        // then the TakerGets asset — an issuer under lsfGlobalFreeze makes
        // the offer tecFROZEN, the issuer's own offer included, ahead of the
        // funding and expiry tests (OfferCreate.cpp:191-200). Ours had none:
        // a frozen sell answered tecUNFUNDED_OFFER, a frozen buy rested.
        for side in ["TakerPays", "TakerGets"] {
            if let Some(leg) = leg_of(&tx.fields[side]) {
                const LSF_GLOBAL_FREEZE: u64 = 0x0040_0000;
                if !leg.xrp
                    && json_at(sandbox, &keylet::account_root_key(&leg.issuer))
                        .is_some_and(|i| i["Flags"].as_u64().unwrap_or(0) & LSF_GLOBAL_FREEZE != 0)
                {
                    return TxResult::Frozen;
                }
            }
        }

        // rippled CreateOffer::preclaim: an offer is unfunded when
        // accountFunds(TakerGets) <= 0 — for XRP that is balance minus
        // reserve, NOT the full sell amount (partially funded offers still
        // cross). Returns tecUNFUNDED_OFFER, not the generic tecUNFUNDED.
        // IOU-side funding is enforced by available() in do_apply.
        if let Some(leg) = leg_of(&tx.fields["TakerGets"]) {
            if me_is_zero(available(sandbox, &tx.account, &leg)) {
                return TxResult::UnfundedOffer;
            }
        }

        // Finding 456: the offer to cancel must come before this transaction. Alone temBAD_SEQUENCE is in no ledger, but in a Batch it keeps its
        // inner out.
        if let Some(cancel) = tx.fields.get("OfferSequence").and_then(|v| v.as_u64()) {
            let next = json_at(sandbox, &keylet::account_root_key(&tx.account)).and_then(|a| a["Sequence"].as_u64());
            if next.is_some_and(|n| n <= cancel) {
                return TxResult::BadSequence;
            }
        }

        // Expiry is checked AFTER funding. rippled's OfferCreate::preclaim
        // (:171) runs terNO_ACCOUNT -> checkGlobalFrozen x2 -> accountFunds ->
        // tecUNFUNDED_OFFER -> temBAD_SEQUENCE -> hasExpired -> tecEXPIRED ->
        // checkAcceptAsset, so an offer that is BOTH expired and unfunded
        // answers tecUNFUNDED_OFFER.
        //
        // d753d7a placed this first, reading OfferCreate.cpp:224-229's "it
        // saves us a call to checkAcceptAsset and possible false negative" as
        // "before funding". It is not — checkAcceptAsset comes AFTER funding,
        // so that comment only places the expiry check ahead of checkAcceptAsset.
        // #105950082 000702037C38 and C79FCB34C1B7 are both expired AND
        // unfunded: mainnet says tecUNFUNDED_OFFER, we said tecEXPIRED.
        //
        // hasExpired is inclusive, `parentCloseTime() >= Expiration`
        // (View.cpp:48-54); the base ledger's close time IS the parent close
        // time of the ledger being replayed. #105887283 17075103474C:
        // Expiration 838475074 against parent close 838475151.
        if let Some(exp) = tx.fields.get("Expiration").and_then(|v| v.as_u64()) {
            if sandbox.base().header.close_time as u64 >= exp {
                return TxResult::Expired;
            }
        }

        // checkAcceptAsset on the TakerPays side, AFTER expiry (CreateOffer.cpp
        // preclaim :63 → :236-300): the issuer must exist (tecNO_ISSUER) and,
        // under its lsfRequireAuth, the taker must hold a line (tecNO_LINE)
        // carrying the ISSUER-side auth bit (tecNO_AUTH) — the issuer's own
        // issuance always passes. #106698333 314D2290 (finding 67): a taker
        // buying GTA6 from a RequireAuth issuer with an unauthorized line
        // crossed here where mainnet refused with tecNO_AUTH.
        if let Some(pays) = leg_of(&tx.fields["TakerPays"]) {
            let taken = accepts(sandbox, &tx.account, &pays);
            if taken != TxResult::Success {
                return taken;
            }
        }
        in_domain(tx, sandbox)
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        // rippled's AMMContext lives for the whole flow of ONE transaction.
        let _amm_ctx = crate::tx::amm_swap::AmmCtxGuard::new();
        soft_stale_clear();
        if crate::tx::alphanet::token_offers::names_one(tx) {
            return crate::tx::alphanet::token_offers::do_apply(tx, sandbox);
        }
        // What a kill goes back to: before the expired credentials go (finding 459: tecKILLED keeps only the deletions of offers) and before the
        // cancel-and-replace below.
        let snap = sandbox.snapshot();
        let verified = verified_domain(tx, sandbox);
        if verified != TxResult::Success {
            return verified;
        }
        // rippled's `preFeeBalance_` (Transactor.cpp:896): the creator's XRP
        // balance as of BEFORE this transaction's fee was taken. Captured here,
        // ahead of the OfferSequence cancel and the crossing, because the
        // reserve gate below reads it AFTER crossing has moved XRP (finding 135).
        let pre_fee_xrp: u128 = json_at(sandbox, &keylet::account_root_key(&tx.account))
            .and_then(|a| a["Balance"].as_str().and_then(|s| s.parse::<u128>().ok()))
            .unwrap_or(0)
            + tx.account_fee() as u128;
        let tp_json = tx.fields["TakerPays"].clone();
        let tg_json = tx.fields["TakerGets"].clone();
        let (Some(tp0), Some(tg0)) =
            (keylet::amount_mant_exp(&tp_json), keylet::amount_mant_exp(&tg_json))
        else {
            return TxResult::Malformed;
        };
        let (Some(pays_leg), Some(gets_leg)) = (leg_of(&tp_json), leg_of(&tg_json)) else {
            return TxResult::Malformed;
        };
        if tp0.0 == 0 || tg0.0 == 0 {
            return TxResult::Malformed;
        }
        let flags = tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);
        let sell = flags & 0x0008_0000 != 0;
        let ioc = flags & 0x0002_0000 != 0;
        let fok = flags & 0x0004_0000 != 0;
        // Finding 302 (differential fuzz of #107009438, three mutants):
        // tfImmediateOrCancel and tfFillOrKill together are malformed
        // (CreateOffer.cpp:82-85) — we crossed as FoK and answered tecKILLED.
        if ioc && fok {
            return TxResult::InvalidFlag;
        }

        // The kill-path snapshot is taken BEFORE the cancel-and-replace: the
        // cancellation is transactional state like any other, and a tec
        // discards it. #106455085 6BCE59E0/32206C22 (full-ledger replay,
        // ticketed IoCs with OfferSequence): both tecKILLED, and mainnet's
        // meta keeps the old offers (105193242/105193222) alive — only the
        // walk's stale-offer reap survives a kill (OfferCreate.cpp:460), not
        // the cancel. With the snapshot after the cancel, the Killed arm's
        // restore preserved the deletion and we reaped two resting offers,
        // their book pages, and the maker's OwnerCount. (`snap`, taken above.)

        // Cancel-and-replace: an OfferSequence names a prior offer to cancel
        // before crossing/placing (rippled does this first, unconditionally —
        // but inside the region a tec rolls back, see above).
        if let Some(old_seq) = tx.fields.get("OfferSequence").and_then(|v| v.as_u64()) {
            let old_key = keylet::offer_key(&tx.account, old_seq as u32);
            if let Some(old) = json_at(sandbox, &old_key) {
                delete_maker_offer(sandbox, &old_key, &old, &tx.account);
            }
        }

        // Issuer tick size rounds the requested rate up to N significant
        // digits and re-derives the non-exact side — BEFORE crossing, so the
        // crossing and the placed remainder both use the rounded amounts
        // (rippled CreateOffer::applyGuts).
        // Finding 134: the crossing's PaymentSandbox opens here — after the
        // cancel, whose freed reserve the taker may spend.
        owner_count_epoch_start();

        let tick = tick_size_for(sandbox, &pays_leg, &gets_leg);
        // An own price that is not representable (getRate 0: TakerPays /
        // TakerGets past the STAmount range either way) under a tick size:
        // 3.4.1 skips the rounding only with MPTokensV2 (OfferCreate.cpp:721-
        // 726, "would make divide() below throw (tefEXCEPTION)"), so
        // `Quality{gets, pays}.round(tick).rate()` is zero (round maps 0 to 0,
        // Quality.cpp:134-163). A sell multiplies TakerGets by it — zero,
        // "Offer rounded to zero", fee only (:733-748); a buy
        // divides TakerPays by it — "division by zero" thrown out of doApply,
        // tefEXCEPTION, nothing applied (STAmount.cpp:1229-1230,
        // applySteps.cpp:488). apply_tick_size would leave both untouched.
        // With MPTokensV2 the price is left alone, and what crosses nothing does not rest (finding 511, below).
        if tick < 16 && !crate::flow::tokens::enabled(sandbox) && rate_of_me_native(tp0, pays_leg.xrp, tg0, gets_leg.xrp).is_none() {
            return if sell { TxResult::Success } else { TxResult::TefException };
        }
        let (tp0, tg0, below_nothing) = apply_tick_size(tp0, tg0, sell, tick, pays_leg.xrp, gets_leg.xrp);
        // Finding 466: the side that is derived again may be beyond what an STAmount holds, and its constructor throws; or below, and it is zero.
        let (Ok(tp0), Ok(tg0)) = (as_stamount(tp0, pays_leg.xrp), as_stamount(tg0, gets_leg.xrp)) else {
            return TxResult::TefException;
        };
        if tp0.0 == 0 || tg0.0 == 0 {
            return TxResult::Success; // rounded to nothing: fee-only
        }

        // Taker funding: the offer can only sell what the account actually
        // holds of the TakerGets asset (issuers mint freely; XRP is balance
        // minus reserve; IOU is the trust-line holding). Holding none is an
        // unfunded offer — fee-only, nothing crossed or placed — no matter
        // how willing a counterparty is (rippled CreateOffer accountFunds).
        // Of less than nothing (finding 494) an issuer has as much as they offer (`accountFunds`).
        if me_is_zero(available(sandbox, &tx.account, &gets_leg)) || below_nothing && tx.account == gets_leg.issuer {
            return TxResult::UnfundedOffer;
        }

        // A DomainID (XLS-80) scopes both crossing and placement to the
        // domain's book.
        let domain: Option<Hash256> = tx_domain(tx);

        // Cross against the inverse book while the maker's rate is within the
        // taker's limit price (threshold = quality with the sides swapped).
        //
        let mut threshold = rate_of_me(tg0, tp0).unwrap_or(0);
        // rippled's `limitQuality` is NOT priced off TakerGets: when the gateway
        // of the side we SPEND charges a transfer fee it takes its cut "without
        // any special consent from the offer taker", so the input is scaled up
        // by the rate and the limit priced off that — `sendMax =
        // multiplyRound(takerAmount.in, gatewayXferRate, ..., /*roundUp*/ true)`
        // then `Quality threshold{takerAmount.out, sendMax}`, OfferCreate.cpp
        // :345-364, "Payment flow code compares quality after the transfer rate
        // is included". A fee makes the taker's limit MORE permissive.
        //
        // We carry it as a SECOND value read only by the self-cross gate, not
        // as the crossing limit. Substituting it wholesale regressed two
        // ledgers, both by over-consuming the POOL rather than the book:
        // #105933892 141D8C8F796B (7 muts vs mainnet's 4, three extra Modified,
        // book `cross=false` throughout) and #105954798 6283AA245088. rippled
        // sizes an AMM offer against `lobQuality` and gates it afterwards
        // (BookStep.cpp:845-851, 479-486), where `amm_swap::consume` sizes
        // AGAINST the limit it is handed — an approximation its own comment
        // already flags as "a MODEL of the pass, not a port". Widening that
        // input therefore buys extra pool liquidity rather than reach up the
        // book. Feeding the book gates the inflated value is the correct next
        // step, but it belongs with the AMM sizing work, not here.
        let xfer_in = match transfer_rate(sandbox, &gets_leg) {
            Some(r) if tx.account != gets_leg.issuer => Some(r),
            _ => None,
        };
        // Finding 344 (#107105811 6BC27A644C0A, ra66c3cz selling 92.5925925925926
        // BST at the issuer's 1.08): `sendMax = multiplyRound(takerAmount.in,
        // gatewayXferRate, issue, true)` (CreateOffer.cpp:354) is the LEGACY
        // mulRound — seventeen digits truncated before the ceiling step — so
        // 92.5925925925926 × 1.08 = 100.000000000000008 lands on
        // 100.0000000000000, not the exact-ceiling 100.0000000000001, and the
        // taker's line closes at 261.0799. The exact ceiling debited one ulp
        // more (the ported engine, which carries the legacy form, matched).
        let send_max = match xfer_in {
            Some(r) => mul_round16_up(tg0, (r as u128, -9)),
            _ => tg0,
        };
        let mut threshold_self = rate_of_me(send_max, tp0).unwrap_or(0);
        // tfPassive: a passive offer crosses only STRICTLY better makers and
        // rests behind equal-quality ones instead of consuming them (rippled
        // OfferCreate.cpp:396 `++threshold`). Our rate encoding is inverted
        // (lower = better) and monotone in the u64, so tighten by one ULP: an
        // equal-quality maker then ties the pre-decrement value and fails the
        // `q <= threshold` / maker-rate gates, while strictly-better makers keep
        // crossing. #105807256 (tfSell|tfPassive) rests where we consumed the
        // equal-priced makers (12v4); #105803327 (tfPassive) crossed too much
        // (10v8).
        if flags & 0x0001_0000 != 0 {
            threshold = threshold.saturating_sub(1);
            threshold_self = threshold_self.saturating_sub(1);
        }
        // Offers the walk removes as STALE — expired, unfunded, empty or the
        // taker's own — are not part of the crossing: rippled applies its
        // removableOffers to the cancel sandbox as well, so the cleanup
        // survives a kill that rolls every fill back (OfferCreate.cpp:460).
        let mut stale: Vec<Hash256> = Vec::new();
        // Crossing spends only what the account actually HOLDS, which can be
        // far less than TakerGets: rippled clamps the crossing input to
        // accountFunds (XRP balance minus reserve) — "Don't send more than our
        // balance", OfferCreate.cpp:399-401 — while TakerGets still bounds
        // what may REST. The threshold above is computed from the unclamped
        // amounts, as rippled builds it before the clamp (OfferCreate.cpp:392).
        //
        // ⚠ The balance bounds the GROSS, not the net. rippled clamps `sendMax`
        // — already transfer-rate inflated at this point — so the comparison is
        // `TakerGets x rate > balance` and the surviving budget is a GROSS one
        // the flow then divides down. `accountFunds` is what the taker parts
        // with; the maker receives that over the rate, because the gateway
        // "takes its cut without any special consent from the offer taker".
        // Clamping the NET to the raw balance instead makes the taker part with
        // `balance x rate` — more of the currency than it holds — and buys the
        // fee's worth of extra output.
        //
        // #106347648 622A7DD2 is the specimen (and the same pair repeats every
        // ledger from a bot): 0.5156870490053416 SGB held against a 1.003
        // issuer, selling for 4762 drops. rippled sends the whole balance as
        // GROSS, the maker receives 0.514144615159862 and pays 474 drops. We
        // fed 0.5156870490053416 as the net and took 476.
        //
        // ⚠⚠ This is NOT the division the 2026-08-11 attempts made and the note
        // above forbids. TakerGets bounds the NET and is still untouched; only
        // the BALANCE, which bounds the gross, is divided down.
        let avail = available(sandbox, &tx.account, &gets_leg);
        let underfunded = me_cmp(avail, send_max) == std::cmp::Ordering::Less;
        let tg_cross = if underfunded {
            // Round DOWN: the taker must not part with more than it holds.
            match xfer_in {
                Some(r) => me_muldiv(avail, (1_000_000_000, 0), (r as u128, 0), false),
                _ => avail,
            }
        } else {
            tg0
        };
        // The surviving budget is a GROSS one — thread it as the walk's
        // gross cap so an exhausting fill or slice debits `cap − spent`
        // VERBATIM (the a12ffd5 gross-primary rule; rippled's clamped
        // sendMax IS the crossing's remaining-in). Without it the drain
        // round-trips balance/rate×rate and overshoots by an ulp:
        // #106455229 7D1380A7 sells its whole 1.58026353300976e-5 BTC line
        // through the pool — mainnet lands canonical zero, the re-gross
        // left +1e-20. Underfunded+rated only: the unclamped path grosses
        // the same product on both sides and never splits.
        // Finding 30 (#106629200 9264210055): armed for UNRATED underfunded
        // too — not for a gross/net split (none exists unrated) but because
        // the funds-EXHAUSTING fill must take `cap − spent` VERBATIM: the
        // walk's rem_gets me_sub chain and the line's STAmount adds round
        // through different sequences and drift ±1 ulp over a multi-fill
        // crossing (slice 5 pays …443496 off the chain where the stored line
        // remainder — rippled's per-iteration re-read — is …443500, and the
        // maker's owed line must close to EXACT ZERO).
        // Fully funded and RATED, the cap is armed too: flowCross grosses
        // sendMax UNCONDITIONALLY — `sendMax = multiplyRound(takerAmount.in,
        // gatewayXferRate, roundUp=true)` (OfferCreate.cpp:354) — and flow()
        // consumes THAT budget, so the in-limited final fill takes the gross
        // remainder verbatim and derives its net by division. `send_max`
        // above is exactly that product. #106679738 DA3C22D8 (F50).
        // ⚠ NOT armed fully-funded UNRATED: an XRP-in budget is integer
        // drops — no 16-digit drift exists — and arming it fed cap−spent
        // through the AMM-slice verbatim arms and broke a passing target
        // on #106693634 (tried and reverted 09-01).
        let gross_cap = if underfunded {
            Some(avail)
        } else if gets_leg.xrp {
            // Integer drops: the in chain is exact and the verbatim arms
            // would distort whole-drop debits (tried twice 09-01 — broke
            // #106693634's account roots both times). XRP-in stays unarmed.
            None
        } else {
            // IOU in, fully funded: sendMax IS the budget — grossed when
            // rated (F50) and AS-IS when unrated. #106693639 8B7AE3 sells
            // TakerGets == its entire RLUSD balance across EIGHT iterations;
            // rippled's per-iteration 16-digit chain lands the line on
            // EXACT ZERO while our exact me_sub chain kept 6e-7. The
            // exhausting fill takes the remainder verbatim (Finding 30's
            // drain law, fully-funded flavor).
            Some(send_max)
        };
        // F69 — NO-RIPPLE REFUSES THE BOOK STEP ITSELF (BookStep.cpp:1385-1401).
        // `BookStep::check` reads the line between the previous DIRECT step's
        // source (the taker) and the book's in-issuer, and fails the strand
        // with terNO_RIPPLE when the ISSUER's side carries NoRipple (terNO_LINE
        // without a line). `toStrands` then has nothing to offer — "failed to
        // add default path" — and `flowCross` swallows the failure: the amounts
        // come back untouched, `crossed` stays false, and the offer rests WHOLE
        // (IoC/FoK: tecKILLED). No offer is ever stepped, so nothing stale is
        // reaped either. The XRP bridge and the AMM ride the same book step,
        // so an IOU/IOU crossing is refused just the same.
        //
        // #106698812 5D50FA86 (tfSell|tfIoC, 9.08905 QUWAGI for 193960 drops):
        // the taker's QUWAGI line carries lsfHighNoRipple on the issuer's side
        // (Flags 0x330000), the book's tip is a funds-limited 199959-drop offer
        // at a better rate, and rippled's own trace reads `toStep failed: -90`
        // → tecKILLED with one mutation. We crossed the tip and reported
        // tesSUCCESS. The issuer's DefaultRipple (set) is irrelevant: the flag
        // that counts is the one FILED on this line.
        let book_refused = !gets_leg.xrp && tx.account != gets_leg.issuer && {
            let lk = keylet::ripple_state_key(&tx.account, &gets_leg.issuer, &gets_leg.cur);
            match json_at(sandbox, &lk) {
                None => true,
                Some(line) => {
                    let bit = if gets_leg.issuer > tx.account { 0x0020_0000 } else { 0x0010_0000 };
                    line["Flags"].as_u64().unwrap_or(0) & bit != 0
                }
            }
        };
        // Finding 269 — THE DELIVERY STEP REFUSES A FROZEN TAKER (StepChecks.h
        // `checkFreeze(view, src, dst)`, run by the strand's LAST step with
        // dst = the taker: `DirectStepI::check` for an IOU delivery,
        // `XRPEndpointStep::check` with src = xrpAccount for XRP). It returns
        // terNO_LINE when the taker's OWN AccountRoot carries lsfGlobalFreeze,
        // or — IOU delivery — when the taker's line to the issuer carries the
        // TAKER-side freeze bit (`(dst > src) ? lsfHighFreeze : lsfLowFreeze`)
        // or either deep-freeze bit. Like F69's NoRipple refusal the strand is
        // never built, `flowCross` swallows it, nothing crosses and nothing is
        // reaped: the offer rests whole, IoC/FoK read tecKILLED.
        //
        // #106921732 D0A14FC6319D (rnkVDWABs, tfSell|tfFillOrKill, 13845
        // drops for 39.469672 OXP): the taker's root has Flags 0xC00000 —
        // lsfGlobalFreeze set on itself — and the XRP/OXP pool (290.86 XRP /
        // 878085 OXP, 331 drops per OXP against the 350.8 asked) would have
        // filled it. rippled's trace: `toStep failed: -94` → `failed to add
        // default path` → tecKILLED, one mutation. We filled it through the
        // pool and reported tesSUCCESS.
        let freeze_refused = {
            const LSF_GLOBAL_FREEZE: u64 = 0x0040_0000;
            const LSF_LOW_FREEZE: u64 = 0x0040_0000;
            const LSF_HIGH_FREEZE: u64 = 0x0080_0000;
            const LSF_DEEP_FREEZE_EITHER: u64 = 0x0200_0000 | 0x0400_0000;
            let root_frozen = json_at(sandbox, &keylet::account_root_key(&tx.account))
                .is_some_and(|a| a["Flags"].as_u64().unwrap_or(0) & LSF_GLOBAL_FREEZE != 0);
            let line_frozen = !pays_leg.xrp && tx.account != pays_leg.issuer && {
                let lk = keylet::ripple_state_key(&tx.account, &pays_leg.issuer, &pays_leg.cur);
                json_at(sandbox, &lk).is_some_and(|line| {
                    let f = line["Flags"].as_u64().unwrap_or(0);
                    let own = if tx.account > pays_leg.issuer { LSF_HIGH_FREEZE } else { LSF_LOW_FREEZE };
                    f & own != 0 || f & LSF_DEEP_FREEZE_EITHER != 0
                })
            };
            root_frozen || line_frozen
        };
        // Track 2: the ported flow engine crosses the books when
        // XRPL_FLOW_ENGINE=port (CreateOffer::flowCross, flow/offer_cross.rs).
        let mut port_after_in: Option<Me> = None;
        let asset_of = |l: &Leg| crate::flow::steps::Asset { currency: l.cur, issuer: if l.xrp { None } else { Some(l.issuer) }, mpt: None };
        let amt_of = |l: &Leg, m: Me| if l.xrp { crate::flow::amounts::EitherAmount::Xrp(me_rescale(m, 0, false) as i128) } else { crate::flow::amounts::EitherAmount::Iou(crate::flow::amounts::IouAmount::from_me(false, m)) };
        // The taker who offers less than nothing (finding 494): a SendMax below zero is none (StrandFlow.h:686-688), so the crossing has no limit but
        // the price, which takes no notice of the sign. Where nothing is crossed the offer is still below nothing: tefINTERNAL.
        let taker_gets = match amt_of(&gets_leg, tg0) {
            crate::flow::amounts::EitherAmount::Iou(a) if below_nothing => crate::flow::amounts::EitherAmount::Iou(crate::flow::amounts::IouAmount { negative: true, ..a }),
            a => a,
        };
        // flowCross's first test (3.4.1 OfferCreate.cpp:388-409): a taker
        // whose `accountFunds(psb, TakerGets, ZeroIfFrozen)` is not positive is
        // {tecUNFUNDED_OFFER, takerAmount} — before the gross-up and before any
        // strand is built — and applyGuts returns that tec (:773, :794-798):
        // the fee only, also under tfFillOrKill / tfImmediateOrCancel and also
        // when the strand would be refused. The engine's own `available()`
        // test above answers the same for every funds reading but one: it
        // prices the reserve on OwnerCount alone, where `xrpLiquid` prices it
        // on `OwnerCounts::count()` (owner − sponsored + sponsoring, Sponsor
        // fields; not live on mainnet). The port used to ignore flow_cross's
        // tecUNFUNDED_OFFER and go on to kill or rest the offer.
        if crate::flow::payment_flow::port_enabled() && crate::flow::offer_cross::taker_unfunded(sandbox, &tx.account, asset_of(&gets_leg), taker_gets) {
            return TxResult::UnfundedOffer;
        }
        // G1: flowCross grosses TakerGets up by the issuer's transfer rate —
        // and throws, tecINTERNAL, when that is past the IOU range — BEFORE
        // flow() builds a strand (3.4.1 OfferCreate.cpp:411-414, :577-581), so
        // the strand refusals below do not spare it.
        if crate::flow::payment_flow::port_enabled()
            && (book_refused || freeze_refused)
            && crate::flow::offer_cross::throws_before_flow(sandbox, &tx.account, asset_of(&gets_leg), taker_gets, amt_of(&pays_leg, tp0), flags)
        {
            return TxResult::TecInternal;
        }
        let (rem_pays, rem_gets_cross, crossed) = if crate::flow::payment_flow::port_enabled() && !(book_refused || freeze_refused) {
            // AlphaNet: an offer that wants no less than so much at once (MinQuantity) rests whole when it crosses less.
            let least = tx.fields.get("MinQuantity").and_then(|m| Some((leg_of(m)?, keylet::amount_mant_exp(m)?)));
            let before = least.as_ref().map(|_| sandbox.snapshot());
            let mut r = crate::flow::offer_cross::flow_cross(sandbox, &tx.account, asset_of(&gets_leg), taker_gets, asset_of(&pays_leg), amt_of(&pays_leg, tp0), flags, domain);
            if let Some(((leg, least), before)) = least.zip(before).filter(|_| r.ter == TxResult::Success) {
                let (all_in, all_out) = (taker_gets, amt_of(&pays_leg, tp0));
                let part = (r.after_in != all_in || r.after_out != all_out) && r.after_in.signum() > 0 && r.after_out.signum() > 0;
                if part && all_in.sub(r.after_in).lt(&amt_of(&leg, least)) {
                    sandbox.restore_snapshot(before);
                    (r.after_in, r.after_out) = (all_in, all_out);
                }
            }
            // The crossing threw: applyGuts returns flowCross's tecINTERNAL
            // (3.4.1 OfferCreate.cpp:773, :794-798) — no offer placed, only
            // the fee kept.
            if r.ter == TxResult::TecInternal {
                return TxResult::TecInternal;
            }
            // flowCross's tecUNFUNDED_OFFER (taker_unfunded above already
            // answered it; kept so the two cannot drift apart).
            if r.ter == TxResult::UnfundedOffer {
                return TxResult::UnfundedOffer;
            }
            for k in &r.removed {
                if !stale.contains(k) {
                    stale.push(*k);
                }
            }
            // Finding 357 (soak #23 receipt, #107155576 E70334ED9A24): rippled
            // judges "crossed" by the AMOUNTS — `if (takerAmount != placeOffer)
            // crossed = true` (OfferCreate.cpp:794), placeOffer being flowCross's
            // afterCross pair — not by whether flow() reported any output. A
            // dust fill that rounds back to the original amounts (175 XLM for
            // 37.301075 USD, unchanged after crossing) is NOT a cross: with the
            // taker under reserve mainnet claimed tecINSUF_RESERVE_OFFER; we
            // read `actual_out > 0`, called it crossed, and answered tesSUCCESS
            // with the identical fee-only mutation set.
            // "Cross left offer negative!" (OfferCreate.cpp:890-898; finding 494).
            if r.after_in.signum() < 0 || r.after_out.signum() < 0 {
                return TxResult::TefInternal;
            }
            let crossed = if r.after_in != taker_gets || r.after_out != amt_of(&pays_leg, tp0) { 1 } else { 0 };
            port_after_in = Some(r.after_in.mantissa_exp());
            (r.after_out.mantissa_exp(), r.after_in.mantissa_exp(), crossed)
        } else if book_refused || freeze_refused {
            if std::env::var("DX_FOK").is_ok() {
                eprintln!("DX_FOK strand refused: book_refused={book_refused} (issuer-side NoRipple on the TakerGets line) freeze_refused={freeze_refused} (taker GlobalFreeze / own freeze on the TakerPays line)");
            }
            if below_nothing {
                return TxResult::TefInternal;
            }
            port_after_in = Some(tg0); // nothing was crossed: it rests as it is (finding 505)
            (tp0, tg_cross, 0)
        } else {
            let (rp, rg, c, _gross) = cross_engine_to_net(
                &tx.account, &tx.account, tp0, tg_cross, &pays_leg, &gets_leg, threshold,
                threshold_self, sell, true, false, None, domain.as_ref(), None, gross_cap,
                sandbox, &mut stale,
            );
            (rp, rg, c)
        };
        // Re-express the leftover against the ORIGINAL TakerGets: only the
        // funded part could be spent, but the whole unspent remainder rests.
        // Left exactly as returned when the clamp did not bite, so the fully
        // funded path keeps its value rather than re-deriving it.
        let rem_gets = if let Some(a) = port_after_in {
            a
        } else if underfunded {
            me_norm(me_sub(tg0, me_sub(tg_cross, rem_gets_cross)))
        } else {
            rem_gets_cross
        };
        // Re-run the stale removals after a rollback restores them.
        // Every one of them: how many a claim keeps is `post_apply::settle_killed`'s (findings 465, 488).
        let reap = |sandbox: &mut Sandbox, stale: &[Hash256]| {
            let mut stale = stale.to_vec();
            stale.sort_unstable_by_key(|k| k.0);
            for okey in &stale {
                let Some(off) = json_at(sandbox, okey) else { continue };
                let Some(maker) = off.get("Account").and_then(|v| v.as_str()).and_then(decode20)
                else { continue };
                delete_maker_offer(sandbox, okey, &off, &maker);
            }
        };

        if std::env::var("DX_FOK").is_ok() {
            eprintln!(
                "DX_FOK crossed={crossed} underfunded={underfunded} avail_after={:?} rem_pays={rem_pays:?} rem_gets={rem_gets:?} rem_gets_cross={rem_gets_cross:?} tg_cross={tg_cross:?} fok={fok} sell={sell}",
                available(sandbox, &tx.account, &gets_leg),
            );
        }
        // A tfSell offer is complete when its INPUT is spent, and the taker's
        // FUNDING bounds that input — so judge the sell side against the funded
        // budget (`rem_gets_cross`), not against the original TakerGets that
        // `rem_gets` was re-expanded to just above.
        //
        // rippled calls `flow(..., partialPayment = !tfFillOrKill, ...)`, so a
        // FillOrKill offer either completes or moves nothing. For a BUY the
        // completion test is the OUT side — TakerPays must be delivered in full
        // — and for a SELL it is the IN side. When crossing exhausts the
        // account, `flowCross` clears BOTH sides of the remainder ("If offer
        // crossing exhausted the account's funds don't create the offer") and
        // `placeOffer.in == 0` then reads as "Offer fully crossed!", returning
        // tesSUCCESS BEFORE FillOrKill is considered (OfferCreate.cpp).
        //
        // #106310137 shows both halves in one ledger, which is what pins the
        // distinction: three plain-FoK offers at indexes 5, 6 and 8 are KILLED
        // by mainnet, while `2441A597` at index 30 — the only one carrying
        // tfSell — SUCCEEDS. It sells 911939809 drops, its entire spendable
        // balance, for 178632521.62303 ATM, and our own fill already matched
        // that to the digit; only the completion test disagreed.
        //
        // ⚠ An earlier attempt generalised this to "crossing drained the taker
        // ⇒ fully crossed" for EVERY offer. Measured 447/449 -> 441/449 and was
        // reverted: it let those three plain-FoK offers succeed, and the
        // liquidity they wrongly consumed then starved this very transaction,
        // which is why the target stayed tecKILLED and the fix looked inert.
        // Finding 336: a sell whose in-fold overshot the entry is NOT filled —
        // rippled's remainingIn is a negative ulp, and only exact zero passes.
        // Finding 336: a sell is filled when rippled's remainingIn — the gross
        // sendMax, clamped to the balance, minus the iterations' gross in-fold
        // — is EXACTLY zero; an ulp past the budget is tecPATH_PARTIAL.
        let filled = if sell {
            let budget = if underfunded { avail } else { send_max };
            let fold = take_sell_in_fold();
            if std::env::var("DX_FOK").is_ok() {
                eprintln!("DX_FOK F336 fold={fold:?} budget={budget:?} underfunded={underfunded} avail={avail:?} send_max={send_max:?} rem_gets_cross={rem_gets_cross:?}");
            }
            match fold {
                Some(fold) => me_cmp(fold, budget).is_eq(),
                None => me_is_zero(rem_gets_cross),
            }
        } else {
            me_is_zero(rem_pays)
        };
        // AlphaNet: tfPostOnly, an offer that must not take anything.
        if flags & 0x0040_0000 != 0 && crossed != 0 {
            return TxResult::Own("tecWOULD_CROSS");
        }
        if fok && !filled {
            // FillOrKill not fully filled: nothing survives but the fee and
            // the stale-offer cleanup.
            sandbox.restore_snapshot(snap);
            if std::env::var("DX_DEL").is_ok() {
                eprintln!("DX_DEL kill-path hard_stale={:?}", hard_stale(&stale).iter().map(|k| hex::encode_upper(&k.0[..6])).collect::<Vec<_>>());
            }
            reap(sandbox, &hard_stale(&stale)); // finding 153: sbCancel carries only permanent removals
            return TxResult::Killed;
        }
        if ioc {
            if crossed == 0 {
                sandbox.restore_snapshot(snap);
                reap(sandbox, &hard_stale(&stale));
                return TxResult::Killed;
            }
            return TxResult::Success; // keep fills, never place
        }
        // "Offer fully crossed" (OfferCreate.cpp:778) is judged on the amounts
        // that would REST — for tfSell the out side is re-derived from the
        // unsold in (flowCross :489-506: afterCross.out = divRoundStrict(
        // afterCross.in, rate)), so a sell whose minimum was met but whose
        // TakerGets did not all sell still rests the rest. Finding 172
        // (#106758110 E664290A): 7559 BAYN tfSell; the pool took 7456.036 for
        // 124.14 XRP — past the 118.68 minimum — and mainnet rested
        // 102.963884945252 BAYN for 1616532 drops; the saturated pays here
        // read as fully crossed and we rested nothing (OwnerCount 1371/1372).
        // Track 2: the port hands back rippled's own `afterCross` pair — for a
        // sell, `afterCross.out = divRoundStrict(afterCross.in, rate, false)`
        // — and `place_offer.in == 0 || place_offer.out == 0` is "Offer fully
        // crossed!" (CreateOffer.cpp:778) whichever side it is: a 1e-11 IOU
        // dust left on the line rounds to zero drops and rests nothing
        // (offer_sell_remaining_input_is_the_fold_of_saved_iteration_ins).
        if me_is_zero(rem_gets) || ((!sell || port_after_in.is_some()) && me_is_zero(rem_pays)) {
            return TxResult::Success; // fully consumed
        }

        if crossed == 0 && me_is_zero(available(sandbox, &tx.account, &gets_leg)) {
            // Pure-placement refusal (preclaim tecUNFUNDED_OFFER; fee-only meta).
            return TxResult::UnfundedOffer;
        }
        // Finding 511: with MPTokensV2 an offer whose price is getRate's 0 does not rest, a token in it or not (OfferCreate.cpp:918-931).
        if crate::flow::tokens::enabled(sandbox) && keylet::rate_encode_native(tp0.0, tp0.1, pays_leg.xrp, tg0.0, tg0.1, gets_leg.xrp).unwrap_or(0) == 0 {
            if crossed == 0 {
                sandbox.restore_snapshot(snap);
                reap(sandbox, &hard_stale(&stale));
                return TxResult::Killed;
            }
            return TxResult::Success; // keep fills, never place
        }
        // Reserve gate, OfferCreate.cpp:835-851: `preFeeBalance_` — the balance
        // as of BEFORE this transaction's fee was taken — against the reserve for
        // one more object at the CURRENT owner count. Below it the remainder is
        // never placed: nothing crossed → tecINSUF_RESERVE_OFFER (fee-only meta);
        // something crossed → tesSUCCESS with the fills kept and the residual
        // dropped ("If something actually crossed, then we allow this").
        // #105845719 90E12EF294C9: post-fee 2799988 vs reserve 2800000 (12 drops,
        // one fee) — mainnet places the offer, and the same account's later
        // OfferCreate at index 46 in that ledger *does* get tecINSUF_RESERVE_OFFER,
        // so the boundary is a genuine off-by-fee rather than a wrong reserve.
        // #106738995 C171D5D57C05 (finding 135): rn3S6j5b crossed 1 offer with a
        // prior balance of 1.602638 XRP < 1.8 XRP (OwnerCount 3 + 1) — mainnet
        // keeps the fill and rests nothing; we placed the residual (extra Offer +
        // directory pages, OwnerCount +1) because the gate ran only when nothing
        // crossed and read the post-crossing balance.
        {
            let acct_key = keylet::account_root_key(&tx.account);
            if let Some(a) = json_at(sandbox, &acct_key) {
                if pre_fee_xrp < crate::tx::sponsor::reserve(sandbox, &a, 1, 0) as u128 {
                    return if crossed == 0 {
                        TxResult::InsufReserveOffer
                    } else {
                        TxResult::Success // keep fills, never place
                    };
                }
            }
        }

        // "If offer crossing exhausted the account's funds don't create the
        // offer" (OfferCreate.cpp:479-484): rippled clears the residual rather
        // than resting something the account cannot begin to fund. The result
        // stays tesSUCCESS; only the offer is dropped. This is the companion
        // to the pre-crossing `accountFunds` clamp above (`1de6d87`) — that one
        // bounds what may be SPENT, this one bounds what may REST.
        //
        // The test is on the CLAMPED input: `rem_gets_cross` is what survives
        // of `accountFunds`, so exhausting it means the crossing consumed
        // everything the account had. Reading the account again here instead
        // would be ambiguous, because deleting a self-crossed offer has already
        // released a 0.2 XRP reserve increment by this point.
        //
        // #105803327 09DA2A02, a tfPassive buy of 9.905704 RLUSD for 11.013387
        // XRP: the account held 10.937718 XRP at OwnerCount 8, so it could
        // spend 8337706 drops, and the whole amount would have cost 8921861.
        // It spent every spendable drop and landed on exactly 2600000 — its
        // 1 + 8×0.2 XRP reserve. Mainnet placed nothing; we rested an offer
        // plus its book page it never had (10v8, both extra, nothing missing —
        // our crossing itself is byte-identical to mainnet's).
        if std::env::var("DX_PLACE").is_ok() {
            let a = json_at(sandbox, &keylet::account_root_key(&tx.account));
            eprintln!(
                "DX_PLACE crossed={crossed} rem_pays={rem_pays:?} rem_gets={rem_gets:?} avail={:?} bal={:?} oc={:?}",
                available(sandbox, &tx.account, &gets_leg),
                a.as_ref().map(|x| x["Balance"].clone()),
                a.as_ref().map(|x| x["OwnerCount"].clone()),
            );
        }
        //
        // Finding 305 (fuzz #54 off 107060755 B90D5364B3D9, TakerGets doubled
        // to 1724548 CNY against a 95186.945 CNY line): 25 fills folded to
        // 95186.94504322240 against an entry of ...241 — one ulp short — so
        // the clamped remainder read 1e-11 instead of zero and the residual
        // was rested (Offer + book page, OwnerCount 2 vs 1). rippled does not
        // test the remainder at all: `takerInBalance = accountFunds(psb, ...)`
        // is re-read AFTER crossing (flowCross :438-446) and `<= 0` clears
        // both sides. The clamped remainder is not the test either way: fuzz
        // #43 (5DA2F55D5276, same ledger) spent its budget to exactly zero
        // while the line kept 1e-17 CNY, and libxrpl rested the residual.
        // The account, read after crossing, is the only judge.
        if me_is_zero(available(sandbox, &tx.account, &gets_leg)) {
            return TxResult::Success;
        }

        // Place the remainder at the taker's ORIGINAL quality (rippled
        // preserves the price for partial fills).
        //
        // ...and that has to hold for the AMOUNTS, not just the book page.
        // Subtracting the fill actually delivered degrades the residual's price
        // whenever the crossing filled BETTER than the offer's own quality —
        // which is the normal case, since a taker crosses at the book's price,
        // not at its own limit. The residual would then offer takers a better
        // deal than its owner ever signed, sitting on a page (below, from
        // `tp0`/`tg0`) whose quality its own ratio contradicts.
        //
        // rippled charges the offer at ITS OWN quality: the gets side falls by
        // `paid * tg0/tp0`, not by the currency actually handed over.
        // #105945386 7EF34E79F13A — 63 ShearPepe for 718602 drops, filled
        // 182925 drops off the pool for 16.01209440508811 SPepe. We rested
        // 63 - 16.01209440508811 = 46.98790559491189; mainnet rests
        // 535677 * 63/718602 = 46.96292384379671, and 63 - 182925*63/718602 is
        // the same number. Verified 16-digit exact on #105912454 FE592890B233
        // too (1913.346495384532 vs our 1913.34664).
        //
        // Re-derived in BOTH directions. The one-way clamp here was a
        // workaround for #105930662 40FB322EC16C while the reprice still used
        // the RAW ratio; `070ca31` fixed the rate itself and that ledger is
        // byte-exact now, so the direction guard only suppressed the reprice
        // where it needed to move the residual UP.
        //
        // #105843839 C1F9FB1F is what it was hiding, and it is the only
        // remaining hit whose stored value is ILLEGAL rather than merely wrong:
        // an OfferCreate crossing an AMM (rDL7HrRz, no Offer SLE) sells
        // 0.410952568532 AUDD, and falling through to `rem_gets` stored the
        // exact subtraction —
        //   7157.9408748 - 0.410952568532 = 7157.5299222314683491
        // TWENTY significant digits, which an IOU STAmount cannot hold at all,
        // against mainnet's repriced 7157.5299222315. `derived` is 16 digits by
        // construction, so using it fixes the value and the representation at
        // once.
        //
        // ⚠ INVISIBLE TO THE GATE: the book page key is built from tp0/tg0, so
        // a residual with the wrong amounts still lands on the correct page and
        // every mutation-set leg stays green. This was found with DX_VALCHECK
        // and its regression evidence is a value sweep, not a key sweep.
        // tfSell rests the SUBTRACTED in-side and REPRICES the out-side —
        // OfferCreate.cpp:491-521: afterCross.in = takerGets − the crossed
        // NET (gateway fee divided back out), a 16-digit STAmount result,
        // then afterCross.out = divRoundStrict(afterCross.in, rate, out,
        // roundUp=false). The buy branch below is the mirror (E7399DA3).
        // #106455038 75F01CB4 (full-ledger replay): 28.729093 LTC minus the
        // pool's 0.0439975579446888 net rests 28.68509544205531 (16-digit
        // truncation of the exact 28.6850954420553112), repriced pays
        // 1058491178 drops.
        // The ported crossing has done all of this, with more XRP than sixteen digits hold to the drop (finding 493): only the walk's result is priced.
        let ported = port_after_in.is_some();
        let (rem_pays, rem_gets) = if sell && !ported {
            if me_cmp(rem_gets, tg0).is_lt() && !me_is_zero(rem_gets) {
                // HALF-EVEN, not truncation: rippled's afterCross.in is an
                // STAmount SUBTRACTION (takerGets − the crossed in), and
                // Number normalizes to 16 digits at to-nearest. #106455088
                // F2E338D5: 19.314637 − 0.0017358593779919 leaves …62200|81,
                // which nearest carries to 19.31290114062201 (mainnet's
                // rested TakerGets) and truncation dropped to …200. The
                // #106455038 75F01CB4 calibration (tail .12) rounds down
                // under both rules and never discriminated.
                let g16 = crate::tx::amm_swap::round16(
                    rem_gets.0,
                    rem_gets.1,
                    false,
                    crate::tx::amm_swap::Rnd::Near,
                );
                let p = match rate_of_me_native(tg0, gets_leg.xrp, tp0, pays_leg.xrp) {
                    Some(q) if pays_leg.xrp => (div_round_drops_strict_floor(g16, rate_me(q)), 0),
                    Some(q) => div_round16_down(g16, rate_me(q)),
                    None => me_muldiv(g16, tp0, tg0, false),
                };
                (p, g16)
            } else {
                (rem_pays, rem_gets)
            }
        } else {
            (rem_pays, rem_gets)
        };
        let rem_gets = if sell || ported {
            rem_gets
        } else {
            // Priced at the offer's ENCODED ratio, not its raw one. rippled
            // reprices the rested remainder through `Quality::rate()`, which is
            // `getRate(TakerGets, TakerPays)` — a 16-DIGIT value — and the last
            // digit of that decides the last digit of the residual.
            //
            // #105924683 E7399DA3 is the specimen and it is exact. 61 ShaPepe
            // for 709289 drops; an AMM takes 290802 drops for 25.0046017186344,
            // leaving 418487 drops to rest:
            //   raw     418487 * 61/709289          = 35.9905581504859091..
            //                                   ceil = 35.99055815048591  <- ours
            //   encoded 418487 * 0.00008600161570248517
            //                                        = 35.99055815048592  <- mainnet
            // Note the remainder is NOT (original - consumed): that would rest
            // 61 - 25.0046017186344 = 35.9953982813656. rippled reprices.
            //
            // ⚠ ONLY when the offer actually crossed. An UNCROSSED offer rests
            // exactly as submitted — repricing `tp0` through the encoded ratio
            // reconstructs `tg0` a hair low and writes 5907469.489999999 for
            // 5907469.49, or 4.999999999999999 for 5. That regressed four
            // ledgers (105778999, 105843839, 105091578, 105847200) before the
            // guard went in, all of them offers nothing had touched.
            let derived = if me_cmp(rem_pays, tp0).is_lt() {
                match rate_of_me_native(tg0, gets_leg.xrp, tp0, pays_leg.xrp) {
                    // An XRP gets side is an INTEGRAL asset, so rippled's
                    // `mulRound` canonicalises to whole drops itself — ceiling
                    // at a tenth of a drop — rather than producing a 16-digit
                    // value for a separate rescale to round again. See
                    // `mul_round_drops`.
                    Some(q) if gets_leg.xrp => (mul_round_drops(rem_pays, rate_me(q)), 0),
                    Some(q) => mul_round16_up(rem_pays, rate_me(q)),
                    None => me_muldiv(rem_pays, tg0, tp0, true),
                }
            } else {
                me_muldiv(rem_pays, tg0, tp0, true)
            };
            // `me_muldiv`'s round-up is at 16 SIGNIFICANT DIGITS. On an XRP leg
            // the value still has to become whole drops, and truncating there
            // throws the round-up away — rippled's `divRound` with an XRP asset
            // rounds up to whole DROPS directly. offer.rs already carried this
            // as a KNOWN GAP with no failing ledger; #105672435 B409D45C is it.
            //
            // Its fill is exactly right (DX_JUDGE `pay=(5713437)`, mainnet's
            // `New flow iter 0: 5713437`) — only the RESIDUAL was a drop out:
            //   exact          165388.7424863568808
            //   16-digit ceil  165388.7424863569 -> floor to drops -> 165388  ours
            //   ceil to drops                                        165389   mainnet
            let derived = if gets_leg.xrp && !me_is_zero(derived) {
                (me_rescale(derived, 0, true), 0)
            } else {
                derived
            };
            if me_is_zero(derived) { rem_gets } else { derived }
        };
        if me_is_zero(rem_pays) || me_is_zero(rem_gets) {
            return TxResult::Success; // fully crossed once repriced (OfferCreate.cpp:778)
        }
        let seq = if tx.uses_ticket() { tx.ticket_seq.unwrap_or(0) } else { tx.sequence };
        let offer_key = keylet::offer_key(&tx.account, seq);
        let owner_node = crate::ledger::directory::owner_dir_insert(sandbox, &tx.account, &offer_key);
        // The STORED flags are the lsf bits, not the tx's tf bits: tfPassive
        // (0x00010000) → lsfPassive (0x00010000) but tfSell (0x00080000) →
        // lsfSell (0x00020000), and tfUniversal/IoC/FoK never persist (byte
        // census: we stored 0x80000 and even 0x80000000 where mainnet has
        // 0x20000 / 0).
        let lsf_flags = (flags & 0x0001_0000) | if flags & 0x0008_0000 != 0 { 0x0002_0000 } else { 0 };
        // What RESTS is an STAmount — 16-digit, always. The BRIDGED
        // controller carries its remainders through exact me_sub (the
        // direct walk's fold re-rounds; the bridge never did), and storing
        // the raw carry wrote a 20-digit TakerPays the encoder refused:
        // ENCODE-ERR #106694175 F6CD9285, value "273.15283573181998844"
        // (InvalidAmount) — the self-documenting receipt's first catch.
        // Finding 240: "16-digit, always" holds for an IOU, NOT for XRP. A
        // native STAmount carries drops as an exact integer up to 1e17, so a
        // seventeen-digit TakerPays rests VERBATIM: mainnet rested
        // 10027343714655998 on #106867574 where round16 gave us
        // 10027343714656000, two drops high. The native side is instead
        // brought to a whole drop count, which is what rippled's
        // XRPAmount{Number} conversion does.
        let rest16 = |v: Me, native: bool| -> Me {
            if native {
                (me_rescale_nearest(v), 0)
            } else {
                crate::tx::amm_swap::round16(v.0, v.1, false, crate::tx::amm_swap::Rnd::Near)
            }
        };
        // F79 — the RESTING remainder is re-derived from the offer's own rate,
        // not carried out of the walk: `flowCross` (CreateOffer.cpp:439-467)
        //   rate = Quality{takerAmount.out, takerAmount.in}.rate()   (in/out)
        //   buy:  out -= actualOut;  in  = mulRound(out, rate, in.issue,  up)
        //   sell: in  -= actualIn;   out = divRound(in,  rate, out.issue, up)
        // so one side is exact and the other is the rate-derived ceiling.
        // #106701372 8BFFFACE (passive RLUSD→BTC, 176.449 RLUSD crossed):
        // mainnet rests 1728.598227693783 RLUSD, the walk's net remainder was
        // …782 — one ULP, the class-B line-ULP costume on the offer itself.
        let (rem_pays, rem_gets) = if !ported && crossed > 0 && !me_is_zero(rem_pays) && !me_is_zero(rem_gets) {
            // `rate_of_me(a, b)` is a/b: in/out = TakerGets/TakerPays.
            match rate_of_me_native(tg0, gets_leg.xrp, tp0, pays_leg.xrp) {
                Some(q) => {
                    let rate = rate_me(q);
                    if sell {
                        // F79b — fixReducedOffersV1: the sell remainder's out is
                        // `divRoundStrict(in, rate, out.issue, /*roundUp*/ false)`
                        // — rounded DOWN, "so the reduced offer never blocks the
                        // book" (CreateOffer.cpp:479-492); the up-rounding
                        // divRound is the pre-amendment arm. The rate is
                        // getRate's legacy divide (17-digit truncate, +5,
                        // nearest), which is what `rate_of_me` encodes.
                        // #106644297 2B6E3D5A: 405718691 / 56222099782.98270
                        // truncates to 0.007216356069340599 (mainnet); rounding
                        // up gave …600 and broke eight HIST60 ledgers.
                        let inn = rest16(rem_gets, gets_leg.xrp);
                        let out = if pays_leg.xrp { (div_round_drops_strict_floor(inn, rate), 0) } else { div_round16_down(inn, rate) };
                        (out, inn)
                    } else {
                        let out = rest16(rem_pays, pays_leg.xrp);
                        let inn = if gets_leg.xrp { (mul_round_drops(out, rate), 0) } else { mul_round16_up(out, rate) };
                        (out, inn)
                    }
                }
                None => (rem_pays, rem_gets),
            }
        } else {
            (rem_pays, rem_gets)
        };
        let mut offer_obj = serde_json::json!({
            "LedgerEntryType": "Offer",
            "Account": hex::encode(tx.account),
            "Sequence": seq,
            "TakerPays": me_amount_json(&tp_json, rest16(rem_pays, pays_leg.xrp)),
            "TakerGets": me_amount_json(&tg_json, rest16(rem_gets, gets_leg.xrp)),
            "Flags": lsf_flags,
            "OwnerNode": format!("{owner_node:x}"),
        });
        // Book quality comes from the offer as REQUESTED (after tick
        // rounding), not from the residual: rippled keeps a partially
        // crossed offer at its original price (uRate is computed before
        // crossing).
        //
        // The directory hints MUST be stored on the offer itself: a later
        // OfferCancel (or crossing reap) reads BookDirectory off the object to
        // unlink the book page. A hydrated offer carries them from mainnet;
        // one WE placed only has what we write here — omitting them left the
        // book page undeleted when a same-ledger cancel followed (D63363BB).
        // Finding 240: the filed rate is rippled's `divide`, which does not
        // shrink a native mantissa — see keylet::rate_encode_native.
        //
        // An own price that is not representable is getRate's 0 (STAmount.cpp:
        // 422-443) and the offer still rests, at `keylet::quality(book, 0)` —
        // the book base itself, ExchangeRate 0 (3.4.1 OfferCreate.cpp:945-961;
        // only MPTokensV2 refuses to place it, :873-885, above). It used to be written
        // with no BookDirectory and no page (found by the libxrpl 3.4.1
        // overflow differential, scenario nonpassive_zero).
        {
            let q = keylet::rate_encode_native(tp0.0, tp0.1, pays_leg.xrp, tg0.0, tg0.1, gets_leg.xrp).unwrap_or(0);
            let base = match &domain {
                Some(d) => keylet::book_base_domain(&pays_leg.cur, &gets_leg.cur, &pays_leg.issuer, &gets_leg.issuer, d),
                None => keylet::book_base(&pays_leg.cur, &gets_leg.cur, &pays_leg.issuer, &gets_leg.issuer),
            };
            let bdir = keylet::book_dir_key(&base, q);
            // Fresh book pages carry the canonical pair fields + rate (byte
            // census: every page we minted lacked them; hydrated pages have
            // them from mainnet).
            let mut book_extra = serde_json::json!({
                "ExchangeRate": format!("{:016x}", u64::from_be_bytes(bdir.0[24..32].try_into().unwrap_or([0u8;8]))),
                "TakerPaysCurrency": hex::encode(pays_leg.cur),
                "TakerPaysIssuer": hex::encode(pays_leg.issuer),
                "TakerGetsCurrency": hex::encode(gets_leg.cur),
                "TakerGetsIssuer": hex::encode(gets_leg.issuer),
            });
            // Permissioned books: fresh pages carry the scoping DomainID too
            // (#106455036 52F5AD01… via the full-ledger replay).
            if let Some(d) = &domain {
                book_extra["DomainID"] = serde_json::Value::String(hex::encode_upper(d.0));
            }
            let book_node = crate::ledger::directory::dir_insert_with(
                sandbox, &bdir, None, &offer_key, Some(&book_extra), true,
            );
            offer_obj["BookDirectory"] = serde_json::Value::String(hex::encode_upper(bdir.0));
            offer_obj["BookNode"] = serde_json::Value::String(format!("{book_node:x}"));
            // Finding 334 (devnet 5419038 A4C673A49260, the campaign's
            // tfHybrid offer): a hybrid domain offer is ALSO appended to the
            // open book at the same rate — the page carries no DomainID — and
            // records that entry in AdditionalBooks; the offer gains lsfHybrid
            // (CreateOffer.cpp applyHybrid :536-580, :923-928).
            if flags & 0x0010_0000 != 0 && domain.is_some() {
                let base_open = keylet::book_base(&pays_leg.cur, &gets_leg.cur, &pays_leg.issuer, &gets_leg.issuer);
                let bdir_open = keylet::book_dir_key(&base_open, q);
                let open_extra = serde_json::json!({
                    "ExchangeRate": format!("{:016x}", u64::from_be_bytes(bdir_open.0[24..32].try_into().unwrap_or([0u8;8]))),
                    "TakerPaysCurrency": hex::encode(pays_leg.cur),
                    "TakerPaysIssuer": hex::encode(pays_leg.issuer),
                    "TakerGetsCurrency": hex::encode(gets_leg.cur),
                    "TakerGetsIssuer": hex::encode(gets_leg.issuer),
                });
                let open_node = crate::ledger::directory::dir_insert_with(
                    sandbox, &bdir_open, None, &offer_key, Some(&open_extra), true,
                );
                let f = offer_obj["Flags"].as_u64().unwrap_or(0) | 0x0004_0000; // lsfHybrid
                offer_obj["Flags"] = serde_json::Value::from(f);
                offer_obj["AdditionalBooks"] = serde_json::json!([{"Book": {
                    "BookDirectory": hex::encode_upper(bdir_open.0),
                    "BookNode": format!("{open_node:x}"),
                }}]);
            }
        }
        if let Some(e) = tx.fields.get("Expiration") {
            offer_obj["Expiration"] = e.clone();
        }
        // AlphaNet: lsfAllOrNone, and the least it is taken by.
        if flags & 0x0020_0000 != 0 {
            offer_obj["Flags"] = serde_json::Value::from(offer_obj["Flags"].as_u64().unwrap_or(0) | 0x0008_0000);
        }
        if let Some(least) = tx.fields.get("MinQuantity") {
            offer_obj["MinQuantity"] = least.clone();
        }
        if let Some(d) = &domain {
            offer_obj["DomainID"] = serde_json::Value::String(hex::encode_upper(d.0));
        }
        sandbox.write(offer_key, serde_json::to_vec(&offer_obj).expect("serializing valid JSON Value"));
        owner_count_add(sandbox, &tx.account, 1);
        TxResult::Success
    }
}

/// OfferCancel transactor — cancel an existing DEX offer.
pub struct OfferCancelTransactor;

impl Transactor for OfferCancelTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "OfferCancel" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if tx.fields.get("OfferSequence").is_none() {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        let Some(acct) = json_at(sandbox, &acct_key) else {
            return TxResult::NoAccount;
        };
        // Finding 315 (fuzz offersequence:+1 on 107060755 5A6E343D5827):
        // CancelOffer::preclaim — the account's Sequence must be past the
        // OfferSequence, `if ((*sle)[sfSequence] <= offerSequence) return
        // temBAD_SEQUENCE` (CancelOffer.cpp:52-56).
        let acct_seq = acct["Sequence"].as_u64().unwrap_or(0);
        if let Some(os) = tx.fields.get("OfferSequence").and_then(|s| s.as_u64()) {
            if acct_seq <= os {
                return TxResult::BadSequence;
            }
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let offer_seq = match tx.fields.get("OfferSequence").and_then(|s| s.as_u64()) {
            Some(s) => s as u32,
            None => return TxResult::Malformed,
        };

        let offer_key = keylet::offer_key(&tx.account, offer_seq);

        if let Some(data) = sandbox.read(&offer_key) {
            // Pull the offer's directory hints before deleting it: OwnerNode
            // (page in the owner's dir), BookDirectory (root key of the order
            // book's quality dir) and BookNode (page within it). rippled's
            // offerDelete unlinks both directories via these hints.
            let offer: Option<serde_json::Value> = serde_json::from_slice(&data).ok();
            let hint = |v: Option<&serde_json::Value>| {
                v.and_then(|v| {
                    v.as_u64()
                        .or_else(|| v.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()))
                })
            };
            let owner_node = offer.as_ref().and_then(|o| hint(o.get("OwnerNode")));
            let book_node = offer.as_ref().and_then(|o| hint(o.get("BookNode")));
            let book_dir = offer
                .as_ref()
                .and_then(|o| o.get("BookDirectory"))
                .and_then(|v| v.as_str())
                .and_then(|s| hex::decode(s).ok())
                .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                .map(xrpl_core::types::Hash256);

            sandbox.delete(offer_key);
            crate::ledger::directory::owner_dir_remove(sandbox, &tx.account, &offer_key, owner_node, false);
            if let Some(bd) = book_dir {
                crate::ledger::directory::dir_remove(sandbox, &bd, &offer_key, book_node, false);
            }
            if let Some(o) = offer.as_ref() {
                remove_additional_books(sandbox, &offer_key, o); // finding 334
            }

            // Decrement OwnerCount
            let acct_key = keylet::account_root_key(&tx.account);
            if let Some(data) = sandbox.read(&acct_key) {
                if let Ok(mut acct) = serde_json::from_slice::<serde_json::Value>(&data) {
                    let count = acct["OwnerCount"].as_u64().unwrap_or(0);
                    if count > 0 {
                        acct["OwnerCount"] = serde_json::Value::Number((count - 1).into());
                    }
                    sandbox.write(acct_key, serde_json::to_vec(&acct).expect("serializing valid JSON Value"));
                }
            }
        }

        TxResult::Success
    }
}

#[cfg(test)]
mod ulp_tests {
    use super::*;

    /// Proves the DX_ULP detector CAN fire, so a silent sweep means "no ledger
    /// decides it" rather than "the detector is mis-wired".
    ///
    /// `norm16` truncates a 16-significant-digit product; `mul_round16_up`
    /// rounds it up. Where the product has a remainder the two differ by one
    /// ulp, and any threshold placed strictly between them admits under one
    /// and rejects under the other — which is exactly the condition the
    /// detector tests.
    #[test]
    fn a_truncated_composition_and_a_rounded_one_can_straddle_the_limit() {
        // Two mantissas whose product needs truncating (remainder non-zero).
        let a: Me = (1_234_567_890_123_457, 0);
        let b: Me = (9_876_543_210_987_653, 0);
        let trunc = norm16((a.0 * b.0, a.1 + b.1));
        let up = mul_round16_up(a, b);
        assert_ne!(trunc, up, "the product must actually need rounding");
        assert_eq!(
            me_cmp(trunc, up),
            std::cmp::Ordering::Less,
            "truncation is the more OPTIMISTIC bound in me-space (smaller is better)"
        );
        // A limit sitting exactly on the truncated value: `within` admits on
        // `q <= thr`, so the truncated bound is admitted and the rounded one
        // is not. That verdict split is what DX_ULP reports.
        let thr = trunc;
        assert!(me_cmp(trunc, thr).is_le(), "truncated bound is admitted");
        assert!(!me_cmp(up, thr).is_le(), "rounded-up bound is dropped");
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn f421_sell_remainder_reprices_through_the_unshrunk_native_rate() {
        // Finding 421, #107696010 548165639AD7: tfSell, TakerPays 99997497183537090
        // drops (seventeen digits) for 749999978876 IOU; it crossed and rested
        // 749999978814.7231 IOU. rippled's rate keeps the drop count whole.
        let (tg0, tp0) = ((7_499_999_788_760_000u128, -4), (99_997_497_183_537_090u128, 0));
        let rest_in = (7_499_999_788_147_231u128, -4);
        let q = super::rate_of_me_native(tg0, false, tp0, true).unwrap();
        assert_eq!(super::rate_me(q), (7_500_187_504_687_621, -21));
        assert_eq!(super::div_round_drops_strict_floor(rest_in, super::rate_me(q)), 99_997_497_175_366_980); // mainnet
        // The shrunk divisor (the IOU rule) was the bug: …617, 53 drops high.
        let shrunk = super::rate_of_me(tg0, tp0).unwrap();
        assert_eq!(super::div_round_drops_strict_floor(rest_in, super::rate_me(shrunk)), 99_997_497_175_367_033);
        // Below 1e16 drops both rules agree.
        let small = (9_999_749_718_353_709u128, 0);
        assert_eq!(super::rate_of_me_native(tg0, false, small, true), super::rate_of_me(tg0, small));
    }

    #[test]
    fn value_string_keeps_an_exponent_80_amount_whole() {
        // Finding 258: 9999999999999999e80 is STAmount's largest value; the
        // formatter used to stop at 40 zeros.
        let s = super::me_to_value_string((9_999_999_999_999_999, 80));
        assert_eq!(s, "9999999999999999e80"); // the decoder's spelling too
        assert_eq!(super::me_to_value_string((5, 3)), "5000");
        assert_eq!(super::me_to_value_string((12345, -2)), "123.45");
        assert_eq!(super::me_to_value_string((5, 11)), "5000000000000000e-4");
        assert_eq!(super::me_to_value_string((7, -30)), "7000000000000000e-45");
        assert_eq!(
            crate::ledger::keylet::amount_mant_exp(&serde_json::Value::String(s)),
            Some((9_999_999_999_999_999, 80))
        );
    }

    use super::*;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::sandbox::{apply_modifications, Sandbox};
    use crate::ledger::state::LedgerState;
    use xrpl_core::types::Hash256;

    /// IOU addition rounds the EXACT sum half-even to 16 digits (rippled's
    /// `Number`), it does not truncate the smaller operand's tail.
    ///
    /// The pool of #106143011 at its third AMM turn, taken from mainnet's own
    /// trace: 2000892.236615386 + 100.153148870651 is exactly
    /// 2000992.389764256|651, so the stored value is ...257. Truncating gives
    /// ...256, one ulp low, which re-prices every later slice off that pool.
    #[test]
    fn iou_subtraction_at_the_cusp_rounds_the_coarse_mantissa_106823197() {
        // Finding 209: 12727272727272.72 − 2727272727272.727 is exactly
        // 9999999999999.993; rippled's sixteen-digit Number lands on 10^15
        // with 0.7 in the guard and re-scales 999999999999999 with a
        // trailing zero.
        let r = stamount_signed_add(false, (1272727272727272, -2), true, (2727272727272727, -3));
        assert_eq!(r, (false, (9999999999999990, -3)));
        // The same cusp below one half keeps 10^15 at the coarse scale.
        let r = stamount_signed_add(false, (1272727272727272, -2), true, (2727272727272723, -3));
        assert_eq!(r, (false, (1000000000000000, -2)));
        // Exactly one half ties to even (10^15).
        let r = stamount_signed_add(false, (1272727272727272, -2), true, (2727272727272725, -3));
        assert_eq!(r, (false, (1000000000000000, -2)));
        // Off the cusp the exact difference rounds half-even as before:
        // 159.3804149074318 − 27.56231189237938 = 131.81810301505242 → …524.
        let r = stamount_signed_add(false, (1593804149074318, -13), true, (2756231189237938, -14));
        assert_eq!(r, (false, (1318181030150524, -13)));
        // A leading cancellation pulls the guard digits back exactly.
        let r = stamount_signed_add(false, (1000000000000000, -2), true, (2727272727272727, -3));
        assert_eq!(r, (false, (7272727272727273, -3)));
        // The maker's residual: 10^13 − 9999999999999.99 = 0.01.
        let r = stamount_signed_add(false, (1000000000000000, -2), true, (9999999999999990, -3));
        assert_eq!(r, (false, (1000000000000000, -17)));
    }

    #[test]
    fn iou_addition_rounds_half_even_not_truncated() {
        let (neg, sum) = stamount_signed_add(
            false,
            (2_000_892_236_615_386, -9),
            false,
            (1_001_531_488_706_510, -13),
        );
        assert!(!neg);
        assert_eq!(norm16(sum), (2_000_992_389_764_257, -9));

        // A tail below half still rounds down, and the half-even tie breaks to
        // the even mantissa rather than always up.
        let (_, down) =
            stamount_signed_add(false, (2_000_892_236_615_386, -9), false, (1_000_000_000_000_000, -13));
        assert_eq!(norm16(down), (2_000_992_236_615_386, -9));
        let (_, tie) = stamount_signed_add(false, (1_000_000_000_000_001, -15), false, (5, -16));
        assert_eq!(norm16(tie), (1_000_000_000_000_002, -15));
        let (_, tie_even) = stamount_signed_add(false, (1_000_000_000_000_002, -15), false, (5, -16));
        assert_eq!(norm16(tie_even), (1_000_000_000_000_002, -15));

        // Opposite signs subtract, and a negligible operand leaves the larger
        // untouched instead of overflowing the alignment.
        let (neg, diff) =
            stamount_signed_add(false, (1_000_000_000_000_000, -15), true, (2_000_000_000_000_000, -15));
        assert!(neg);
        assert_eq!(norm16(diff), (1_000_000_000_000_000, -15));
        let (_, tiny) = stamount_signed_add(false, (1_234_567_890_123_456, 0), false, (1, -40));
        assert_eq!(norm16(tiny), (1_234_567_890_123_456, 0));
    }

    fn read_balance(sandbox: &Sandbox, id: &[u8; 20]) -> u64 {
        json_at(sandbox, &keylet::account_root_key(id))
            .and_then(|a| a["Balance"].as_str().and_then(|s| s.parse().ok()))
            .unwrap_or(0)
    }

    fn make_state_with_account(id: &[u8; 20], balance: u64) -> LedgerState {
        let header = LedgerHeader {
            sequence: 100,
            total_coins: 100_000_000_000_000_000,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 0,
            close_time: 10,
            close_time_resolution: 10,
            close_flags: 0,
        };
        let mut state = LedgerState::new_unverified(header);
        let acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": hex::encode(id),
            "Balance": balance.to_string(),
            "Sequence": 1,
            "OwnerCount": 0,
        });
        let key = keylet::account_root_key(id);
        state.state_map.insert(key, serde_json::to_vec(&acct).unwrap()).unwrap();
        state
    }

    /// Finding 333: an OfferCreate naming a domain the creator is not in is
    /// tecNO_PERMISSION (CreateOffer.cpp:221-227); the domain owner passes.
    #[test]
    fn offer_create_preclaim_requires_the_creator_in_its_domain_finding_333() {
        let taker = [0x41u8; 20];
        let issuer = [0x42u8; 20];
        let mut state = make_state_with_account(&taker, 1_000_000_000);
        let iss = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(issuer), "Balance": "1000000000",
            "Sequence": 1, "OwnerCount": 0, "Flags": 0,
        });
        state.state_map.insert(keylet::account_root_key(&issuer), serde_json::to_vec(&iss).unwrap()).unwrap();
        let dkey = Hash256([0x55u8; 32]);
        let pd = serde_json::json!({
            "LedgerEntryType": "PermissionedDomain", "Flags": 0, "Owner": hex::encode(taker), "Sequence": 1,
            "AcceptedCredentials": [{"Credential": {"Issuer": hex::encode(issuer), "CredentialType": "AB"}}],
        });
        state.state_map.insert(dkey, serde_json::to_vec(&pd).unwrap()).unwrap();
        let mk = |domain: [u8; 32]| TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 1, last_ledger_seq: None, ticket_seq: None,
            fields: serde_json::json!({
                "TakerGets": "1000000",
                "TakerPays": {"currency": "USD", "issuer": hex::encode(issuer), "value": "1"},
                "DomainID": hex::encode_upper(domain),
            }),
            inner_batch: false,
        };
        let sandbox = Sandbox::new(&state);
        assert_eq!(OfferCreateTransactor.preclaim(&mk(dkey.0), &sandbox), TxResult::Success);
        assert_eq!(OfferCreateTransactor.preclaim(&mk([0x56u8; 32]), &sandbox), TxResult::NoPermission);
    }

    #[test]
    fn xrp_leg_never_takes_the_line_path_in_move_leg_gross() {
        // F75b: gross ≠ net on an XRP leg moves NET through the roots and
        // fabricates nothing (no zero-account line, no owner directory).
        let (from, to) = ([0x11u8; 20], [0x22u8; 20]);
        let mut state = make_state_with_account(&from, 50_000_000);
        let acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(to), "Balance": "20000000",
            "Sequence": 1, "OwnerCount": 0, "Flags": 0, "PreviousTxnID": "00".repeat(32), "PreviousTxnLgrSeq": 1,
        });
        state.state_map.insert(keylet::account_root_key(&to), serde_json::to_vec(&acct).unwrap()).unwrap();
        let mut sandbox = Sandbox::new(&state);
        let xrp = Leg { xrp: true, cur: [0u8; 20], issuer: [0u8; 20] };
        move_leg_gross(&mut sandbox, &from, &to, &xrp, (5_181_445, 0), (11_694_499, 0));
        let bal = |sb: &Sandbox, id: &[u8; 20]| {
            json_at(sb, &keylet::account_root_key(id)).unwrap()["Balance"].as_str().unwrap().parse::<u64>().unwrap()
        };
        assert_eq!(bal(&sandbox, &from), 50_000_000 - 5_181_445);
        assert_eq!(bal(&sandbox, &to), 20_000_000 + 5_181_445);
        assert!(!sandbox.exists(&keylet::owner_dir_key(&[0u8; 20])), "phantom owner_dir(zero)");
        assert!(!sandbox.exists(&keylet::ripple_state_key(&from, &[0u8; 20], &[0u8; 20])), "phantom XRP line");
    }

    #[test]
    fn offer_create_places_on_book() {
        let acct = [0x01u8; 20];
        let state = make_state_with_account(&acct, 50_000_000);

        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: acct,
            tx_type: "OfferCreate".to_string(),
            fee: 12,
            sequence: 5,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerPays": {"currency": "USD", "issuer": hex::encode([0x02u8; 20]), "value": "10"},
                "TakerGets": "1000000",
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.preflight(&tx), TxResult::Success);
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        // Offer should exist on the book
        let offer_key = keylet::offer_key(&acct, 5);
        assert!(sandbox.exists(&offer_key));

        // OwnerCount incremented
        let acct_key = keylet::account_root_key(&acct);
        let data = sandbox.read(&acct_key).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(v["OwnerCount"].as_u64().unwrap(), 1);
    }

    #[test]
    fn offer_cancel_removes_from_book() {
        let acct = [0x01u8; 20];
        let state = make_state_with_account(&acct, 50_000_000);

        // First create
        let mut sandbox = Sandbox::new(&state);
        let create_tx = TxFields {
            account: acct,
            tx_type: "OfferCreate".to_string(),
            fee: 12,
            sequence: 5,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerPays": "1000000",
                "TakerGets": {"currency": "USD", "issuer": hex::encode([0x02u8; 20]), "value": "10"},
            }),
            inner_batch: false,
        };
        OfferCreateTransactor.do_apply(&create_tx, &mut sandbox);

        // Then cancel
        let cancel_tx = TxFields {
            account: acct,
            tx_type: "OfferCancel".to_string(),
            fee: 12,
            sequence: 6,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({"OfferSequence": 5}),
            inner_batch: false,
        };
        assert_eq!(OfferCancelTransactor.do_apply(&cancel_tx, &mut sandbox), TxResult::Success);

        let offer_key = keylet::offer_key(&acct, 5);
        assert!(!sandbox.exists(&offer_key));

        // OwnerCount back to 0
        let acct_key = keylet::account_root_key(&acct);
        let data = sandbox.read(&acct_key).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(v["OwnerCount"].as_u64().unwrap(), 0);
    }

    #[test]
    fn quality_one_matches_rippled_constant() {
        // getRate(1 XRP, 1 XRP) — rippled's QUALITY_ONE.
        let one = serde_json::Value::String("1000000".into());
        assert_eq!(keylet::offer_quality(&one, &one), Some(0x55038D7EA4C68000));
        // mainnet-verified vector (#105666725 offer 95551964FE):
        // 602250000 drops / 602.25 RLUSD-ish IOU — sanity: nonzero, monotonic
        let pays = serde_json::Value::String("3500000".into());
        let gets = serde_json::json!({"currency":"ABC","issuer":"0000000000000000000000000000000000000001","value":"7"});
        let q1 = keylet::offer_quality(&pays, &gets).unwrap();
        let gets2 = serde_json::json!({"currency":"ABC","issuer":"0000000000000000000000000000000000000001","value":"14"});
        let q2 = keylet::offer_quality(&pays, &gets2).unwrap();
        assert!(q2 < q1); // paying the same for more = better (lower) quality
    }

    #[test]
    fn immediate_or_cancel_no_place() {
        let acct = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let mut state = make_state_with_account(&acct, 50_000_000);
        // Fund the taker's TakerGets (10 USD) so the offer is not rejected as
        // unfunded before the IoC-crosses-nothing path is even reached.
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");
        let (lo, hi) = if acct < issuer { (acct, issuer) } else { (issuer, acct) };
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
            "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                        "value": if acct < issuer { "10" } else { "-10" }},
            "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000"},
        });
        state.state_map.insert(keylet::ripple_state_key(&acct, &issuer, &cur), serde_json::to_vec(&line).unwrap()).unwrap();

        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: acct,
            tx_type: "OfferCreate".to_string(),
            fee: 12,
            sequence: 5,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerPays": "1000000",
                "TakerGets": {"currency": "USD", "issuer": hex::encode([0x02u8; 20]), "value": "10"},
                "Flags": 0x00020000u64, // tfImmediateOrCancel
            }),
            inner_batch: false,
        };
        // Mainnet (ImmediateOfferKilled amendment): IoC that crosses nothing
        // is tecKILLED, and nothing is placed.
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Killed);

        // IOC offer should NOT be placed on the book (no crossing happened)
        let offer_key = keylet::offer_key(&acct, 5);
        assert!(!sandbox.exists(&offer_key));
    }

    /// Mainnet tx A2AED79309E6… (ledger 105035380): a tfSell FoK selling XRP
    /// from an account whose balance sits BELOW its reserve (available <= 0)
    /// is tecUNFUNDED_OFFER, not tecUNFUNDED — rippled's accountFunds for a
    /// native sell is balance-minus-reserve.
    #[test]
    fn xrp_sell_below_reserve_is_unfunded_offer() {
        let taker = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        // Balance 725_581 with OwnerCount 1 → reserve 1_200_000 → available < 0.
        let mut state = make_state_with_account(&taker, 725_581);
        {
            let key = keylet::account_root_key(&taker);
            let mut a = json_at(&Sandbox::new(&state), &key).unwrap();
            a["OwnerCount"] = serde_json::json!(1);
            state.state_map.insert(key, serde_json::to_vec(&a).unwrap()).unwrap();
        }
        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 5,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerGets": "468801653",
                "TakerPays": {"currency": "USD", "issuer": hex::encode(issuer), "value": "5"},
                "Flags": 0x000C_0000u64,
            }),
            inner_batch: false,
        };
        // The probe runs preclaim first — it must agree on tecUNFUNDED_OFFER,
        // not the generic tecUNFUNDED.
        assert_eq!(OfferCreateTransactor.preclaim(&tx, &sandbox), TxResult::UnfundedOffer);
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::UnfundedOffer);
    }

    /// Mainnet tx 8A70D6556E… (ledger 105035380): a tfSell FoK offering to
    /// sell an IOU the account holds NONE of is unfunded — rippled returns
    /// tecUNFUNDED_OFFER (fee-only) without crossing anything, even though a
    /// willing maker exists. The taker's funding of the TakerGets asset caps
    /// the crossing; zero holdings means nothing to sell.
    #[test]
    fn sell_offer_unfunded_when_taker_holds_none() {
        let taker = [0x01u8; 20];
        let maker = [0x04u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");

        let mut state = make_state_with_account(&taker, 50_000_000);
        for id in [&maker, &issuer] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": "50000000", "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        // Maker holds 100 USD and offers to buy it back for XRP — a willing
        // counterparty, so any spurious crossing would show up.
        let mkey = keylet::ripple_state_key(&maker, &issuer, &cur);
        let (lo, hi) = if maker < issuer { (maker, issuer) } else { (issuer, maker) };
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
            "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                        "value": if maker < issuer { "100" } else { "-100" }},
            "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000"},
        });
        state.state_map.insert(mkey, serde_json::to_vec(&line).unwrap()).unwrap();
        let mut sandbox = Sandbox::new(&state);
        let maker_offer = TxFields {
            account: maker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerPays": {"currency": "USD", "issuer": hex::encode(issuer), "value": "100"},
                "TakerGets": "10000000",
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&maker_offer, &mut sandbox), TxResult::Success);
        let mods = sandbox.into_modifications();
        apply_modifications(&mut state, mods).unwrap();

        // Taker holds NO USD but tries to sell 50 USD for XRP, tfSell + FoK.
        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerGets": {"currency": "USD", "issuer": hex::encode(issuer), "value": "50"},
                "TakerPays": "1000000",
                "Flags": 0x000C_0000u64,
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::UnfundedOffer);
        // Nothing crossed: maker's offer and taker's XRP untouched.
        assert!(sandbox.exists(&keylet::offer_key(&maker, 2)));
        assert_eq!(read_balance(&sandbox, &taker), 50_000_000);
    }

    /// Mainnet tx 1C8E3BF4C2B2… (ledger 105802230): a FillOrKill offering 50
    /// XRP from an account holding ~14 XRP against a 36-object reserve — only
    /// ~5.8 XRP is actually spendable. rippled clamps the crossing input to
    /// accountFunds ("Don't send more than our balance", OfferCreate.cpp:399
    /// -401), so the offer cannot fully fill and is killed. TakerGets bounds
    /// what may REST, never what may be spent: crossing the full 50 XRP would
    /// spend money the account does not have, and on mainnet the DeepTide it
    /// wrongly acquired was then sold on by two later Payments in the same
    /// ledger that mainnet returned tecPATH_DRY.
    #[test]
    fn fill_or_kill_killed_when_taker_cannot_fund_taker_gets() {
        let taker = [0x01u8; 20];
        let maker = [0x04u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");

        // 14 XRP with OwnerCount 36 → reserve 8.2 XRP → only 5.8 XRP spendable.
        let mut state = make_state_with_account(&taker, 14_000_000);
        {
            let key = keylet::account_root_key(&taker);
            let mut a = json_at(&Sandbox::new(&state), &key).unwrap();
            a["OwnerCount"] = serde_json::json!(36);
            state.state_map.insert(key, serde_json::to_vec(&a).unwrap()).unwrap();
        }
        for id in [&maker, &issuer] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": "50000000", "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        // Maker holds 100 USD and rests an offer selling all of it for 50 XRP.
        let mkey = keylet::ripple_state_key(&maker, &issuer, &cur);
        let (lo, hi) = if maker < issuer { (maker, issuer) } else { (issuer, maker) };
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
            "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                        "value": if maker < issuer { "100" } else { "-100" }},
            "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000"},
        });
        state.state_map.insert(mkey, serde_json::to_vec(&line).unwrap()).unwrap();
        let mut sandbox = Sandbox::new(&state);
        let maker_offer = TxFields {
            account: maker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerPays": "50000000",
                "TakerGets": {"currency": "USD", "issuer": hex::encode(issuer), "value": "100"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&maker_offer, &mut sandbox), TxResult::Success);
        let mods = sandbox.into_modifications();
        apply_modifications(&mut state, mods).unwrap();

        // Taker wants the whole 100 USD for 50 XRP — priced exactly at the
        // maker's rate, so only full funding could fill it.
        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerGets": "50000000",
                "TakerPays": {"currency": "USD", "issuer": hex::encode(issuer), "value": "100"},
                "Flags": 0x0004_0000u64,
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Killed);
        // Killed rolls everything back: the maker's offer survives untouched
        // and the taker keeps every drop.
        assert!(sandbox.exists(&keylet::offer_key(&maker, 2)));
        assert_eq!(read_balance(&sandbox, &taker), 14_000_000);
    }

    /// A PLAIN offer crossing an UNDERFUNDED maker at exactly the taker's limit
    /// quality must cross the maker to its funded amount and rest the remainder,
    /// not strand the whole offer. The section-1 achieved-quality break — meant
    /// for the #105780948 IoC tecKILLED, where the TAKER's side clamps the fill
    /// short — also fired here: the ≤1e-7 round-up on `pay` for the small
    /// maker-funds-clamped fill tips just past the 1e-7 forgiveness, so we broke
    /// and rested the whole offer. Mainnet #105672435 B409D45C crosses maker
    /// 499CA86D (funded 22.283542 of 22.928591 at the taker's exact q).
    #[test]
    fn plain_offer_crosses_underfunded_maker_at_equal_quality() {
        let taker = [0x01u8; 20];
        let maker = [0x04u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"666");

        let mut state = make_state_with_account(&taker, 50_000_000);
        for id in [&maker, &issuer] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": "50000000", "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        let mkey = keylet::ripple_state_key(&maker, &issuer, &cur);
        let (lo, hi) = if maker < issuer { (maker, issuer) } else { (issuer, maker) };
        let mline = |bal: &str| serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
            "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                        "value": if maker < issuer { bal.to_string() } else { format!("-{bal}") }},
            "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000000"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000000"},
        });
        // Maker holds 100 666 and rests a full-size sell: 22.928591 for 5878826
        // drops (q = the taker's exact limit below).
        state.state_map.insert(mkey, serde_json::to_vec(&mline("100")).unwrap()).unwrap();
        let mut sandbox = Sandbox::new(&state);
        let maker_offer = TxFields {
            account: maker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerPays": "5878826",
                "TakerGets": {"currency": "666", "issuer": hex::encode(issuer), "value": "22.928591"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&maker_offer, &mut sandbox), TxResult::Success);
        let mods = sandbox.into_modifications();
        apply_modifications(&mut state, mods).unwrap();
        assert!(json_at(&Sandbox::new(&state), &keylet::offer_key(&maker, 2)).is_some());
        // Maker then spends most of its 666 elsewhere: the resting offer is now
        // underfunded — only 22.283542 backs the 22.928591 it still advertises.
        state.state_map.insert(mkey, serde_json::to_vec(&mline("22.283542")).unwrap()).unwrap();

        // Taker (PLAIN, Flags 0): buy 22.928591 666 for 5878826 drops.
        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerGets": "5878826",
                "TakerPays": {"currency": "666", "issuer": hex::encode(issuer), "value": "22.928591"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
        // The maker's funds are exhausted so its offer is consumed, and the taker
        // spent XRP acquiring the 666. Without the gate the achieved-quality
        // break stranded the whole crossing: the maker offer survived and the
        // taker spent only its fee.
        assert!(!sandbox.exists(&keylet::offer_key(&maker, 2)), "underfunded maker crossed to exhaustion");
        assert!(read_balance(&sandbox, &taker) < 49_000_000, "taker spent XRP crossing the maker");
    }

    /// tfPassive: a passive offer does NOT consume makers at its own quality —
    /// it rests behind them, crossing only strictly-better offers (rippled
    /// OfferCreate.cpp:396 `++threshold`). An identical NON-passive offer
    /// crosses the same maker. #105807256 / #105803327 over-mutated by
    /// consuming the equal-priced makers a passive offer must leave alone.
    #[test]
    fn passive_offer_rests_behind_equal_quality_maker() {
        let taker = [0x01u8; 20];
        let maker = [0x04u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");

        // Maker holds 100 USD and rests: sell 100 USD for 50 XRP (rate 500000
        // drops/USD, exact). The taker below buys at that same exact rate.
        let base = || -> LedgerState {
            let mut state = make_state_with_account(&taker, 200_000_000);
            for id in [&maker, &issuer] {
                let a = serde_json::json!({
                    "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                    "Balance": "50000000", "Sequence": 1, "OwnerCount": 0,
                });
                state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
            }
            let mkey = keylet::ripple_state_key(&maker, &issuer, &cur);
            let (lo, hi) = if maker < issuer { (maker, issuer) } else { (issuer, maker) };
            let line = serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
                "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                            "value": if maker < issuer { "100" } else { "-100" }},
                "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000"},
                "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000"},
            });
            state.state_map.insert(mkey, serde_json::to_vec(&line).unwrap()).unwrap();
            let mut sandbox = Sandbox::new(&state);
            let maker_offer = TxFields {
                account: maker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
                ticket_seq: None, last_ledger_seq: None,
                fields: serde_json::json!({
                    "TakerPays": "50000000",
                    "TakerGets": {"currency": "USD", "issuer": hex::encode(issuer), "value": "100"},
                }),
                inner_batch: false,
            };
            assert_eq!(OfferCreateTransactor.do_apply(&maker_offer, &mut sandbox), TxResult::Success);
            let mods = sandbox.into_modifications();
            apply_modifications(&mut state, mods).unwrap();
            state
        };
        let taker_tx = |flags: u64| TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerGets": "50000000",
                "TakerPays": {"currency": "USD", "issuer": hex::encode(issuer), "value": "100"},
                "Flags": flags,
            }),
            inner_batch: false,
        };

        // Non-passive at the maker's exact rate: crosses and consumes it.
        let st = base();
        let mut sb = Sandbox::new(&st);
        assert_eq!(OfferCreateTransactor.do_apply(&taker_tx(0), &mut sb), TxResult::Success);
        assert!(!sb.exists(&keylet::offer_key(&maker, 2)), "non-passive crosses the equal-quality maker");
        assert!(read_balance(&sb, &taker) < 199_000_000, "non-passive spent XRP");

        // Passive (tfPassive): rests behind the equal-quality maker, untouched.
        let stp = base();
        let mut sbp = Sandbox::new(&stp);
        assert_eq!(OfferCreateTransactor.do_apply(&taker_tx(0x0001_0000), &mut sbp), TxResult::Success);
        assert!(sbp.exists(&keylet::offer_key(&maker, 2)), "passive rests behind the equal maker");
        assert_eq!(read_balance(&sbp, &taker), 200_000_000, "passive consumed nothing");
    }

    /// tfSell means "sell the ENTIRE TakerGets, even if that acquires more
    /// than TakerPays." A FillOrKill sell against a maker offering a better
    /// rate than the taker's minimum must consume the whole TakerGets (taking
    /// the surplus), not stop once TakerPays is reached — otherwise the
    /// unsold remainder fails the fill check and the offer is wrongly killed.
    #[test]
    fn fill_or_kill_sell_takes_surplus_over_taker_pays() {
        let taker = [0x01u8; 20];
        let maker = [0x04u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");

        let mut state = make_state_with_account(&taker, 50_000_000);
        for id in [&maker, &issuer] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": "50000000", "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        // Maker holds 100 USD.
        let mkey = keylet::ripple_state_key(&maker, &issuer, &cur);
        let (lo, hi) = if maker < issuer { (maker, issuer) } else { (issuer, maker) };
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
            "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                        "value": if maker < issuer { "100" } else { "-100" }},
            "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000"},
        });
        state.state_map.insert(mkey, serde_json::to_vec(&line).unwrap()).unwrap();

        // Maker sells 100 USD for 10 XRP (10 USD per XRP — very generous).
        let mut sandbox = Sandbox::new(&state);
        let maker_offer = TxFields {
            account: maker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerPays": "10000000",
                "TakerGets": {"currency": "USD", "issuer": hex::encode(issuer), "value": "100"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&maker_offer, &mut sandbox), TxResult::Success);
        assert!(sandbox.exists(&keylet::offer_key(&maker, 2)), "maker offer placed");
        let mods = sandbox.into_modifications();
        apply_modifications(&mut state, mods).unwrap();
        assert!(json_at(&Sandbox::new(&state), &keylet::offer_key(&maker, 2)).is_some(), "maker offer persisted");

        // Taker: tfSell + tfFillOrKill, sell 10 XRP for at least 5 USD.
        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerGets": "10000000",
                "TakerPays": {"currency": "USD", "issuer": hex::encode(issuer), "value": "5"},
                "Flags": 0x000C_0000u64, // tfSell | tfFillOrKill
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        // Taker sold all 10 XRP and acquired ~100 USD — far above TakerPays 5.
        assert_eq!(read_balance(&sandbox, &taker), 40_000_000);
        let tkey = keylet::ripple_state_key(&taker, &issuer, &cur);
        let tl = json_at(&sandbox, &tkey).expect("taker USD line");
        let (_neg, mag) = signed_value(&tl["Balance"]);
        assert!(me_cmp(mag, (50, 0)).is_gt(), "acquired well over TakerPays 5, got {mag:?}");
    }

    /// Build a state with `holder` and `issuer` accounts (no trust line).
    fn state_for_line(holder: &[u8; 20], issuer: &[u8; 20]) -> crate::ledger::state::LedgerState {
        let mut state = make_state_with_account(holder, 50_000_000);
        let iss = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": hex::encode(issuer),
            "Balance": "50000000",
            "Sequence": 1,
            "OwnerCount": 0,
        });
        state
            .state_map
            .insert(keylet::account_root_key(issuer), serde_json::to_vec(&iss).unwrap())
            .unwrap();
        state
    }

    fn owner_count(sandbox: &Sandbox, id: &[u8; 20]) -> u64 {
        json_at(sandbox, &keylet::account_root_key(id))
            .and_then(|a| a["OwnerCount"].as_u64())
            .unwrap_or(0)
    }

    /// rippled's trustCreate charges the reserve to the RECEIVER only: the
    /// line joins both owner directories, but just one OwnerCount moves. The
    /// receiver's side also gets NoRipple (their account lacks DefaultRipple).
    #[test]
    fn line_creation_charges_only_the_receiver() {
        let holder = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let state = state_for_line(&holder, &issuer);
        let mut sandbox = Sandbox::new(&state);
        let leg = Leg { xrp: false, cur: *b"USD\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0", issuer };

        line_adjust(&mut sandbox, &holder, &leg, (5, 0), true);

        let line = json_at(&sandbox, &keylet::ripple_state_key(&holder, &issuer, &leg.cur))
            .expect("line created");
        let flags = line["Flags"].as_u64().unwrap();
        let holder_low = holder < issuer;
        let (reserve, no_ripple) = if holder_low {
            (0x0001_0000, 0x0010_0000)
        } else {
            (0x0002_0000, 0x0020_0000)
        };
        assert_eq!(flags & reserve, reserve, "receiver reserve flag");
        assert_eq!(flags & no_ripple, no_ripple, "receiver NoRipple flag");
        assert_eq!(owner_count(&sandbox, &holder), 1);
        assert_eq!(owner_count(&sandbox, &issuer), 0, "issuer pays no reserve");
    }

    /// Mainnet tx 0A207078B3A4… (ledger 105666725): a line spent back to
    /// exactly zero returns to its default state and rippled DELETES it,
    /// releasing the holder's reserve and unlinking both owner directories.
    #[test]
    fn line_spent_to_zero_is_deleted() {
        let holder = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let state = state_for_line(&holder, &issuer);
        let mut sandbox = Sandbox::new(&state);
        let leg = Leg { xrp: false, cur: *b"USD\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0", issuer };
        let lkey = keylet::ripple_state_key(&holder, &issuer, &leg.cur);

        line_adjust(&mut sandbox, &holder, &leg, (5, 0), true);
        assert!(sandbox.exists(&lkey));
        assert_eq!(owner_count(&sandbox, &holder), 1);

        // Spend every unit back out.
        line_adjust(&mut sandbox, &holder, &leg, (5, 0), false);

        assert!(!sandbox.exists(&lkey), "default line deleted at zero balance");
        assert_eq!(owner_count(&sandbox, &holder), 0, "reserve released");
    }

    /// Money that goes from holder to holder is credited first and taken after (`directSendNoLimitIOU`). The gateway's page is full, the payer's line
    /// on it ends with the transfer: the receiver's new line is on the next page all the same.
    #[test]
    fn a_transfer_credits_before_it_takes() {
        let (buyer, seller, gw) = ([0x01u8; 20], [0x02u8; 20], [0x03u8; 20]);
        for gross in [(5, 0), (6, 0)] {
            let mut state = state_for_line(&buyer, &gw);
            let root = serde_json::json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode(seller), "Balance": "50000000", "Sequence": 1,
                "OwnerCount": 0, "Flags": 0});
            state.state_map.insert(keylet::account_root_key(&seller), serde_json::to_vec(&root).unwrap()).unwrap();
            let mut sandbox = Sandbox::new(&state);
            let leg = Leg { xrp: false, cur: *b"USD\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0", issuer: gw };
            line_adjust(&mut sandbox, &buyer, &leg, gross, true);
            for n in 0..31u8 {
                assert_eq!(crate::ledger::directory::owner_dir_insert(&mut sandbox, &gw, &Hash256([n + 1; 32])), 0);
            }
            move_leg_gross(&mut sandbox, &buyer, &seller, &leg, (5, 0), gross);
            assert!(json_at(&sandbox, &keylet::ripple_state_key(&buyer, &gw, &leg.cur)).is_none(), "the payer's line has ended");
            let line = json_at(&sandbox, &keylet::ripple_state_key(&seller, &gw, &leg.cur)).expect("the receiver's line");
            assert_eq!((dirnum(&line["LowNode"]), dirnum(&line["HighNode"])), (0, 1), "{gross:?}");
        }
    }

    /// Finding 429: two gateways on one line. The second holds 5 of the first's money and then pays it 8, or 5, of its own: whatever it held is
    /// used up, so its reserve goes back, also when the balance swings past zero.
    #[test]
    fn a_line_that_swings_past_zero_frees_the_payers_reserve() {
        let (first, second) = ([0x01u8; 20], [0x02u8; 20]);
        for (paid, lives) in [(8, true), (5, false)] {
            let mut state = state_for_line(&first, &second);
            let ripples = serde_json::json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode(second), "Balance": "50000000", "Sequence": 1,
                "OwnerCount": 0, "Flags": 0x0080_0000});
            state.state_map.insert(keylet::account_root_key(&second), serde_json::to_vec(&ripples).unwrap()).unwrap();
            let mut sandbox = Sandbox::new(&state);
            let cur = *b"USD\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
            line_adjust(&mut sandbox, &second, &Leg { xrp: false, cur, issuer: first }, (5, 0), true);
            assert_eq!((owner_count(&sandbox, &first), owner_count(&sandbox, &second)), (0, 1));
            line_adjust(&mut sandbox, &first, &Leg { xrp: false, cur, issuer: second }, (paid, 0), true);
            assert_eq!((owner_count(&sandbox, &first), owner_count(&sandbox, &second)), (0, 0), "{paid}");
            let line = json_at(&sandbox, &keylet::ripple_state_key(&first, &second, &cur));
            assert_eq!(line.is_some(), lives, "{paid}");
            if let Some(line) = line {
                assert_eq!((line["Flags"].as_u64().unwrap() & 0x0003_0000, line["Balance"]["value"].as_str()), (0, Some("3")));
            }
        }
    }

    /// A line spent only PART of the way down survives untouched.
    #[test]
    fn line_partially_spent_survives() {
        let holder = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let state = state_for_line(&holder, &issuer);
        let mut sandbox = Sandbox::new(&state);
        let leg = Leg { xrp: false, cur: *b"USD\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0", issuer };
        let lkey = keylet::ripple_state_key(&holder, &issuer, &leg.cur);

        line_adjust(&mut sandbox, &holder, &leg, (5, 0), true);
        line_adjust(&mut sandbox, &holder, &leg, (2, 0), false);

        assert!(sandbox.exists(&lkey));
        assert_eq!(owner_count(&sandbox, &holder), 1);
    }

    /// Mainnet tx 9870DA80… (ledger 105091579): the STX issuer publishes
    /// TickSize 6, so rippled rounds the offer rate UP to 6 significant
    /// digits and re-derives the non-exact side before placing. The tx asks
    /// to sell 8539920 drops for 813087.72688567 STX; mainnet stored an
    /// offer of 8539914 drops at book quality 5321D3536A38DBA4.
    #[test]
    fn offer_placement_honors_issuer_tick_size() {
        let acct = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let mut state = make_state_with_account(&acct, 500_000_000);
        // Issuer account publishing TickSize 6.
        let iss_acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": hex::encode(issuer),
            "Balance": "50000000",
            "Sequence": 1,
            "OwnerCount": 0,
            "TickSize": 6,
        });
        state
            .state_map
            .insert(keylet::account_root_key(&issuer), serde_json::to_vec(&iss_acct).unwrap())
            .unwrap();

        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: acct,
            tx_type: "OfferCreate".to_string(),
            fee: 12,
            sequence: 5,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerPays": {"currency": "STX", "issuer": hex::encode(issuer), "value": "813087.72688567"},
                "TakerGets": "8539920",
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        let placed = json_at(&sandbox, &keylet::offer_key(&acct, 5)).expect("offer placed");
        assert_eq!(placed["TakerGets"].as_str(), Some("8539914"));
        assert_eq!(placed["TakerPays"]["value"].as_str(), Some("813087.72688567"));

        // ...and it lands in the book page for the tick-rounded quality.
        let q = keylet::offer_quality(&placed["TakerPays"], &placed["TakerGets"]).unwrap();
        assert_eq!(format!("{q:016x}"), "5321d3536a38dba4");
    }

    /// A holder whose line the ISSUER has frozen can sell nothing, however
    /// large the balance: rippled reads spendable IOU through `accountHolds`
    /// with `fhZERO_IF_FROZEN`, and `isFrozen` (RippleStateHelpers.cpp:127) is
    /// the issuer's global freeze OR the issuer's side of the line —
    /// `(issuer > account) ? lsfHighFreeze : lsfLowFreeze`.
    ///
    /// #105878507 475EA928 and ten siblings across six ledgers: rLiq73yy holds
    /// 5811047220.15868 ARK and offers to sell it, but rBWfabv7 froze the line.
    /// Mainnet claims the fee and returns tecUNFUNDED_OFFER (1 mutation); we
    /// read the balance alone, crossed, and placed (4).
    #[test]
    fn a_frozen_holder_cannot_fund_an_offer() {
        let acct = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");

        let mut state = make_state_with_account(&acct, 500_000_000);
        let iss = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(issuer),
            "Balance": "50000000", "Sequence": 1, "OwnerCount": 0,
        });
        state.state_map.insert(keylet::account_root_key(&issuer), serde_json::to_vec(&iss).unwrap()).unwrap();
        // issuer (0x02..) > acct (0x01..) ⇒ the issuer is the HIGH side, so its
        // freeze flag is lsfHighFreeze. 100 USD held, and every drop frozen.
        let (lo, hi) = (acct, issuer);
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64 | 0x0080_0000u64,
            "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                        "value": "100"},
            "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000"},
        });
        state.state_map.insert(keylet::ripple_state_key(&acct, &issuer, &cur), serde_json::to_vec(&line).unwrap()).unwrap();

        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: acct, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 5,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerPays": "1000000",
                "TakerGets": {"currency": "USD", "issuer": hex::encode(issuer), "value": "10"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::UnfundedOffer);
        assert!(!sandbox.exists(&keylet::offer_key(&acct, 5)), "and nothing is placed");
    }

    /// A single-path bridged pass takes a pool leg at the POOL OFFER'S OWN
    /// quality, and the leg's book does not join that pass. rippled's
    /// `forEachOffer` runs `tryAMM(tip)` first; the pool offer sets `ofrQ`,
    /// and `execOffer(tip)` then breaks on `*ofrQ != offer.quality()` — the
    /// book's level follows on a LATER pass, once the pool has been drawn
    /// down to it. The offer is `maxOffer` (quality = the feeless spot) when
    /// the tip sits beyond the limit, else the anchored slice (quality = its
    /// own average). Here leg A's pool (100 AAA / 500 XRP) is 500x better
    /// than leg A's book, so the bridge prices inside the limit and the whole
    /// 100 BBB crosses for 0.2004 AAA, both book makers' offers untouched
    /// except leg B's, which carries the XRP.
    ///
    /// This supersedes the earlier reading of #105807256 84FD7DC8 ("the pass
    /// is judged with the book's composition"), which had no specimen pin;
    /// findings 103 (#106720945 527C1FA5) and 111 (#106723136 DDE9287F) pin
    /// the tip()/execOffer semantics byte-for-byte.
    #[test]
    fn a_bridged_pass_off_the_default_path_takes_the_pool_leg_at_its_own_quality() {
        let taker = [0x01u8; 20];
        let mk_a = [0x04u8; 20];
        let mk_b = [0x05u8; 20];
        let iss_a = [0x02u8; 20];
        let iss_b = [0x03u8; 20];
        let pool = [0x06u8; 20];
        let (mut ca, mut cb) = ([0u8; 20], [0u8; 20]);
        ca[12..15].copy_from_slice(b"AAA");
        cb[12..15].copy_from_slice(b"BBB");

        let mut state = make_state_with_account(&taker, 500_000_000);
        for id in [&mk_a, &mk_b, &iss_a, &iss_b, &pool] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": "500000000", "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        let mut line = |who: &[u8; 20], iss: &[u8; 20], cur: &[u8; 20], bal: &str| {
            let (lo, hi) = if who < iss { (*who, *iss) } else { (*iss, *who) };
            let v = serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
                "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                            "value": if who < iss { bal.to_string() } else { format!("-{bal}") }},
                "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000000"},
                "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000000"},
            });
            state.state_map.insert(keylet::ripple_state_key(who, iss, cur), serde_json::to_vec(&v).unwrap()).unwrap();
        };
        line(&taker, &iss_a, &ca, "1000");   // the taker's AAA to sell
        line(&mk_b, &iss_b, &cb, "1000");    // leg B maker's BBB
        line(&pool, &iss_a, &ca, "100");     // leg A pool: 100 AAA / 100 XRP

        // Leg A pool at 1 AAA per XRP — 100x better than leg A's book below.
        let amm = serde_json::json!({
            "LedgerEntryType": "AMM", "Account": hex::encode(pool), "TradingFee": 0,
        });
        let xrp_leg = leg_of(&serde_json::json!("1")).unwrap();
        let a_leg = leg_of(&serde_json::json!({"currency":"AAA","issuer":hex::encode(iss_a),"value":"1"})).unwrap();
        let akey = keylet::amm_key(&xrp_leg.cur, &xrp_leg.issuer, &a_leg.cur, &a_leg.issuer);
        state.state_map.insert(akey, serde_json::to_vec(&amm).unwrap()).unwrap();

        // Leg A book: 1 XRP for 100 AAA. Leg B book: 100 BBB for 1 XRP.
        for (who, pays, gets) in [
            (mk_a, serde_json::json!({"currency":"AAA","issuer":hex::encode(iss_a),"value":"100"}), serde_json::json!("1000000")),
            (mk_b, serde_json::json!("1000000"), serde_json::json!({"currency":"BBB","issuer":hex::encode(iss_b),"value":"100"})),
        ] {
            let mut sandbox = Sandbox::new(&state);
            let tx = TxFields {
                account: who, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
                ticket_seq: None, last_ledger_seq: None,
                fields: serde_json::json!({"TakerPays": pays, "TakerGets": gets}),
                inner_batch: false,
            };
            assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
            let mods = sandbox.into_modifications();
            apply_modifications(&mut state, mods).unwrap();
        }

        // Sell 10 AAA for 100 BBB — limit 0.1 AAA/BBB. Bridged via the pool
        // that is 0.01; via the two BOOKS it is 1.0, ten times past the limit.
        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 9,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerGets": {"currency": "AAA", "issuer": hex::encode(iss_a), "value": "10"},
                "TakerPays": {"currency": "BBB", "issuer": hex::encode(iss_b), "value": "100"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
        // Leg A's book maker is untouched: the pool priced and filled the leg.
        assert_eq!(
            json_at(&sandbox, &keylet::offer_key(&mk_a, 2)).unwrap()["TakerGets"].as_str(),
            Some("1000000"),
            "leg A's book maker must be untouched",
        );
        // Leg B's book carried the XRP into BBB: the maker's 100 BBB are gone.
        assert!(
            json_at(&sandbox, &keylet::offer_key(&mk_b, 2)).is_none(),
            "leg B's maker offer is consumed in full",
        );
        // The taker got the whole 100 BBB and nothing rests.
        assert!(!sandbox.exists(&keylet::offer_key(&taker, 9)), "fully crossed: nothing rests");
        let bbb = json_at(&sandbox, &keylet::ripple_state_key(&taker, &iss_b, &cb)).expect("taker's BBB line");
        assert_eq!(bbb["Balance"]["value"].as_str().map(|v| v.trim_start_matches('-')), Some("100"));
        let aaa = json_at(&sandbox, &keylet::ripple_state_key(&taker, &iss_a, &ca)).expect("taker's AAA line");
        assert_eq!(aaa["Balance"]["value"].as_str(), Some("999.7995991983967"), "0.2004008016033 AAA left the taker");
    }

    /// The taker's OWN resting offer keeps a second strand alive, and that is
    /// what lets a bridge leg's POOL price the pass.
    ///
    /// `AMMContext::multiPath()` is `activeStrands.size() > 1`
    /// (StrandFlow.h:649) and it decides what `AMMLiquidity::getOffer` returns:
    /// with two strands a FIB slice at the pool's own quality, with one a
    /// `changeSpotPriceQuality` offer matched to the book's, which `tip` then
    /// discards in favour of the book. `BookTip` applies no owner filter, so an
    /// offer of the taker's own still prices the direct strand for admission
    /// (and, finding 139, it is removed only if that strand ever runs).
    ///
    /// Same books and pool as the test above, whose only difference is that
    /// there the direct strand does not exist — so the composition gate must
    /// come out the other way here. #105930662 40FB322EC16C is the live case:
    /// the taker's own 991CFC15 tips the direct book at 5.1422 BBRL/RLUSD
    /// inside its own 5.14324 limit, leg A's pool is 72x better than leg A's
    /// book, and mainnet crosses two fib slices where we crossed nothing —
    /// 6 mutations against 13, all 7 missing ones Modified.
    #[test]
    fn a_takers_own_offer_keeps_the_second_strand_and_the_pool_prices_the_bridge() {
        let taker = [0x01u8; 20];
        let mk_a = [0x04u8; 20];
        let mk_b = [0x05u8; 20];
        let iss_a = [0x02u8; 20];
        let iss_b = [0x03u8; 20];
        let pool = [0x06u8; 20];
        let (mut ca, mut cb) = ([0u8; 20], [0u8; 20]);
        ca[12..15].copy_from_slice(b"AAA");
        cb[12..15].copy_from_slice(b"BBB");

        let mut state = make_state_with_account(&taker, 500_000_000);
        for id in [&mk_a, &mk_b, &iss_a, &iss_b, &pool] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": "500000000", "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        let mut line = |who: &[u8; 20], iss: &[u8; 20], cur: &[u8; 20], bal: &str| {
            let (lo, hi) = if who < iss { (*who, *iss) } else { (*iss, *who) };
            let v = serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
                "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                            "value": if who < iss { bal.to_string() } else { format!("-{bal}") }},
                "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000000"},
                "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000000"},
            });
            state.state_map.insert(keylet::ripple_state_key(who, iss, cur), serde_json::to_vec(&v).unwrap()).unwrap();
        };
        line(&taker, &iss_a, &ca, "1000");   // the taker's AAA to sell
        line(&taker, &iss_b, &cb, "1000");   // and the BBB its own resting offer sells
        line(&mk_b, &iss_b, &cb, "1000");    // leg B maker's BBB
        line(&pool, &iss_a, &ca, "100");     // leg A pool: 100 AAA / 100 XRP

        // Leg A pool at 1 AAA per XRP — 100x better than leg A's book below.
        let amm = serde_json::json!({
            "LedgerEntryType": "AMM", "Account": hex::encode(pool), "TradingFee": 0,
        });
        let xrp_leg = leg_of(&serde_json::json!("1")).unwrap();
        let a_leg = leg_of(&serde_json::json!({"currency":"AAA","issuer":hex::encode(iss_a),"value":"1"})).unwrap();
        let akey = keylet::amm_key(&xrp_leg.cur, &xrp_leg.issuer, &a_leg.cur, &a_leg.issuer);
        state.state_map.insert(akey, serde_json::to_vec(&amm).unwrap()).unwrap();

        // Leg A book: 1 XRP for 100 AAA. Leg B book: 100 BBB for 1 XRP. Then
        // the TAKER's own offer on the direct AAA/BBB book, asking 9 AAA for
        // 100 BBB — 0.09, just inside the 0.1 limit the crossing tx sets, so it
        // tips the direct strand inside the limit and keeps it a candidate.
        for (who, seq, pays, gets) in [
            (mk_a, 2u32, serde_json::json!({"currency":"AAA","issuer":hex::encode(iss_a),"value":"100"}), serde_json::json!("1000000")),
            (mk_b, 2, serde_json::json!("1000000"), serde_json::json!({"currency":"BBB","issuer":hex::encode(iss_b),"value":"100"})),
            (taker, 3, serde_json::json!({"currency":"AAA","issuer":hex::encode(iss_a),"value":"9"}),
                       serde_json::json!({"currency":"BBB","issuer":hex::encode(iss_b),"value":"100"})),
        ] {
            let mut sandbox = Sandbox::new(&state);
            let tx = TxFields {
                account: who, tx_type: "OfferCreate".to_string(), fee: 12, sequence: seq,
                ticket_seq: None, last_ledger_seq: None,
                fields: serde_json::json!({"TakerPays": pays, "TakerGets": gets}),
                inner_batch: false,
            };
            assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
            let mods = sandbox.into_modifications();
            apply_modifications(&mut state, mods).unwrap();
        }
        // Sell 10 AAA for 100 BBB — limit 0.1 AAA/BBB. Bridged via the pool
        // that is 0.01; via the two BOOKS it is 1.0, ten times past the limit.
        let mut sandbox = Sandbox::new(&state);
        assert!(json_at(&sandbox, &keylet::offer_key(&taker, 3)).is_some(),
                "the taker's own offer must be resting on the direct book");
        let tx = TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 9,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerGets": {"currency": "AAA", "issuer": hex::encode(iss_a), "value": "10"},
                "TakerPays": {"currency": "BBB", "issuer": hex::encode(iss_b), "value": "100"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        // The POOL carried leg A, so leg A's book maker is never touched while
        // leg B's is consumed. Book-only admission crosses neither.
        assert_eq!(
            json_at(&sandbox, &keylet::offer_key(&mk_a, 2)).unwrap()["TakerGets"].as_str(),
            Some("1000000"),
            "leg A's book maker must be untouched — the pool priced that leg",
        );
        assert!(
            json_at(&sandbox, &keylet::offer_key(&mk_b, 2)).is_none(),
            "leg B's book maker must be consumed by the bridged pass",
        );
        // Finding 139: the bridge wins every iteration and fills the want, so
        // the direct strand is never flowed — `flow()` stops at the first
        // strand that produces — and `limitSelfCrossQuality` never runs on the
        // taker's own offer. It survives (#106738901: three self-offers stay;
        // #105930662: the one there goes because the bridge fails at the end
        // and the direct strand runs).
        assert!(
            json_at(&sandbox, &keylet::offer_key(&taker, 3)).is_some(),
            "and the taker's own offer survives: the direct strand never ran",
        );
    }

    /// An out-limited fill is priced through the offer's ENCODED quality, and
    /// the last digit of that decides whether the pass survives.
    ///
    /// `Quality::ceil_out` is `result.in = mulRound(limit, quality.rate(),
    /// asset, roundUp)` with roundUp always true (Quality.cpp `ceilOutImpl`),
    /// so a partial take is priced off the 16-digit BookDirectory rate, NOT off
    /// the offer's raw TakerPays/TakerGets ratio. The two differ in the last
    /// digit whenever the raw ratio needs more than 16 digits.
    ///
    /// Here maker2 ties the taker's limit exactly (both 61 USD / 709289 drops),
    /// maker1 fills the first 290802 drops more cheaply, and the remaining
    /// 418487 drops are taken from maker2:
    ///   raw 418487*61/709289 = 35.9905581504859091…, ceil -> 35.99055815048591
    ///   mulRound(418487, encoded 0.00008600161570248517, up)
    ///                                                 -> 35.99055815048592
    /// At …591 the achieved rate ties the limit and the fill is kept; at …592
    /// it is 3 units worse and the whole pass is discarded, so maker2 must be
    /// left untouched and the remainder rested.
    ///
    /// #105924683 E7399DA36A79 is the live case, same numbers: rippled logs
    ///   Path rejected by limitQuality
    ///     limit: 5773207684604483397  path q: 5773207684604483400
    /// and rests. We crossed it — 9 mutations against 7.
    #[test]
    fn an_out_limited_fill_is_priced_through_the_offers_encoded_quality() {
        let taker = [0x01u8; 20];
        let mk1 = [0x04u8; 20];
        let mk2 = [0x05u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");

        let mut state = make_state_with_account(&taker, 500_000_000);
        for id in [&mk1, &mk2, &issuer] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": "500000000", "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        let mut line = |who: &[u8; 20], bal: &str| {
            let (lo, hi) = if who < &issuer { (*who, issuer) } else { (issuer, *who) };
            let v = serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
                "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                            "value": if who < &issuer { bal.to_string() } else { format!("-{bal}") }},
                "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000000"},
                "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000000"},
            });
            state.state_map.insert(keylet::ripple_state_key(who, &issuer, &cur), serde_json::to_vec(&v).unwrap()).unwrap();
        };
        line(&taker, "1000");
        line(&mk1, "0");
        line(&mk2, "0");

        // mk1 is strictly cheaper and clears first; mk2 ties the taker's limit.
        for (who, gets, pays) in [
            (mk1, "290802", "25"),
            (mk2, "709289", "61"),
        ] {
            let mut sandbox = Sandbox::new(&state);
            let tx = TxFields {
                account: who, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
                ticket_seq: None, last_ledger_seq: None,
                fields: serde_json::json!({
                    "TakerGets": gets,
                    "TakerPays": {"currency": "USD", "issuer": hex::encode(issuer), "value": pays},
                }),
                inner_batch: false,
            };
            assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
            let mods = sandbox.into_modifications();
            apply_modifications(&mut state, mods).unwrap();
        }

        // Buy 709289 drops for 61 USD — the same ratio mk2 rests at.
        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 9,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerGets": {"currency": "USD", "issuer": hex::encode(issuer), "value": "61"},
                "TakerPays": "709289",
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        assert!(
            json_at(&sandbox, &keylet::offer_key(&mk1, 2)).is_none(),
            "the cheaper maker must be fully consumed",
        );
        assert_eq!(
            json_at(&sandbox, &keylet::offer_key(&mk2, 2)).unwrap()["TakerGets"].as_str(),
            Some("709289"),
            "the tying maker must be UNTOUCHED — its fill prices 3 units past \
             the limit and rippled discards the whole pass",
        );
    }

    /// A single-path leg is priced by its pool's SPOT quality when the taker's
    /// limit beats that leg's book.
    ///
    /// `BookOfferCrossingStep::qualityThreshold` returns nullopt in that case
    /// (BookStep.cpp:475-480), so `getAMMOffer(view, nullopt)` yields
    /// `maxOffer` — built `AMMOffer(*this, amounts, balances, Quality{balances})`
    /// (AMMLiquidity.cpp), whose **quality() is the pool SPOT** even though its
    /// amounts drain ~99% of the pool. `tip` compares on quality(), so the pool
    /// wins whenever spot beats the book.
    ///
    /// Here leg B's pool is 9800 drops/BBB against a 10000 drops/BBB book. Via
    /// the books the bridge composes to 1.0 AAA/BBB and misses the taker's
    /// 0.995 limit; via leg B's spot it composes to 0.98 and clears it. There
    /// is no direct book, so only one strand is ever a candidate — this is the
    /// single-path branch, not the multiPath one.
    ///
    /// #105940336 CA2C624ED031 is the live case: leg B (XRP->BTC, pool
    /// rQBeAgh) spot 1.681884e-11 BTC/drop beats its book's 1.679720e-11, and
    /// rippled admits the strand at 63928.92 against a 63958.12 limit where the
    /// book composition is 64011.27. We rested: 6 mutations against 10.
    #[test]
    fn a_single_path_leg_is_priced_by_its_pools_spot_quality() {
        let taker = [0x01u8; 20];
        let mk_a = [0x04u8; 20];
        let mk_b = [0x05u8; 20];
        let iss_a = [0x02u8; 20];
        let iss_b = [0x03u8; 20];
        let pool_b = [0x07u8; 20];
        let (mut ca, mut cb) = ([0u8; 20], [0u8; 20]);
        ca[12..15].copy_from_slice(b"AAA");
        cb[12..15].copy_from_slice(b"BBB");

        let mut state = make_state_with_account(&taker, 500_000_000);
        for (id, bal) in [(&mk_a, "500000000"), (&mk_b, "500000000"), (&iss_a, "500000000"),
                          (&iss_b, "500000000"), (&pool_b, "98000000")] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": bal, "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        let mut line = |who: &[u8; 20], iss: &[u8; 20], cur: &[u8; 20], bal: &str| {
            let (lo, hi) = if who < iss { (*who, *iss) } else { (*iss, *who) };
            let v = serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
                "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                            "value": if who < iss { bal.to_string() } else { format!("-{bal}") }},
                "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000000"},
                "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000000"},
            });
            state.state_map.insert(keylet::ripple_state_key(who, iss, cur), serde_json::to_vec(&v).unwrap()).unwrap();
        };
        line(&taker, &iss_a, &ca, "1000");    // the taker's AAA to sell
        line(&mk_b, &iss_b, &cb, "1000");     // leg B book maker's BBB
        line(&pool_b, &iss_b, &cb, "10000");  // leg B pool: 98 XRP / 10000 BBB

        // Leg B pool spot = 98000000/10000 = 9800 drops per BBB, strictly
        // better than the 10000 its book head asks.
        let amm = serde_json::json!({
            "LedgerEntryType": "AMM", "Account": hex::encode(pool_b), "TradingFee": 0,
        });
        let xrp_leg = leg_of(&serde_json::json!("1")).unwrap();
        let b_leg = leg_of(&serde_json::json!({"currency":"BBB","issuer":hex::encode(iss_b),"value":"1"})).unwrap();
        let akey = keylet::amm_key(&xrp_leg.cur, &xrp_leg.issuer, &b_leg.cur, &b_leg.issuer);
        state.state_map.insert(akey, serde_json::to_vec(&amm).unwrap()).unwrap();

        // Leg A book: 1 XRP for 100 AAA. Leg B book: 100 BBB for 1 XRP.
        // No direct AAA/BBB book at all, so only one strand is ever a candidate.
        for (who, pays, gets) in [
            (mk_a, serde_json::json!({"currency":"AAA","issuer":hex::encode(iss_a),"value":"100"}), serde_json::json!("1000000")),
            (mk_b, serde_json::json!("1000000"), serde_json::json!({"currency":"BBB","issuer":hex::encode(iss_b),"value":"100"})),
        ] {
            let mut sandbox = Sandbox::new(&state);
            let tx = TxFields {
                account: who, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
                ticket_seq: None, last_ledger_seq: None,
                fields: serde_json::json!({"TakerPays": pays, "TakerGets": gets}),
                inner_batch: false,
            };
            assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
            let mods = sandbox.into_modifications();
            apply_modifications(&mut state, mods).unwrap();
        }

        // Sell 99.5 AAA for 100 BBB — limit 0.995 AAA/BBB. Book composition is
        // 1.0 and misses it; leg B's spot composition is 0.98 and clears it.
        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 9,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerGets": {"currency": "AAA", "issuer": hex::encode(iss_a), "value": "99.5"},
                "TakerPays": {"currency": "BBB", "issuer": hex::encode(iss_b), "value": "100"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        // Leg A's book is the only source on that leg, so it must be consumed;
        // book-only admission crosses nothing at all and rests the lot.
        let a_left = json_at(&sandbox, &keylet::offer_key(&mk_a, 2))
            .and_then(|o| o["TakerGets"].as_str().map(|s| s.to_string()));
        assert_ne!(
            a_left.as_deref(), Some("1000000"),
            "leg A's book maker must be crossed — the strand was admitted on leg B's spot",
        );
        let rested = json_at(&sandbox, &keylet::offer_key(&taker, 9));
        let gets_left = rested.as_ref().and_then(|o| o["TakerGets"]["value"].as_str());
        assert_ne!(gets_left, Some("99.5"), "and the taker's offer cannot rest in full");
    }

    /// A maker with NO trust line for what it is selling holds ZERO of it, and
    /// its offer must be reaped.
    ///
    /// `reap_if_dead` refuses to condemn a maker whose funding it cannot see —
    /// an unhydrated maker reading as unfunded caused phantom deletions once
    /// already. But a maker whose ACCOUNT ROOT we hold plainly WAS hydrated,
    /// so a missing trust line for the sold currency is the answer, not a gap.
    ///
    /// #106096771 69A1FF138D85: rDaQRnUv rests three STSH offers across three
    /// quality levels and has no STSH trust line at all — `ledger_entry`
    /// returns entryNotFound on mainnet itself. rippled logs `Removing unfunded
    /// offer` for each; we read "cannot judge" and left all three plus their
    /// emptied book pages, 8 mutations against 16. The same book cost the
    /// Payment 9EBC82AB5041 two more, and one fix closed both.
    #[test]
    fn a_maker_with_no_line_for_what_it_sells_is_reaped() {
        let taker = [0x01u8; 20];
        let mkr = [0x04u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");

        let mut state = make_state_with_account(&taker, 500_000_000);
        for id in [&mkr, &issuer] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": "500000000", "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        let line = |who: &[u8; 20], bal: &str| {
            let (lo, hi) = if who < &issuer { (*who, issuer) } else { (issuer, *who) };
            serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
                "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                            "value": if who < &issuer { bal.to_string() } else { format!("-{bal}") }},
                "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000000"},
                "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000000"},
            })
        };
        // The TAKER has a USD line to receive on. The MAKER has none at all —
        // its AccountRoot is present, so this is absence, not ignorance.
        state
            .state_map
            .insert(keylet::ripple_state_key(&taker, &issuer, &cur), serde_json::to_vec(&line(&taker, "0")).unwrap())
            .unwrap();

        // Place the maker's offer while it still has the USD to back it, then
        // take the line away — on chain the account simply never had one.
        state
            .state_map
            .insert(keylet::ripple_state_key(&mkr, &issuer, &cur), serde_json::to_vec(&line(&mkr, "100")).unwrap())
            .unwrap();
        let mut sandbox = Sandbox::new(&state);
        let mk = TxFields {
            account: mkr, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                // 1e6 drops per USD — WORSE than the taker's 9e5 limit below,
                // so the crossing walk never enters this level.
                "TakerPays": "100000000",
                "TakerGets": {"currency": "USD", "issuer": hex::encode(issuer), "value": "100"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&mk, &mut sandbox), TxResult::Success);
        let mods = sandbox.into_modifications();
        apply_modifications(&mut state, mods).unwrap();
        state.state_map.delete(&keylet::ripple_state_key(&mkr, &issuer, &cur)).unwrap();

        // A 500 XRP / 1000 USD pool, priced inside the taker's limit, so the
        // strand is built and the level scan runs.
        let pool = [0x06u8; 20];
        let a = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(pool),
            "Balance": "500000000", "Sequence": 1, "OwnerCount": 0,
        });
        state.state_map.insert(keylet::account_root_key(&pool), serde_json::to_vec(&a).unwrap()).unwrap();
        state
            .state_map
            .insert(keylet::ripple_state_key(&pool, &issuer, &cur), serde_json::to_vec(&line(&pool, "1000")).unwrap())
            .unwrap();
        let xrp_leg = leg_of(&serde_json::json!("1")).unwrap();
        let usd_leg = leg_of(&serde_json::json!({
            "currency": "USD", "issuer": hex::encode(issuer), "value": "1"
        }))
        .unwrap();
        let amm = serde_json::json!({
            "LedgerEntryType": "AMM", "Account": hex::encode(pool), "TradingFee": 0,
        });
        let akey = keylet::amm_key(&xrp_leg.cur, &xrp_leg.issuer, &usd_leg.cur, &usd_leg.issuer);
        state.state_map.insert(akey, serde_json::to_vec(&amm).unwrap()).unwrap();

        let okey = keylet::offer_key(&mkr, 2);
        let mut sandbox = Sandbox::new(&state);
        assert!(sandbox.exists(&okey), "the maker's offer starts on the book");
        assert!(
            json_at(&sandbox, &keylet::ripple_state_key(&mkr, &issuer, &cur)).is_none(),
            "and the maker has no line for the USD it sells",
        );

        // Cross PAST the maker's level: it asks 1e6 drops/USD and the taker
        // will pay only 0.9e6, so the crossing walk never reaches it and
        // cannot delete it on the way through. Only the level scan can, and
        // the scan runs at all because the POOL (0.5e6 drops/USD) keeps the
        // strand inside the limit — the #105922825 shape.
        let tx = TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 9,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerGets": "90000000",
                "TakerPays": {"currency": "USD", "issuer": hex::encode(issuer), "value": "100"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        assert!(
            !sandbox.exists(&okey),
            "an offer backed by no line at all must be reaped, even on a level \
             the crossing never enters",
        );
    }

    /// A bridge leg with a POOL but NO BOOK cannot carry the pass at all.
    ///
    /// The composition gate was written `if let (Some(a), Some(b), Some(t)) =
    /// (qa_book, qb_book, thr)`, so an empty leg book made `qb_book` None, the
    /// pattern failed, and the gate was SKIPPED — the bridge then crossed on
    /// that leg's pool alone. The reasoning above applies with more force, not
    /// less: off the default path the step keeps going into that leg's CLOB and
    /// StrandFlow judges the pass as a whole, so with no CLOB behind the pool
    /// there is nothing for it to clear.
    ///
    /// All 8 cases in the fresh batch were Flags=65536 exactly (tfPassive),
    /// buy side, IOU<->IOU with no XRP leg — every one bridged. #105813899
    /// 44E799C6FF9B: lb=0, bq=1889698131091803e-12 just inside
    /// thr=1890192915687964e-12, so one AMM slice crossed and the next
    /// iteration broke — 7 extra mutations, nothing missing, where mainnet
    /// moved no value and simply rested the offer.
    /// A leg-B book maker can only deliver what it HOLDS.
    ///
    /// Leg A has clamped its maker to `available()` since the bridge was built;
    /// leg B took the offer's whole TakerPays as capacity and never consulted
    /// the maker, because `live_head` tests funding only for ZERO. An
    /// underfunded maker therefore passed straight through at full size and its
    /// trust line went NEGATIVE — a non-issuer minting the currency.
    ///
    /// #106146362 75511674AD58 is the live case: `rwnJpjMn18m7xd` holds
    /// 0.64751384169623 RLUSD and rests TWO offers against it (9.328507 and
    /// 12.735909). We drove a whole 1 RLUSD through the first and wrote that
    /// line to -0.35248615830377; rippled delivers exactly the balance, then
    /// logs `Removing became unfunded offer` for the second and walks on.
    ///
    /// ★ The differential probe compares mutation KEYS, so it reported this as
    /// "5 missing nodes" — the minting itself was invisible to it. That is why
    /// this assertion is on the VALUE.
    #[test]
    fn a_bridge_leg_b_maker_cannot_deliver_more_than_it_holds() {
        let taker = [0x01u8; 20];
        let iss_a = [0x02u8; 20];
        let iss_b = [0x03u8; 20];
        let mk_a = [0x04u8; 20];
        let mk_b = [0x05u8; 20];
        let (mut ca, mut cb) = ([0u8; 20], [0u8; 20]);
        ca[12..15].copy_from_slice(b"AAA");
        cb[12..15].copy_from_slice(b"BBB");

        let mut state = make_state_with_account(&taker, 500_000_000);
        for id in [&iss_a, &iss_b, &mk_a, &mk_b] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": "500000000", "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        let mut line = |who: &[u8; 20], iss: &[u8; 20], cur: &[u8; 20], bal: &str| {
            let (lo, hi) = if who < iss { (*who, *iss) } else { (*iss, *who) };
            let v = serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
                "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                            "value": if who < iss { bal.to_string() } else { format!("-{bal}") }},
                "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000000"},
                "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000000"},
            });
            state.state_map.insert(keylet::ripple_state_key(who, iss, cur), serde_json::to_vec(&v).unwrap()).unwrap();
        };
        line(&taker, &iss_a, &ca, "1000"); // the taker's AAA to sell
        line(&taker, &iss_b, &cb, "0");    // and where it receives BBB
        line(&mk_a, &iss_a, &ca, "0");     // leg A maker can receive AAA
        // ★ leg B's maker rests an offer for 10 BBB while holding only 3.
        line(&mk_b, &iss_b, &cb, "3");

        // Leg A: mk_a gives 10 XRP for 5 AAA. Leg B: mk_b gives 10 BBB for
        // 5 XRP. Composed that is 0.25 AAA/BBB, well inside the taker's limit
        // of 2, so nothing here is decided by the quality judge.
        for (who, seq, pays, gets) in [
            (mk_a, 2u32, serde_json::json!({"currency":"AAA","issuer":hex::encode(iss_a),"value":"5"}),
                        serde_json::json!("10000000")),
            (mk_b, 2u32, serde_json::json!("5000000"),
                        serde_json::json!({"currency":"BBB","issuer":hex::encode(iss_b),"value":"10"})),
        ] {
            let mut sandbox = Sandbox::new(&state);
            let tx = TxFields {
                account: who, tx_type: "OfferCreate".to_string(), fee: 12, sequence: seq,
                ticket_seq: None, last_ledger_seq: None,
                fields: serde_json::json!({"TakerPays": pays, "TakerGets": gets}),
                inner_batch: false,
            };
            assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
            let mods = sandbox.into_modifications();
            apply_modifications(&mut state, mods).unwrap();
        }

        // Sell 10 AAA for 5 BBB. Leg B can only fund 3 of those 5.
        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 9,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerGets": {"currency": "AAA", "issuer": hex::encode(iss_a), "value": "10"},
                "TakerPays": {"currency": "BBB", "issuer": hex::encode(iss_b), "value": "5"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        let bal = |sb: &Sandbox, who: &[u8; 20], iss: &[u8; 20], cur: &[u8; 20]| -> f64 {
            json_at(sb, &keylet::ripple_state_key(who, iss, cur))
                .and_then(|v| v["Balance"]["value"].as_str().and_then(|s| s.parse::<f64>().ok()))
                .unwrap_or(0.0)
                .abs()
        };
        let maker_left = bal(&sandbox, &mk_b, &iss_b, &cb);
        let taker_got = bal(&sandbox, &taker, &iss_b, &cb);
        assert!(
            maker_left < 1e-9,
            "the leg B maker must be drained to zero, never past it: {maker_left}",
        );
        assert!(
            taker_got <= 3.0 + 1e-9,
            "the taker cannot receive more BBB than the maker held (3): got {taker_got}",
        );
    }

    #[test]
    fn a_bridge_leg_with_a_pool_but_no_book_is_priced_by_the_pool() {
        let taker = [0x01u8; 20];
        let mk_a = [0x04u8; 20];
        let pool_b = [0x07u8; 20];
        let iss_a = [0x02u8; 20];
        let iss_b = [0x03u8; 20];
        let (mut ca, mut cb) = ([0u8; 20], [0u8; 20]);
        ca[12..15].copy_from_slice(b"AAA");
        cb[12..15].copy_from_slice(b"BBB");

        let mut state = make_state_with_account(&taker, 500_000_000);
        for (id, bal) in [(&mk_a, "500000000"), (&iss_a, "500000000"),
                          (&iss_b, "500000000"), (&pool_b, "100000000")] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": bal, "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        let mut line = |who: &[u8; 20], iss: &[u8; 20], cur: &[u8; 20], bal: &str| {
            let (lo, hi) = if who < iss { (*who, *iss) } else { (*iss, *who) };
            let v = serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
                "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                            "value": if who < iss { bal.to_string() } else { format!("-{bal}") }},
                "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000000"},
                "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000000"},
            });
            state.state_map.insert(keylet::ripple_state_key(who, iss, cur), serde_json::to_vec(&v).unwrap()).unwrap();
        };
        line(&taker, &iss_a, &ca, "1000");     // the taker's AAA to sell
        line(&mk_a, &iss_a, &ca, "0");         // leg A maker can receive AAA
        line(&pool_b, &iss_b, &cb, "10000");   // leg B pool: 100 XRP / 10000 BBB

        // Leg B pool at 0.01 XRP per BBB. There is deliberately NO leg B book.
        let amm = serde_json::json!({
            "LedgerEntryType": "AMM", "Account": hex::encode(pool_b), "TradingFee": 0,
        });
        let xrp_leg = leg_of(&serde_json::json!("1")).unwrap();
        let b_leg = leg_of(&serde_json::json!({"currency":"BBB","issuer":hex::encode(iss_b),"value":"1"})).unwrap();
        let bkey = keylet::amm_key(&xrp_leg.cur, &xrp_leg.issuer, &b_leg.cur, &b_leg.issuer);
        state.state_map.insert(bkey, serde_json::to_vec(&amm).unwrap()).unwrap();

        // Leg A book only: 1 XRP for 1 AAA.
        {
            let mut sandbox = Sandbox::new(&state);
            let tx = TxFields {
                account: mk_a, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
                ticket_seq: None, last_ledger_seq: None,
                fields: serde_json::json!({
                    "TakerPays": {"currency":"AAA","issuer":hex::encode(iss_a),"value":"1"},
                    "TakerGets": "1000000",
                }),
                inner_batch: false,
            };
            assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
            let mods = sandbox.into_modifications();
            apply_modifications(&mut state, mods).unwrap();
        }

        let pool_xrp_before = read_balance(&Sandbox::new(&state), &pool_b);

        // Sell 10 AAA for 100 BBB — limit 0.1 AAA/BBB. Composed through leg A's
        // book (1 AAA/XRP) and leg B's POOL (0.01 XRP/BBB) that is 0.01, well
        // inside the limit — so without the gate the pass crosses.
        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 9,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerGets": {"currency": "AAA", "issuer": hex::encode(iss_a), "value": "10"},
                "TakerPays": {"currency": "BBB", "issuer": hex::encode(iss_b), "value": "100"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        // F77 (2026-09-01): rippled's `forEachOffer` falls to `tryAMM(nullopt)`
        // on an empty book and the single-path `getOffer` emits `maxOffer`, so
        // the pool IS the leg. The 07-30 rule ("carries nothing") had the right
        // OUTCOME on #105813899 44E799C6 for the wrong reason: rippled's trace
        // shows the pool-only leg admitted and sized (in 0.01243304967819184,
        // out 0.000006577394048876431) and the pass then "rejected by
        // limitQuality" — the judge, not a gate. Here the composition (0.01
        // AAA/BBB) sits well inside the 0.1 limit, so the pass crosses.
        assert!(
            read_balance(&sandbox, &pool_b) > pool_xrp_before,
            "the pool behind an empty leg book is the leg's liquidity",
        );
        let leg_a = json_at(&sandbox, &keylet::offer_key(&mk_a, 2));
        assert!(
            leg_a.map_or(true, |o| o["TakerGets"].as_str() != Some("1000000")),
            "leg A's book maker was consumed on the way to the pool",
        );
    }

    /// Mainnet #106867574's offer, 10027343714655998 drops for 1253417.964332 BAWK, placed under an issuer TickSize
    /// (3, 5 and 8 all round its rate up to 8e9 drops a unit). rippled's `divide` takes a native mantissa as it
    /// is, all seventeen digits (STAmount.cpp:1235-1247 only scale an integral one UP): 10027343714655998e17 /
    /// 8e15 = 125341796433199975, + 5, canonicalized to 1253417.964332. libxrpl 3.4.1 files exactly that TakerGets
    /// at either Number scale (the Large330 campaign's TickSize mutants). Cut to sixteen digits first, the drops
    /// lose their last 8 and the offer rests on 1253417.964331999, one book level off.
    #[test]
    fn tick_rounding_divides_the_full_seventeen_digit_drops() {
        for tick in [3, 5, 8] {
            let (pays, gets, _) = apply_tick_size((10_027_343_714_655_998, 0), (1_253_417_964_332_000, -9), false, tick, true, false);
            assert_eq!(pays, (10_027_343_714_655_998, 0));
            assert_eq!(norm16(gets), (1_253_417_964_332_000, -9), "TickSize {tick}");
        }
    }

    /// Mainnet tx 9BA91A9E… (ledger 105777146): the WETH issuer publishes
    /// TickSize 6, so the rate rounds up to 6 significant digits and the
    /// non-exact side is re-derived. rippled re-derives with the STAmount
    /// `divide` — truncating muldiv at 10^17 then `+5` — NOT the Number-exact
    /// half-even the fill path uses, and the two disagree in the last digit.
    /// Mainnet stored TakerGets 0.0005909397123305481, one ulp ABOVE the
    /// half-even result, which is what makes the rate encode to `…ABFB5800`.
    /// With the fill-path divide we derived `…480` and rested the offer one
    /// book level off at `…ABFB5801` — the ledger's sole divergence (4v4).
    #[test]
    fn tick_rounding_re_derives_with_the_stamount_divide() {
        let acct = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..16].copy_from_slice(b"WETH");

        let mut state = make_state_with_account(&acct, 500_000_000);
        let iss_acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(issuer),
            "Balance": "50000000", "Sequence": 1, "OwnerCount": 0, "TickSize": 6,
        });
        state.state_map.insert(keylet::account_root_key(&issuer), serde_json::to_vec(&iss_acct).unwrap()).unwrap();
        let (lo, hi) = if acct < issuer { (acct, issuer) } else { (issuer, acct) };
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
            "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                        "value": if acct < issuer { "1" } else { "-1" }},
            "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000"},
        });
        state.state_map.insert(keylet::ripple_state_key(&acct, &issuer, &cur), serde_json::to_vec(&line).unwrap()).unwrap();

        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: acct, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 5,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerPays": "1000000",
                "TakerGets": {"currency": "WETH", "issuer": hex::encode(issuer), "value": "0.00059094"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        let placed = json_at(&sandbox, &keylet::offer_key(&acct, 5)).expect("offer placed");
        assert_eq!(placed["TakerGets"]["value"].as_str(), Some("0.0005909397123305481"));
        let q = keylet::offer_quality(&placed["TakerPays"], &placed["TakerGets"]).unwrap();
        assert_eq!(format!("{q:016X}"), "5E060310ABFB5800");
    }

    /// A book level holding nothing but a dead offer, with a pool that can
    /// satisfy the whole fill on its own.
    ///
    /// Returns `(state, taker, maker, legs)`: the maker rests 100 USD for
    /// 100 XRP and that offer has expired, while the XRP/USD pool is deep and
    /// priced far better, so the pool alone covers the taker's 1 XRP.
    fn state_with_expired_head_and_pool(
    ) -> (LedgerState, [u8; 20], [u8; 20], Leg, Leg) {
        let taker = [0x01u8; 20];
        let maker = [0x04u8; 20];
        let issuer = [0x02u8; 20];
        let pool = [0x05u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");

        let mut state = make_state_with_account(&taker, 50_000_000);
        for id in [&maker, &issuer, &pool] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": "500000000", "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        let line = |who: &[u8; 20], bal: &str| {
            let (lo, hi) = if who < &issuer { (*who, issuer) } else { (issuer, *who) };
            serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
                "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                            "value": if who < &issuer { bal.to_string() } else { format!("-{bal}") }},
                "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "10000000"},
                "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "10000000"},
            })
        };
        for (who, bal) in [(&maker, "100"), (&pool, "1000")] {
            state
                .state_map
                .insert(keylet::ripple_state_key(who, &issuer, &cur), serde_json::to_vec(&line(who, bal)).unwrap())
                .unwrap();
        }

        // The maker rests 100 USD for 100 XRP — the book's only level.
        let mut sandbox = Sandbox::new(&state);
        let maker_offer = TxFields {
            account: maker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerPays": "100000000",
                "TakerGets": {"currency": "USD", "issuer": hex::encode(issuer), "value": "100"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&maker_offer, &mut sandbox), TxResult::Success);
        let mods = sandbox.into_modifications();
        apply_modifications(&mut state, mods).unwrap();

        // It expired before the base ledger closed (close_time 10).
        let okey = keylet::offer_key(&maker, 2);
        {
            let mut o = json_at(&Sandbox::new(&state), &okey).expect("maker offer");
            o["Expiration"] = serde_json::json!(5);
            state.state_map.insert(okey, serde_json::to_vec(&o).unwrap()).unwrap();
        }

        // A 500 XRP / 1000 USD pool, priced far inside the dead level.
        let xrp_leg = leg_of(&serde_json::json!("1")).unwrap();
        let usd_leg = leg_of(&serde_json::json!({
            "currency": "USD", "issuer": hex::encode(issuer), "value": "1"
        }))
        .unwrap();
        let amm = serde_json::json!({
            "LedgerEntryType": "AMM", "Account": hex::encode(pool), "TradingFee": 0,
        });
        let akey = keylet::amm_key(&xrp_leg.cur, &xrp_leg.issuer, &usd_leg.cur, &usd_leg.issuer);
        state.state_map.insert(akey, serde_json::to_vec(&amm).unwrap()).unwrap();

        (state, taker, maker, usd_leg, xrp_leg)
    }

    /// rippled steps the offer stream BEFORE it consults the pool, and every
    /// dead offer stepped past is removed whether or not anything crossed
    /// (`BookStep::forEachOffer` BookStep.cpp:835-852, `OfferStream::step`
    /// OfferStream.cpp:192). We consulted the pool first and broke out the
    /// moment it satisfied the fill, so a level whose page we never read kept
    /// its dead offers. #105795716 5CDFDC74: the XRP→RPLS book's only level
    /// held an offer that expired 1h50m before the parent closed; mainnet
    /// reaped it — offer and emptied book page Deleted, maker's root and owner
    /// dir Modified, and no RippleState, so nothing crossed — then filled from
    /// the pool (8 muts vs 12).
    #[test]
    fn dead_book_level_is_reaped_even_when_the_pool_fills_everything() {
        let (state, taker, maker, usd_leg, xrp_leg) = state_with_expired_head_and_pool();
        let okey = keylet::offer_key(&maker, 2);
        let mut sandbox = Sandbox::new(&state);
        assert!(sandbox.exists(&okey), "the expired offer starts on the book");

        let mut stale = Vec::new();
        // Payment semantics: no limitQuality, so the pool is free to fill it all.
        let (rp, rg, _crossed) = cross_engine_to(
            &taker, &taker, (1_000_000_000_000_000, -15), (1_000_000, 0), &usd_leg, &xrp_leg,
            u64::MAX, u64::MAX, false, false, false, None, None, &mut sandbox, &mut stale,);

        assert!(!sandbox.exists(&okey), "the expired offer must be reaped");
        assert!(stale.contains(&okey), "and reported as removed for the cancel view");
        // The reap is bookkeeping, not a crossing: the maker's reserve is
        // released but it never sold anything, so its USD is untouched.
        let mroot = json_at(&sandbox, &keylet::account_root_key(&maker)).unwrap();
        assert_eq!(mroot["OwnerCount"].as_u64().unwrap(), 0);
        assert!(me_cmp(available(&mut sandbox, &maker, &usd_leg), (100_000_000_000_000_000, -15)).is_eq());
        // The pool alone delivered the full 1 USD — which is why the page was
        // never read and the dead offer used to survive.
        assert!(me_is_zero(rp), "the pool covered the whole USD request");
        assert!(me_cmp(rg, (1_000_000, 0)).is_lt(), "and was paid for in XRP");
    }

    /// ...but ONLY when the crossing actually opens the book. An offer-crossing
    /// strand whose best possible quality is worse than the taker's limit is
    /// dropped before `flow()` runs (StrandFlow.h:682-690), so no stream is
    /// built and nothing is reaped. #105795013 428E0550 sells RLUSD priced
    /// above the entire book: mainnet rests it in 4 nodes and leaves the
    /// expired E39542EC for its owner's own later 612F4E95 to clear. Reaping
    /// it here moved 4 mutations into the wrong transaction.
    #[test]
    fn dead_offer_survives_a_taker_priced_past_the_whole_book() {
        let (state, taker, maker, usd_leg, xrp_leg) = state_with_expired_head_and_pool();
        let okey = keylet::offer_key(&maker, 2);
        let mut sandbox = Sandbox::new(&state);

        let mut stale = Vec::new();
        // `threshold` 1 is better than any real book level, so every level is
        // past the limit and the strand never runs.
        cross_engine_to(
            &taker, &taker, (1_000_000_000_000_000, -15), (1_000_000, 0), &usd_leg, &xrp_leg,
            1, 1, true, true, false, None, None, &mut sandbox, &mut stale,);

        assert!(sandbox.exists(&okey), "an unopened book must not be reaped");
        assert!(stale.is_empty());
    }

    /// The dead tests apply to the taker's OWN offer too. `OfferStream::step`
    /// has no owner==taker case — every condition reads `offer_.owner()` and
    /// none compares it to the taker — so a self-owned offer that is UNFUNDED
    /// is reaped exactly like a stranger's. Only a LIVE self-owned offer stops
    /// the scan, because cancelling that is offer crossing's job.
    ///
    /// #105949459 4A03010A4B1E: `rKkBNf2d` buys 63 ShearPepe holding NONE, and
    /// its own `EC95059B` heads that book promising 63 it does not have. The
    /// pool filled all 708735 drops so the page was never read, and the
    /// `maker == taker` bail then stopped the level scan from reaping it —
    /// 4 mutations against 7. rippled logs `Removing unfunded offer EC95059B…`.
    /// A PAYMENT consumes the payer's own offer; only OFFER CROSSING cancels
    /// it. rippled says so outright — `BookPaymentStep::limitSelfCrossQuality`
    /// is `{ return false; }` under the comment "Never limit self cross
    /// quality on a payment" (BookStep.cpp:295-308), while the removal lives
    /// only in `BookOfferCrossingStep`.
    ///
    /// #106137720 `F2C989D4843A`: a circular-arb Payment (Account ==
    /// Destination) sells CNY for XRP with tfPartialPayment. The CNY→XRP book
    /// holds exactly ONE offer and the payer owns it, worth 960 852 drops
    /// against a DeliverMin of 1 937 153 — so mainnet crosses it, falls short,
    /// and returns tecPATH_PARTIAL. We cancelled the offer unconditionally,
    /// found the book empty, and returned tecPATH_DRY.
    fn self_offer_book(
    ) -> (LedgerState, [u8; 20], [u8; 20], Leg, Leg, Hash256) {
        let taker = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");

        let mut state = make_state_with_account(&taker, 500_000_000);
        let a = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(issuer),
            "Balance": "500000000", "Sequence": 1, "OwnerCount": 0,
        });
        state.state_map.insert(keylet::account_root_key(&issuer), serde_json::to_vec(&a).unwrap()).unwrap();
        let (lo, hi) = if taker < issuer { (taker, issuer) } else { (issuer, taker) };
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
            "Balance": {"currency": hex::encode_upper(cur),
                        "issuer": "0000000000000000000000000000000000000000",
                        "value": if taker < issuer { "100".to_string() } else { "-100".to_string() }},
            "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "10000000"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "10000000"},
        });
        state.state_map
            .insert(keylet::ripple_state_key(&taker, &issuer, &cur), serde_json::to_vec(&line).unwrap())
            .unwrap();

        // The payer rests the book's ONLY level: 100 XRP offered for 100 USD.
        // Far larger than the request below, so a crossing leaves it standing.
        let mut sandbox = Sandbox::new(&state);
        let own = TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerGets": "100000000",
                "TakerPays": {"currency": "USD", "issuer": hex::encode(issuer), "value": "100"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&own, &mut sandbox), TxResult::Success);
        let mods = sandbox.into_modifications();
        apply_modifications(&mut state, mods).unwrap();

        let xrp_leg = leg_of(&serde_json::json!("1")).unwrap();
        let usd_leg = leg_of(&serde_json::json!({
            "currency": "USD", "issuer": hex::encode(issuer), "value": "1"
        }))
        .unwrap();
        let okey = keylet::offer_key(&taker, 2);
        (state, taker, issuer, usd_leg, xrp_leg, okey)
    }

    #[test]
    fn a_payment_crosses_the_payers_own_offer() {
        let (state, taker, _issuer, usd_leg, xrp_leg, okey) = self_offer_book();
        let mut sandbox = Sandbox::new(&state);
        assert!(sandbox.exists(&okey), "the payer's own offer is the book");

        let mut stale = Vec::new();
        // offer_crossing = false → payment semantics.
        let (rp, _rg, crossed) = cross_engine_to(
            &taker, &taker, (1_000_000, 0), (1_000_000_000_000_000, -15), &xrp_leg, &usd_leg,
            u64::MAX, u64::MAX, false, false, false, None, None, &mut sandbox, &mut stale,
        );
        assert!(crossed > 0, "a payment must CROSS the payer's own offer, not skip it");
        assert!(me_is_zero(rp), "and deliver the requested XRP");
        assert!(sandbox.exists(&okey), "the offer is consumed, not cancelled");
        assert!(!stale.contains(&okey), "and never reported as removed");
    }

    #[test]
    fn offer_crossing_cancels_the_takers_own_offer_instead() {
        let (state, taker, _issuer, usd_leg, xrp_leg, okey) = self_offer_book();
        let mut sandbox = Sandbox::new(&state);
        let mut stale = Vec::new();
        // offer_crossing = true → the older own offer is cancelled.
        let (rp, _rg, crossed) = cross_engine_to(
            &taker, &taker, (1_000_000, 0), (1_000_000_000_000_000, -15), &xrp_leg, &usd_leg,
            u64::MAX, u64::MAX, false, true, false, None, None, &mut sandbox, &mut stale,
        );
        assert_eq!(crossed, 0, "nothing crosses: the only level was the taker's own");
        assert!(!me_is_zero(rp), "so the request goes unfilled");
        assert!(!sandbox.exists(&okey), "the own offer is cancelled");
        assert!(stale.contains(&okey), "and reported as removed");
    }

    #[test]
    fn the_takers_own_unfunded_offer_is_reaped_when_the_pool_fills_everything() {
        let taker = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let pool = [0x05u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");

        let mut state = make_state_with_account(&taker, 50_000_000);
        for id in [&issuer, &pool] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": "500000000", "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        let line = |who: &[u8; 20], bal: &str| {
            let (lo, hi) = if who < &issuer { (*who, issuer) } else { (issuer, *who) };
            serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
                "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                            "value": if who < &issuer { bal.to_string() } else { format!("-{bal}") }},
                "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "10000000"},
                "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "10000000"},
            })
        };
        for (who, bal) in [(&taker, "100"), (&pool, "1000")] {
            state
                .state_map
                .insert(keylet::ripple_state_key(who, &issuer, &cur), serde_json::to_vec(&line(who, bal)).unwrap())
                .unwrap();
        }

        // The TAKER rests 100 USD for 100 XRP — the book's only level. It has
        // to be funded to be placed at all (`tecUNFUNDED_OFFER`), so the USD
        // goes afterwards, exactly as it does on chain when the account sells
        // its holding and leaves the offer standing.
        let mut sandbox = Sandbox::new(&state);
        let own = TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerPays": "100000000",
                "TakerGets": {"currency": "USD", "issuer": hex::encode(issuer), "value": "100"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&own, &mut sandbox), TxResult::Success);
        let mods = sandbox.into_modifications();
        apply_modifications(&mut state, mods).unwrap();
        state
            .state_map
            .insert(keylet::ripple_state_key(&taker, &issuer, &cur), serde_json::to_vec(&line(&taker, "0")).unwrap())
            .unwrap();

        // A 500 XRP / 1000 USD pool, priced far inside that level.
        let xrp_leg = leg_of(&serde_json::json!("1")).unwrap();
        let usd_leg = leg_of(&serde_json::json!({
            "currency": "USD", "issuer": hex::encode(issuer), "value": "1"
        }))
        .unwrap();
        let amm = serde_json::json!({
            "LedgerEntryType": "AMM", "Account": hex::encode(pool), "TradingFee": 0,
        });
        let akey = keylet::amm_key(&xrp_leg.cur, &xrp_leg.issuer, &usd_leg.cur, &usd_leg.issuer);
        state.state_map.insert(akey, serde_json::to_vec(&amm).unwrap()).unwrap();

        let okey = keylet::offer_key(&taker, 2);
        let mut sandbox = Sandbox::new(&state);
        assert!(sandbox.exists(&okey), "the taker's own offer starts on the book");
        assert!(me_is_zero(available(&mut sandbox, &taker, &usd_leg)), "and is unfunded");

        let mut stale = Vec::new();
        let (rp, _rg, _crossed) = cross_engine_to(
            &taker, &taker, (1_000_000_000_000_000, -15), (1_000_000, 0), &usd_leg, &xrp_leg,
            u64::MAX, u64::MAX, false, false, false, None, None, &mut sandbox, &mut stale,);

        assert!(!sandbox.exists(&okey), "the taker's own unfunded offer must be reaped");
        assert!(stale.contains(&okey), "and reported as removed for the cancel view");
        assert!(me_is_zero(rp), "the pool covered the whole USD request");
    }

    /// One book level holding two identical offers — 100 USD for 100 XRP —
    /// from two makers, funded as given, `first` resting first.
    /// Build a book holding two offers owned by `taker` (the better one first)
    /// and, optionally, a BETTER one owned by someone else ahead of both.
    fn state_with_own_offers(foreign_head: bool) -> (LedgerState, [u8; 20], Vec<(u64, Hash256)>) {
        let taker = [0x01u8; 20];
        let other = [0x04u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");

        let mut state = make_state_with_account(&taker, 500_000_000);
        for id in [&other, &issuer] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": "500000000", "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        for who in [&taker, &other] {
            let (lo, hi) = if who < &issuer { (*who, issuer) } else { (issuer, *who) };
            let line = serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
                "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                            "value": if who < &issuer { "1000".to_string() } else { "-1000".to_string() }},
                "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000000"},
                "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000000"},
            });
            state.state_map.insert(keylet::ripple_state_key(who, &issuer, &cur), serde_json::to_vec(&line).unwrap()).unwrap();
        }
        // All on the SAME side of the book (give USD, want XRP), so none of
        // them cross each other; a bigger TakerPays is a worse level.
        let mut plan: Vec<([u8; 20], u32, &str)> = vec![(taker, 2, "100000000"), (taker, 3, "200000000")];
        if foreign_head {
            plan.insert(0, (other, 2, "50000000"));
        }
        let mut keys: Vec<(u64, Hash256)> = Vec::new();
        for (who, seq, pays) in plan {
            let mut sandbox = Sandbox::new(&state);
            let tx = TxFields {
                account: who, tx_type: "OfferCreate".to_string(), fee: 12, sequence: seq,
                ticket_seq: None, last_ledger_seq: None,
                fields: serde_json::json!({
                    "TakerPays": pays,
                    "TakerGets": {"currency": "USD", "issuer": hex::encode(issuer), "value": "100"},
                }),
                inner_batch: false,
            };
            assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
            let mods = sandbox.into_modifications();
            apply_modifications(&mut state, mods).unwrap();
            let okey = keylet::offer_key(&who, seq);
            let o = json_at(&Sandbox::new(&state), &okey).expect("offer written");
            // The engine does not stamp BookDirectory into the offer it rests,
            // so derive the level the same way it does when inserting.
            let tp = keylet::amount_mant_exp(&o["TakerPays"]).unwrap();
            let tg = keylet::amount_mant_exp(&o["TakerGets"]).unwrap();
            keys.push((rate_of_me(tp, tg).unwrap(), okey));
        }
        keys.sort_by_key(|(q, _)| *q);
        (state, taker, keys)
    }

    /// rippled DELETES our own offers off the book tip rather than crossing
    /// them (BookStep.cpp:415-455) — but only those inside the taker's limit:
    /// `offer.quality() >= qualityThreshold_`. That gate is the whole difficulty
    /// here. Two earlier attempts removed self-offers unconditionally; each
    /// closed #105949459 and broke #105808080, netting zero, because they also
    /// removed offers priced outside the limit.
    #[test]
    fn a_self_offer_is_removed_at_the_tip_only_within_the_limit() {
        let (state, taker, keys) = state_with_own_offers(false);
        let mut sb = Sandbox::new(&state);
        assert_eq!(keys.len(), 2);
        let mut stale = Vec::new();

        // Threshold admits the tip only — the second, worse level is outside it.
        reap_self_offers_at_head(&mut sb, &keys, 0, &taker, keys[0].0, &mut stale);
        assert!(json_at(&sb, &keys[0].1).is_none(), "the tip is ours and inside the limit: removed");
        assert!(
            json_at(&sb, &keys[1].1).is_some(),
            "the next level is ours too but priced OUTSIDE the limit — rippled leaves it",
        );
        assert_eq!(stale, vec![keys[0].1]);

        // Widen the limit to cover both and the second one goes as well.
        let mut sb = Sandbox::new(&state);
        let mut stale = Vec::new();
        reap_self_offers_at_head(&mut sb, &keys, 0, &taker, keys[1].0, &mut stale);
        assert_eq!(stale.len(), 2, "both levels inside the limit are removed");
    }

    /// Removal operates on the TIP only. A stranger's offer ahead of ours ends
    /// the walk: rippled crosses that one normally and never reaches ours.
    #[test]
    fn a_foreign_offer_at_the_tip_ends_self_offer_removal() {
        let (state, taker, keys) = state_with_own_offers(true);
        let mut sb = Sandbox::new(&state);
        assert_eq!(keys.len(), 3);
        let mut stale = Vec::new();
        // Threshold wide enough to admit every level.
        reap_self_offers_at_head(&mut sb, &keys, 0, &taker, keys[2].0, &mut stale);
        assert!(stale.is_empty(), "the tip belongs to someone else, so nothing is removed");
        for (_, k) in &keys {
            assert!(json_at(&sb, k).is_some());
        }
    }

    /// An "unbounded" want-cap CANNOT be recovered by subtraction, so nothing
    /// may account for a multi-fill total that way. `me_rescale` saturates
    /// (`saturating_mul`), and a sentinel that huge saturates on every fill
    /// whose exponent is smaller — which resets the running remainder to
    /// u128::MAX and ERASES the fills before it. Sixteen significant digits
    /// cannot represent 1e76 minus 2.3; no choice of sentinel fixes it.
    ///
    /// This is why `PaymentTransactor` measures an intermediate hop's carry as
    /// the balance delta on the account's own line instead. #105912291
    /// 2AE3693EF556, a circular 1 XRP -> RLUSD -> DMNDBR partial payment, read
    /// its first hop as 0.0231 RLUSD when 2.309 had been bought — the last
    /// fill's mantissa at the last fill's exponent — and failed
    /// tecPATH_PARTIAL where mainnet delivers in full.
    #[test]
    fn an_unbounded_want_cap_cannot_be_recovered_by_subtraction() {
        const CAP: Me = (9_990_000_000_000_000, 60);

        // ONE fill round-trips, which is what makes the bug survivable in
        // simple cases and invisible in single-hop tests.
        let one = me_sub(CAP, (2_309_435_512_000_000, -15));
        assert_eq!(me_sub(CAP, one), (2_309_435_512_000_000, -15));

        // A SECOND fill at a smaller exponent re-saturates and erases the first.
        let two = me_sub(one, (1_062_984_355_120_000, -17));
        assert_eq!(
            me_sub(CAP, two),
            (1_062_984_355_120_000, -17),
            "recovers only the LAST fill — the 2.309e-15 before it is gone",
        );

        // The saturation itself, stated plainly.
        assert_eq!(me_rescale(CAP, -15, false), u128::MAX);
    }

    fn state_with_two_offers(
        first_usd: &str,
        second_usd: &str,
        expire_second: bool,
        second_pays: &str,
    ) -> (LedgerState, [u8; 20], [u8; 20], [u8; 20], Leg, Leg) {
        let taker = [0x01u8; 20];
        let m1 = [0x04u8; 20];
        let m2 = [0x06u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");

        let mut state = make_state_with_account(&taker, 500_000_000);
        for id in [&m1, &m2, &issuer] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": "500000000", "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        for (who, bal) in [(&m1, first_usd), (&m2, second_usd)] {
            let (lo, hi) = if who < &issuer { (*who, issuer) } else { (issuer, *who) };
            let line = serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
                "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                            "value": if who < &issuer { bal.to_string() } else { format!("-{bal}") }},
                "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000000"},
                "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000000"},
            });
            state.state_map.insert(keylet::ripple_state_key(who, &issuer, &cur), serde_json::to_vec(&line).unwrap()).unwrap();
        }
        // Equal `TakerPays` ⇒ equal quality ⇒ one shared book page, m1 first;
        // a larger `second_pays` puts m2 on its own, worse level instead.
        for (who, pays) in [(&m1, "100000000"), (&m2, second_pays)] {
            let mut sandbox = Sandbox::new(&state);
            let tx = TxFields {
                account: *who, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
                ticket_seq: None, last_ledger_seq: None,
                fields: serde_json::json!({
                    "TakerPays": pays,
                    "TakerGets": {"currency": "USD", "issuer": hex::encode(issuer), "value": "100"},
                }),
                inner_batch: false,
            };
            assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
            let mods = sandbox.into_modifications();
            apply_modifications(&mut state, mods).unwrap();
        }
        if expire_second {
            let okey = keylet::offer_key(&m2, 2);
            let mut o = json_at(&Sandbox::new(&state), &okey).expect("second offer");
            o["Expiration"] = serde_json::json!(5);
            state.state_map.insert(okey, serde_json::to_vec(&o).unwrap()).unwrap();
        }
        let xrp_leg = leg_of(&serde_json::json!("1")).unwrap();
        let usd_leg = leg_of(&serde_json::json!({
            "currency": "USD", "issuer": hex::encode(issuer), "value": "1"
        }))
        .unwrap();
        (state, taker, m1, m2, usd_leg, xrp_leg)
    }

    /// A satisfied fill does not end the walk. rippled's reverse pass returns
    /// true from the offer callback whenever the step's output fits inside what
    /// is still wanted — "return true b/c even if the payment is satisfied, we
    /// need to consume the offer" (BookStep.cpp:1036) — so `offers.step()` runs
    /// again and reaps the dead offers behind the one just consumed. We stopped
    /// the instant the taker's input was spent. #105778999 6B2A11B3 crossed its
    /// 140 XRP against the page's one funded offer exactly as mainnet did, then
    /// left mainnet's three reaped spam offers untouched (5v15).
    #[test]
    fn a_satisfied_fill_still_reaps_the_offers_behind_it() {
        let (state, taker, m1, m2, usd_leg, xrp_leg) = state_with_two_offers("100", "100", true, "100000000");
        let (live, dead) = (keylet::offer_key(&m1, 2), keylet::offer_key(&m2, 2));
        let mut sandbox = Sandbox::new(&state);

        let mut stale = Vec::new();
        // 10 XRP to spend against a sentinel want, so the fill is bounded by
        // the taker's INPUT — never trimmed to the remaining output.
        let (_rp, rg, _c) = cross_engine_to(
            &taker, &taker, (1_000_000_000_000_000, -8), (10_000_000, 0), &usd_leg, &xrp_leg,
            u64::MAX, u64::MAX, false, false, false, None, None, &mut sandbox, &mut stale,);

        assert!(me_is_zero(rg), "the 10 XRP is spent");
        assert!(sandbox.exists(&live), "the funded maker is only part-filled");
        assert!(!sandbox.exists(&dead), "the expired offer behind it must be reaped");
        assert!(stale.contains(&dead));
    }

    /// `shouldRmSmallIncreasedQOffer` (OfferStream.cpp:136, applied at :302):
    /// an offer whose owner-funds-limited fill floors away is removed, not
    /// crossed. #105778999's three deleted offers each sold 5,907,469.49 POSAA
    /// for 343.742177 XRP on 0.0028–0.0103 POSAA of backing — ~0.36 drops of
    /// input, which floors to zero. Mainnet deleted them and moved no balance;
    /// we saw a non-zero balance, called them funded, and crossed for a drop.
    #[test]
    fn a_dust_funded_offer_is_reaped_rather_than_crossed() {
        let (state, taker, m1, _m2, usd_leg, xrp_leg) =
            state_with_two_offers("0.0000001", "100", false, "100000000");
        let dusty = keylet::offer_key(&m1, 2);
        let mut sandbox = Sandbox::new(&state);
        let before = read_balance(&sandbox, &m1);

        let mut stale = Vec::new();
        cross_engine_to(
            &taker, &taker, (1_000_000_000_000_000, -8), (10_000_000, 0), &usd_leg, &xrp_leg,
            u64::MAX, u64::MAX, false, false, false, None, None, &mut sandbox, &mut stale,);

        assert!(!sandbox.exists(&dusty), "a dust-backed offer must be reaped");
        assert!(stale.contains(&dusty));
        assert_eq!(read_balance(&sandbox, &m1), before, "and never crossed for value");
    }

    /// "If offer crossing exhausted the account's funds don't create the offer"
    /// (OfferCreate.cpp:479-484). A crossing clamped to `accountFunds` that
    /// spends every drop leaves a residual the account cannot begin to fund,
    /// and rippled drops it rather than resting it — tesSUCCESS, no offer.
    /// #105803327 09DA2A02: 10.937718 XRP at OwnerCount 8 could spend 8337706
    /// drops against a 8921861-drop ask; it spent all of them, landed on its
    /// exact 2600000 reserve, and mainnet placed nothing while we rested an
    /// offer and a book page (10v8, both extra).
    #[test]
    fn a_crossing_that_exhausts_the_account_places_no_remainder() {
        let taker = [0x01u8; 20];
        let maker = [0x04u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");

        // 5 XRP at OwnerCount 0 ⇒ 1 XRP reserve ⇒ 4 XRP spendable.
        let mut state = make_state_with_account(&taker, 5_000_000);
        for id in [&maker, &issuer] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": "500000000", "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        let (lo, hi) = if maker < issuer { (maker, issuer) } else { (issuer, maker) };
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
            "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                        "value": if maker < issuer { "100" } else { "-100" }},
            "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000000"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000000"},
        });
        state.state_map.insert(keylet::ripple_state_key(&maker, &issuer, &cur), serde_json::to_vec(&line).unwrap()).unwrap();

        // Maker sells 100 USD at 0.5 XRP each — better than the taker's limit.
        let mut sandbox = Sandbox::new(&state);
        let maker_offer = TxFields {
            account: maker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerPays": "50000000",
                "TakerGets": {"currency": "USD", "issuer": hex::encode(issuer), "value": "100"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&maker_offer, &mut sandbox), TxResult::Success);
        let mods = sandbox.into_modifications();
        apply_modifications(&mut state, mods).unwrap();

        // Taker asks for 9 USD and offers 5 XRP, but can only spend 4 — which
        // buys 8 USD at the maker's price. The 1 USD it still wants is the
        // residual that must NOT be placed.
        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: taker, tx_type: "OfferCreate".to_string(), fee: 12, sequence: 7,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "TakerGets": "5000000",
                "TakerPays": {"currency": "USD", "issuer": hex::encode(issuer), "value": "9"},
            }),
            inner_batch: false,
        };
        assert_eq!(OfferCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        assert_eq!(read_balance(&sandbox, &taker), 1_000_000, "every spendable drop is gone");
        assert!(
            !sandbox.exists(&keylet::offer_key(&taker, 7)),
            "an exhausted account rests no remainder",
        );
    }

    /// The trailing step follows the stream across BOOK LEVELS, not just to the
    /// end of the level it was crossing on. `OfferStream::step` carries no
    /// quality test at all — it keeps reaping until it reaches a live offer,
    /// and only then does `execOffer`'s `checkQualityThreshold` end the walk
    /// (BookStep.cpp:851). #105798806 10465EB9: we crossed the one live offer
    /// on level 4f03f3de…, then stopped; mainnet went on to reap rfPBiFvFeBQ's
    /// 8CFBD89A on the NEXT level (4f03f3f5…), expired 28s before the parent
    /// closed — offer and its emptied page Deleted, owner dir and root
    /// Modified. 5v9, those exact four missing and nothing extra.
    #[test]
    fn the_trailing_step_crosses_book_levels() {
        // m2 wants 110 XRP for the same 100 USD, so it rests on its own,
        // strictly worse level — and it has expired.
        let (state, taker, m1, m2, usd_leg, xrp_leg) =
            state_with_two_offers("100", "100", true, "110000000");
        let (live, dead) = (keylet::offer_key(&m1, 2), keylet::offer_key(&m2, 2));
        let mut sandbox = Sandbox::new(&state);
        let level = |k: &Hash256| {
            let o = json_at(&sandbox, k).unwrap();
            keylet::offer_quality(&o["TakerPays"], &o["TakerGets"]).unwrap()
        };
        assert_ne!(level(&live), level(&dead), "the two offers must rest on different book levels");

        let mut stale = Vec::new();
        let (_rp, rg, _c) = cross_engine_to(
            &taker, &taker, (1_000_000_000_000_000, -8), (10_000_000, 0), &usd_leg, &xrp_leg,
            u64::MAX, u64::MAX, false, false, false, None, None, &mut sandbox, &mut stale,);

        assert!(me_is_zero(rg), "the 10 XRP is spent on the first level");
        assert!(sandbox.exists(&live), "the funded maker is only part-filled");
        assert!(!sandbox.exists(&dead), "the expired offer one level down must be reaped");
        assert!(stale.contains(&dead));
    }

    /// Build a state whose `who` sells USD for XRP: an AccountRoot at the
    /// given balance/OwnerCount plus a funded trust line, and an empty book.
    fn state_selling_usd(who: &[u8; 20], issuer: &[u8; 20], balance: u64, owner_count: u64)
        -> (LedgerState, [u8; 20])
    {
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");
        let mut state = make_state_with_account(who, balance);
        let a = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(who),
            "Balance": balance.to_string(), "Sequence": 1, "OwnerCount": owner_count,
        });
        state.state_map.insert(keylet::account_root_key(who), serde_json::to_vec(&a).unwrap()).unwrap();

        let iss = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(issuer),
            "Balance": "500000000", "Sequence": 1, "OwnerCount": 0,
        });
        state.state_map.insert(keylet::account_root_key(issuer), serde_json::to_vec(&iss).unwrap()).unwrap();

        let (lo, hi) = if who < issuer { (*who, *issuer) } else { (*issuer, *who) };
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
            "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000",
                        "value": if who < issuer { "100" } else { "-100" }},
            "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000000"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000000"},
        });
        state.state_map.insert(keylet::ripple_state_key(who, issuer, &cur), serde_json::to_vec(&line).unwrap()).unwrap();
        (state, cur)
    }

    fn sell_usd_tx(who: &[u8; 20], issuer: &[u8; 20], seq: u32, expiration: Option<u64>) -> TxFields {
        let mut fields = serde_json::json!({
            "TakerPays": "5000000",
            "TakerGets": {"currency": "USD", "issuer": hex::encode(issuer), "value": "10"},
        });
        if let Some(e) = expiration {
            fields["Expiration"] = serde_json::json!(e);
        }
        TxFields {
            account: *who, tx_type: "OfferCreate".to_string(), fee: 12, sequence: seq,
            ticket_seq: None, last_ledger_seq: None, fields,
            inner_batch: false,
        }
    }

    /// rippled tests the owner reserve against `preFeeBalance_` — the balance
    /// as of BEFORE this transaction's fee (OfferCreate.cpp:834-841) — while
    /// our check runs in `do_apply`, after the fee is already gone. At the
    /// boundary that is an off-by-one-fee rejection.
    ///
    /// #105845719 90E12EF294C9 (rMWVf1qJsgHgEd1Tuy378Zs53noKh4BujK): post-fee
    /// balance 2799988, OwnerCount 8, reserve(9) 2800000 — short by exactly the
    /// 12-drop fee. Mainnet placed the offer (4 nodes). That the same account's
    /// LATER OfferCreate in that ledger (index 46) really does earn
    /// tecINSUF_RESERVE_OFFER is what proves the reserve itself is right and
    /// only the pre/post-fee basis was wrong.
    #[test]
    fn the_owner_reserve_is_tested_against_the_pre_fee_balance() {
        let who = [0x01u8; 20];
        let issuer = [0x02u8; 20];

        // Exactly the mainnet arithmetic: reserve(8 + 1) = 2_800_000, and the
        // post-fee balance lands one fee below it.
        let reserve = XRP_RESERVE_BASE + XRP_RESERVE_INC * 9;
        assert_eq!(reserve, 2_800_000);
        let (state, _) = state_selling_usd(&who, &issuer, reserve as u64 - 12, 8);

        let mut sandbox = Sandbox::new(&state);
        let tx = sell_usd_tx(&who, &issuer, 7, None);
        assert_eq!(
            OfferCreateTransactor.do_apply(&tx, &mut sandbox),
            TxResult::Success,
            "pre-fee the account is exactly at reserve, so the offer rests",
        );
        assert!(sandbox.exists(&keylet::offer_key(&who, 7)));

        // One drop lower and even the pre-fee balance is short — the gate still
        // bites, so this is a shifted boundary and not a removed one.
        let (state, _) = state_selling_usd(&who, &issuer, reserve as u64 - 13, 8);
        let mut sandbox = Sandbox::new(&state);
        assert_eq!(
            OfferCreateTransactor.do_apply(&sell_usd_tx(&who, &issuer, 7, None), &mut sandbox),
            TxResult::InsufReserveOffer,
        );
    }

    /// Funding outranks expiry. rippled's OfferCreate::preclaim (:171) runs
    /// accountFunds -> tecUNFUNDED_OFFER BEFORE hasExpired -> tecEXPIRED, so an
    /// offer that is both unfunded AND expired answers tecUNFUNDED_OFFER.
    ///
    /// d753d7a had this backwards, reading OfferCreate.cpp:224-229's "it saves
    /// us a call to checkAcceptAsset and possible false negative" as "before
    /// funding" — but checkAcceptAsset comes after funding, so that comment
    /// only orders expiry ahead of checkAcceptAsset. #105950082 000702037C38
    /// and C79FCB34C1B7 are both expired and unfunded; mainnet says
    /// tecUNFUNDED_OFFER and we said tecEXPIRED.
    #[test]
    fn an_unfunded_expired_offer_answers_unfunded_not_expired() {
        let who = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");

        // Funded but expired -> tecEXPIRED (the control).
        let (state, _) = state_selling_usd(&who, &issuer, 100_000_000, 0);
        assert_eq!(
            OfferCreateTransactor.preclaim(&sell_usd_tx(&who, &issuer, 7, Some(9)), &Sandbox::new(&state)),
            TxResult::Expired,
            "funded and expired is still tecEXPIRED",
        );

        // Same transaction, but the USD line is empty: funding is checked first.
        let (mut state, _) = state_selling_usd(&who, &issuer, 100_000_000, 0);
        let key = keylet::ripple_state_key(&who, &issuer, &cur);
        let mut line: serde_json::Value =
            serde_json::from_slice(&state.state_map.lookup(&key).unwrap().to_vec()).unwrap();
        line["Balance"]["value"] = serde_json::json!("0");
        state.state_map.insert(key, serde_json::to_vec(&line).unwrap()).unwrap();

        assert_eq!(
            OfferCreateTransactor.preclaim(&sell_usd_tx(&who, &issuer, 7, Some(9)), &Sandbox::new(&state)),
            TxResult::UnfundedOffer,
            "unfunded outranks expired — rippled checks accountFunds first",
        );
    }

    /// `CreateOffer::preclaim` rejects an already-expired offer before it ever
    /// looks at funding (OfferCreate.cpp:224-229), and `hasExpired` is
    /// `parentCloseTime() >= exp` — inclusive (View.cpp:48-54).
    ///
    /// #105887283 17075103474C: Expiration 838475074 against a parent close of
    /// 838475151, so mainnet returned tecEXPIRED with no state touched; we ran
    /// on to the reserve check and answered tecINSUF_RESERVE_OFFER.
    #[test]
    fn an_offer_expiring_at_or_before_the_parent_close_is_dead_on_arrival() {
        let who = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        // make_state_with_account closes the base ledger at 10, which is the
        // parent close time of the ledger being replayed.
        let (state, _) = state_selling_usd(&who, &issuer, 100_000_000, 0);
        let sandbox = Sandbox::new(&state);

        for exp in [9u64, 10] {
            assert_eq!(
                OfferCreateTransactor.preclaim(&sell_usd_tx(&who, &issuer, 7, Some(exp)), &sandbox),
                TxResult::Expired,
                "Expiration {exp} is at or before the parent close of 10",
            );
        }
        assert_eq!(
            OfferCreateTransactor.preclaim(&sell_usd_tx(&who, &issuer, 7, Some(11)), &sandbox),
            TxResult::Success,
            "one tick past the parent close is still live",
        );
    }

    /// A trust line torn down mid-payment must leave BOTH owner directories,
    /// and both removals need the line's LowNode/HighNode page hint — exactly
    /// as TrustSet's trustDelete passes them.
    ///
    /// `dir_remove` returns immediately when the directory ROOT is not in the
    /// sandbox (directory.rs:274). The probe hydrates the page mainnet's meta
    /// names, not the whole chain, so for a big IOU issuer the named page is
    /// present while the root is not — and a hintless removal silently no-ops
    /// on precisely the issuer's side. A counterparty with one trust line has a
    /// single-page directory and never shows the bug.
    ///
    /// 8 Payments diverged on this, each missing exactly one Modified
    /// DirectoryNode and nothing else: six in #105854147 all missing 6ABA617A
    /// (owner rU5wZyCbZ2, the HIYO issuer) while the sender's own dir came out
    /// right, plus #105843539 BB9651ABA1B6 and #105872154 D217CCCAE1E3.
    #[test]
    fn a_line_deleted_mid_payment_leaves_the_issuers_page_too() {
        let party = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");

        let mut state = make_state_with_account(&party, 100_000_000);
        let iss = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(issuer),
            "Balance": "100000000", "Sequence": 1, "OwnerCount": 9,
        });
        state.state_map.insert(keylet::account_root_key(&issuer), serde_json::to_vec(&iss).unwrap()).unwrap();

        // The party holds 5 USD and is about to spend all of it. Their side
        // carries the reserve; the issuer's side does not, so the line reverts
        // to default on both sides and is deleted.
        let party_low = party < issuer;
        let line_key = keylet::ripple_state_key(&party, &issuer, &cur);
        let (lo, hi) = if party_low { (party, issuer) } else { (issuer, party) };
        let (reserve, no_ripple) = if party_low {
            (0x0001_0000u64, 0x0010_0000u64)
        } else {
            (0x0002_0000u64, 0x0020_0000u64)
        };
        // The line lives on PAGE 7 of the issuer's directory, page 0 of the
        // party's — the asymmetry the bug turns on.
        let (low_node, high_node) = if party_low { (0u64, 7u64) } else { (7u64, 0u64) };
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState",
            "Flags": reserve | no_ripple,
            "Balance": {"currency": hex::encode_upper(cur),
                        "issuer": "0000000000000000000000000000000000000000",
                        "value": if party_low { "5" } else { "-5" }},
            "LowLimit":  {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo),
                          "value": if party_low { "0" } else { "0" }},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi),
                          "value": "0"},
            "LowNode": low_node,
            "HighNode": high_node,
        });
        state.state_map.insert(line_key, serde_json::to_vec(&line).unwrap()).unwrap();

        // The issuer's directory: page 7 is hydrated and holds the line; the
        // ROOT is deliberately absent, mirroring what the probe actually loads.
        let iss_root = keylet::owner_dir_key(&issuer);
        let iss_page7 = keylet::dir_page_key(&iss_root, 7);
        let page7 = serde_json::json!({
            "LedgerEntryType": "DirectoryNode",
            "Owner": hex::encode(issuer),
            "RootIndex": hex::encode_upper(iss_root.0),
            // A second, unrelated line keeps the page non-empty, so removal
            // leaves it Modified rather than Deleted — what mainnet shows for
            // an issuer holding thousands of lines.
            "Indexes": [hex::encode_upper(line_key.0), hex::encode_upper([0xEEu8; 32])],
        });
        state.state_map.insert(iss_page7, serde_json::to_vec(&page7).unwrap()).unwrap();
        assert!(
            state.state_map.lookup(&iss_root).is_none(),
            "the issuer's dir ROOT is intentionally unhydrated — that is the bug's precondition",
        );

        // The party's own single-page directory, root present.
        let mut sandbox = Sandbox::new(&state);
        crate::ledger::directory::owner_dir_insert(&mut sandbox, &party, &line_key);

        // Spend the whole 5 USD away: the line reverts to default and is deleted.
        let leg = Leg { xrp: false, cur, issuer };
        line_adjust(&mut sandbox, &party, &leg, (5_000_000_000_000_000, -15), false);

        assert!(!sandbox.exists(&line_key), "the emptied line is deleted");
        let page: serde_json::Value =
            serde_json::from_slice(&sandbox.read(&iss_page7).expect("issuer page 7 still exists")).unwrap();
        let idx = page["Indexes"].as_array().expect("page keeps its Indexes");
        assert_eq!(
            idx.len(), 1,
            "the hint must reach the issuer's page 7 — hintless, dir_remove bails on the absent root",
        );
        assert_eq!(
            idx[0].as_str().unwrap(),
            hex::encode_upper([0xEEu8; 32]),
            "the deleted line is gone; the unrelated one stays",
        );
    }

    /// An issuer with lsfRequireAuth cannot put its IOU into a line that lacks
    /// the ISSUER-side auth flag while that line is still EMPTY — all three
    /// conditions at once (DirectStep.cpp:430-437). An existing balance is
    /// grandfathered. Because the test runs at strand construction, a failure
    /// means the payment has NO path: tecPATH_DRY, not a short fill.
    ///
    /// 6 payments in the fresh batch answered tesSUCCESS where mainnet said
    /// tecPATH_DRY — #105933892 845CB9790984 and friends, self-payments
    /// converting XRP to RUBY under tfPartialPayment with no Paths. The
    /// XRP/RUBY book is EMPTY; the liquidity we found was the XRP/RUBY AMM
    /// (644 XRP). Issuer rG71TpU2 sets lsfRequireAuth and the senders' RUBY
    /// lines are unauthorized with balance 0.
    #[test]
    fn an_unauthorized_empty_line_can_receive_nothing() {
        let dest = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");
        let leg = Leg { xrp: false, cur, issuer };
        let dest_low = dest < issuer;
        let (lo, hi) = if dest_low { (dest, issuer) } else { (issuer, dest) };
        // The auth flag lives on the ISSUER's side of the line.
        let issuer_auth_bit: u64 = if issuer < dest { 0x0004_0000 } else { 0x0008_0000 };

        let build = |issuer_flags: u64, line_flags: u64, balance: &str| -> LedgerState {
            let mut state = make_state_with_account(&dest, 100_000_000);
            let iss = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(issuer),
                "Balance": "100000000", "Sequence": 1, "OwnerCount": 0,
                "Flags": issuer_flags,
            });
            state.state_map.insert(keylet::account_root_key(&issuer), serde_json::to_vec(&iss).unwrap()).unwrap();
            let line = serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": line_flags,
                "Balance": {"currency": hex::encode_upper(cur),
                            "issuer": "0000000000000000000000000000000000000000",
                            "value": if dest_low { balance.to_string() } else { format!("-{balance}") }},
                "LowLimit":  {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000000"},
                "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000000"},
            });
            state.state_map.insert(keylet::ripple_state_key(&dest, &issuer, &cur), serde_json::to_vec(&line).unwrap()).unwrap();
            state
        };
        let recv = |st: &LedgerState| dest_receivable(&Sandbox::new(st), &dest, &leg);

        // RequireAuth + unauthorized + empty  ⇒ receives NOTHING.
        let st = build(0x0004_0000, 0, "0");
        assert_eq!(recv(&st), Some((0, 0)), "unauthorized empty line under RequireAuth");

        // Authorized ⇒ normal capacity.
        let st = build(0x0004_0000, issuer_auth_bit, "0");
        assert!(
            recv(&st).is_none_or(|r| r.0 > 0),
            "an authorized line receives normally",
        );

        // Unauthorized but NON-EMPTY ⇒ grandfathered, still receives.
        let st = build(0x0004_0000, 0, "5");
        assert!(
            recv(&st).is_none_or(|r| r.0 > 0),
            "an existing balance is grandfathered — rippled tests Balance == 0",
        );

        // Issuer does NOT require auth ⇒ the flag is irrelevant.
        let st = build(0, 0, "0");
        assert!(
            recv(&st).is_none_or(|r| r.0 > 0),
            "no RequireAuth on the issuer means no auth gate",
        );
    }

    /// An arithmetically-inert IOU move writes NOTHING. Values carry ~16
    /// significant digits, so adding a tiny amount to a large balance rounds
    /// back to the stored mantissa — and rippled emits no node for that line.
    ///
    /// #105840045 3F942A682131 pays 0.000001 ZERPS between accounts holding
    /// 137,330,862,022.1269 and 254,893,727,053.43. Neither can represent the
    /// change, so mainnet's meta is ONE node — the sender's AccountRoot for the
    /// fee — and the result is still tesSUCCESS. We wrote both lines and
    /// invented two Modified nodes.
    #[test]
    fn an_inert_iou_move_writes_no_node() {
        let party = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"USD");
        let leg = Leg { xrp: false, cur, issuer };

        let party_low = party < issuer;
        let (lo, hi) = if party_low { (party, issuer) } else { (issuer, party) };
        let big = "137330862022.1269";
        let mut state = make_state_with_account(&party, 100_000_000);
        let iss = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(issuer),
            "Balance": "100000000", "Sequence": 1, "OwnerCount": 0,
        });
        state.state_map.insert(keylet::account_root_key(&issuer), serde_json::to_vec(&iss).unwrap()).unwrap();
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
            "Balance": {"currency": hex::encode_upper(cur),
                        "issuer": "0000000000000000000000000000000000000000",
                        "value": if party_low { big.to_string() } else { format!("-{big}") }},
            "LowLimit":  {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "1000000000000"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "1000000000000"},
        });
        let lkey = keylet::ripple_state_key(&party, &issuer, &cur);
        state.state_map.insert(lkey, serde_json::to_vec(&line).unwrap()).unwrap();

        // Spend 0.000001 — 18 significant digits away, so it cannot land.
        let mut sandbox = Sandbox::new(&state);
        line_adjust(&mut sandbox, &party, &leg, (1_000_000_000_000_000, -21), false);
        let mods = sandbox.into_modifications();
        assert!(
            !mods.contains_key(&lkey),
            "a balance that cannot change must not be written at all",
        );

        // Control: a move the balance CAN represent still writes.
        let mut sandbox = Sandbox::new(&state);
        line_adjust(&mut sandbox, &party, &leg, (1_000_000_000_000_000, -12), false);
        let mods = sandbox.into_modifications();
        assert!(mods.contains_key(&lkey), "a representable move still writes");
    }

    /// fixCleanup3_4_0 (RippleStateHelpers.cpp:592): a pseudo-account's
    /// unauthorized line under a RequireAuth issuer is implicitly authorized,
    /// through every door the engine asks it by (Finding 420).
    #[test]
    fn require_auth_admits_a_pseudo_account_under_fixcleanup340() {
        let pool = [0x11u8; 20];
        let issuer = [0x22u8; 20];
        let mut state = make_state_with_account(&pool, 100_000_000);
        let ikey = keylet::account_root_key(&issuer);
        let iss = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(issuer), "Balance": "100000000",
            "Sequence": 1, "OwnerCount": 0, "Flags": 0x0004_0000u64,
        });
        state.state_map.insert(ikey, serde_json::to_vec(&iss).unwrap()).unwrap();
        let cur = amount_currency20(&serde_json::json!({"currency": "USD", "issuer": hex::encode(issuer), "value": "1"})).unwrap();
        let (lo, hi) = if pool < issuer { (pool, issuer) } else { (issuer, pool) };
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0u64,
            "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000", "value": "0"},
            "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "0"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "0"},
        });
        state.state_map.insert(keylet::ripple_state_key(&pool, &issuer, &cur), serde_json::to_vec(&line).unwrap()).unwrap();
        let leg = Leg { xrp: false, cur, issuer };
        // Finding 420: the book walk asks the same question through two more
        // doors — the model's `require_auth_known` (an AMM pool, amm_swap.rs)
        // and the port's `is_authorized` (BookStep.cpp:768, book_step.rs) —
        // and both must answer as `requireAuth` does at every stage.
        let asset = crate::flow::steps::Asset::iou(cur, issuer);
        let all = |sb: &Sandbox| {
            (require_auth_ter(sb, &leg, &pool, false), require_auth_known(sb, &leg, &pool), crate::flow::view::is_authorized(sb, &asset, &pool))
        };
        let mut sb = Sandbox::new(&state);
        assert_eq!(all(&sb), (Some(TxResult::NoAuth), Some(false), false), "an ordinary account needs the auth bit");
        let pkey = keylet::account_root_key(&pool);
        let mut p: serde_json::Value = serde_json::from_slice(&sb.read(&pkey).unwrap()).unwrap();
        p["AMMID"] = serde_json::Value::String("11".repeat(32));
        sb.write(pkey, serde_json::to_vec(&p).unwrap());
        assert_eq!(all(&sb), (Some(TxResult::NoAuth), Some(false), false), "so does a pseudo-account pre-amendment");
        let am = serde_json::json!({
            "LedgerEntryType": "Amendments", "Flags": 0,
            "Amendments": [crate::ledger::amendments::FIX_CLEANUP_3_4_0],
        });
        sb.write(keylet::amendments_key(), serde_json::to_vec(&am).unwrap());
        assert_eq!(all(&sb), (Some(TxResult::Success), Some(true), true), "implicitly authorized under fixCleanup3_4_0");
        // the exemption is the pseudo-account's alone: an ordinary account
        // under the amendment still needs the bit
        let other = [0x33u8; 20];
        let okey = keylet::account_root_key(&other);
        let o = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(other), "Balance": "100000000",
            "Sequence": 1, "OwnerCount": 0, "Flags": 0u64,
        });
        sb.write(okey, serde_json::to_vec(&o).unwrap());
        let (lo, hi) = if other < issuer { (other, issuer) } else { (issuer, other) };
        let oline = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0u64,
            "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000000", "value": "0"},
            "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(lo), "value": "0"},
            "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(hi), "value": "0"},
        });
        sb.write(keylet::ripple_state_key(&other, &issuer, &cur), serde_json::to_vec(&oline).unwrap());
        assert_eq!(require_auth_known(&sb, &leg, &other), Some(false));
        assert!(!crate::flow::view::is_authorized(&sb, &asset, &other));
    }

}
