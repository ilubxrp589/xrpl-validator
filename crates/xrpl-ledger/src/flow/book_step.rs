//! rippled `BookStep` (`src/xrpld/app/paths/detail/BookStep.cpp`): the
//! step that crosses one order book, as `BookPaymentStep` (a payment) or
//! `BookOfferCrossingStep` (an OfferCreate — self-cross removal on the
//! default path, the `limitQuality` prune, fee waivers when the taker is
//! the owner). The three passes are literal:
//!
//!   * `forEachOffer` (717–876): transfer rates, the stream, `execOffer`
//!     (same-quality guard → self-cross → owner authorisation →
//!     `checkQualityThreshold` → `stpAmt` from `ofrAmt` through the in
//!     rate → owner funds clamp with `limitOut(roundUp=false)`) and
//!     `tryAMM` at the tip's quality;
//!   * `revImp` (1014–1135): consume by the OUT wanted, whole offers first,
//!     the last through `limitStepOut`, continue past a satisfied want ("we
//!     need to consume the offer") and stop only on a trimmed offer that
//!     survives (`fully_consumed`);
//!   * `fwdImp` (1137–1308): consume by the IN carried, `limitStepIn` on
//!     the trimming offer (processMore = false), and the cache fix-up when
//!     the forward pass over-delivers.
//!
//! `savedIns` / `savedOuts` are `flat_multiset`s: `sum` folds them in
//! ASCENDING order, which is where an IOU strand's rounding comes from —
//! the port sorts before it folds.
//!
//! The AMM half (`ammLiquidity_`, `getAMMOffer`, `AMMOffer`) lands with
//! slice 3; here `amm_offer` is a hook that returns None, so every book is
//! CLOB-only until then.
use xrpl_core::types::Hash256;

use super::amm::{AmmLiquidity, SharedAmmContext};
use super::amounts::{EitherAmount, IouAmount, Unit};
use super::offer_stream::{BookTip, FlowOfferStream, Offer, StepCounter};
use super::payment_sandbox::PaymentSandbox;
use super::quality_function::{Quality, QualityFunction};
use super::steps::{
    check_near, redeems, Asset, Book, DebtDirection, FlowError, OffersToRemove, Step, StrandContext, StrandDirection,
};
use super::tokens;
use super::view::{account_send_fee, asset_rate, is_authorized, mul_ratio_either, transfer_rate, QUALITY_ONE};
use crate::ledger::transactor::TxResult;

/// `OfferType`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OfferType {
    Amm,
    Clob,
}

/// What kind of BookStep this is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BookKind {
    /// `BookPaymentStep`.
    Payment,
    /// `BookOfferCrossingStep { defaultPath_, qualityThreshold_ }`.
    OfferCrossing { default_path: bool, quality_threshold: Quality },
}

/// `TAmounts<TIn, TOut>` as the step passes them around.
#[derive(Clone, Copy, Debug)]
pub struct StepAmounts {
    pub input: EitherAmount,
    pub output: EitherAmount,
}

/// The callback `forEachOffer` invokes per offer:
/// `(offer, ofrAmt, stpAmt, ownerGives, (ofrInRate, ofrOutRate), inLimited) -> continue?`
pub type OfferCallback<'c> = dyn FnMut(&mut PaymentSandbox, &mut Offer, StepAmounts, StepAmounts, EitherAmount, (u32, u32), bool) -> Result<bool, FlowError> + 'c;

pub struct BookStep {
    pub book: Book,
    kind: BookKind,
    strand_src: [u8; 20],
    strand_dst: [u8; 20],
    /// `prevStep_->directStepSrcAcct()` and `prevStep_->bookStepBook()`
    /// stay what they are once the strand is built.
    prev_direct_src: Option<[u8; 20]>,
    prev_is_book: bool,
    is_first: bool,
    strand_deliver: Asset,
    /// `maxIn_`: the most there may be of the token that comes in.
    max_in: Option<EitherAmount>,
    /// `prevStep_->debtDirection(sb, dir)`, as of the last `look_back`.
    prev_dir: DebtDirection,
    owner_pays_transfer_fee: bool,
    max_offers_to_consume: u32,
    inactive: bool,
    offers_used: u32,
    cache: Option<(EitherAmount, EitherAmount)>,
    /// `ammLiquidity_`: set when the pair has a pool with LP tokens.
    /// AlphaNet: one more for each pool of the pair with another curve.
    amm: Vec<AmmLiquidity>,
    amm_ctx: SharedAmmContext,
}

impl BookStep {
    /// `BookStep(ctx, in, out)` for a payment or a crossing. `prev` carries
    /// what `ctx.prevStep` would answer.
    pub fn new(ctx: &StrandContext, input: Asset, output: Asset, prev: Option<&dyn Step>, sb: &PaymentSandbox, amm_ctx: &SharedAmmContext) -> BookStep {
        let kind = match ctx.offer_crossing {
            super::steps::OfferCrossing::No => BookKind::Payment,
            _ => BookKind::OfferCrossing {
                default_path: ctx.is_default_path,
                quality_threshold: ctx.limit_quality.expect("Offer requires quality."),
            },
        };
        let (prev_direct_src, prev_is_book, prev_dir) = match prev {
            Some(p) => (
                p.direct_step_src_acct(),
                p.book_step_book().is_some(),
                p.debt_direction(sb, StrandDirection::Reverse),
            ),
            None => (None, false, DebtDirection::Issues),
        };
        BookStep {
            book: Book { input, output, domain: ctx.domain },
            kind,
            strand_src: ctx.strand_src,
            strand_dst: ctx.strand_dst,
            prev_direct_src,
            prev_is_book,
            is_first: prev.is_none(),
            strand_deliver: ctx.strand_deliver,
            max_in: input.token_id().and_then(|id| tokens::issuance(sb.sandbox(), &id)).map(|i| EitherAmount::Mpt(tokens::most(&i))),
            prev_dir,
            owner_pays_transfer_fee: ctx.owner_pays_transfer_fee,
            // fix1515 is live: 1000.
            max_offers_to_consume: 1000,
            inactive: false,
            offers_used: 0,
            cache: None,
            amm: AmmLiquidity::discover_all(sb.sandbox(), amm_ctx, &input, &output),
            amm_ctx: amm_ctx.clone(),
        }
    }

    fn amm_multi_path(&self) -> bool {
        !self.amm.is_empty() && self.amm_ctx.borrow().multi_path()
    }

    fn in_unit(&self) -> Unit {
        self.book.input.unit()
    }
    fn out_unit(&self) -> Unit {
        self.book.output.unit()
    }

    /// The `rate` lambda: parity for XRP and for the strand's destination,
    /// else the issuer's TransferRate.
    ///
    /// A token goes without its fee only where the strand delivers it to its issuer.
    fn rate(&self, sb: &PaymentSandbox, asset: &Asset) -> u32 {
        if asset.mpt.is_some() {
            let home = *asset == self.strand_deliver && asset.issuer == Some(self.strand_dst);
            return if home { QUALITY_ONE } else { asset_rate(sb.sandbox(), asset) };
        }
        match asset.issuer {
            None => QUALITY_ONE,
            Some(id) if id == self.strand_dst => QUALITY_ONE,
            Some(id) => transfer_rate(sb.sandbox(), &id, &asset.currency),
        }
    }

    // ---- the TDerived hooks --------------------------------------------

    /// `limitSelfCrossQuality`: a crossing on the default path removes the
    /// taker's own offer at or above the limit quality.
    fn limit_self_cross_quality(&self, offer: &Offer, ofr_q: &mut Option<Quality>, offers: &mut FlowOfferStream, offer_attempted: bool) -> bool {
        let BookKind::OfferCrossing { default_path, quality_threshold } = self.kind else { return false };
        // `offer.quality() >= qualityThreshold_`: a LOWER encoded value is
        // a better quality.
        if default_path && offer.quality.0 <= quality_threshold.0 && self.strand_src == offer.owner && self.strand_dst == offer.owner {
            if let Some(key) = offer.key {
                offers.perm_rm_offer_pub(key);
            }
            if !offer_attempted {
                *ofr_q = None;
            }
            return true;
        }
        false
    }

