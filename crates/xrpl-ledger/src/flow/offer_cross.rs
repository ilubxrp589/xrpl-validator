//! rippled `CreateOffer::flowCross` (`CreateOffer.cpp`): an OfferCreate
//! crosses the books by running the payment flow from the taker to
//! itself — `deliver` = TakerPays (a sell delivers "the largest possible
//! amount"), `sendMax` = TakerGets grossed up by its issuer's transfer
//! rate and capped at what the taker holds, `limitQuality` =
//! `Quality{takerAmount.out, sendMax}` (one notch stricter under
//! tfPassive), the XRP bridge as the one explicit path when both sides are
//! IOUs, default path on, owner pays the transfer fee, partial unless
//! tfFillOrKill. `result.removableOffers` are deleted in the view (and the
//! cancel view) whatever the result; the rest of the offer (`afterCross`)
//! is re-derived from what the flow actually moved.
use super::amounts::{EitherAmount, IouAmount, Unit};
use super::offer_stream::{over, times};
use super::pay_steps::PathElement;
use super::payment_flow::{flow, StAmountJson};
use super::payment_sandbox::PaymentSandbox;
use super::quality_function::Quality;
use super::st_amount::{div_round_strict, mul_round, StAmount};
use super::steps::{Asset, OfferCrossing};
use super::tokens;
use super::view::{account_holds_iou, asset_rate, xrp_liquid, AuthHandling, FreezeHandling, QUALITY_ONE};
use crate::ledger::sandbox::Sandbox;
use crate::ledger::transactor::TxResult;
use xrpl_core::types::Hash256;

/// What the transactor gets back: the TER, the offer that remains
/// (`afterCross`: in = TakerGets, out = TakerPays), what the flow moved,
/// and the offers the flow removed (already deleted in `sandbox`; the
/// kill path re-deletes them after its snapshot restore).
pub struct CrossResult {
    pub ter: TxResult,
    pub after_in: EitherAmount,
    pub after_out: EitherAmount,
    pub actual_in: EitherAmount,
    pub actual_out: EitherAmount,
    pub removed: Vec<Hash256>,
}

/// `accountFunds(psb, account, takerAmount.in, fhZERO_IF_FROZEN)`: the
/// issuer of an IOU has unlimited funds; XRP is `xrpLiquid`.
fn account_funds(ps: &PaymentSandbox, account: &[u8; 20], asset: &Asset, amount: EitherAmount) -> EitherAmount {
    match amount {
        EitherAmount::Xrp(_) => EitherAmount::Xrp(xrp_liquid(ps, account, 0)),
        EitherAmount::Mpt(_) => {
            let id = asset.token_id().unwrap_or([0; 24]);
            EitherAmount::Mpt(tokens::funds(ps, account, &id, FreezeHandling::ZeroIfFrozen, AuthHandling::ZeroIfUnauthorized, false))
        }
        EitherAmount::Iou(_) => {
            if asset.issuer == Some(*account) {
                // `STAmount{issue, cMaxValue, cMaxOffset}`.
                EitherAmount::Iou(IouAmount { negative: false, mantissa: 9_999_999_999_999_999, exponent: 80 })
            } else {
                EitherAmount::Iou(account_holds_iou(ps, account, asset, FreezeHandling::ZeroIfFrozen, AuthHandling::IgnoreAuth))
            }
        }
    }
}

/// `Quality{out, in}` = in / out.
fn quality(out: EitherAmount, input: EitherAmount) -> Option<Quality> {
    EitherAmount::rate(input, out).map(Quality)
}

/// `Quality::rate() == beast::kZero`: `amountFromQuality` of a value whose
/// mantissa bits are zero (getRate's 0, "not representable").
fn rate_is_zero(q: Quality) -> bool {
    q.0 & 0x00FF_FFFF_FFFF_FFFF == 0
}

