//! rippled `StrandFlow.h`: `flow()` over one strand (the reverse pass
//! from the last step, the limiting step re-executed, the forward pass
//! from it), `qualityUpperBound(strand)`, `limitOut`, `ActiveStrands`
//! (featureFlowSortStrands: best bound first, one strand flowed per
//! iteration), and `flow()` over all strands with the limitQuality judge,
//! the Fibonacci-iteration AMM context, savedIns/savedOuts summed
//! ascending, and the tfFillOrKill / partial-payment verdicts.
//!
//! Every strand runs inside its own PaymentSandbox layer (`sb.push()`):
//! the layer's opening snapshot is the "all funds" view its OfferStreams
//! judge "found unfunded" against, and the layer is applied to the flow's
//! view only when the strand wins the iteration (`best->sb.apply(sb)`),
//! discarded otherwise — with `ofrsToRm` kept either way ("rm bad offers
//! even if the strand fails").
use super::amm::{AmmContext, SharedAmmContext};
use super::amounts::{EitherAmount, Unit};
use super::offer_stream::offer_delete;
use super::payment_sandbox::PaymentSandbox;
use super::quality_function::{Quality, QualityFunction};
use super::steps::{check_near, DebtDirection, FlowError, OffersToRemove, OfferCrossing, Step, Strand, StrandDirection};
use crate::ledger::transactor::TxResult;
use xrpl_core::types::Hash256;

/// `StrandResult`.
pub struct StrandResult {
    pub success: bool,
    pub input: EitherAmount,
    pub out: EitherAmount,
    pub ofrs_to_rm: OffersToRemove,
    pub ofrs_used: u32,
    pub inactive: bool,
}

/// `isDirectXrpToXrp`: a one-step strand from XRP to XRP.
fn is_direct_xrp_to_xrp(strand: &Strand, in_unit: Unit, out_unit: Unit) -> bool {
    (in_unit, out_unit) == (Unit::Xrp, Unit::Xrp) && strand.len() == 1
}

fn is_zero(a: &EitherAmount) -> bool {
    a.is_zero() || a.signum() < 0
}

/// Step `i` of the strand, about to run in this direction, after a look at the one before it.
fn next_up<'s>(sb: &PaymentSandbox, strand: &'s mut Strand, i: usize, dir: StrandDirection) -> &'s mut dyn Step {
    let (before, rest) = strand.split_at_mut(i);
    if let Some(prev) = before.last() {
        rest[0].look_back(sb, prev.as_ref(), dir);
    }
    rest[0].as_mut()
}