    /// `checkQualityThreshold`: a payment looks at any quality; a crossing
    /// on the default path prunes worse than its limit.
    fn check_quality_threshold(&self, quality: Quality) -> bool {
        match self.kind {
            BookKind::Payment => true,
            BookKind::OfferCrossing { default_path, quality_threshold } => !default_path || quality.0 <= quality_threshold.0,
        }
    }

    /// `qualityThreshold(lobQuality)` for the AMM offer generator.
    #[allow(dead_code)]
    fn quality_threshold(&self, lob_quality: Quality, amm_multi_path: bool) -> Option<Quality> {
        match self.kind {
            BookKind::Payment => Some(lob_quality),
            BookKind::OfferCrossing { quality_threshold, .. } => {
                if !amm_multi_path && quality_threshold.0 < lob_quality.0 {
                    None
                } else {
                    Some(lob_quality)
                }
            }
        }
    }

    /// `getOfrInRate`: a crossing whose previous step is the taker's own
    /// DirectStep pays no in-fee on the taker's offer.
    fn ofr_in_rate(&self, owner: &[u8; 20], tr_in: u32) -> u32 {
        match self.kind {
            BookKind::Payment => tr_in,
            BookKind::OfferCrossing { .. } => {
                if self.prev_direct_src == Some(*owner) { QUALITY_ONE } else { tr_in }
            }
        }
    }

    /// `getOfrOutRate`: a crossing whose previous step is a book and whose
    /// offer owner is the strand's destination pays no out-fee.
    fn ofr_out_rate(&self, owner: &[u8; 20], tr_out: u32) -> u32 {
        match self.kind {
            BookKind::Payment => tr_out,
            BookKind::OfferCrossing { .. } => {
                if self.prev_is_book && *owner == self.strand_dst { QUALITY_ONE } else { tr_out }
            }
        }
    }

    /// `adjustQualityWithFees`: a payment composes the in/out transfer
    /// rates into the tip's quality; a crossing leaves a CLOB (or
    /// multi-path AMM) quality alone and composes only the in rate for a
    /// single-path AMM offer.
    fn adjust_quality_with_fees(&self, sb: &PaymentSandbox, ofr_q: Quality, prev_dir: DebtDirection, waive: bool, offer_type: OfferType, amm_multi_path: bool) -> Quality {
        let tr_in = if redeems(prev_dir) { self.rate(sb, &self.book.input) } else { QUALITY_ONE };
        let (tr_out, apply) = match self.kind {
            BookKind::Payment => (if self.owner_pays_transfer_fee && !waive { self.rate(sb, &self.book.output) } else { QUALITY_ONE }, true),
            BookKind::OfferCrossing { .. } => {
                if offer_type == OfferType::Clob || amm_multi_path {
                    return ofr_q;
                }
                (QUALITY_ONE, true)
            }
        };
        if !apply {
            return ofr_q;
        }
        // `Quality q1{getRate(STAmount(trOut), STAmount(trIn))}` then
        // `composed_quality(q1, ofrQ)` = mulRound(q1.rate, ofrQ.rate, up).
        let q1 = crate::ledger::keylet::rate_encode_native(tr_in as u128, 0, false, tr_out as u128, 0, false).map(Quality);
        match q1 {
            Some(q1) => composed_quality(q1, ofr_q),
            None => ofr_q,
        }
    }

    /// `adjustedTipQuality` (P2, 3.5.0 BookStep.cpp:661-680, commit
    /// 2e915e047): `adjustQualityWithFees` inside a `try`. A composition past
    /// the IOU range (an offer priced at the limit of the range on a book
    /// whose in issuer charges a fee) is `std::overflow_error`; under
    /// fixCleanup3_5_0 the tip has no quality, so the strand drops out of the
    /// ranking ("The offer itself is removed when a step walks into it").
    /// Before, it is rethrown: the flow ends tecINTERNAL, as 3.4.1's
    /// qualityUpperBound / getQualityFunc do (BookStep.cpp, no `try`).
    fn adjusted_tip_quality(&self, sb: &PaymentSandbox, ofr_q: Quality, prev_dir: DebtDirection, waive: bool, offer_type: OfferType, amm_multi_path: bool) -> Option<Quality> {
        let (q, thrown) = super::exception::catching(|| self.adjust_quality_with_fees(sb, ofr_q, prev_dir, waive, offer_type, amm_multi_path));
        match thrown {
            None => Some(q),
            Some(super::exception::Thrown::Overflow) if crate::ledger::amendments::fix_cleanup_3_5_0(sb.sandbox()) => None,
            Some(k) => {
                super::exception::rethrow(k);
                Some(q)
            }
        }
    }

    // ---- the AMM hook (slice 3) ----------------------------------------

    /// `getAMMOffer(view, clobQuality)` (BookStep.cpp:967-981). AMM does not support domain books: `tryAMM` never
    /// takes a pool offer on one, and under fixCleanup3_3_0 this returns nothing for one either, so that the
    /// step's tip, quality upper bound and quality function are the book's alone ("exclude AMM liquidity so quality
    /// estimation matches actual crossing"). Without that gate a pool with a better spot price than a domain
    /// book's tip gave the strand a sloped quality function, and `limitOut` cut the crossing into passes.
    fn amm_offer(&self, sb: &PaymentSandbox, clob_quality: Option<Quality>) -> Option<Offer> {
        if self.book.domain.is_some() && crate::ledger::amendments::fix_cleanup_3_3_0(sb.sandbox()) {
            return None;
        }
        // The best by what it really gives; of two as good, the first.
        let mut best: Option<super::amm::AmmOffer> = None;
        for offer in self.amm.iter().filter_map(|l| l.get_offer(sb.sandbox(), clob_quality)) {
            if best.as_ref().is_none_or(|b| offer.realized().0 < b.realized().0) {
                best = Some(offer);
            }
        }
        best.map(Offer::from_amm)
    }

    /// `tip(view)`: the raw BookTip quality, or the AMM offer when it is
    /// strictly better (slice 3).
    fn tip(&self, sb: &PaymentSandbox) -> Option<(Quality, OfferType)> {
        let mut bt = BookTip::new(&self.book.input, &self.book.output, self.book.domain.as_ref());
        let lob_quality = if bt.peek(sb) { bt.quality() } else { None };
        // `getAMMOffer(view, qualityThreshold)` — fixAMMv1_1: the crossing's
        // `qualityThreshold(lobQuality)` (nullopt when the limit beats the
        // tip under single path), a payment's is the tip itself.
        let threshold = lob_quality.and_then(|lq| self.quality_threshold(lq, self.amm_multi_path()));
        if let Some(amm) = self.amm_offer(sb, threshold) {
            if lob_quality.is_none_or(|lq| amm.quality.0 < lq.0) {
                return Some((amm.quality, OfferType::Amm));
            }
        }
        lob_quality.map(|q| (q, OfferType::Clob))
    }

    /// `checkMPTDEX`: whether this owner's offer may trade the tokens of the book.
    fn tokens_allow(&self, sb: &PaymentSandbox, owner: &[u8; 20]) -> bool {
        let sb = sb.sandbox();
        let (input, output) = (&self.book.input, &self.book.output);
        if input.mpt.is_none() && output.mpt.is_none() {
            return true;
        }
        if [input, output].iter().any(|a| tokens::can_trade(sb, &a.held()) != TxResult::Success) {
            return false;
        }
        let passes = |id: &[u8; 24]| tokens::can_transfer(sb, id, owner, owner) == TxResult::Success;
        if let Some(id) = input.token_id() {
            // The issuer that pays, or a book before this one, has settled it.
            let settled = self.is_first || input.issuer == Some(*owner) || self.prev_is_book;
            if !settled && !passes(&id) {
                return false;
            }
        }
        match output.token_id() {
            Some(id) => (self.strand_deliver == *output && output.issuer == Some(self.strand_dst)) || output.issuer == Some(*owner) || passes(&id),
            None => true,
        }
    }