/// What flowCross computes between the funds check and `flow()`: the
/// gateway's transfer rate on what the taker gives, `sendMax` (before the
/// clamp to the balance) and the crossing's limit quality. None when it
/// throws — the exception reaches flowCross's `catch` and the crossing is
/// `{tecINTERNAL, takerAmount}` (3.4.1 OfferCreate.cpp:577-581).
///
/// - G1 (mainnet today; 3.4.1 :411-414, 3.5.0 :445-452 and :475-476 without
///   the amendment): `multiplyRound(takerAmount.in, gatewayXferRate, …,
///   true)` of an IOU TakerGets near the top of the range (9e95 at a 0.2%
///   fee) is past kMaxOffset and throws. It used to fall back to the ungrossed
///   TakerGets and keep crossing.
/// - P4 (fixCleanup3_5_0, 3.5.0 :453-506, commit 2e915e047): that overflow is
///   caught — sendMax is the starting balance (the taker can't send more
///   anyway), and the threshold is the taker's own price composed with the fee
///   rate, as BookStep composes an offer's, or the taker's own price when that
///   composition overflows too or the own price is not representable.
/// - The threshold is `Quality{out, in}` = getRate, which is 0 for a ratio the
///   STAmount range can't hold (3.4.1 STAmount.cpp:422-443) — the best quality
///   there is, which admits no offer. It used to be refused as Malformed.
/// - P5 (3.5.0 :513-519): tfPassive's `++threshold` on that zero wraps to
///   0xFFFF…FFFF, the worst quality, which admits every offer (3.4.1
///   Quality.cpp:22-27: `--value_`, an assert only). Under fixCleanup3_5_0 a
///   zero threshold is not incremented.
#[allow(clippy::too_many_arguments)]
pub(crate) fn cross_prelude(ps: &PaymentSandbox, fix350: bool, account: &[u8; 20], asset_in: &Asset, taker_in: EitherAmount, taker_out: EitherAmount, in_start_balance: EitherAmount, tf_passive: bool) -> Option<(u32, EitherAmount, Quality)> {
    // The gateway's transfer rate on what the taker gives, unless the
    // taker is its issuer.
    let mut gateway_rate = QUALITY_ONE;
    let mut send_max = taker_in;
    // "the threshold is computed from the grossed-up input" (3.5.0 :436-438).
    let mut threshold_in = send_max;
    // Set when the grossed-up input is not representable (P4).
    let mut fee_adjusted_threshold: Option<Quality> = None;
    if let (false, Some(iss)) = (taker_in.is_xrp(), asset_in.issuer) {
        if *account != iss {
            gateway_rate = asset_rate(ps.sandbox(), asset_in);
            if gateway_rate != QUALITY_ONE {
                // `multiplyRound(takerAmount.in, rate, issue, true)`.
                let rate_st = StAmount::iou(false, gateway_rate as u64, -9);
                match times(taker_in, &rate_st, taker_in.unit(), true, mul_round) {
                    Ok(v) => {
                        send_max = v;
                        threshold_in = send_max;
                    }
                    // What a token would cost with its fee is more than there can be of it: by the price alone.
                    Err(super::st_amount::StError::Overflow) if taker_in.is_mpt() => {
                        send_max = in_start_balance;
                        let plain = EitherAmount::Iou(IouAmount::from_me(false, taker_in.mantissa_exp()));
                        threshold_in = times(plain, &rate_st, Unit::Iou, true, mul_round).ok()?;
                    }
                    // `catch (std::overflow_error const&)` — 3.5.0 :453; the
                    // legacy rethrow at :475-476 (G1).
                    Err(e) => {
                        if !fix350 || e != super::st_amount::StError::Overflow {
                            return None;
                        }
                        send_max = in_start_balance;
                        // :488-503: `composedQuality(feeQ, ownQuality)`, feeQ =
                        // `getRate(STAmount(QUALITY_ONE), STAmount(rate))`.
                        fee_adjusted_threshold = quality(taker_out, taker_in).and_then(|own| {
                            let fee_q = quality(EitherAmount::Xrp(QUALITY_ONE as i128), EitherAmount::Xrp(gateway_rate as i128))?;
                            super::book_step::try_composed_quality(fee_q, own).ok()
                        });
                    }
                }
            }
        }
    }
    // :508-510.
    let mut threshold = fee_adjusted_threshold.unwrap_or_else(|| quality(taker_out, threshold_in).unwrap_or(Quality(0)));
    if tf_passive && !(fix350 && rate_is_zero(threshold)) {
        // `++threshold`: one notch better (a smaller encoded value) — and
        // from zero, around to the worst.
        threshold = Quality(threshold.0.wrapping_sub(1));
    }
    Some((gateway_rate, send_max, threshold))
}