/// `flow(baseView, strand, maxIn, out)`: runs the strand inside a pushed
/// layer of `sb`. On success the layer is LEFT OPEN for the caller to
/// apply or discard; on failure it is discarded here.
pub fn flow_strand(sb: &mut PaymentSandbox, strand: &mut Strand, max_in: Option<EitherAmount>, out: EitherAmount, in_unit: Unit, out_unit: Unit) -> StrandResult {
    let mut ofrs_to_rm = OffersToRemove::new();
    // `StrandResult(strand, ofrsToRm)`, the failure constructor. 3.5.0
    // (StrandFlow.h:85-96, 7307ec804) reports the steps' `inactive()` here too,
    // "so that a strand which hit a step's offer limit without filling is not
    // run again"; 3.4.1 left it false. Only fixCleanup3_5_0's re-rank test in
    // `flow_strands` reads a failed strand's flag, so this changes nothing
    // without the amendment.
    let fail = |strand: &Strand, ofrs_to_rm: OffersToRemove| StrandResult {
        success: false,
        input: EitherAmount::zero(in_unit),
        out: EitherAmount::zero(out_unit),
        ofrs_to_rm,
        ofrs_used: super::steps::offers_used(strand),
        inactive: strand.iter().any(|st| st.inactive()),
    };
    if strand.is_empty() {
        return fail(strand, ofrs_to_rm);
    }
    if is_direct_xrp_to_xrp(strand, in_unit, out_unit) {
        return fail(strand, ofrs_to_rm);
    }
    let s = strand.len();
    let mut limiting_step = s;
    sb.push();
    let mut limit_step_out = EitherAmount::zero(out_unit);
    // Reverse pass.
    {
        let mut step_out = out;
        let mut i = s;
        while i > 0 {
            i -= 1;
            let r = match next_up(sb, strand, i, StrandDirection::Reverse).rev(sb, &mut ofrs_to_rm, &step_out) {
                Ok(r) => r,
                Err(e) => {
                    if std::env::var("XRPL_FLOW_TRACE").is_ok() {
                        eprintln!("FLOW rev step {i} error {:?}", e.0);
                    }
                    sb.discard();
                    return fail(strand, ofrs_to_rm);
                }
            };
            if std::env::var("XRPL_FLOW_TRACE").is_ok() {
                eprintln!("FLOW rev step {i} ({}) out_req={} -> in={} out={}", strand[i].log_string().split(':').next().unwrap_or(""), step_out, r.0, r.1);
            }
            if is_zero(&r.1) {
                // "Strand found dry in rev"
                if std::env::var("XRPL_FLOW_TRACE").is_ok() {
                    eprintln!("FLOW strand found dry in rev at step {i}");
                }
                sb.discard();
                return fail(strand, ofrs_to_rm);
            }
            let mut r = r;
            if i == 0 && max_in.is_some_and(|m| m.lt(&r.0)) {
                // Limiting — exceeded maxIn: throw out the sandbox, re-run
                // the first step forward at maxIn.
                let m = max_in.expect("checked");
                sb.discard();
                sb.push();
                limiting_step = i;
                r = match next_up(sb, strand, i, StrandDirection::Forward).fwd(sb, &mut ofrs_to_rm, &m) {
                    Ok(r) => r,
                    Err(_) => {
                        sb.discard();
                        return fail(strand, ofrs_to_rm);
                    }
                };
                limit_step_out = r.1;
                if is_zero(&r.1) {
                    sb.discard();
                    return fail(strand, ofrs_to_rm);
                }
                if r.0 != m {
                    sb.discard();
                    return fail(strand, ofrs_to_rm);
                }
            } else if r.1 != step_out {
                // Limiting: throw out the sandbox (and the all-funds view),
                // re-execute this step at what it can give.
                if std::env::var("XRPL_FLOW_TRACE").is_ok() {
                    eprintln!("FLOW step {i} is limiting: re-executing rev at out={}", r.1);
                }
                sb.discard();
                sb.push();
                limiting_step = i;
                step_out = r.1;
                r = match next_up(sb, strand, i, StrandDirection::Reverse).rev(sb, &mut ofrs_to_rm, &step_out) {
                    Ok(r) => r,
                    Err(_) => {
                        sb.discard();
                        return fail(strand, ofrs_to_rm);
                    }
                };
                limit_step_out = r.1;
                if is_zero(&r.1) {
                    if std::env::var("XRPL_FLOW_TRACE").is_ok() {
                        eprintln!("FLOW limiting step {i} found dry");
                    }
                    sb.discard();
                    return fail(strand, ofrs_to_rm);
                }
                if r.1 != step_out {
                    if std::env::var("XRPL_FLOW_TRACE").is_ok() {
                        eprintln!("FLOW re-executed limiting step {i} failed: out={} wanted {}", r.1, step_out);
                    }
                    sb.discard();
                    return fail(strand, ofrs_to_rm);
                }
            }
            // The previous node must produce what this one consumes.
            step_out = r.0;
        }
    }
    // Forward pass from the step after the limiting one.
    {
        let mut step_in = limit_step_out;
        let mut i = limiting_step + 1;
        while i < s {
            let r = match next_up(sb, strand, i, StrandDirection::Forward).fwd(sb, &mut ofrs_to_rm, &step_in) {
                Ok(r) => r,
                Err(e) => {
                    if std::env::var("XRPL_FLOW_TRACE").is_ok() {
                        eprintln!("FLOW fwd step {i} error {:?}", e.0);
                    }
                    sb.discard();
                    return fail(strand, ofrs_to_rm);
                }
            };
            if std::env::var("XRPL_FLOW_TRACE").is_ok() {
                eprintln!("FLOW fwd step {i} ({}) in={} -> in={} out={}", strand[i].log_string().split(':').next().unwrap_or(""), step_in, r.0, r.1);
            }
            if is_zero(&r.1) {
                if std::env::var("XRPL_FLOW_TRACE").is_ok() {
                    eprintln!("FLOW non-limiting step {i} found dry");
                }
                sb.discard();
                return fail(strand, ofrs_to_rm);
            }
            if r.0 != step_in {
                if std::env::var("XRPL_FLOW_TRACE").is_ok() {
                    eprintln!("FLOW re-executed forward pass failed at step {i}: in={} wanted {}", r.0, step_in);
                }
                sb.discard();
                return fail(strand, ofrs_to_rm);
            }
            step_in = r.1;
            i += 1;
        }
    }
    let strand_in = strand.first().and_then(|st| st.cached_in());
    let strand_out = strand.last().and_then(|st| st.cached_out());
    let (Some(strand_in), Some(strand_out)) = (strand_in, strand_out) else {
        sb.discard();
        return fail(strand, ofrs_to_rm);
    };
    let inactive = strand.iter().any(|st| st.inactive());
    StrandResult { success: true, input: strand_in, out: strand_out, ofrs_to_rm, ofrs_used: super::steps::offers_used(strand), inactive }
}

/// `qualityUpperBound(v, strand)`: the composition of every step's bound.
pub fn strand_quality_upper_bound(sb: &PaymentSandbox, strand: &Strand) -> Option<Quality> {
    let mut q = Quality(crate::ledger::keylet::rate_encode_native(1, 0, false, 1, 0, false)?);
    let mut dir = DebtDirection::Issues;
    for step in strand.iter() {
        let (sq, d) = step.quality_upper_bound(sb, dir);
        dir = d;
        q = super::book_step::composed_quality(q, sq?);
    }
    Some(q)
}