    /// `tokenIssuanceHeadroom` for an offer that is always funded, less what such offers gave before it.
    fn left_of_cap(&self, sb: &PaymentSandbox, offer: &Offer, gave: IouAmount) -> Option<EitherAmount> {
        let issuer = self.book.output.issuer.filter(|_| offer.is_funded() && self.book.output.mpt.is_none())?;
        let left = crate::tx::alphanet::tokens::headroom(sb.sandbox(), &issuer, &self.book.output.currency, &|k| sb.af_json(k))?;
        let left = left.sub(gave);
        Some(EitherAmount::Iou(if left.signum() < 0 { IouAmount::ZERO } else { left }))
    }

    // ---- forEachOffer ------------------------------------------------------

    /// `forEachOffer(sb, afView, prevStepDir, callback)` → (permToRemove,
    /// steps counted).
    pub fn for_each_offer(&self, sb: &mut PaymentSandbox, prev_step_dir: DebtDirection, callback: &mut OfferCallback<'_>, wanted: &dyn Fn(StepAmounts) -> bool) -> Result<(Vec<Hash256>, u32), FlowError> {
        let tr_in = if redeems(prev_step_dir) { self.rate(sb, &self.book.input) } else { QUALITY_ONE };
        let tr_out = if self.owner_pays_transfer_fee { self.rate(sb, &self.book.output) } else { QUALITY_ONE };
        let mut counter = StepCounter::new(self.max_offers_to_consume);
        let expire = sb.sandbox().base().header.close_time as u64;
        let mut offers = FlowOfferStream::new(self.book.input, self.book.output, self.book.domain.as_ref(), expire);
        // P6 (3.5.0 BookStep.cpp:795-806, 7307ec804): "With more than one
        // strand active, the strands were ranked by the raw book tip, and the
        // step only consumes offers in that quality directory. The stream reads
        // the same raw tip. If the first usable offer is in a worse directory
        // (the tip offers were unfunded, expired, or otherwise unusable), the
        // step consumes nothing; flow() removes those offers and ranks the
        // strands again, so the pass is filled at the quality the ranking saw.
        // [...] A single strand is not ranked and runs as before."
        // `ammContext_.multiPath()` is the flow's, whether or not this book has
        // a pool.
        let strands_ranked = self.amm_ctx.borrow().multi_path() && crate::ledger::amendments::fix_cleanup_3_5_0_released(sb.sandbox());
        let mut offer_attempted = false;
        let mut ofr_q: Option<Quality> = None;
        // `rankedQ` (:809-811): "The quality of the first offer seen, which is
        // the quality the strand was ranked by. ofrQ moves past it only after a
        // removal."
        let mut ranked_q: Option<Quality> = None;

        // `issuerOffersOut`: what funded offers have given in this pass.
        let issuer_gave = std::cell::Cell::new(IouAmount::ZERO);
        // `execOffer`, written as a closure over the same state.
        #[allow(clippy::too_many_arguments)]
        let mut exec_offer = |this: &BookStep, sb: &mut PaymentSandbox, offers: &mut FlowOfferStream, offer: &mut Offer, offer_attempted: &mut bool, ofr_q: &mut Option<Quality>, ranked_q: &mut Option<Quality>, callback: &mut OfferCallback<'_>| -> Result<bool, FlowError> {
            match ofr_q {
                None => {
                    *ofr_q = Some(offer.quality);
                    if ranked_q.is_none() {
                        *ranked_q = *ofr_q;
                    }
                }
                Some(q) if *q != offer.quality => return Ok(false),
                _ => {}
            }
            if this.limit_self_cross_quality(offer, ofr_q, offers, *offer_attempted) {
                return Ok(true);
            }
            // Owner authorisation to hold the IN asset from its issuer.
            let trades = this.tokens_allow(sb, &offer.owner);
            if !trades || (!offer.asset_in.is_xrp() && Some(offer.owner) != offer.asset_in.issuer) {
                // As it stood when the pass began (`requireAuth(afView, …)`; finding 463): an owner who sold all in a book before this one has no
                // line now, and gets one again. No pass authorizes anybody, so the view of before is asked only where the live one refuses.
                if !trades || !is_authorized(sb.sandbox(), &offer.asset_in, &offer.owner) && !is_authorized(sb.af_sandbox(), &offer.asset_in, &offer.owner) {
                    if let Some(key) = offer.key {
                        offers.perm_rm_offer_pub(key);
                    }
                    if !*offer_attempted {
                        *ofr_q = None;
                    }
                    return Ok(true);
                }
            }
            if !this.check_quality_threshold(offer.quality) {
                return Ok(false);
            }
            let (ofr_in_rate, ofr_out_rate) = offer.adjust_rates(this.ofr_in_rate(&offer.owner, tr_in), this.ofr_out_rate(&offer.owner, tr_out));
            // The `try` of 3.5.0 BookStep.cpp:892-1046 (3.4.1 :788-866), up to
            // the callback: the transfer-rate gross-ups and the funds clamp.
            let (mut none_left, mut short, mut clipped) = (false, false, false);
            // A bid above all there may be of a token is grossed up from that.
            let cap = this.max_in.filter(|_| !this.is_first && offer.asset_in.issuer != Some(offer.owner));
            let bid = |i: EitherAmount| cap.filter(|c| c.lt(&i)).unwrap_or(i);
            let of_tokens = offer.asset_out.mpt.is_some();
            let out_amount = offer.amount_out;
            let ((mut ofr_amt, mut stp_amt, mut owner_gives), thrown) = super::exception::catching(|| {
                let mut ofr_amt = StepAmounts { input: offer.amount_in, output: offer.amount_out };
                let mut stp_amt = StepAmounts { input: mul_ratio_either(bid(ofr_amt.input), ofr_in_rate, QUALITY_ONE, true), output: ofr_amt.output };
                // The owner pays the transfer fee. Of a token, all of it: and more than there can be is more than any owner has.
                let gross = match out_amount {
                    EitherAmount::Mpt(v) => tokens::try_ratio(v, ofr_out_rate, QUALITY_ONE, true).map(EitherAmount::Mpt),
                    out => Some(mul_ratio_either(out, ofr_out_rate, QUALITY_ONE, false)),
                };
                let mut owner_gives = gross.unwrap_or(out_amount);
                let mut funds = if offer.is_funded() { owner_gives } else { offers.owner_funds().unwrap_or(owner_gives) };
                // AlphaNet: an issuer with a cap gives no more than it leaves, by the ledger as the strand found it.
                if let Some(left) = this.left_of_cap(sb, offer, issuer_gave.get()) {
                    if left.lt(&funds) {
                        funds = left;
                        if funds.signum() <= 0 {
                            none_left = true;
                            return (ofr_amt, stp_amt, owner_gives);
                        }
                    }
                }
                if gross.is_none() || funds.lt(&owner_gives) {
                    short = true;
                    owner_gives = funds;
                    stp_amt.output = mul_ratio_either(owner_gives, QUALITY_ONE, ofr_out_rate, false);
                    let (i, o) = offer.limit_out(ofr_amt.input, ofr_amt.output, stp_amt.output, false);
                    ofr_amt = StepAmounts { input: i, output: o };
                    stp_amt.input = mul_ratio_either(bid(ofr_amt.input), ofr_in_rate, QUALITY_ONE, true);
                    clipped = stp_amt.output.signum() <= 0 || ofr_amt.input.signum() <= 0;
                    if of_tokens && !clipped {
                        owner_gives = mul_ratio_either(stp_amt.output, ofr_out_rate, QUALITY_ONE, true);
                    }
                }
                (ofr_amt, stp_amt, owner_gives)
            });
            if let Some(kind) = thrown {
                // P3 (3.5.0 BookStep.cpp:1034-1046, commit 2e915e047): an IOU
                // offer whose gross-up overflows (priced at the limit of the
                // range, a fee on the book's in issuer) is removed before the
                // callback ever runs, and the walk goes on — `removeOffer`
                // (:836-850), as for an unauthorised owner above.
                let caught = crate::ledger::amendments::fix_cleanup_3_5_0(sb.sandbox()) || tokens::enabled(sb.sandbox());
                if kind == super::exception::Thrown::Overflow && caught {
                    if let Some(key) = offer.key {
                        offers.perm_rm_offer_pub(key);
                    }
                    if !*offer_attempted {
                        *ofr_q = None;
                    }
                    return Ok(true);
                }
                // Before fixCleanup3_5_0 the exception escapes flow() and the
                // transaction is tecINTERNAL (3.4.1 BookStep.cpp:846-866 rethrows
                // without MPTokensV2). Unwind: the strand stops here.
                super::exception::rethrow(kind);
                return Err(FlowError(crate::ledger::transactor::TxResult::TecInternal));
            }
            // MPTokensV2: an offer whose owner has so little that nothing is left of it, or it costs nothing, goes.
            if clipped && crate::ledger::amendments::enabled(sb.sandbox(), crate::ledger::amendments::MPTOKENS_V2) {
                if let Some(key) = offer.key {
                    offers.perm_rm_offer_pub(key);
                }
                if !*offer_attempted {
                    *ofr_q = None;
                }
                return Ok(true);
            }
            // What may still be there of a token that comes in: the taker gets less, and the offer stays.
            let (funded_out, mut limited, mut none_to_issue) = (stp_amt.output, false, false);
            let ((), thrown) = super::exception::catching(|| {
                let Some(id) = offer.asset_in.token_id().filter(|_| offer.asset_in.issuer != Some(offer.owner)) else { return };
                if this.is_first {
                    let mut issuer = [0; 20];
                    issuer.copy_from_slice(&id[4..]);
                    let left = tokens::funds(sb, &issuer, &id, super::view::FreezeHandling::IgnoreFreeze, super::view::AuthHandling::IgnoreAuth, false);
                    none_to_issue = left <= 0;
                    if left > 0 && stp_amt.input.gt(&EitherAmount::Mpt(left)) {
                        limited = true;
                        (ofr_amt, stp_amt, owner_gives) = limit_step_in(offer, ofr_amt, stp_amt, owner_gives, ofr_in_rate, ofr_out_rate, EitherAmount::Mpt(left));
                    }
                } else if let Some(most) = this.max_in.filter(|m| ofr_amt.input.gt(m)) {
                    limited = true;
                    (ofr_amt, stp_amt, owner_gives) = limit_offer_in(offer, ofr_amt, stp_amt, ofr_out_rate, most);
                }
            });
            if none_to_issue {
                return Ok(false);
            }
            if let Some(kind) = thrown {
                if kind != super::exception::Thrown::Overflow {
                    super::exception::rethrow(kind);
                    return Err(FlowError(TxResult::TecInternal));
                }
                if let Some(key) = offer.key {
                    offers.perm_rm_offer_pub(key);
                }
                if !*offer_attempted {
                    *ofr_q = None;
                }
                return Ok(true);
            }
            // P6 (3.5.0 BookStep.cpp:1013-1020), the last thing inside the
            // `try` before the callback: "A ranked strand fills only at the
            // quality it was ranked by. This offer is usable but in a worse
            // directory than the offers removed ahead of it, so it waits for
            // the next pass, when those removals are applied and the strands
            // are ranked again. The removals are what make flow() retry the
            // pass; with none, a retry would change nothing, so the fill goes
            // ahead." It cannot throw, so here, after the catch, is the same.
            if strands_ranked && *ofr_q != *ranked_q && !offers.perm_to_remove().is_empty() {
                return Ok(false);
            }
            if none_left {
                if let Some(key) = offer.key {
                    offers.perm_rm_offer_pub(key);
                }
                if !*offer_attempted {
                    *ofr_q = None;
                }
                return Ok(true);
            }
            // AlphaNet (OfferQualifiers): an offer that is taken whole or not at all, or by no less than a part.
            if offer.whole || offer.at_least.is_some() {
                let mut pass = |offers: &mut FlowOfferStream, dead: bool| {
                    match offer.key.filter(|_| dead) {
                        Some(key) => offers.perm_rm_offer_pub(key),
                        None => offers.keep_current_offer(),
                    }
                    if !*offer_attempted {
                        *ofr_q = None;
                    }
                    Ok(true)
                };
                if !matches!(this.kind, BookKind::OfferCrossing { .. }) {
                    return pass(offers, false);
                }
                match offer.at_least {
                    // Its owner cannot give it whole, or this taker does not want all of it.
                    None if short => return pass(offers, true),
                    None if limited || !wanted(stp_amt) => return pass(offers, false),
                    None => {}
                    Some(least) => {
                        let least = if least.lt(&offer.amount_out) { least } else { offer.amount_out };
                        if funded_out.lt(&least) {
                            return pass(offers, true);
                        }
                        if stp_amt.output.lt(&least) {
                            return pass(offers, false);
                        }
                        let floor = offer.limit_out(ofr_amt.input, ofr_amt.output, least, true).0;
                        let floor = StepAmounts { input: mul_ratio_either(floor, ofr_in_rate, QUALITY_ONE, true), output: least };
                        if !wanted(floor) {
                            return pass(offers, false);
                        }
                    }
                }
            }
            *offer_attempted = true;
            if offer.is_funded() {
                if let EitherAmount::Iou(a) = owner_gives {
                    issuer_gave.set(issuer_gave.get().add(a));
                }
            }
            if !tokens::enabled(sb.sandbox()) {
                return callback(sb, offer, ofr_amt, stp_amt, owner_gives, (ofr_in_rate, ofr_out_rate), limited);
            }
            // MPTokensV2: an offer that overflows where it is cut to what is wanted goes too.
            let (r, thrown) = super::exception::catching(|| callback(sb, offer, ofr_amt, stp_amt, owner_gives, (ofr_in_rate, ofr_out_rate), limited));
            match thrown {
                Some(super::exception::Thrown::Overflow) => {
                    if let Some(key) = offer.key {
                        offers.perm_rm_offer_pub(key);
                    }
                    Ok(true)
                }
                Some(kind) => {
                    super::exception::rethrow(kind);
                    r
                }
                None => r,
            }
        };

