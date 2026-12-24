//! rippled `Flow.cpp` (`flow()`), `RippleCalc::rippleCalculate` and the
//! flow half of `Payment::doApply`: the entry the Payment transactor
//! takes for every "ripple" payment — paths, a SendMax, or a non-XRP
//! Amount — under `XRPL_FLOW_ENGINE=port`.
//!
//! Inputs as rippled derives them (Payment.cpp): `maxSourceAmount` is the
//! SendMax, or the Amount re-issued by the sender for an IOU;
//! `limitQuality` is `Quality{Amounts(maxSourceAmount, dstAmount)}` when
//! tfLimitQuality is set and the max is positive; partial payment from
//! tfPartialPayment; default paths unless tfNoRippleDirect; the flow
//! then runs in a PaymentSandbox over the transactor's sandbox, applied
//! on tesSUCCESS (a partial delivery below DeliverMin is
//! tecPATH_PARTIAL) and discarded otherwise — any ter from the flow is
//! tecPATH_DRY in a closed ledger.
use std::cell::RefCell;
use std::rc::Rc;

use super::amm::{AmmContext, SharedAmmContext};
use super::amounts::{EitherAmount, IouAmount};
use super::pay_steps::{to_strands, PathElement, StrandInputs};
use super::payment_sandbox::PaymentSandbox;
use super::quality_function::Quality;
use super::steps::{Asset, OfferCrossing};
use super::strand_flow::{flow_strands, FlowResult};
use crate::ledger::sandbox::Sandbox;
use crate::ledger::transactor::{TxFields, TxResult};
use crate::tx::offer::{decode20, Me};
use xrpl_core::types::Hash256;

/// `XRPL_FLOW_ENGINE=port` selects this engine for a transaction.
///
/// At Number's Large330 scale (SingleAssetVault or LendingProtocol enabled)
/// this engine is selected whatever the variable says: it takes its
/// arithmetic from `tx::number` and the AMM formulas that follow the scale,
/// while the model engine in `tx::offer` / `tx::payment` is calibrated at
/// sixteen digits and has not been audited for nineteen.
pub fn port_enabled() -> bool {
    #[cfg(test)]
    if PORT.with(std::cell::Cell::get) {
        return true;
    }
    crate::tx::number::mantissa_scale() != crate::tx::number::MantissaScale::Small
        || std::env::var("XRPL_FLOW_ENGINE").map(|v| v == "port").unwrap_or(false)
}