/// `limitOut(v, strand, remainingOut, limitQuality)`: with one active
/// strand whose composed quality function is sloped (an AMM), the output
/// that lands exactly on the limit quality, unless within 1e-9 of the
/// remaining out.
pub fn limit_out(sb: &PaymentSandbox, strand: &Strand, remaining_out: EitherAmount, limit_quality: Quality) -> EitherAmount {
    let mut qf: Option<QualityFunction> = None;
    let mut dir = DebtDirection::Issues;
    for step in strand.iter() {
        let (sqf, d) = step.get_quality_func(sb, dir);
        if std::env::var("XRPL_FLOW_TRACE").is_ok() {
            eprintln!("FLOW   qf step {}: prev_dir={:?} -> dir={:?} const={:?} m={:?} b={:?}", step.log_string().split(':').next().unwrap_or(""), dir, d, sqf.as_ref().map(|f| f.is_const()), sqf.as_ref().map(|f| f.m_parts()), sqf.as_ref().map(|f| f.b_parts()));
        }
        dir = d;
        let Some(sqf) = sqf else { return remaining_out };
        match qf.as_mut() {
            None => qf = Some(sqf),
            Some(f) => {
                if f.combine(&sqf).is_err() {
                    return remaining_out;
                }
            }
        }
    }
    let Some(qf) = qf else { return remaining_out };
    if std::env::var("XRPL_FLOW_TRACE").is_ok() {
        eprintln!("FLOW limitOut: composed qf const={} m={:?} b={:?} limit={:x} remaining_out={}", qf.is_const(), qf.m_parts(), qf.b_parts(), limit_quality.0, remaining_out);
    }
    if qf.is_const() {
        return remaining_out;
    }
    let Ok(Some(out)) = qf.out_from_avg_q(limit_quality) else { return remaining_out };
    if std::env::var("XRPL_FLOW_TRACE").is_ok() {
        eprintln!("FLOW limitOut: outFromAvgQ={:?}", (out.negative, out.mantissa, out.exponent));
    }
    let out = match remaining_out {
        EitherAmount::Xrp(_) | EitherAmount::Mpt(_) => {
            use crate::tx::number::{Number, Rounding};
            // `XRPAmount{*out}`, which throws for what no int64 holds (finding 464).
            let Ok(mut drops) = out.to_drops(Rounding::ToNearest) else {
                super::exception::throw_overflow();
                return remaining_out;
            };
            // MPTokensV2: a drop too many can be worse than the limit, and is left.
            if crate::ledger::amendments::enabled(sb.sandbox(), crate::ledger::amendments::MPTOKENS_V2) {
                let whole = Number::new(drops, 0, Rounding::ToNearest).unwrap_or(out);
                if whole > out && !qf.satisfies_avg_q(limit_quality, whole).unwrap_or(true) {
                    drops = out.to_drops(Rounding::Downward).unwrap_or(0);
                }
            }
            if remaining_out.is_mpt() { EitherAmount::Mpt(drops as i128) } else { EitherAmount::Xrp(drops as i128) }
        }
        EitherAmount::Iou(_) => EitherAmount::Iou(super::amounts::IouAmount::from_number(out)),
    };
    // A tiny difference could be round-off.
    if within_relative_distance_amt(out, remaining_out) {
        return remaining_out;
    }
    if out.lt(&remaining_out) { out } else { remaining_out }
}

/// `withinRelativeDistance(out, remainingOut, Number(1, -9))` on amounts.
fn within_relative_distance_amt(a: EitherAmount, b: EitherAmount) -> bool {
    if a == b {
        return true;
    }
    use crate::tx::amm_swap::{n_cmp, n_div, n_sub, Rnd};
    if a.is_mpt() {
        use crate::tx::number::{Number, Rounding::ToNearest};
        let (least, most) = if a.lt(&b) { (a, b) } else { (b, a) };
        let part = most.sub(least).number().div(most.number(), ToNearest);
        return part.is_ok_and(|p| Number::new(1, -9, ToNearest).is_ok_and(|near| p < near));
    }
    let (mn, mx) = if a.lt(&b) { (a, b) } else { (b, a) };
    let (mnm, mxm) = (mn.mantissa_exp(), mx.mantissa_exp());
    if mxm.0 == 0 {
        return true;
    }
    // `(max - min) / max`: the difference is an amount (an IOUAmount's
    // sixteen digits), the quotient a Number (AMMHelpers.h:144-152).
    let diff = crate::tx::amm_swap::st_amount(n_sub(mxm, mnm, Rnd::Near), matches!(mx, EitherAmount::Xrp(_)), Rnd::Near);
    let rel = n_div(diff, mxm, Rnd::Near);
    n_cmp(rel, (1_000_000_000_000_000, -24)).is_lt()
}