        // `tryAMM(lobQuality)`: slice 3 fills `amm_offer`; a domain book
        // never has one.
        #[allow(clippy::too_many_arguments)]
        let try_amm = |this: &BookStep, sb: &mut PaymentSandbox, offers: &mut FlowOfferStream, lob_quality: Option<Quality>, offer_attempted: &mut bool, ofr_q: &mut Option<Quality>, ranked_q: &mut Option<Quality>, callback: &mut OfferCallback<'_>| -> Result<bool, FlowError> {
            if this.book.domain.is_some() {
                return Ok(true);
            }
            let quality_threshold = lob_quality.and_then(|lq| this.quality_threshold(lq, this.amm_multi_path()));
            match this.amm_offer(sb, quality_threshold) {
                None => Ok(true),
                Some(mut amm) => exec_offer(this, sb, offers, &mut amm, offer_attempted, ofr_q, ranked_q, callback),
            }
        };

        let stepped = offers.step(sb, &mut counter);
        if std::env::var("XRPL_FLOW_TRACE").is_ok() {
            eprintln!(
                "FLOW   book {}: amm={} tip={} perm_rm={}",
                self.log_string(),
                !self.amm.is_empty(),
                offers.tip().map(|o| format!("{} q={:x} in={} out={}", hex::encode(&o.key.map(|k| k.0).unwrap_or([0; 32])[..6]), o.quality.0, o.amount_in, o.amount_out)).unwrap_or_else(|| "none".into()),
                offers.perm_to_remove().len()
            );
        }
        if stepped {
            let tip_q = offers.tip().map(|o| o.quality);
            // P6 (3.5.0 BookStep.cpp:1063-1076): "The stream removed the tip
            // offers it stepped over, and the first usable offer is in a worse
            // quality directory than the raw tip the strand was ranked by. (An
            // entry skipped without removal would be at the tip again next
            // pass, so that case fills as before.)"
            let raw_tip_q = offers.raw_tip_quality();
            let stale_tip = strands_ranked && !offers.perm_to_remove().is_empty() && raw_tip_q.is_some() && raw_tip_q != tip_q;
            if stale_tip {
                // "AMM only, at the ranked quality. The order book offers wait
                // for the next pass, once the removed offers are gone and the
                // strands are ranked again."
                try_amm(self, sb, &mut offers, raw_tip_q, &mut offer_attempted, &mut ofr_q, &mut ranked_q, callback)?;
            } else if try_amm(self, sb, &mut offers, tip_q, &mut offer_attempted, &mut ofr_q, &mut ranked_q, callback)? {
                loop {
                    let mut offer = offers.tip().cloned().expect("stream sits on an offer");
                    let cont = exec_offer(self, sb, &mut offers, &mut offer, &mut offer_attempted, &mut ofr_q, &mut ranked_q, callback)?;
                    // The callback may have consumed the offer: carry its
                    // amounts back into the stream's copy.
                    if let Some(t) = offers.tip_mut() {
                        t.amount_in = offer.amount_in;
                        t.amount_out = offer.amount_out;
                    }
                    if !cont {
                        break;
                    }
                    if !offers.step(sb, &mut counter) {
                        break;
                    }
                }
            }
        } else {
            // "Might have AMM offer if there are no LOB offers. If the stream
            // removed every offer it stepped over, the strand was ranked by the
            // raw tip, and the AMM fills at that quality or waits for the next
            // pass, as above." (3.5.0 BookStep.cpp:1086-1093)
            let ranked_tip_removed = strands_ranked && !offers.perm_to_remove().is_empty();
            let lob_quality = if ranked_tip_removed { offers.raw_tip_quality() } else { None };
            try_amm(self, sb, &mut offers, lob_quality, &mut offer_attempted, &mut ofr_q, &mut ranked_q, callback)?;
        }
        Ok((offers.perm_to_remove().to_vec(), counter.count()))
    }

    /// `consumeOffer`: the owner receives `ofrAmt.in` from the IN issuer
    /// and pays `ownerGives` to the OUT issuer; the offer is reduced.
    fn consume_offer(&self, sb: &mut PaymentSandbox, offer: &mut Offer, ofr_amt: StepAmounts, _stp_amt: StepAmounts, owner_gives: EitherAmount) -> Result<(), FlowError> {
        if !tokens::enabled(sb.sandbox()) {
            return self.consume(sb, offer, ofr_amt, owner_gives);
        }
        // `tryConsumeOffer`: under MPTokensV2 an overflow here fails the strand, not the offer.
        let (r, thrown) = super::exception::catching(|| self.consume(sb, offer, ofr_amt, owner_gives));
        match thrown {
            Some(super::exception::Thrown::Overflow) => Err(FlowError(TxResult::TecInternal)),
            Some(kind) => {
                super::exception::rethrow(kind);
                r
            }
            None => r,
        }
    }

    fn consume(&self, sb: &mut PaymentSandbox, offer: &mut Offer, ofr_amt: StepAmounts, owner_gives: EitherAmount) -> Result<(), FlowError> {
        let in_issuer = self.book.input.issuer.unwrap_or([0; 20]);
        let out_issuer = self.book.output.issuer.unwrap_or([0; 20]);
        if !offer.check_invariant(ofr_amt.input, ofr_amt.output) {
            if std::env::var("XRPL_FLOW_TRACE").is_ok() {
                eprintln!("FLOW   the pool's check fails: {:?} takes {:?} for {:?}", offer.amm, ofr_amt.input, ofr_amt.output);
            }
            // fixAMMOverflowOffer: tecINVARIANT_FAILED.
            return Err(FlowError(crate::ledger::transactor::TxResult::InvariantFailed));
        }
        if let Some(id) = self.book.input.token_id() {
            let r = tokens::make_place(sb, &id, &offer.owner);
            if r != TxResult::Success {
                return Err(FlowError(r));
            }
        }
        account_send_fee(sb, &in_issuer, &offer.owner, &self.book.input, ofr_amt.input, false).map_err(FlowError)?;
        account_send_fee(sb, &offer.owner, &out_issuer, &self.book.output, owner_gives, false).map_err(FlowError)?;
        if let Some(id) = self.book.output.token_id().filter(|_| offer.owner == out_issuer) {
            tokens::issuer_gave(sb, &id, ofr_amt.output.mpt());
        }
        offer.consume(sb, Some(&self.amm_ctx), ofr_amt.input, ofr_amt.output).map_err(FlowError)
    }

    /// `revImp(sb, afView, ofrsToRm, out)`.
    pub fn rev_imp(&mut self, sb: &mut PaymentSandbox, ofrs_to_rm: &mut OffersToRemove, out: EitherAmount) -> Result<(EitherAmount, EitherAmount), FlowError> {
        self.cache = None;
        let out_unit = self.out_unit();
        let in_unit = self.in_unit();
        let mut result = (EitherAmount::zero(in_unit), EitherAmount::zero(out_unit));
        let left_out = std::cell::Cell::new(out);
        let mut saved_ins: Vec<EitherAmount> = Vec::new();
        let mut saved_outs: Vec<EitherAmount> = Vec::new();
        let this: *const BookStep = self;
        let mut each_offer = |sb: &mut PaymentSandbox, offer: &mut Offer, ofr_amt: StepAmounts, stp_amt: StepAmounts, owner_gives: EitherAmount, (tr_in, tr_out): (u32, u32), limited: bool| -> Result<bool, FlowError> {
            // SAFETY: `self` outlives the closure and is not mutated while
            // the callback runs (only `cache`/`offers_used` after).
            let this = unsafe { &*this };
            if left_out.get().signum() <= 0 {
                return Ok(false);
            }
            if stp_amt.output.le(&left_out.get()) {
                saved_ins.push(stp_amt.input);
                saved_outs.push(stp_amt.output);
                result = (sum(&saved_ins, in_unit)?, sum(&saved_outs, out_unit)?);
                left_out.set(out.sub(result.1));
                this.consume_offer(sb, offer, ofr_amt, stp_amt, owner_gives)?;
                // Even if the payment is satisfied, we need to consume the
                // offer; but not one cut to what an issuer can still issue.
                Ok(!limited)
            } else {
                let (ofr_adj, stp_adj, owner_gives_adj) = limit_step_out(offer, ofr_amt, stp_amt, owner_gives, tr_in, tr_out, left_out.get());
                if super::exception::thrown() {
                    return Err(FlowError(TxResult::TecInternal));
                }
                left_out.set(EitherAmount::zero(out_unit));
                saved_ins.push(stp_adj.input);
                saved_outs.push(left_out.get());
                result = (sum(&saved_ins, in_unit)?, out);
                this.consume_offer(sb, offer, ofr_adj, stp_adj, owner_gives_adj)?;
                // Given stpAmt.out > remainingOut the offer is usually still
                // funded — but two IOU mantissas within ten of each other
                // subtract to zero.
                Ok(offer.fully_consumed())
            }
        };
        let prev_dir = self.prev_dir;
        let (to_rm, consumed) = self.for_each_offer(sb, prev_dir, &mut each_offer, &|a: StepAmounts| a.output.le(&left_out.get()))?;
        self.offers_used = consumed;
        ofrs_to_rm.extend(to_rm.into_iter().map(|k| k.0));
        if consumed >= self.max_offers_to_consume {
            // fix1515: use the liquidity, mark the strand inactive.
            self.inactive = true;
        }
        match left_out.get().signum() {
            -1 => {
                self.cache = Some((EitherAmount::zero(in_unit), EitherAmount::zero(out_unit)));
                return Ok((EitherAmount::zero(in_unit), EitherAmount::zero(out_unit)));
            }
            0 => {
                // Normalisation can zero remainingOut without result.out ==
                // out; force it.
                result.1 = out;
            }
            _ => {}
        }
        self.cache = Some(result);
        Ok(result)
    }

    /// `fwdImp(sb, afView, ofrsToRm, in)`.
    pub fn fwd_imp(&mut self, sb: &mut PaymentSandbox, ofrs_to_rm: &mut OffersToRemove, input: EitherAmount) -> Result<(EitherAmount, EitherAmount), FlowError> {
        let cache = self.cache.expect("fwdImp: cache is set");
        let out_unit = self.out_unit();
        let in_unit = self.in_unit();
        let mut result = (EitherAmount::zero(in_unit), EitherAmount::zero(out_unit));
        let left_in = std::cell::Cell::new(input);
        let mut saved_ins: Vec<EitherAmount> = Vec::new();
        let mut saved_outs: Vec<EitherAmount> = Vec::new();
        let this: *const BookStep = self;
        let mut each_offer = |sb: &mut PaymentSandbox, offer: &mut Offer, ofr_amt: StepAmounts, stp_amt: StepAmounts, owner_gives: EitherAmount, (tr_in, tr_out): (u32, u32), limited: bool| -> Result<bool, FlowError> {
            let this = unsafe { &*this };
            if left_in.get().signum() <= 0 {
                return Ok(false);
            }
            let process_more;
            let before = result;
            let mut ofr_adj = ofr_amt;
            let mut stp_adj = stp_amt;
            let mut owner_gives_adj = owner_gives;
            let last_out_idx;
            if stp_amt.input.le(&left_in.get()) {
                saved_ins.push(stp_amt.input);
                saved_outs.push(stp_amt.output);
                last_out_idx = saved_outs.len() - 1;
                result = (sum(&saved_ins, in_unit)?, sum(&saved_outs, out_unit)?);
                // Consume the offer even if stepAmt.in == remainingIn.
                process_more = !limited;
            } else {
                let (a, s, g) = limit_step_in(offer, ofr_amt, stp_amt, owner_gives, tr_in, tr_out, left_in.get());
                if super::exception::thrown() {
                    return Err(FlowError(TxResult::TecInternal));
                }
                ofr_adj = a;
                stp_adj = s;
                owner_gives_adj = g;
                saved_ins.push(left_in.get());
                saved_outs.push(stp_adj.output);
                last_out_idx = saved_outs.len() - 1;
                result.1 = sum(&saved_outs, out_unit)?;
                result.0 = input;
                process_more = false;
            }
            if result.1.gt(&cache.1) && result.0.le(&cache.0) {
                // The forward pass produced more output than the reverse
                // pass for the same (or less) input: re-derive the input the
                // reverse output needs and, when it equals what is left,
                // deliver exactly the cached output.
                let last_out_amt = saved_outs.remove(last_out_idx);
                let remaining_out = cache.1.sub(sum(&saved_outs, out_unit)?);
                let (ofr_rev, stp_rev, gives_rev) = limit_step_out(offer, ofr_amt, stp_amt, owner_gives, tr_in, tr_out, remaining_out);
                if super::exception::thrown() {
                    // Nothing of this offer is counted.
                    saved_ins.pop();
                    result = before;
                    return Err(FlowError(TxResult::TecInternal));
                }
                if stp_rev.input == left_in.get() {
                    result = (input, cache.1);
                    saved_ins.clear();
                    saved_ins.push(result.0);
                    saved_outs.clear();
                    saved_outs.push(result.1);
                    ofr_adj = ofr_rev;
                    stp_adj = StepAmounts { input: left_in.get(), output: remaining_out };
                    owner_gives_adj = gives_rev;
                } else {
                    saved_outs.push(last_out_amt);
                }
            }
            left_in.set(input.sub(result.0));
            this.consume_offer(sb, offer, ofr_adj, stp_adj, owner_gives_adj)?;
            // Two IOU mantissas within ten of each other subtract to zero:
            // the offer may be spent even when stpAmt.in > remainingIn.
            Ok(process_more || offer.fully_consumed())
        };
        let prev_dir = self.prev_dir;
        let (to_rm, consumed) = self.for_each_offer(sb, prev_dir, &mut each_offer, &|a: StepAmounts| a.input.le(&left_in.get()))?;
        self.offers_used = consumed;
        ofrs_to_rm.extend(to_rm.into_iter().map(|k| k.0));
        if consumed >= self.max_offers_to_consume {
            self.inactive = true;
        }
        match left_in.get().signum() {
            -1 => {
                self.cache = Some((EitherAmount::zero(in_unit), EitherAmount::zero(out_unit)));
                return Ok((EitherAmount::zero(in_unit), EitherAmount::zero(out_unit)));
            }
            0 => {
                result.0 = input;
            }
            _ => {}
        }
        self.cache = Some(result);
        Ok(result)
    }

    /// `check(ctx)`, the part that is the step's own: a book whose in and
    /// out are the same issue is `temBAD_PATH` (false). Loops, issuer
    /// existence and the previous DirectStep's line/NoRipple tests are
    /// the strand builder's (slice 4).
    pub fn check(&self) -> bool {
        self.book.input != self.book.output
    }
}