#[cfg(test)]
thread_local! {
    static PORT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` with this engine at sixteen digits, as the live validator runs it.
#[cfg(test)]
pub(crate) fn with_port<R>(f: impl FnOnce() -> R) -> R {
    PORT.with(|p| p.set(true));
    let r = f();
    PORT.with(|p| p.set(false));
    r
}

/// An amount from a transaction field: XRP drops or an IOU with its asset.
#[derive(Clone, Copy, Debug)]
pub struct StAmountJson {
    pub asset: Asset,
    pub amount: EitherAmount,
}

pub fn amount_from_json(v: &serde_json::Value) -> Option<StAmountJson> {
    if let Some(s) = v.as_str() {
        let d: i128 = s.parse().ok()?;
        return Some(StAmountJson { asset: Asset::XRP, amount: EitherAmount::Xrp(d) });
    }
    if v.get("mpt_issuance_id").is_some() {
        let (id, value) = crate::tx::mpt::parse_mpt_amount(v)?;
        return Some(StAmountJson { asset: Asset::token(&id), amount: EitherAmount::Mpt(value as i128) });
    }
    let cur = v.get("currency").and_then(|c| c.as_str())?;
    let currency = crate::tx::offer::currency20(cur)?;
    let issuer = v.get("issuer").and_then(|i| i.as_str()).and_then(decode20)?;
    let (neg, me): (bool, Me) = crate::tx::offer::signed_value(v);
    Some(StAmountJson { asset: Asset::iou(currency, issuer), amount: EitherAmount::Iou(IouAmount::from_me(neg && me.0 > 0, me)) })
}

/// `getMaxSourceAmount(account, dstAmount, sendMax)`.
fn max_source_amount(account: &[u8; 20], dst: &StAmountJson, send_max: Option<&StAmountJson>) -> StAmountJson {
    if let Some(sm) = send_max {
        return *sm;
    }
    if dst.asset.is_xrp() || dst.asset.mpt.is_some() {
        return *dst;
    }
    StAmountJson { asset: Asset::iou(dst.asset.currency, *account), amount: dst.amount }
}

/// `Quality{Amounts(in, out)}` = `getRate(out, in)`.
fn quality_of(input: EitherAmount, out: EitherAmount) -> Option<Quality> {
    EitherAmount::rate(input, out).map(Quality)
}

/// `flow(sb, deliver, src, dst, paths, defaultPaths, partialPayment,
/// ownerPaysTransferFee, offerCrossing, limitQuality, sendMax, domainID)`
/// — Flow.cpp. Returns the result; on success the flow's writes are in
/// `ps`'s live view already (the flow's own view is applied onto it).
/// What it throws is caught, as a payment and an offer do: tecINTERNAL.
#[allow(clippy::too_many_arguments)]
pub fn flow(
    ps: &mut PaymentSandbox,
    deliver: &StAmountJson,
    src: [u8; 20],
    dst: [u8; 20],
    paths: &[Vec<PathElement>],
    default_paths: bool,
    partial_payment: bool,
    owner_pays_transfer_fee: bool,
    offer_crossing: OfferCrossing,
    limit_quality: Option<Quality>,
    send_max: Option<&StAmountJson>,
    domain: Option<Hash256>,
) -> FlowResult {
    flow_thrown_as(TxResult::TecInternal, ps, deliver, src, dst, paths, default_paths, partial_payment, owner_pays_transfer_fee, offer_crossing, limit_quality, send_max, domain)
}

/// [`flow`] with the code that a throw comes to at the caller's: tecINTERNAL where it is caught, tefEXCEPTION where it is not (CheckCash).
#[allow(clippy::too_many_arguments)]
pub fn flow_thrown_as(
    thrown: TxResult,
    ps: &mut PaymentSandbox,
    deliver: &StAmountJson,
    src: [u8; 20],
    dst: [u8; 20],
    paths: &[Vec<PathElement>],
    default_paths: bool,
    partial_payment: bool,
    owner_pays_transfer_fee: bool,
    offer_crossing: OfferCrossing,
    limit_quality: Option<Quality>,
    send_max: Option<&StAmountJson>,
    domain: Option<Hash256>,
) -> FlowResult {
    let src_issue: Asset = match send_max {
        Some(sm) => sm.asset,
        None => {
            if deliver.asset.mpt.is_some() {
                deliver.asset
            } else if !deliver.asset.is_xrp() {
                Asset::iou(deliver.asset.currency, src)
            } else {
                Asset::XRP
            }
        }
    };
    let amm_ctx: SharedAmmContext = Rc::new(RefCell::new(AmmContext::new(src, false)));
    let inputs = StrandInputs {
        src,
        dst,
        deliver: deliver.asset,
        limit_quality,
        send_max_issue: send_max.map(|s| s.asset),
        owner_pays_transfer_fee,
        offer_crossing,
        amm_ctx: &amm_ctx,
        domain,
    };
    let mut strands = match to_strands(ps, &inputs, paths, default_paths) {
        Ok(s) => s,
        Err(t) => {
            return FlowResult { input: EitherAmount::zero(src_issue.unit()), out: EitherAmount::zero(deliver.asset.unit()), removable_offers: Default::default(), ter: t };
        }
    };
    amm_ctx.borrow_mut().set_multi_path(strands.len() > 1);
    // The flow's own view: a layer over the caller's, applied on success.
    ps.push();
    // After a throw anywhere in the flow nothing is applied and no offer
    // removed (3.4.1 RippleCalc.cpp:95-103, OfferCreate.cpp:577-581).
    let guard = super::exception::FlowGuard::enter(crate::ledger::amendments::fix_cleanup_3_5_0(ps.sandbox()));
    let mut r = flow_strands(ps, &mut strands, deliver.amount, partial_payment, offer_crossing, limit_quality, send_max.map(|s| s.amount), &amm_ctx);
    if super::exception::thrown() {
        r = FlowResult { input: EitherAmount::zero(src_issue.unit()), out: EitherAmount::zero(deliver.asset.unit()), removable_offers: Default::default(), ter: thrown };
    }
    drop(guard);
    if r.ter == TxResult::Success {
        ps.apply_to_parent();
    } else {
        ps.discard();
    }
    r
}

/// An amount spelled like `like` (its currency and issuer) carrying `out`'s value: what the flow delivered.
pub fn delivered_json(like: &serde_json::Value, out: &EitherAmount) -> serde_json::Value {
    match out {
        EitherAmount::Xrp(d) => serde_json::Value::String(d.to_string()),
        EitherAmount::Mpt(d) => {
            let mut a = like.clone();
            a["value"] = serde_json::Value::String(d.to_string());
            a
        }
        EitherAmount::Iou(v) => {
            let mut a = like.clone();
            if a.is_object() {
                a["value"] = serde_json::Value::String(v.to_decimal_string());
            }
            a
        }
    }
}

/// `RippleCalc::rippleCalculate` + the flow half of `Payment::doApply`.
/// Returns the TER and, on success, delivers into `sandbox`.
pub fn apply_ripple_payment(tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
    let Some(dst_amount) = tx.fields.get("Amount").and_then(amount_from_json) else { return TxResult::Malformed };
    let send_max = tx.fields.get("SendMax").and_then(amount_from_json);
    let deliver_min = tx.fields.get("DeliverMin").and_then(amount_from_json);
    let Some(dst) = tx.fields.get("Destination").and_then(|v| v.as_str()).and_then(decode20) else { return TxResult::Malformed };
    let flags = tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);
    let partial = flags & 0x0002_0000 != 0;
    let limit_quality_flag = flags & 0x0004_0000 != 0;
    let default_paths = flags & 0x0001_0000 == 0;
    let max_source = max_source_amount(&tx.account, &dst_amount, send_max.as_ref());
    let paths: Vec<Vec<PathElement>> = tx
        .fields
        .get("Paths")
        .and_then(|p| p.as_array())
        .map(|ps| ps.iter().map(|p| p.as_array().map(|els| els.iter().filter_map(PathElement::from_json).collect()).unwrap_or_default()).collect())
        .unwrap_or_default();
    let domain = tx.fields.get("DomainID").and_then(|v| v.as_str()).and_then(|s| hex::decode(s).ok()).and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok()).map(Hash256);
    // rippleCalculate's inputs.
    // Finding 304: `Quality{Amounts{maxSourceAmount, dstAmount}}` = getRate,
    // which files rate 0 for a ratio the STAmount range cannot hold (a
    // deliver-max Amount against a small SendMax) — and Quality(0) is the
    // BEST quality: every strand falls short, "Path rejected by
    // limitQuality", tecPATH_DRY. An unencodable ratio used to read as no
    // limit here.
    let limit_quality = if limit_quality_flag && max_source.amount.signum() > 0 { Some(quality_of(max_source.amount, dst_amount.amount).unwrap_or(Quality(0))) } else { None };
    // sendMax: the max unless it is the Amount re-issued by the sender
    // (then no SendMax at all).
    let flow_send_max = {
        let same_as_dst = max_source.asset.currency == dst_amount.asset.currency && max_source.asset.issuer == Some(tx.account) && send_max.is_none();
        if max_source.amount.signum() >= 0 || !same_as_dst { Some(max_source) } else { None }
    };
    let mut ps = PaymentSandbox::new(sandbox);
    let r = flow(&mut ps, &dst_amount, tx.account, dst, &paths, default_paths, partial, false, OfferCrossing::No, limit_quality, flow_send_max.as_ref(), domain);
    let mut ter = r.ter;
    if ter == TxResult::Success && r.out != dst_amount.amount {
        if let Some(dm) = deliver_min {
            if r.out.lt(&dm.amount) {
                ter = TxResult::PathPartial;
            }
        }
        // `ctx_.deliver(actualAmountOut)` (Payment.cpp:664): the metadata's DeliveredAmount.
        if ter == TxResult::Success {
            if let Some(amount) = tx.fields.get("Amount") {
                crate::tx::deliver(delivered_json(amount, &r.out));
            }
        }
    }
    // A ter (retry) from the flow is tecPATH_DRY once the ledger closes
    // (Payment.cpp `isTerRetry`). A tec stays: fixCleanup3_5_0's LPToken
    // authorization fails a DirectStep with tecNO_LINE / tecNO_AUTH
    // (DirectStep.cpp:906-922), and those are the payment's result.
    if matches!(ter, TxResult::TerNoLine | TxResult::NoRipple | TxResult::NoAccount | TxResult::TerNoAuth | TxResult::TerLocked) {
        ter = TxResult::PathDry;
    }
    ter
}