/// P7, `isRemovalCausedByPriorPasses(baseView, view, offerKey, j)` (3.5.0
/// StrandFlow.h:456-502; 4f1af6369, 0641a6607): "Return true if an offer that a
/// strand marked for removal may be removable only because of the passes
/// already taken, which are in view and not in baseView. That is the case if
/// the owner's funds for the offer's TakerGets differ between the two views. It
/// is also the case if the owner is authorized for an LPToken's pool assets in
/// baseView and not in view. [...] An expired offer is removable whatever the
/// funds are. An offer that is not in baseView reports false."
///
/// `ps` has the flow's own layer innermost (`payment_flow::flow` pushes it), so
/// its `afView` is the flow's base view (rippled's `baseView`) and its live view
/// is the flow's `sb` after every pass so far.
pub(crate) fn is_removal_caused_by_prior_passes(ps: &PaymentSandbox, offer_key: &Hash256) -> bool {
    // "The only caller is already gated, but the check is cheap and makes the
    // gate obvious without tracing every caller."
    if !crate::ledger::amendments::fix_cleanup_3_5_0_released(ps.sandbox()) {
        return false;
    }
    // `baseView.read(keylet::offer(offerKey))`.
    let base = ps.af_sandbox();
    let Some(offer) = super::view::read_offer(base, offer_key) else { return false };
    // `hasExpired(baseView, Expiration)`: the parent close time at or past
    // it, the test the offer stream applies (`exp <= expire`).
    if offer.expiration.is_some_and(|exp| exp <= ps.sandbox().base().header.close_time as u64) {
        return false;
    }
    // `offerOwnerFunds(baseView, …) != offerOwnerFunds(view, …)`.
    let gets = super::offer_stream::either(offer.asset_out.unit(), offer.taker_gets);
    let funds = |original: bool| super::offer_stream::offer_owner_funds(ps, &offer.owner, &offer.asset_out, gets, original);
    if funds(true) != funds(false) {
        return true;
    }
    // 0641a6607: `lostAuth(takerGets) || lostAuth(takerPays)` — authorized for
    // the LPToken's pool assets in baseView, not in view. A non-IOU side passes
    // (`!amount.holds<Issue>() || isXRP(amount)`); so does an IOU that is no
    // AMM's LPToken (`checkLPTokenAuthorization`, View.cpp:237-246).
    let authorized = |v: &crate::ledger::sandbox::Sandbox, asset: &super::steps::Asset| match asset.issuer {
        Some(issuer) if asset.mpt.is_none() => crate::tx::lptoken_auth::check_lp_token_authorization(v, &offer.owner, &asset.currency, &issuer).is_success(),
        _ => true,
    };
    let lost_auth = |asset: &super::steps::Asset| authorized(base, asset) && !authorized(ps.sandbox(), asset);
    lost_auth(&offer.asset_out) || lost_auth(&offer.asset_in)
}

/// `ActiveStrands` under featureFlowSortStrands.
pub struct ActiveStrands {
    cur: Vec<usize>,
    next: Vec<usize>,
}

impl ActiveStrands {
    pub fn new(n: usize) -> ActiveStrands {
        ActiveStrands { cur: Vec::with_capacity(n), next: (0..n).collect() }
    }

    /// `activateNext`: the strands in `next_` become current, sorted by
    /// their bounds (best first, stable), dropping any whose bound misses
    /// the limit quality — only when more than one is pending.
    pub fn activate_next(&mut self, sb: &PaymentSandbox, strands: &[Strand], limit_quality: Option<Quality>) {
        self.cur.clear();
        if !self.next.is_empty() && self.next.len() > 1 {
            let mut quals: Vec<(Quality, usize)> = Vec::with_capacity(self.next.len());
            for &i in &self.next {
                if let Some(q) = strand_quality_upper_bound(sb, &strands[i]) {
                    // `*qual < *limitQuality`: worse than the limit → out.
                    if limit_quality.is_some_and(|lq| q.0 > lq.0) {
                        continue;
                    }
                    quals.push((q, i));
                }
            }
            // Higher qualities first (smaller encoded value); stable.
            quals.sort_by(|a, b| a.0 .0.cmp(&b.0 .0));
            self.next = quals.into_iter().map(|(_, i)| i).collect();
        }
        std::mem::swap(&mut self.cur, &mut self.next);
    }

    pub fn get(&self, i: usize) -> Option<usize> {
        self.cur.get(i).copied()
    }
    pub fn push(&mut self, s: usize) {
        self.next.push(s);
    }
    pub fn push_remaining_cur_to_next(&mut self, i: usize) {
        if i >= self.cur.len() {
            return;
        }
        let tail: Vec<usize> = self.cur[i..].to_vec();
        self.next.extend(tail);
    }
    pub fn size(&self) -> usize {
        self.cur.len()
    }
}

/// `FlowResult`.
pub struct FlowResult {
    pub input: EitherAmount,
    pub out: EitherAmount,
    pub removable_offers: OffersToRemove,
    pub ter: TxResult,
}