/// `sum(col)` over a `flat_multiset`: ascending order, `accumulate` from
/// the second element onto the first through `checkedStepAdd` (rippled
/// 3.4.1 BookStep.cpp:1056-1067), which throws `FlowException(tecPATH_DRY)`
/// when an XRP total leaves rippled's int64 range. Here that is the
/// `FlowError` each call site's `?` carries out of `forEachOffer` and the
/// pass, before the offer is consumed; `flow_strand` then fails the strand,
/// as StrandFlow.h's `catch (FlowException const&)` does.
///
/// An IOU total past the range (P1, 3.5.0 BookStep.cpp:1284-1292, `checkIOU`
/// read at :1314 and :1438): the same FlowException under fixCleanup3_5_0;
/// before it, `std::overflow_error`, which `checked_step_add` throws — the
/// `FlowError` then only carries the unwinding to the strand boundary, and
/// the flow ends tecINTERNAL.
fn sum(col: &[EitherAmount], unit: Unit) -> Result<EitherAmount, FlowError> {
    if col.is_empty() {
        return Ok(EitherAmount::zero(unit));
    }
    let mut v = col.to_vec();
    v.sort_by(|a, b| a.cmp_like(b));
    let mut acc = v[0];
    for x in &v[1..] {
        acc = acc.checked_step_add(*x).ok_or(FlowError(crate::ledger::transactor::TxResult::PathDry))?;
    }
    Ok(acc)
}

