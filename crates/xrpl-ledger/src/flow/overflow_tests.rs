//! IOU overflow in the ported flow: today's rules (G1, G2: rippled 3.4.1's
//! `std::overflow_error` → tecINTERNAL) and the fixCleanup3_5_0 arms built on
//! them (P1-P5, rippled 3.5.0 commits 5bdfe6329 and 2e915e047). Each case runs
//! with the amendment off (= mainnet today) and on.
//!
//! The largest IOU is 9999999999999999e80; 6e95 + 6e95 is past it, and so is a
//! near-max amount grossed up by a transfer rate. rippled's IOUAmount throws
//! there (IOUAmount.cpp:58-68), and before fixCleanup3_5_0 nothing in the
//! payment engine catches it: RippleCalc / flowCross answer tecINTERNAL, fee
//! only. The engine used to read such a sum as zero and carry on.
use crate::flow::amounts::{EitherAmount, IouAmount};
use crate::flow::exception::{self, FlowGuard, Thrown};
use crate::flow::payment_sandbox::PaymentSandbox;
use crate::flow::quality_function::Quality;
use crate::flow::steps::Asset;
use crate::ledger::amendments as am;
use crate::ledger::header::LedgerHeader;
use crate::ledger::keylet;
use crate::ledger::sandbox::{apply_modifications, Sandbox};
use crate::ledger::state::LedgerState;
use crate::ledger::transactor::{Transactor, TxFields, TxResult};
use serde_json::{json, Value};
use xrpl_core::types::Hash256;

const GW: [u8; 20] = [0xA0; 20];
const EGW: [u8; 20] = [0xA1; 20];
const ALICE: [u8; 20] = [0x11; 20];
const BOB: [u8; 20] = [0x12; 20];
const MAKER1: [u8; 20] = [0x13; 20];
const MAKER2: [u8; 20] = [0x14; 20];
const MAKER3: [u8; 20] = [0x15; 20];
const MAKER4: [u8; 20] = [0x16; 20];
/// 10,000 XRP.
const FUNDS: u64 = 10_000_000_000;
/// `STAmount{usd, kMaxValue, kMaxOffset}`.
const MAX: &str = "9999999999999999e80";
const TF_PASSIVE: u64 = 0x0001_0000;
const TF_PARTIAL: u64 = 0x0002_0000;
const NO_RIPPLE_HIGH: u64 = 0x0020_0000;

fn small(i: u8) -> [u8; 20] {
    [0x20 + i; 20]
}

fn cur(code: &[u8; 3]) -> [u8; 20] {
    let mut c = [0u8; 20];
    c[12..15].copy_from_slice(code);
    c
}

fn usd(value: &str) -> Value {
    json!({"currency": "USD", "issuer": hex::encode(GW), "value": value})
}

fn eur(value: &str) -> Value {
    json!({"currency": "EUR", "issuer": hex::encode(EGW), "value": value})
}

fn put(state: &mut LedgerState, key: Hash256, v: &Value) {
    state.state_map.insert(key, serde_json::to_vec(v).unwrap()).unwrap();
}