/// `sum(col)` (rippled 3.4.1 StrandFlow.h:648-663): the ascending fold of a
/// `flat_multiset` through `checkedStepAddOpt`, None when an XRP aggregate
/// leaves rippled's int64 range. Callers treat that as a dry path.
fn sum(col: &[EitherAmount], unit: Unit) -> Option<EitherAmount> {
    if col.is_empty() {
        return Some(EitherAmount::zero(unit));
    }
    let mut v = col.to_vec();
    v.sort_by(|a, b| a.cmp_like(b));
    let mut acc = v[0];
    for x in &v[1..] {
        acc = acc.checked_step_add(*x)?;
    }
    Some(acc)
}

/// `{tecPATH_DRY, std::move(ofrsToRmOnFail)}`: no amounts, the offers found
/// dead so far.
fn path_dry(in_unit: Unit, out_unit: Unit, removable_offers: OffersToRemove) -> FlowResult {
    FlowResult { input: EitherAmount::zero(in_unit), out: EitherAmount::zero(out_unit), removable_offers, ter: TxResult::PathDry }
}

/// `Quality{out, in}` of a strand's realised amounts.
/// `Quality{Amounts{in, out}}`'s getRate, None where getRate answers 0.
fn quality_of(out: EitherAmount, input: EitherAmount) -> Option<Quality> {
    EitherAmount::rate(input, out).map(Quality)
}