/// `limitStepIn(offer, ofrAmt, stpAmt, ownerGives, trIn, trOut, limit)`.
pub fn limit_step_in(offer: &Offer, mut ofr_amt: StepAmounts, mut stp_amt: StepAmounts, mut owner_gives: EitherAmount, tr_in: u32, tr_out: u32, limit: EitherAmount) -> (StepAmounts, StepAmounts, EitherAmount) {
    if limit.lt(&stp_amt.input) {
        stp_amt.input = limit;
        let in_lmt = mul_ratio_either(stp_amt.input, QUALITY_ONE, tr_in, false);
        // `offer.limitIn(ofrAmt, inLmt, roundUp = false)` — fixReducedOffersV2
        // is live: `ceil_in_strict` rounding DOWN (the pool's offer re-prices).
        (ofr_amt, stp_amt, owner_gives) = limit_offer_in(offer, ofr_amt, stp_amt, tr_out, in_lmt);
    }
    (ofr_amt, stp_amt, owner_gives)
}

/// `limitOfferIn`: the offer cut to this input; the caller has set what the step takes.
fn limit_offer_in(offer: &Offer, ofr_amt: StepAmounts, mut stp_amt: StepAmounts, tr_out: u32, limit: EitherAmount) -> (StepAmounts, StepAmounts, EitherAmount) {
    let (i, o) = offer.limit_in(ofr_amt.input, ofr_amt.output, limit, false);
    stp_amt.output = o;
    // Of a token the owner pays the whole fee.
    let gives = mul_ratio_either(o, tr_out, QUALITY_ONE, o.is_mpt());
    (StepAmounts { input: i, output: o }, stp_amt, gives)
}