/// For a caller that does not run the flow because the strand builder would
/// refuse it (`tx::offer`'s NoRipple / freeze refusals): whether flowCross
/// would already have ended tecINTERNAL before `flow()` (G1) — rippled grosses
/// sendMax up before it builds a strand. A taker with no funds is
/// tecUNFUNDED_OFFER first, not this.
#[allow(clippy::too_many_arguments)]
pub fn throws_before_flow(sandbox: &mut Sandbox, account: &[u8; 20], asset_in: Asset, taker_in: EitherAmount, taker_out: EitherAmount, flags: u64) -> bool {
    let ps = PaymentSandbox::new(sandbox);
    let fix350 = crate::ledger::amendments::fix_cleanup_3_5_0_released(ps.sandbox());
    let in_start_balance = account_funds(&ps, account, &asset_in, taker_in);
    in_start_balance.signum() > 0 && cross_prelude(&ps, fix350, account, &asset_in, taker_in, taker_out, in_start_balance, flags & 0x0001_0000 != 0).is_none()
}

/// flowCross's first test (3.4.1 OfferCreate.cpp:388-409): the taker's
/// `accountFunds(psb, TakerGets, ZeroIfFrozen)` is not positive —
/// `{tecUNFUNDED_OFFER, takerAmount}`, before the gross-up and before `flow()`
/// builds a strand. For a caller that may not run [`flow_cross`] (a refused
/// strand) and must answer it first.
pub fn taker_unfunded(sandbox: &mut Sandbox, account: &[u8; 20], asset_in: Asset, taker_in: EitherAmount) -> bool {
    let ps = PaymentSandbox::new(sandbox);
    account_funds(&ps, account, &asset_in, taker_in).signum() <= 0
}