/// `flow(baseView, strands, outReq, partialPayment, offerCrossing,
/// limitQuality, sendMax, ammContext)`. `sb` is the flow's view: the
/// winning strand of each iteration is applied into it; the caller
/// applies or discards `sb` as a whole per the TER.
#[allow(clippy::too_many_arguments)]
pub fn flow_strands(
    sb: &mut PaymentSandbox,
    strands: &mut [Strand],
    out_req: EitherAmount,
    partial_payment: bool,
    offer_crossing: OfferCrossing,
    limit_quality: Option<Quality>,
    send_max: Option<EitherAmount>,
    amm_ctx: &SharedAmmContext,
) -> FlowResult {
    let in_unit = send_max.map_or(Unit::Iou, |m| m.unit());
    let out_unit = out_req.unit();
    let max_tries = 1000usize;
    let mut cur_try = 0usize;
    let max_offers_to_consider = 1500u32;
    let mut offers_considered = 0u32;
    let send_max = send_max.filter(|m| m.signum() >= 0);
    let mut remaining_in = send_max;
    let mut remaining_out = out_req;
    let mut active = ActiveStrands::new(strands.len());
    let mut saved_ins: Vec<EitherAmount> = Vec::new();
    let mut saved_outs: Vec<EitherAmount> = Vec::new();
    let mut ofrs_to_rm_on_fail = OffersToRemove::new();
    // `fix350Enabled` (3.5.0 StrandFlow.h:709): the ledger's fixCleanup3_5_0.
    let fix350 = crate::ledger::amendments::fix_cleanup_3_5_0_released(sb.sandbox());

    while remaining_out.signum() > 0 && remaining_in.is_none_or(|r| r.signum() > 0) {
        cur_try += 1;
        if cur_try >= max_tries {
            return FlowResult { input: EitherAmount::zero(in_unit), out: EitherAmount::zero(out_unit), removable_offers: ofrs_to_rm_on_fail, ter: TxResult::FailedProcessing };
        }
        active.activate_next(sb, strands, limit_quality);
        amm_ctx.borrow_mut().set_multi_path(active.size() > 1);
        if std::env::var("XRPL_FLOW_TRACE").is_ok() {
            eprintln!("FLOW iter {} active={} remaining_out={} remaining_in={:?}", cur_try - 1, active.size(), remaining_out, remaining_in);
        }
        // Limit only if one strand and limitQuality.
        let limit_remaining_out = match (active.size(), limit_quality) {
            (1, Some(lq)) => match active.get(0) {
                Some(i) => limit_out(sb, &strands[i], remaining_out, lq),
                None => remaining_out,
            },
            _ => remaining_out,
        };
        let adjusted_rem_out = limit_remaining_out != remaining_out;
        let mut ofrs_to_rm = OffersToRemove::new();
        // (in, out, strand index, quality) of the best strand; its layer is
        // left open on `sb` while it is the best.
        let mut best: Option<(EitherAmount, EitherAmount, usize, Quality)> = None;
        // P6 (3.5.0 StrandFlow.h:754-761, 7307ec804): "A strand ranked by
        // unusable offers at a book tip consumes nothing (see
        // BookStep::forEachOffer). The pass ends without a fill, those offers
        // are removed, and the next pass ranks the strands again. A pass that
        // starts over the offer budget may still fill, but it does not rank
        // the strands again, so at most one pass runs over budget."
        let budget_left = offers_considered < max_offers_to_consider;
        let mut retried = false;
        let mut strand_index = 0usize;
        while strand_index < active.size() {
            let Some(si) = active.get(strand_index) else { strand_index += 1; continue };
            amm_ctx.borrow_mut().clear();
            if offer_crossing != OfferCrossing::No {
                if let Some(lq) = limit_quality {
                    let sq = strand_quality_upper_bound(sb, &strands[si]);
                    if sq.is_none_or(|q| q.0 > lq.0) {
                        strand_index += 1;
                        continue;
                    }
                }
            }
            let f = flow_strand(sb, &mut strands[si], remaining_in, limit_remaining_out, in_unit, out_unit);
            if std::env::var("XRPL_FLOW_TRACE").is_ok() {
                eprintln!("FLOW iter {} strand {} -> success={} in={:?} out={:?} inactive={} rm={}", cur_try - 1, si, f.success, f.input, f.out, f.inactive, f.ofrs_to_rm.len());
            }
            // A step threw (not a FlowException): rippled has left flow()
            // altogether — nothing of it is kept, not even the offers found
            // dead (`super::exception`).
            if super::exception::thrown() {
                if f.success {
                    sb.discard();
                }
                return FlowResult { input: EitherAmount::zero(in_unit), out: EitherAmount::zero(out_unit), removable_offers: OffersToRemove::new(), ter: TxResult::TecInternal };
            }
            // rm bad offers even if the strand fails
            ofrs_to_rm.extend(f.ofrs_to_rm.iter().copied());
            offers_considered += f.ofrs_used;
            if !f.success || f.out.is_zero() {
                if f.success {
                    sb.discard();
                }
                // P6 (3.5.0 StrandFlow.h:789-803): "With more than one strand,
                // a strand that removed offers but filled nothing may have been
                // ranked by a tip it could not fill. Rank again before treating
                // it as dry. Every such pass removes an offer, so this
                // terminates." This strand and every one after it go back to
                // `next_`; the strands before it that failed are dry, as before.
                if amm_ctx.borrow().multi_path() && budget_left && !f.inactive && !f.ofrs_to_rm.is_empty() && fix350 {
                    if std::env::var("XRPL_FLOW_TRACE").is_ok() {
                        eprintln!("FLOW iter {} strand {si}: unusable tip, strands ranked again next pass", cur_try - 1);
                    }
                    active.push_remaining_cur_to_next(strand_index);
                    retried = true;
                    break;
                }
                strand_index += 1;
                continue;
            }
            // `Quality const q(f.out, f.in)` (StrandFlow.h:813 at 3.5.0): getRate, whose every failure — a
            // quotient past STAmount's range or under its floor, a `muldiv` past 64 bits — is rate 0, Quality(0),
            // the best quality there is, which no limit quality rejects. A strand that fills a Quality(0) AMM offer
            // (1e-81 FOO for 5e19 BAR) gets here; it used to be dropped as if it had no quality.
            let q = quality_of(f.out, f.input).unwrap_or(Quality(0));
            // limitOut() finds the output for the exact limit quality, but
            // round-off can leave it slightly off.
            if let Some(lq) = limit_quality {
                if q.0 > lq.0 && (!adjusted_rem_out || !super::amm::within_relative_distance_q(q, lq)) {
                    // "Path rejected by limitQuality"
                    sb.discard();
                    strand_index += 1;
                    continue;
                }
            }
            // featureFlowSortStrands: the first strand that flows is the best.
            if !f.inactive {
                active.push(si);
            }
            best = Some((f.input, f.out, si, q));
            active.push_remaining_cur_to_next(strand_index + 1);
            break;
        }
        // 3.5.0 StrandFlow.h:834-840: "A retried pass fills nothing, so
        // neither the dry check nor the offer cap ends the payment on it. The
        // next pass cannot retry once the budget is spent (see budgetLeft), so
        // the cap ends the payment there." (`retried` is false without
        // fixCleanup3_5_0: 3.4.1's test.)
        let should_break = !retried && (best.is_none() || offers_considered >= max_offers_to_consider);
        // P7 (3.5.0 StrandFlow.h:841-845, 4f1af6369): "The strands of this
        // pass judged offers "found unfunded" against sb. Once a pass was
        // taken, sb no longer holds the balances the payment started with,
        // and the offers removed below are checked." Read before this pass's
        // winner joins savedOuts.
        let check_funds = !saved_outs.is_empty() && fix350;
        if let Some((bin, bout, _si, _q)) = best {
            saved_ins.push(bin);
            saved_outs.push(bout);
            // rippled 3.4.1: an aggregate that overflows is a dry path,
            // returned before the winner's view is applied and before this
            // iteration's dead offers join ofrsToRmOnFail. rippled destroys
            // `best` with its sandbox; here the winner's layer is still open
            // on `sb`, so it is discarded and the caller's flow layer is
            // back on top.
            let Some(sum_out) = sum(&saved_outs, out_unit) else {
                sb.discard();
                return path_dry(in_unit, out_unit, ofrs_to_rm_on_fail);
            };
            remaining_out = out_req.sub(sum_out);
            if let Some(m) = send_max {
                let Some(sum_in) = sum(&saved_ins, in_unit) else {
                    sb.discard();
                    return path_dry(in_unit, out_unit, ofrs_to_rm_on_fail);
                };
                remaining_in = Some(m.sub(sum_in));
            }
            // `best->sb.apply(sb)`: fold the strand's layer into the flow's view.
            sb.apply_to_parent();
            amm_ctx.borrow_mut().update();
        }
        if !ofrs_to_rm.is_empty() {
            for o in &ofrs_to_rm {
                // P7 (3.5.0 StrandFlow.h:883-896): "If a pass changed the
                // owner's funds, the offer may be unfunded only because of a
                // pass that a failed payment rolls back, so it is removed only
                // on success. A PaymentSandbox defers credits, so funds a pass
                // took are never seen restored and sb can be read at any later
                // time." Judged in order, after the offers before it in this
                // loop are deleted, as rippled does. Without fixCleanup3_5_0
                // every one joins ofrsToRmOnFail (3.4.1 `setUnion`).
                if !check_funds || !is_removal_caused_by_prior_passes(sb, &Hash256(*o)) {
                    ofrs_to_rm_on_fail.insert(*o);
                }
                offer_delete(sb, &Hash256(*o));
            }
        }
        if should_break {
            break;
        }
    }
    // Both totals, then the check (rippled 3.4.1): savedIns is first summed
    // here when there is no sendMax.
    let (Some(actual_out), Some(actual_in)) = (sum(&saved_outs, out_unit), sum(&saved_ins, in_unit)) else {
        return path_dry(in_unit, out_unit, ofrs_to_rm_on_fail);
    };
    // fixFillOrKill is live.
    if actual_out != out_req {
        if actual_out.gt(&out_req) {
            // StrandFlow.h:927-935 (3.4.1 :835-839): a rounding overshoot is tefEXCEPTION (its assert commented
            // out), not telFAILED_PROCESSING, which is the max-tries return only. Neither is applied; the code is
            // what a shadow comparison sees (fix350/b fuzz seeds 270, 287).
            return FlowResult { input: actual_in, out: actual_out, removable_offers: ofrs_to_rm_on_fail, ter: TxResult::TefException };
        }
        if !partial_payment {
            if offer_crossing == OfferCrossing::No || offer_crossing != OfferCrossing::Sell {
                return FlowResult { input: actual_in, out: actual_out, removable_offers: ofrs_to_rm_on_fail, ter: TxResult::PathPartial };
            }
        } else if actual_out.is_zero() {
            return FlowResult { input: actual_in, out: actual_out, removable_offers: ofrs_to_rm_on_fail, ter: TxResult::PathDry };
        }
    }
    if offer_crossing != OfferCrossing::No && !partial_payment && offer_crossing == OfferCrossing::Sell {
        if remaining_in.is_some_and(|r| !r.is_zero()) {
            return FlowResult { input: actual_in, out: actual_out, removable_offers: ofrs_to_rm_on_fail, ter: TxResult::PathPartial };
        }
    }
    FlowResult { input: actual_in, out: actual_out, removable_offers: ofrs_to_rm_on_fail, ter: TxResult::Success }
}