/// `limitStepOut(offer, ofrAmt, stpAmt, ownerGives, trIn, trOut, limit)`.
pub fn limit_step_out(offer: &Offer, mut ofr_amt: StepAmounts, mut stp_amt: StepAmounts, mut owner_gives: EitherAmount, tr_in: u32, tr_out: u32, limit: EitherAmount) -> (StepAmounts, StepAmounts, EitherAmount) {
    if limit.lt(&stp_amt.output) {
        stp_amt.output = limit;
        owner_gives = mul_ratio_either(stp_amt.output, tr_out, QUALITY_ONE, limit.is_mpt());
        // fixReducedOffersV1 is live: `ceil_out_strict(.., roundUp = true)`
        // (`offer.limitOut`; the pool's offer re-prices).
        let (i, o) = offer.limit_out(ofr_amt.input, ofr_amt.output, stp_amt.output, true);
        ofr_amt = StepAmounts { input: i, output: o };
        stp_amt.input = mul_ratio_either(ofr_amt.input, tr_in, QUALITY_ONE, true);
    }
    (ofr_amt, stp_amt, owner_gives)
}

/// `composed_quality(lhs, rhs)`: `mulRound(lhs.rate, rhs.rate, up)` encoded
/// (3.4.1 Quality.cpp `composed_quality`). A product past the IOU range
/// throws `std::overflow_error` in rippled, uncaught before 3.5.0: the flow
/// ends tecINTERNAL ([`super::exception`]; `rhs` is the placeholder the
/// unwinding carries). It used to be swallowed here and `rhs` used as if it
/// were the composition. See [`try_composed_quality`] for the catching callers.
pub fn composed_quality(lhs: Quality, rhs: Quality) -> Quality {
    try_composed_quality(lhs, rhs).unwrap_or_else(|e| {
        super::exception::throw_st(e);
        rhs
    })
}

/// [`composed_quality`] without the throw: what the product's STAmount threw.
///
/// A zero operand is Quality(0), as in rippled (Quality.cpp:150-168 at 3.5.0;
/// its asserts are debug-only): `mulRound` of a zero rate is a zero STAmount,
/// canonical exponent -100, so the stored exponent is 0 and the mantissa 0.
/// Quality(0) is a real tip: an AMM offer whose amounts (or, for maxOffer, the
/// pool's balances) getRate cannot represent is built at Quality(0)
/// (AMMLiquidity.cpp, `Quality{amounts}`), and composes to Quality(0), the best
/// quality there is, on either side of the composition.
pub fn try_composed_quality(lhs: Quality, rhs: Quality) -> Result<Quality, super::st_amount::StError> {
    let l = super::st_amount::rate_amount(lhs.0);
    let r = super::st_amount::rate_amount(rhs.0);
    let p = super::st_amount::mul_round(&l, &r, false, true)?;
    if p.mantissa == 0 {
        return Ok(Quality(0));
    }
    let stored_exponent = (p.exponent + 100) as u64;
    Ok(Quality((stored_exponent << 56) | p.mantissa))
}

impl Step for BookStep {
    fn rev(&mut self, sb: &mut PaymentSandbox, ofrs_to_rm: &mut OffersToRemove, out: &EitherAmount) -> Result<(EitherAmount, EitherAmount), FlowError> {
        self.rev_imp(sb, ofrs_to_rm, *out)
    }

    fn fwd(&mut self, sb: &mut PaymentSandbox, ofrs_to_rm: &mut OffersToRemove, input: &EitherAmount) -> Result<(EitherAmount, EitherAmount), FlowError> {
        self.fwd_imp(sb, ofrs_to_rm, *input)
    }

    fn cached_in(&self) -> Option<EitherAmount> {
        self.cache.map(|c| c.0)
    }
    fn cached_out(&self) -> Option<EitherAmount> {
        self.cache.map(|c| c.1)
    }

    fn look_back(&mut self, sb: &PaymentSandbox, prev: &dyn Step, dir: StrandDirection) {
        self.prev_dir = prev.debt_direction(sb, dir);
    }

    fn debt_direction(&self, _sb: &PaymentSandbox, _dir: StrandDirection) -> DebtDirection {
        if self.owner_pays_transfer_fee { DebtDirection::Issues } else { DebtDirection::Redeems }
    }

    fn quality_upper_bound(&self, sb: &PaymentSandbox, prev_step_dir: DebtDirection) -> (Option<Quality>, DebtDirection) {
        let dir = self.debt_direction(sb, StrandDirection::Forward);
        let Some((q, offer_type)) = self.tip(sb) else { return (None, dir) };
        let waive = offer_type == OfferType::Amm;
        // P2: 3.5.0 BookStep.cpp:616-618 (`adjustedTipQuality`).
        (self.adjusted_tip_quality(sb, q, prev_step_dir, waive, offer_type, self.amm_multi_path()), dir)
    }

    /// `getQualityFunc`: `tipOfferQualityF` — a CLOB tip's constant
    /// function, or the pool offer's (sloped under single path), with the
    /// fee-adjusted parity quality composed in front of an AMM function.
    fn get_quality_func(&self, sb: &PaymentSandbox, prev_step_dir: DebtDirection) -> (Option<QualityFunction>, DebtDirection) {
        let dir = self.debt_direction(sb, StrandDirection::Forward);
        let mut bt = BookTip::new(&self.book.input, &self.book.output, self.book.domain.as_ref());
        let lob_quality = if bt.peek(sb) { bt.quality() } else { None };
        let threshold = lob_quality.and_then(|lq| self.quality_threshold(lq, self.amm_multi_path()));
        let amm = self.amm_offer(sb, threshold).filter(|a| lob_quality.is_none_or(|lq| a.quality.0 < lq.0));
        match amm {
            Some(a) => {
                let Some(res) = a.amm.as_ref().and_then(|x| x.get_quality_func()) else { return (None, dir) };
                if let Some(q) = res.quality().filter(|_| res.is_const()) {
                    // At one price, as an offer in the book, and with the fees of one.
                    let Some(q) = self.adjusted_tip_quality(sb, q, prev_step_dir, false, OfferType::Clob, self.amm_multi_path()) else { return (None, dir) };
                    return (QualityFunction::clob_like(q).ok(), dir);
                }
                // `adjustQualityWithFees(qOne, …, WaiveTransferFee::Yes, AMM)`
                let q_one = Quality(crate::ledger::keylet::rate_encode_native(1, 0, false, 1, 0, false).unwrap_or(0));
                // P2: 3.5.0 BookStep.cpp:635-639 — no quality, no function.
                let Some(q) = self.adjusted_tip_quality(sb, q_one, prev_step_dir, true, OfferType::Amm, self.amm_multi_path()) else { return (None, dir) };
                if std::env::var("XRPL_FLOW_TRACE").is_ok() {
                    eprintln!("FLOW   qf book {}: prev_dir={:?} q_one={:x} q={:x} amm_fn m={:?} b={:?}", self.log_string().split(':').next().unwrap_or(""), prev_step_dir, q_one.0, q.0, res.m_parts(), res.b_parts());
                }
                if q == q_one {
                    return (Some(res), dir);
                }
                let mut qf = match QualityFunction::clob_like(q) { Ok(f) => f, Err(_) => return (None, dir) };
                if qf.combine(&res).is_err() {
                    return (None, dir);
                }
                (Some(qf), dir)
            }
            None => {
                let Some(q) = lob_quality else { return (None, dir) };
                // P2: 3.5.0 BookStep.cpp:647-656.
                let Some(q) = self.adjusted_tip_quality(sb, q, prev_step_dir, false, OfferType::Clob, self.amm_multi_path()) else { return (None, dir) };
                (QualityFunction::clob_like(q).ok(), dir)
            }
        }
    }

    fn offers_used(&self) -> u32 {
        self.offers_used
    }

    fn book_step_book(&self) -> Option<Book> {
        Some(self.book)
    }

    fn inactive(&self) -> bool {
        self.inactive
    }

    fn valid_fwd(&mut self, sb: &mut PaymentSandbox, input: &EitherAmount) -> Result<(bool, EitherAmount), FlowError> {
        let Some(sav) = self.cache else {
            return Ok((false, EitherAmount::zero(self.out_unit())));
        };
        let mut dummy = OffersToRemove::new();
        match self.fwd_imp(sb, &mut dummy, *input) {
            Ok(_) => {}
            Err(_) => return Ok((false, EitherAmount::zero(self.out_unit()))),
        }
        let cache = self.cache.expect("fwdImp sets the cache");
        if !(check_near(&sav.0, &cache.0) && check_near(&sav.1, &cache.1)) {
            return Ok((false, cache.1));
        }
        Ok((true, cache.1))
    }