/// `CreateOffer::flowCross(psb, psbCancel, takerAmount, domainID)`.
/// `taker_in` is TakerGets, `taker_out` is TakerPays.
#[allow(clippy::too_many_arguments)]
pub fn flow_cross(sandbox: &mut Sandbox, account: &[u8; 20], asset_in: Asset, taker_in: EitherAmount, asset_out: Asset, taker_out: EitherAmount, flags: u64, domain: Option<Hash256>) -> CrossResult {
    let mut ps = PaymentSandbox::new(sandbox);
    let fix350 = crate::ledger::amendments::fix_cleanup_3_5_0_released(ps.sandbox());
    let unchanged = |ter: TxResult| CrossResult { ter, after_in: taker_in, after_out: taker_out, actual_in: EitherAmount::zero(taker_in.unit()), actual_out: EitherAmount::zero(taker_out.unit()), removed: Vec::new() };
    let in_start_balance = account_funds(&ps, account, &asset_in, taker_in);
    // An issuer of the token it gives is never without.
    let own_token = asset_in.mpt.is_some() && asset_in.issuer == Some(*account);
    if !own_token && in_start_balance.signum() <= 0 {
        return unchanged(TxResult::UnfundedOffer);
    }
    let tf_passive = flags & 0x0001_0000 != 0;
    let tf_sell = flags & 0x0008_0000 != 0;
    // AlphaNet's tfAllOrNone crosses whole or not at all as well, and then rests.
    let tf_fill_or_kill = flags & (0x0004_0000 | 0x0020_0000) != 0;
    let Some((gateway_rate, mut send_max, threshold)) = cross_prelude(&ps, fix350, account, &asset_in, taker_in, taker_out, in_start_balance, tf_passive) else {
        return unchanged(TxResult::TecInternal);
    };
    if send_max.gt(&in_start_balance) {
        send_max = in_start_balance;
    }
    // The XRP bridge as the one explicit path for an IOU/IOU crossing.
    let mut paths: Vec<Vec<PathElement>> = Vec::new();
    if !taker_in.is_xrp() && !taker_out.is_xrp() {
        paths.push(vec![PathElement::offer(Some([0u8; 20]), None)]);
    }
    let mut deliver = taker_out;
    let offer_crossing = if tf_sell {
        deliver = match taker_out {
            EitherAmount::Xrp(_) => EitherAmount::Xrp(100_000_000_000_000_000),
            EitherAmount::Mpt(_) => EitherAmount::Mpt(i64::MAX as i128 / 2),
            EitherAmount::Iou(_) => EitherAmount::Iou(IouAmount { negative: false, mantissa: 9_999_999_999_999_999 / 2, exponent: 80 }),
        };
        OfferCrossing::Sell
    } else {
        OfferCrossing::Yes
    };
    let deliver_j = StAmountJson { asset: asset_out, amount: deliver };
    let send_max_j = StAmountJson { asset: asset_in, amount: send_max };
    let result = flow(&mut ps, &deliver_j, *account, *account, &paths, true, !tf_fill_or_kill, true, offer_crossing, Some(threshold), Some(&send_max_j), domain);
    // The flow threw: `catch (std::exception)` → `{tecINTERNAL, takerAmount}`
    // (3.4.1 OfferCreate.cpp:577-581), before any removal below.
    if result.ter == TxResult::TecInternal {
        return unchanged(TxResult::TecInternal);
    }
    // `for toRemove in result.removableOffers: offerDelete(psb, …)` and in
    // psbCancel — on failure only: `finishFlow` (Flow.cpp:22-41) hands
    // `removableOffers` out only when the flow failed; on success the flow
    // already deleted them in its own view, which is applied to psb, and
    // psbCancel never sees them. So a crossing that succeeds and is then
    // killed (tfFillOrKill whose sell leaves a remainder, tfImmediateOrCancel
    // that moved nothing) keeps those offers in the ledger. The caller's kill
    // path re-deletes `removed` after its snapshot restore; on success it used
    // to get the flow's dead offers too.
    let removed: Vec<Hash256> = if result.ter == TxResult::Success { Vec::new() } else { result.removable_offers.iter().map(|k| Hash256(*k)).collect() };
    for k in &removed {
        super::offer_stream::offer_delete(&mut ps, k);
    }
    let mut after_in = taker_in;
    let mut after_out = taker_out;
    if result.ter == TxResult::Success {
        // Still inside flowCross's `try` (3.4.1 OfferCreate.cpp:497-573): an
        // STAmount operation that throws here — an own price that is not
        // representable gives rate 0, and a sell's `divRoundStrict` by it is
        // "division by zero"; a near-max amount re-scaled past the range — is
        // `{tecINTERNAL, takerAmount}` too (:577-581). It used to keep the
        // amounts it had.
        let ((ai, ao), thrown) = super::exception::catching(|| {
            let (mut after_in, mut after_out) = (after_in, after_out);
            let taker_in_balance = account_funds(&ps, account, &asset_in, taker_in);
            if !own_token && taker_in_balance.signum() <= 0 {
                after_in = EitherAmount::zero(taker_in.unit());
                after_out = EitherAmount::zero(taker_out.unit());
            } else {
                // `STAmount const rate{Quality{takerAmount.out, takerAmount.in}.rate()}`
                let q = quality(taker_out, taker_in).unwrap_or(Quality(0));
                let rate = super::st_amount::rate_amount(q.0);
                let threw = |e: super::st_amount::StError, keep: EitherAmount| {
                    super::exception::throw_st(e);
                    keep
                };
                if tf_sell {
                    let mut non_gateway_in = result.input;
                    if gateway_rate != QUALITY_ONE {
                        // `divideRound(actualAmountIn, gatewayXferRate, issue, true)`
                        let rate_st = StAmount::iou(false, gateway_rate as u64, -9);
                        non_gateway_in = over(result.input, &rate_st, result.input.unit(), true, super::st_amount::div_round).unwrap_or_else(|e| threw(e, result.input));
                    }
                    after_in = after_in.sub(non_gateway_in);
                    if after_in.signum() < 0 {
                        after_in = EitherAmount::zero(taker_in.unit());
                    }
                    // fixReducedOffersV1: `divRoundStrict(afterCross.in, rate, out issue, false)`.
                    after_out = over(after_in, &rate, taker_out.unit(), false, div_round_strict).unwrap_or_else(|e| threw(e, after_out));
                } else {
                    after_out = after_out.sub(result.out);
                    if after_out.signum() < 0 {
                        after_out = EitherAmount::zero(taker_out.unit());
                    }
                    after_in = times(after_out, &rate, taker_in.unit(), true, mul_round).unwrap_or_else(|e| threw(e, after_in));
                }
            }
            (after_in, after_out)
        });
        if thrown.is_some() {
            return unchanged(TxResult::TecInternal);
        }
        (after_in, after_out) = (ai, ao);
    }
    CrossResult { ter: result.ter, after_in, after_out, actual_in: result.input, actual_out: result.out, removed }
}