fn base(fix: bool, extra: &[&str]) -> LedgerState {
    let mut state = LedgerState::new_unverified(LedgerHeader {
        sequence: 100, total_coins: 100_000_000_000_000_000, parent_hash: Hash256([0; 32]),
        transaction_hash: Hash256([0; 32]), account_hash: Hash256([0; 32]),
        parent_close_time: 0, close_time: 10, close_time_resolution: 10, close_flags: 0,
    });
    let mut rules = vec![am::FIX_CLEANUP_3_2_0, am::FIX_CLEANUP_3_3_0, am::FIX_CLEANUP_3_4_0];
    rules.extend(extra);
    if fix {
        rules.push(am::FIX_CLEANUP_3_5_0);
    }
    put(&mut state, keylet::amendments_key(), &json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": rules}));
    state
}

fn account(state: &mut LedgerState, id: &[u8; 20], transfer_rate: Option<u32>) {
    let mut a = json!({
        "LedgerEntryType": "AccountRoot", "Account": hex::encode(id), "Balance": FUNDS.to_string(),
        "Sequence": 1, "OwnerCount": 1, "Flags": 0,
    });
    if let Some(r) = transfer_rate {
        a["TransferRate"] = json!(r);
    }
    put(state, keylet::account_root_key(id), &a);
}

/// `holder`'s line to `issuer` in `code`, holding `held` under `limit`.
fn line(state: &mut LedgerState, holder: &[u8; 20], issuer: &[u8; 20], code: &[u8; 3], held: &str, limit: &str, extra_flags: u64) {
    let c = cur(code);
    let ch = hex::encode_upper(c);
    let low = holder < issuer;
    let (lo, hi) = if low { (*holder, *issuer) } else { (*issuer, *holder) };
    let balance = if low || held == "0" { held.to_string() } else { format!("-{held}") };
    let reserve: u64 = if low { 0x0001_0000 } else { 0x0002_0000 };
    put(state, keylet::ripple_state_key(holder, issuer, &c), &json!({
        "LedgerEntryType": "RippleState", "Flags": reserve | extra_flags,
        "Balance": {"currency": ch, "issuer": "0000000000000000000000000000000000000000", "value": balance},
        "LowLimit": {"currency": ch, "issuer": hex::encode(lo), "value": if low { limit } else { "0" }},
        "HighLimit": {"currency": ch, "issuer": hex::encode(hi), "value": if low { "0" } else { limit }},
        "LowNode": "0", "HighNode": "0",
    }));
}

fn offer_create(account: [u8; 20], taker_pays: Value, taker_gets: Value, flags: u64) -> TxFields {
    TxFields {
        account, tx_type: "OfferCreate".to_string(), fee: 10, sequence: 1, ticket_seq: None, last_ledger_seq: None,
        fields: json!({"TakerPays": taker_pays, "TakerGets": taker_gets, "Flags": flags}),
        inner_batch: false,
    }
}

/// Places resting offers (none of them crosses) and commits them.
fn place(state: &mut LedgerState, offers: &[([u8; 20], Value, Value)]) {
    let mut sb = Sandbox::new(state);
    for (owner, pays, gets) in offers {
        let r = crate::tx::offer::OfferCreateTransactor.do_apply(&offer_create(*owner, pays.clone(), gets.clone(), 0), &mut sb);
        assert_eq!(r, TxResult::Success, "offer of {}", hex::encode(&owner[..2]));
    }
    let mods = sb.into_modifications();
    apply_modifications(state, mods).unwrap();
    for (owner, _, _) in offers {
        assert!(Sandbox::new(state).exists(&keylet::offer_key(owner, 1)), "offer placed");
    }
}

fn payment(amount: Value, send_max: Value, paths: Value, flags: u64) -> TxFields {
    TxFields {
        account: ALICE, tx_type: "Payment".to_string(), fee: 10, sequence: 1, ticket_seq: None, last_ledger_seq: None,
        fields: json!({"Destination": hex::encode(BOB), "Amount": amount, "SendMax": send_max, "Paths": paths, "Flags": flags}),
        inner_batch: false,
    }
}

fn eur_path() -> Value {
    json!([[{"currency": "EUR", "issuer": hex::encode(EGW)}]])
}

fn has_offer(sb: &Sandbox, owner: &[u8; 20]) -> bool {
    sb.exists(&keylet::offer_key(owner, 1))
}

/// What `holder` holds of `code` from `issuer` (zero without a line).
fn held(sb: &Sandbox, holder: &[u8; 20], issuer: &[u8; 20], code: &[u8; 3]) -> IouAmount {
    let Some(b) = sb.read(&keylet::ripple_state_key(holder, issuer, &cur(code))) else { return IouAmount::ZERO };
    let l: Value = serde_json::from_slice(&b).unwrap();
    let (neg, me) = crate::tx::offer::signed_value(&l["Balance"]);
    let neg = neg && me.0 > 0;
    IouAmount::from_me(if holder < issuer { neg } else { !neg && me.0 > 0 }, me)
}

fn iou(value: &str) -> IouAmount {
    let (neg, me) = crate::tx::offer::signed_value(&json!({"value": value}));
    IouAmount::from_me(neg, me)
}

fn usd_asset() -> Asset {
    Asset { currency: cur(b"USD"), issuer: Some(GW) }
}

fn eur_asset() -> Asset {
    Asset { currency: cur(b"EUR"), issuer: Some(EGW) }
}

fn usd_amt(v: &str) -> EitherAmount {
    EitherAmount::Iou(iou(v))
}

// ---- P1 / G2: an IOU step sum past the range ------------------------------

/// rippled 3.5.0 FlowMPT_test.cpp:1273-1355, testStepInputSumOverflow (an IOU
/// test despite the file): two 6e95-USD offers and eight 3e94-USD offers at
/// one quality; the BookStep's sum of their inputs is past the range though
/// each input is not. fixCleanup3_5_0: the strand fails, tecPATH_DRY (P1,
/// Steps.h:527-553, BookStep.cpp:1314/:1438). Before: tecINTERNAL (G2). Either
/// way nothing changes.
#[test]
fn step_input_sum_overflow_rippled_flowmpt_test() {
    for fix in [true, false] {
        let mut state = base(fix, &[]);
        for id in [GW, EGW, MAKER1, MAKER2, ALICE, BOB] {
            account(&mut state, &id, None);
        }
        for i in 0..8 {
            account(&mut state, &small(i), None);
        }
        for m in [MAKER1, MAKER2] {
            line(&mut state, &m, &GW, b"USD", "0", MAX, 0);
            line(&mut state, &m, &EGW, b"EUR", "100", "1000", 0);
        }
        line(&mut state, &ALICE, &GW, b"USD", MAX, MAX, 0);
        line(&mut state, &BOB, &EGW, b"EUR", "0", "1000", 0);
        for i in 0..8 {
            line(&mut state, &small(i), &GW, b"USD", "0", MAX, 0);
            line(&mut state, &small(i), &EGW, b"EUR", "5", "1000", 0);
        }
        let mut offers = vec![(MAKER1, usd("6e95"), eur("100")), (MAKER2, usd("6e95"), eur("100"))];
        for i in 0..8 {
            offers.push((small(i), usd("3e94"), eur("5")));
        }
        place(&mut state, &offers);

        let mut sb = Sandbox::new(&state);
        let tx = payment(eur("1000"), usd(MAX), eur_path(), TF_PARTIAL);
        let r = crate::flow::payment_flow::apply_ripple_payment(&tx, &mut sb);
        assert_eq!(r, if fix { TxResult::PathDry } else { TxResult::TecInternal }, "fix={fix}");
        // Nothing changes.
        assert_eq!(held(&sb, &BOB, &EGW, b"EUR"), IouAmount::ZERO);
        assert_eq!(held(&sb, &ALICE, &GW, b"USD"), iou(MAX));
        for m in [MAKER1, MAKER2] {
            assert_eq!(held(&sb, &m, &EGW, b"EUR"), iou("100"));
            assert!(has_offer(&sb, &m));
        }
        for i in 0..8 {
            assert_eq!(held(&sb, &small(i), &EGW, b"EUR"), iou("5"));
            assert!(has_offer(&sb, &small(i)));
        }
    }
}

/// `checkedStepAddOpt` on IOUs (3.5.0 Steps.h:527-540): None under
/// fixCleanup3_5_0 without a throw; before it, the overflow_error of 3.4.1's
/// `lhs + rhs` (Steps.h:525-529).
#[test]
fn checked_step_add_iou_overflow_by_rule() {
    let big = usd_amt("6e95");
    for fix in [true, false] {
        let _g = FlowGuard::enter(fix);
        assert_eq!(big.checked_step_add(usd_amt("3e95")), Some(usd_amt("9e95")));
        assert!(!exception::thrown());
        assert_eq!(big.checked_step_add(big), None);
        assert_eq!(exception::thrown(), !fix, "fix={fix}");
    }
}

/// `IOUAmount::operator+=` / `IOUAmount(Number)` throw past kMaxOffset
/// (IOUAmount.cpp:58-68); below kMinOffset is zero, no throw.
#[test]
fn iou_amount_add_past_the_range_throws() {
    let _g = FlowGuard::enter(false);
    assert_eq!(iou("6e95").checked_add(iou("6e95")), None);
    let (v, k) = exception::catching(|| iou("6e95").add(iou("6e95")));
    assert_eq!((v, k), (IouAmount::ZERO, Some(Thrown::Overflow)));
    let (v, k) = exception::catching(|| iou("9999999999999999e80").add(iou("1e65")));
    assert_eq!((v, k), (iou(MAX), None), "rounds back into range");
    // 2e-81 − 1.5e-81 = 5e-82, under kMinOffset: zero, no throw.
    let (v, k) = exception::catching(|| iou("2e-81").sub(iou("1.5e-81")));
    assert_eq!(k, None);
    assert!(v.is_zero(), "under the range is zero");
}

// ---- G2: a trust line past the range while an offer is consumed ----------

/// maker1 already holds 9e95 USD and is paid 9e95 more through its offer (an
/// offer is not capped by its owner's limit). rippled's `rippleCreditIOU`
/// throws at `saBalance -= saAmount` (3.4.1 TokenHelpers.cpp:728), inside
/// the callback, so even 3.5.0 rethrows (BookStep.cpp:1037): tecINTERNAL in
/// both rule states. The engine used to write a zero balance.
#[test]
fn an_owner_balance_past_the_range_is_tecinternal_in_both_rule_states() {
    for fix in [false, true] {
        let mut state = base(fix, &[]);
        for id in [GW, EGW, MAKER1, ALICE, BOB] {
            account(&mut state, &id, None);
        }
        line(&mut state, &MAKER1, &GW, b"USD", "9e95", MAX, 0);
        line(&mut state, &MAKER1, &EGW, b"EUR", "10", "1000", 0);
        line(&mut state, &ALICE, &GW, b"USD", "9e95", MAX, 0);
        line(&mut state, &BOB, &EGW, b"EUR", "0", "1000", 0);
        place(&mut state, &[(MAKER1, usd("9e95"), eur("10"))]);
        let mut sb = Sandbox::new(&state);
        let r = crate::flow::payment_flow::apply_ripple_payment(&payment(eur("10"), usd("9e95"), eur_path(), 0), &mut sb);
        assert_eq!(r, TxResult::TecInternal, "fix={fix}");
        assert_eq!(held(&sb, &MAKER1, &GW, b"USD"), iou("9e95"));
        assert_eq!(held(&sb, &ALICE, &GW, b"USD"), iou("9e95"));
        assert_eq!(held(&sb, &BOB, &EGW, b"EUR"), IouAmount::ZERO);
        assert!(has_offer(&sb, &MAKER1));
    }
}

// ---- P3: forEachOffer, an offer whose gross-up overflows ------------------

/// USD carries a 50% transfer fee. maker1 offers 9e95 EUR for 9e95 USD
/// (quality 1, the tip); grossing its input up by the fee is past the range
/// (`mulRatio(ofrAmt.in, ofrInRate, QUALITY_ONE, true)`, 3.4.1 BookStep.cpp:794,
/// 3.5.0 :902).
/// maker2 offers 5 EUR for 10 USD behind it. Before fixCleanup3_5_0 the
/// overflow escapes flow(): tecINTERNAL, nothing changes (3.4.1
/// BookStep.cpp:846-866). Under it (P3, 3.5.0 :1034-1046) maker1's offer is
/// removed before the callback and the walk takes maker2's: bob gets 5 EUR,
/// alice pays 15 USD.
#[test]
fn an_offer_whose_gross_up_overflows_by_rule() {
    for fix in [false, true] {
        let mut state = base(fix, &[]);
        account(&mut state, &GW, Some(1_500_000_000));
        for id in [EGW, MAKER1, MAKER2, ALICE, BOB] {
            account(&mut state, &id, None);
        }
        line(&mut state, &MAKER1, &GW, b"USD", "0", MAX, 0);
        line(&mut state, &MAKER1, &EGW, b"EUR", "9e95", MAX, 0);
        line(&mut state, &MAKER2, &GW, b"USD", "0", "1000", 0);
        line(&mut state, &MAKER2, &EGW, b"EUR", "5", "1000", 0);
        line(&mut state, &ALICE, &GW, b"USD", "100", "1000", 0);
        line(&mut state, &BOB, &EGW, b"EUR", "0", "1000", 0);
        place(&mut state, &[(MAKER1, usd("9e95"), eur("9e95")), (MAKER2, usd("10"), eur("5"))]);
        let mut sb = Sandbox::new(&state);
        let r = crate::flow::payment_flow::apply_ripple_payment(&payment(eur("5"), usd("100"), eur_path(), 0), &mut sb);
        if fix {
            assert_eq!(r, TxResult::Success);
            assert_eq!(held(&sb, &BOB, &EGW, b"EUR"), iou("5"));
            assert_eq!(held(&sb, &ALICE, &GW, b"USD"), iou("85"));
            assert!(!has_offer(&sb, &MAKER1), "the overflowing offer is removed");
            assert!(!has_offer(&sb, &MAKER2), "maker2's offer is taken whole");
        } else {
            assert_eq!(r, TxResult::TecInternal);
            assert_eq!(held(&sb, &BOB, &EGW, b"EUR"), IouAmount::ZERO);
            assert_eq!(held(&sb, &ALICE, &GW, b"USD"), iou("100"));
            assert!(has_offer(&sb, &MAKER1) && has_offer(&sb, &MAKER2));
        }
    }
}

// ---- P2: the fee-adjusted tip quality past the range ----------------------

/// Two strands (USD→EUR, and USD→XRP→EUR), so the flow ranks them by their
/// quality upper bounds. The direct book's tip asks 9e95 USD for 1 EUR; its
/// quality composed with USD's 50% fee is past the range
/// (`adjustQualityWithFees` → `composed_quality`). Before fixCleanup3_5_0
/// that throws out of flow(): tecINTERNAL. Under it (P2, 3.5.0
/// BookStep.cpp:661-680) the strand has no bound, drops out of the ranking,
/// and the bridge delivers; the direct book's offer is never walked.
#[test]
fn a_tip_quality_past_the_range_by_rule() {
    for fix in [false, true] {
        let mut state = base(fix, &[]);
        account(&mut state, &GW, Some(1_500_000_000));
        for id in [EGW, MAKER1, MAKER3, MAKER4, ALICE, BOB] {
            account(&mut state, &id, None);
        }
        line(&mut state, &MAKER1, &GW, b"USD", "0", MAX, 0);
        line(&mut state, &MAKER1, &EGW, b"EUR", "10", "1000", 0);
        line(&mut state, &MAKER3, &GW, b"USD", "0", "1000", 0);
        line(&mut state, &MAKER4, &EGW, b"EUR", "10", "1000", 0);
        line(&mut state, &ALICE, &GW, b"USD", "100", "1000", 0);
        line(&mut state, &BOB, &EGW, b"EUR", "0", "1000", 0);
        place(&mut state, &[
            (MAKER1, usd("9e95"), eur("1")),
            (MAKER3, usd("10"), json!("10000000")),
            (MAKER4, json!("10000000"), eur("10")),
        ]);
        let paths = json!([
            [{"currency": "EUR", "issuer": hex::encode(EGW)}],
            [{"currency": "XRP"}, {"currency": "EUR", "issuer": hex::encode(EGW)}],
        ]);
        let mut sb = Sandbox::new(&state);
        let r = crate::flow::payment_flow::apply_ripple_payment(&payment(eur("1"), usd("100"), paths, 0), &mut sb);
        if fix {
            assert_eq!(r, TxResult::Success);
            assert_eq!(held(&sb, &BOB, &EGW, b"EUR"), iou("1"));
            assert_eq!(held(&sb, &ALICE, &GW, b"USD"), iou("98.5"), "1 USD through the bridge, plus the fee");
            assert!(has_offer(&sb, &MAKER1), "not walked");
        } else {
            assert_eq!(r, TxResult::TecInternal);
            assert_eq!(held(&sb, &BOB, &EGW, b"EUR"), IouAmount::ZERO);
            assert_eq!(held(&sb, &ALICE, &GW, b"USD"), iou("100"));
        }
    }
}

/// `composed_quality` past the range throws `std::overflow_error`; the
/// non-throwing form says so.
#[test]
fn composed_quality_past_the_range_throws() {
    let q = |m: u128, e: i32| Quality(keylet::rate_encode_native(m, e, false, 1, 0, false).unwrap());
    let _g = FlowGuard::enter(false);
    assert!(crate::flow::book_step::try_composed_quality(q(15, -1), q(9, 95)).is_err());
    let (_, k) = exception::catching(|| crate::flow::book_step::composed_quality(q(15, -1), q(9, 95)));
    assert_eq!(k, Some(Thrown::Overflow));
    let (c, k) = exception::catching(|| crate::flow::book_step::composed_quality(q(15, -1), q(2, 0)));
    assert_eq!((c, k), (q(3, 0), None));
}

/// `Quality::rate()` is `amountFromQuality`, an STAmount: the wrapped passive
/// threshold (exponent 155) is past the range and throws; every quality a
/// rate can encode does not.
#[test]
fn the_rate_of_the_wrapped_threshold_throws() {
    let _g = FlowGuard::enter(false);
    let (r, k) = exception::catching(|| Quality(u64::MAX).rate());
    assert_eq!(k, Some(Thrown::Overflow));
    assert!(r.is_zero());
    let top = Quality(keylet::rate_encode_native(9_999_999_999_999_999, 80, false, 1, 0, false).unwrap());
    let (r, k) = exception::catching(|| top.rate());
    assert_eq!(k, None);
    assert!(!r.is_zero());
    // `outFromAvgQ` of a sloped function at that limit: the throw, no answer.
    let n = |v: i64| crate::tx::number::Number::new(v, 0, crate::tx::number::Rounding::ToNearest).unwrap();
    let f = crate::flow::quality_function::QualityFunction::amm(n(1000), n(2000), 0).unwrap();
    let (out, k) = exception::catching(|| f.out_from_avg_q(Quality(u64::MAX)));
    assert!(matches!(out, Ok(None)));
    assert_eq!(k, Some(Thrown::Overflow));
}

// ---- G1 / P4 / P5: OfferCreate's crossing prelude -------------------------

/// The state for the crossings: USD's issuer charges `rate`; alice holds 100
/// USD (and an EUR line); bob offers 10 XRP for 10 USD and 10 EUR for 10 USD.
fn crossing_state(fix: bool, rate: Option<u32>, alice_flags: u64, extra: &[&str]) -> LedgerState {
    let mut state = base(fix, extra);
    account(&mut state, &GW, rate);
    for id in [EGW, ALICE, BOB] {
        account(&mut state, &id, None);
    }
    line(&mut state, &ALICE, &GW, b"USD", "100", MAX, alice_flags);
    line(&mut state, &ALICE, &EGW, b"EUR", "0", "1000", 0);
    line(&mut state, &BOB, &GW, b"USD", "0", "1000", 0);
    line(&mut state, &BOB, &EGW, b"EUR", "10", "1000", 0);
    // Two offers from one owner: sequences 1 and 2.
    let mut sb = Sandbox::new(&state);
    let mut tx = offer_create(BOB, usd("10"), json!("10000000"), 0);
    assert_eq!(crate::tx::offer::OfferCreateTransactor.do_apply(&tx, &mut sb), TxResult::Success);
    tx = offer_create(BOB, usd("10"), eur("10"), 0);
    tx.sequence = 2;
    assert_eq!(crate::tx::offer::OfferCreateTransactor.do_apply(&tx, &mut sb), TxResult::Success);
    let mods = sb.into_modifications();
    apply_modifications(&mut state, mods).unwrap();
    state
}

/// `cross_prelude` on the crossing state's view.
fn prelude(state: &LedgerState, fix: bool, taker_in: &str, taker_out: EitherAmount, passive: bool) -> Option<(u32, EitherAmount, Quality)> {
    let mut sb = Sandbox::new(state);
    let ps = PaymentSandbox::new(&mut sb);
    crate::flow::offer_cross::cross_prelude(&ps, fix, &ALICE, &usd_asset(), usd_amt(taker_in), taker_out, usd_amt("100"), passive)
}

fn qe(exponent: i32, mantissa: u64) -> Quality {
    Quality((((exponent + 100) as u64) << 56) | mantissa)
}

/// G1 (3.4.1 OfferCreate.cpp:411-414): `multiplyRound` of a 9.999e95 USD
/// TakerGets by a 0.2% fee throws → None (tecINTERNAL). P4 (3.5.0 :453-506):
/// sendMax is the balance and the threshold is the own price (in/out =
/// 9.999999999999999e92 per drop) composed with the fee, rounded up:
/// 1.002e93. The own price at one drop (9.999999999999999e95) composed with
/// the fee overflows too: the threshold is the own price.
#[test]
fn the_gross_up_past_the_range_by_rule() {
    let state = crossing_state(false, Some(1_002_000_000), 0, &[]);
    assert_eq!(prelude(&state, false, MAX, EitherAmount::Xrp(1000), false), None, "G1");
    let (rate, send_max, threshold) = prelude(&state, true, MAX, EitherAmount::Xrp(1000), false).unwrap();
    assert_eq!((rate, send_max), (1_002_000_000, usd_amt("100")));
    assert_eq!(threshold, qe(78, 1_002_000_000_000_000), "{:x}", threshold.0);
    let (_, send_max, threshold) = prelude(&state, true, MAX, EitherAmount::Xrp(1), false).unwrap();
    assert_eq!(send_max, usd_amt("100"));
    assert_eq!(threshold, qe(80, 9_999_999_999_999_999), "the own price, {:x}", threshold.0);
    // The own price not representable (9.999e95 USD for 1e-11 EUR): zero.
    let (_, _, threshold) = prelude(&state, true, MAX, EitherAmount::Iou(iou("1e-11")), false).unwrap();
    assert_eq!(threshold, Quality(0));
    // P5: and passive leaves it at zero.
    let (_, _, threshold) = prelude(&state, true, MAX, EitherAmount::Iou(iou("1e-11")), true).unwrap();
    assert_eq!(threshold, Quality(0));
    // A gross-up in range: grossed sendMax, threshold from it, both rules.
    for fix in [false, true] {
        let (_, send_max, threshold) = prelude(&state, fix, "1000", EitherAmount::Xrp(1000), false).unwrap();
        assert_eq!(send_max, usd_amt("1002"));
        assert_eq!(threshold, qe(-15, 1_002_000_000_000_000));
    }
}

/// P5 (3.5.0 OfferCreate.cpp:513-519): a passive offer whose own price is not
/// representable (getRate 0, 9e95 USD for 1e-11 EUR, no fee). `++threshold`
/// wraps the zero to the worst quality before fixCleanup3_5_0; not under it.
/// A threshold that is not zero moves one notch either way.
#[test]
fn the_passive_increment_of_a_zero_threshold_by_rule() {
    let state = crossing_state(false, None, 0, &[]);
    let tiny = EitherAmount::Iou(iou("1e-11"));
    assert_eq!(prelude(&state, false, "9e95", tiny, false).unwrap().2, Quality(0));
    assert_eq!(prelude(&state, false, "9e95", tiny, true).unwrap().2, Quality(u64::MAX));
    assert_eq!(prelude(&state, true, "9e95", tiny, true).unwrap().2, Quality(0));
    for fix in [false, true] {
        let one = prelude(&state, fix, "10", EitherAmount::Iou(iou("10")), false).unwrap().2;
        assert_eq!(prelude(&state, fix, "10", EitherAmount::Iou(iou("10")), true).unwrap().2, Quality(one.0 - 1));
    }
}

/// G1 / P4 through `flowCross`: alice sells up to 9.999e95 USD (she holds 100)
/// for 1000 drops at a 0.2% fee. Before fixCleanup3_5_0: tecINTERNAL, nothing
/// crossed, takerAmount back. Under it: sendMax is her 100 USD, the threshold
/// admits bob's 10 XRP for 10 USD, and she gets her 1000 drops.
#[test]
fn flow_cross_gross_up_past_the_range_by_rule() {
    for fix in [false, true] {
        let state = crossing_state(fix, Some(1_002_000_000), 0, &[]);
        let mut sb = Sandbox::new(&state);
        let r = crate::flow::offer_cross::flow_cross(&mut sb, &ALICE, usd_asset(), usd_amt(MAX), Asset::XRP, EitherAmount::Xrp(1000), 0, None);
        if fix {
            assert_eq!(r.ter, TxResult::Success);
            assert_eq!(r.actual_out, EitherAmount::Xrp(1000));
            assert_eq!((r.after_in, r.after_out), (usd_amt("0"), EitherAmount::Xrp(0)), "fully crossed");
            assert_eq!(held(&sb, &ALICE, &GW, b"USD"), iou("99.998998"), "0.001 USD plus the 0.2% fee");
        } else {
            assert_eq!(r.ter, TxResult::TecInternal);
            assert!(r.removed.is_empty());
            assert_eq!((r.after_in, r.after_out), (usd_amt(MAX), EitherAmount::Xrp(1000)));
            assert_eq!(held(&sb, &ALICE, &GW, b"USD"), iou("100"));
            assert!(sb.exists(&keylet::offer_key(&BOB, 1)));
        }
    }
}

/// P5 through `flowCross`: passive, 9e95 USD for 1e-11 EUR. Before
/// fixCleanup3_5_0 the wrapped threshold admits bob's 10 EUR for 10 USD and
/// alice buys her 1e-11 EUR; the own rate is zero, so the rest is zero too
/// (`mulRound(0, rate 0)`): fully crossed. Under it nothing crosses and the
/// amounts come back whole. Not passive: no crossing under either rule (the
/// zero threshold admits nothing) — what used to be answered Malformed.
#[test]
fn flow_cross_passive_zero_threshold_by_rule() {
    let tiny = EitherAmount::Iou(iou("1e-11"));
    for fix in [false, true] {
        for passive in [false, true] {
            let state = crossing_state(fix, None, 0, &[]);
            let mut sb = Sandbox::new(&state);
            let flags = if passive { TF_PASSIVE } else { 0 };
            let r = crate::flow::offer_cross::flow_cross(&mut sb, &ALICE, usd_asset(), usd_amt("9e95"), eur_asset(), tiny, flags, None);
            if passive && !fix {
                assert_eq!(r.ter, TxResult::Success);
                assert_eq!(r.actual_out, tiny);
                assert_eq!((r.after_in, r.after_out), (usd_amt("0"), EitherAmount::Iou(IouAmount::ZERO)));
                assert_eq!(held(&sb, &ALICE, &EGW, b"EUR"), iou("1e-11"));
            } else {
                assert_ne!(r.ter, TxResult::Success, "fix={fix} passive={passive}");
                assert_ne!(r.ter, TxResult::Malformed);
                assert_eq!((r.after_in, r.after_out), (usd_amt("9e95"), tiny), "unchanged");
                assert_eq!(held(&sb, &ALICE, &EGW, b"EUR"), IouAmount::ZERO);
            }
        }
    }
}

/// P5 with tfSell: before fixCleanup3_5_0 the wrapped threshold lets alice buy
/// bob's 10 EUR with 10 USD, and afterCross then divides what is left of her
/// TakerGets by her own rate, zero: `divRoundStrict` throws "division by zero"
/// inside flowCross's `try` (3.4.1 OfferCreate.cpp:555-556, :577-581) —
/// tecINTERNAL. Under the amendment nothing crosses.
#[test]
fn flow_cross_passive_sell_zero_rate_by_rule() {
    let tiny = EitherAmount::Iou(iou("1e-11"));
    for fix in [false, true] {
        let state = crossing_state(fix, None, 0, &[]);
        let mut sb = Sandbox::new(&state);
        let r = crate::flow::offer_cross::flow_cross(&mut sb, &ALICE, usd_asset(), usd_amt("9e95"), eur_asset(), tiny, TF_PASSIVE | 0x0008_0000, None);
        if fix {
            assert_eq!(r.ter, TxResult::PathDry);
            assert_eq!((r.after_in, r.after_out), (usd_amt("9e95"), tiny));
        } else {
            assert_eq!(r.ter, TxResult::TecInternal);
            assert_eq!((r.after_in, r.after_out), (usd_amt("9e95"), tiny), "takerAmount back");
        }
    }
}

/// The whole OfferCreate (dispatch; SingleAssetVault selects the ported
/// engine, as ceil_out_tests do). G1: tecINTERNAL with the fee only before
/// fixCleanup3_5_0 — also when the strand would be refused (issuer-side
/// NoRipple on alice's USD line), because rippled grosses sendMax up before it
/// builds a strand. Under it the crossing (or, refused, the resting offer)
/// goes ahead.
#[test]
fn offer_create_gross_up_past_the_range_through_the_pipeline() {
    for refused in [false, true] {
        for fix in [false, true] {
            let flags = if refused { NO_RIPPLE_HIGH } else { 0 };
            let state = crossing_state(fix, Some(1_002_000_000), flags, &[am::SINGLE_ASSET_VAULT]);
            let mut sb = Sandbox::new(&state);
            let (r, applied) = crate::tx::dispatch::apply_on_sandbox(&offer_create(ALICE, json!("1000"), usd(MAX), 0), &mut sb);
            let mods = sb.into_modifications();
            let mut after = state.clone();
            apply_modifications(&mut after, mods).unwrap();
            let sb = Sandbox::new(&after);
            let alice: Value = serde_json::from_slice(&sb.read(&keylet::account_root_key(&ALICE)).unwrap()).unwrap();
            if fix {
                assert_eq!((r, applied), (TxResult::Success, true), "refused={refused}");
                if refused {
                    assert!(has_offer(&sb, &ALICE), "rests whole");
                    assert_eq!(held(&sb, &ALICE, &GW, b"USD"), iou("100"));
                } else {
                    assert!(held(&sb, &ALICE, &GW, b"USD") < iou("100"), "crossed");
                }
            } else {
                assert_eq!((r, applied), (TxResult::TecInternal, true), "refused={refused}: a tec, the fee is claimed");
                assert_eq!(alice["Balance"], json!((FUNDS - 10).to_string()), "only the fee");
                assert!(!has_offer(&sb, &ALICE));
                assert_eq!(held(&sb, &ALICE, &GW, b"USD"), iou("100"));
                assert!(sb.exists(&keylet::offer_key(&BOB, 1)));
            }
        }
    }
}

// ---- G4: a tick size on an own price that is not representable ------------

/// USD's issuer has TickSize 5; alice offers 9e95 USD for 1e-11 EUR, a price
/// getRate files as 0. 3.4.1 rounds that zero quality to zero (no MPTokensV2,
/// OfferCreate.cpp:721-748): a sell's TakerPays becomes zero — "Offer rounded
/// to zero", tesSUCCESS with the fee only, nothing crossed or placed; a buy
/// divides by the zero rate and throws — tefEXCEPTION, nothing applied. Not a
/// fixCleanup3_5_0 arm: the same under both rules. (Before, the offer went on
/// crossing and resting with its amounts untouched.)
#[test]
fn a_tick_size_on_an_unrepresentable_price() {
    for fix in [false, true] {
        for sell in [true, false] {
            let mut state = crossing_state(fix, None, 0, &[]);
            let k = keylet::account_root_key(&GW);
            let mut gw: Value = serde_json::from_slice(&Sandbox::new(&state).read(&k).unwrap()).unwrap();
            gw["TickSize"] = json!(5);
            put(&mut state, k, &gw);
            let mut sb = Sandbox::new(&state);
            let flags = if sell { 0x0008_0000 } else { 0 };
            let (r, applied) = crate::tx::dispatch::apply_on_sandbox(&offer_create(ALICE, eur("1e-11"), usd("9e95"), flags), &mut sb);
            let mods = sb.into_modifications();
            let mut after = state.clone();
            apply_modifications(&mut after, mods).unwrap();
            let sb = Sandbox::new(&after);
            if sell {
                assert_eq!((r, applied), (TxResult::Success, true), "fix={fix}");
                let alice: Value = serde_json::from_slice(&sb.read(&keylet::account_root_key(&ALICE)).unwrap()).unwrap();
                assert_eq!(alice["Balance"], json!((FUNDS - 10).to_string()), "only the fee");
            } else {
                assert_eq!((r, applied), (TxResult::TefException, false), "fix={fix}");
            }
            assert!(!has_offer(&sb, &ALICE), "nothing placed");
            assert!(sb.exists(&keylet::offer_key(&BOB, 2)), "nothing crossed");
            assert_eq!(held(&sb, &ALICE, &EGW, b"EUR"), IouAmount::ZERO);
            assert_eq!(held(&sb, &ALICE, &GW, b"USD"), iou("100"));
        }
    }
}

// ---- G5: resting an offer whose own price is not representable -------------

/// Alice offers 9e95 USD for 1e-11 EUR (getRate 0) and crosses nothing (not
/// passive: the zero threshold admits no offer). rippled rests it at
/// `keylet::quality(book, 0)`, the book base, ExchangeRate 0 (3.4.1
/// OfferCreate.cpp:945-961); the engine wrote the offer without a
/// BookDirectory and no page. Both rule states, both engines.
#[test]
fn an_unrepresentable_price_rests_at_the_book_base() {
    for (fix, extra) in [(false, &[][..]), (true, &[][..]), (false, &[am::SINGLE_ASSET_VAULT][..])] {
        let state = crossing_state(fix, None, 0, extra);
        let mut sb = Sandbox::new(&state);
        let (r, _) = crate::tx::dispatch::apply_on_sandbox(&offer_create(ALICE, eur("1e-11"), usd("9e95"), 0), &mut sb);
        assert_eq!(r, TxResult::Success);
        let offer: Value = serde_json::from_slice(&sb.read(&keylet::offer_key(&ALICE, 1)).unwrap()).unwrap();
        let dir = keylet::book_dir_key(&keylet::book_base(&cur(b"EUR"), &cur(b"USD"), &EGW, &GW), 0);
        assert_eq!(offer["BookDirectory"], json!(hex::encode_upper(dir.0)), "fix={fix} extra={extra:?}");
        let page: Value = serde_json::from_slice(&sb.read(&dir).unwrap()).unwrap();
        assert_eq!(page["ExchangeRate"], json!("0000000000000000"));
        assert!(sb.exists(&keylet::offer_key(&BOB, 2)), "nothing crossed");
    }
}