    fn equal(&self, other: &dyn Step) -> bool {
        other.book_step_book().is_some_and(|b| b == self.book)
    }

    fn log_string(&self) -> String {
        format!(
            "{}: in {}/{} out {}/{}",
            match self.kind {
                BookKind::Payment => "BookPaymentStep",
                BookKind::OfferCrossing { .. } => "BookOfferCrossingStep",
            },
            hex::encode(self.book.input.currency),
            self.book.input.issuer.map(hex::encode).unwrap_or_else(|| "XRP".into()),
            hex::encode(self.book.output.currency),
            self.book.output.issuer.map(hex::encode).unwrap_or_else(|| "XRP".into()),
        )
    }
}

#[allow(dead_code)]
fn _unused(_: IouAmount) {}

#[cfg(test)]
mod tests {
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::keylet;
    use crate::ledger::sandbox::{apply_modifications, Sandbox};
    use crate::ledger::state::LedgerState;
    use crate::ledger::transactor::{Transactor, TxFields, TxResult};
    use serde_json::{json, Value};
    use xrpl_core::types::Hash256;

    const ISSUER: [u8; 20] = [0xA0; 20];
    const SRC: [u8; 20] = [0xB0; 20];
    const DST: [u8; 20] = [0xC0; 20];
    /// STAmount's cap on an XRP amount (cMaxNativeN): 1e17 drops.
    const MAX_NATIVE: u64 = 100_000_000_000_000_000;
    const OWNER_XRP: u64 = 100_000_000;

    fn usd() -> [u8; 20] {
        let mut c = [0u8; 20];
        c[12..15].copy_from_slice(b"USD");
        c
    }

    fn owner(k: usize) -> [u8; 20] {
        let mut id = [0x10u8; 20];
        id[18] = (k >> 8) as u8;
        id[19] = k as u8;
        id
    }

    fn account(state: &mut LedgerState, id: &[u8; 20], drops: u64) {
        let a = json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode(id), "Balance": drops.to_string(),
                       "Sequence": 1, "OwnerCount": 0, "Flags": 0});
        state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
    }

    /// `holder`'s USD line to ISSUER, holding `held` under `limit`.
    fn line(state: &mut LedgerState, holder: &[u8; 20], held: &str, limit: &str) {
        let cur = hex::encode_upper(usd());
        let low = holder < &ISSUER;
        let (lo, hi) = if low { (*holder, ISSUER) } else { (ISSUER, *holder) };
        let balance = if low || held == "0" { held.to_string() } else { format!("-{held}") };
        let v = json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
            "Balance": {"currency": cur, "issuer": "0000000000000000000000000000000000000000", "value": balance},
            "LowLimit": {"currency": cur, "issuer": hex::encode(lo), "value": if low { limit } else { "0" }},
            "HighLimit": {"currency": cur, "issuer": hex::encode(hi), "value": if low { "0" } else { limit }},
        });
        state.state_map.insert(keylet::ripple_state_key(holder, &ISSUER, &usd()), serde_json::to_vec(&v).unwrap()).unwrap();
    }

    /// An XRP -> USD book of `n` offers at one quality, each from its own
    /// owner: 10 USD for 1e17 - 1e8 drops. The taker pays the XRP, so no
    /// owner needs it, and each owner's 1e8 drops plus what it is paid is
    /// exactly STAmount's 1e17 cap: a book a real ledger can hold. 92 of them
    /// ask 9.19999999908e18 drops in all, inside int64; 93 ask 9.3e18, past
    /// i64::MAX (9.223e18).
    fn state_with_book(n: usize) -> LedgerState {
        let header = LedgerHeader {
            sequence: 100, total_coins: MAX_NATIVE, parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]), account_hash: Hash256([0; 32]),
            parent_close_time: 0, close_time: 10, close_time_resolution: 10, close_flags: 0,
        };
        let mut state = LedgerState::new_unverified(header);
        account(&mut state, &ISSUER, 1_000_000_000);
        account(&mut state, &SRC, 1_000_000_000);
        account(&mut state, &DST, 1_000_000_000);
        line(&mut state, &DST, "0", "100000");
        for k in 0..n {
            account(&mut state, &owner(k), OWNER_XRP);
            line(&mut state, &owner(k), "10", "1000");
        }
        let mut sb = Sandbox::new(&state);
        for k in 0..n {
            let offer = TxFields {
                account: owner(k), tx_type: "OfferCreate".to_string(), fee: 10, sequence: 1,
                ticket_seq: None, last_ledger_seq: None,
                fields: json!({
                    "TakerPays": (MAX_NATIVE - OWNER_XRP).to_string(),
                    "TakerGets": {"currency": "USD", "issuer": hex::encode(ISSUER), "value": "10"},
                }),
                inner_batch: false,
            };
            assert_eq!(crate::tx::offer::OfferCreateTransactor.do_apply(&offer, &mut sb), TxResult::Success, "offer {k}");
        }
        let mods = sb.into_modifications();
        apply_modifications(&mut state, mods).unwrap();
        state
    }

    /// 1000 USD to DST for at most 1e17 drops of SRC's XRP: the book's 920 or
    /// 930 USD is the whole of what it could get.
    fn pay(partial: bool) -> TxFields {
        TxFields {
            account: SRC, tx_type: "Payment".to_string(), fee: 10, sequence: 1,
            ticket_seq: None, last_ledger_seq: None,
            fields: json!({
                "Destination": hex::encode(DST),
                "Amount": {"currency": "USD", "issuer": hex::encode(ISSUER), "value": "1000"},
                "SendMax": MAX_NATIVE.to_string(),
                "Flags": if partial { 0x0002_0000u64 } else { 0 },
            }),
            inner_batch: false,
        }
    }

    fn dst_usd(sb: &Sandbox) -> String {
        let b = sb.read(&keylet::ripple_state_key(&DST, &ISSUER, &usd())).unwrap();
        let v: Value = serde_json::from_slice(&b).unwrap();
        v["Balance"]["value"].as_str().unwrap().trim_start_matches('-').to_string()
    }

    /// rippled 3.4.1 BookStep.cpp:1056-1067: revImp sums the IN of every offer
    /// it takes through checkedStepAdd, which throws FlowException(tecPATH_DRY)
    /// once the XRP total leaves int64, before the offer is consumed. The strand
    /// fails (StrandFlow.h's catch), no other strand flows, and the payment is
    /// tecPATH_DRY (partial) or tecPATH_PARTIAL. The engine's drops are i128,
    /// so its total carried on to 9.3e18: the source's XRP then limited the
    /// strand, and the partial payment delivered a sliver as tesSUCCESS.
    #[test]
    fn a_reverse_pass_whose_xrp_total_leaves_int64_fails_the_strand() {
        let state = state_with_book(93);
        let mut sb = Sandbox::new(&state);
        assert_eq!(crate::flow::payment_flow::apply_ripple_payment(&pay(true), &mut sb), TxResult::PathDry);
        assert_eq!(dst_usd(&sb), "0", "nothing delivered");
        let mut sb = Sandbox::new(&state);
        assert_eq!(crate::flow::payment_flow::apply_ripple_payment(&pay(false), &mut sb), TxResult::PathPartial);
    }

    /// The control: 92 offers ask 9.19999999908e18 drops, inside int64, so
    /// the pass completes and the partial payment delivers what the source's
    /// XRP buys.
    #[test]
    fn a_reverse_pass_inside_int64_still_flows() {
        let state = state_with_book(92);
        let mut sb = Sandbox::new(&state);
        assert_eq!(crate::flow::payment_flow::apply_ripple_payment(&pay(true), &mut sb), TxResult::Success);
        assert_ne!(dst_usd(&sb), "0", "the partial payment delivered");
    }
}