#[allow(dead_code)]
fn _unused(_: &AmmContext, _: fn(&EitherAmount, &EitherAmount) -> bool) {
    let _ = check_near;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flow::amounts::IouAmount;
    use crate::flow::steps::{Step, StrandDirection};
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::sandbox::Sandbox;
    use crate::ledger::state::LedgerState;
    use std::cell::RefCell;
    use std::rc::Rc;

    const MAX: i128 = i64::MAX as i128;

    /// A one-step strand that hands back one scripted (in, out) pair per
    /// flow iteration and reports one dead offer per iteration, `[k; 32]`
    /// for iteration k (from 1). A real XRP strand never delivers more than
    /// it is asked; this one may, which is how it reaches flow()'s aggregate
    /// check at amounts that are each a valid int64 (in rippled, MPT reaches
    /// it; the engine has no MPT strands).
    struct Scripted {
        plan: Vec<(EitherAmount, EitherAmount)>,
        next: usize,
        cached: Option<(EitherAmount, EitherAmount)>,
    }

    impl Scripted {
        fn strand(plan: Vec<(EitherAmount, EitherAmount)>) -> Strand {
            vec![Box::new(Scripted { plan, next: 0, cached: None })]
        }
    }

    impl Step for Scripted {
        fn rev(&mut self, _sb: &mut PaymentSandbox, ofrs_to_rm: &mut OffersToRemove, out: &EitherAmount) -> Result<(EitherAmount, EitherAmount), FlowError> {
            // flow_strand re-runs a limiting step at the out it gave: the same pair.
            if let Some(c) = self.cached.filter(|c| c.1 == *out) {
                return Ok(c);
            }
            let pair = self.plan[self.next.min(self.plan.len() - 1)];
            self.next += 1;
            ofrs_to_rm.insert([self.next as u8; 32]);
            self.cached = Some(pair);
            Ok(pair)
        }
        fn fwd(&mut self, _sb: &mut PaymentSandbox, _ofrs_to_rm: &mut OffersToRemove, _input: &EitherAmount) -> Result<(EitherAmount, EitherAmount), FlowError> {
            self.cached.ok_or(FlowError(TxResult::PathDry))
        }
        fn cached_in(&self) -> Option<EitherAmount> {
            self.cached.map(|c| c.0)
        }
        fn cached_out(&self) -> Option<EitherAmount> {
            self.cached.map(|c| c.1)
        }
        fn debt_direction(&self, _sb: &PaymentSandbox, _dir: StrandDirection) -> DebtDirection {
            DebtDirection::Issues
        }
        fn quality_upper_bound(&self, _sb: &PaymentSandbox, _prev_step_dir: DebtDirection) -> (Option<Quality>, DebtDirection) {
            (None, DebtDirection::Issues)
        }
        fn valid_fwd(&mut self, _sb: &mut PaymentSandbox, _input: &EitherAmount) -> Result<(bool, EitherAmount), FlowError> {
            Ok((true, EitherAmount::zero(true)))
        }
        fn equal(&self, _other: &dyn Step) -> bool {
            false
        }
        fn log_string(&self) -> String {
            "Scripted".to_string()
        }
    }

    fn iou(m: u128) -> EitherAmount {
        EitherAmount::Iou(IouAmount::from_me(false, (m, 0)))
    }

    /// flow_strands as `payment_flow::flow` runs it, inside the flow's own
    /// layer. Returns the result and the layer depth it left behind.
    fn run(strand: Strand, out_req: EitherAmount, send_max: Option<EitherAmount>) -> (FlowResult, usize) {
        let header = LedgerHeader {
            sequence: 100, total_coins: 0, parent_hash: Hash256([0; 32]), transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]), parent_close_time: 0, close_time: 10, close_time_resolution: 10, close_flags: 0,
        };
        let state = LedgerState::new_unverified(header);
        let mut sandbox = Sandbox::new(&state);
        let mut ps = PaymentSandbox::new(&mut sandbox);
        let amm: SharedAmmContext = Rc::new(RefCell::new(AmmContext::new([0; 20], false)));
        ps.push();
        let mut strands = vec![strand];
        let r = flow_strands(&mut ps, &mut strands, out_req, false, OfferCrossing::No, None, send_max, &amm);
        (r, ps.depth())
    }

    /// rippled 3.4.1 StrandFlow.h:760-762: when savedOuts' total leaves
    /// int64, flow() returns {tecPATH_DRY, ofrsToRmOnFail} — no amounts, and
    /// only the dead offers of the iterations before this one — without
    /// applying the winner's view. In i128 the engine summed on and failed
    /// later, on actualOut > outReq: telFAILED_PROCESSING.
    #[test]
    fn an_out_total_past_int64_is_a_dry_path() {
        let strand = Scripted::strand(vec![(iou(1), EitherAmount::Xrp(MAX - 10)), (iou(1), EitherAmount::Xrp(20))]);
        let (r, depth) = run(strand, EitherAmount::Xrp(MAX), None);
        assert_eq!(r.ter, TxResult::PathDry);
        assert_eq!((r.input, r.out), (EitherAmount::zero(false), EitherAmount::zero(true)), "no amounts");
        assert_eq!(r.removable_offers.iter().copied().collect::<Vec<_>>(), vec![[1u8; 32]], "iteration 1's, not 2's");
        assert_eq!(depth, 1, "the winner's layer is dropped; the flow's own is left to the caller");
    }

    /// The same check on actualIn (StrandFlow.h:806-809): with no sendMax the
    /// loop never sums savedIns, so the final total is where it shows. Seven
    /// passes of 1.4e18 drops: 9.8e18 in all. (Each in stays small enough for
    /// `quality_of`: `rate_encode_native` cannot take a native amount whose
    /// rate mantissa passes 2^64, which no ledger amount reaches.)
    #[test]
    fn an_in_total_past_int64_without_send_max_is_a_dry_path() {
        let d = EitherAmount::Xrp(1_400_000_000_000_000_000);
        let mut plan = vec![(d, iou(9)); 6];
        plan.push((d, iou(8)));
        let (r, depth) = run(Scripted::strand(plan), iou(62), None);
        assert_eq!(r.ter, TxResult::PathDry);
        assert_eq!(r.removable_offers.len(), 7, "every iteration completed, so all seven iterations' dead offers");
        assert_eq!(depth, 1);
    }

    /// The control: totals that end exactly on i64::MAX are not an overflow.
    #[test]
    fn an_out_total_of_exactly_i64_max_flows() {
        let strand = Scripted::strand(vec![(iou(1), EitherAmount::Xrp(MAX - 10)), (iou(1), EitherAmount::Xrp(10))]);
        let (r, depth) = run(strand, EitherAmount::Xrp(MAX), None);
        assert_eq!(r.ter, TxResult::Success);
        assert_eq!(r.out, EitherAmount::Xrp(MAX));
        assert_eq!(depth, 1);
    }
}
