//! R10 at AMMOffer::checkInvariant (AMMOffer.cpp:144-148 at tag 3.5.0):
//! `balances_.in + consumed.in` is XRPAmount arithmetic when the pool's IN
//! side is XRP.
//!
//! The pool holds 1,000,000 XRP (I = 1e12 drops) and 1,000,000 USD, no
//! trading fee. carol's order-book offer sells 0.001 USD for 85070600953606903
//! drops: a quality so poor that the single-path AMM offer anchored to it
//! (`changeSpotPriceQuality` → `getAMMOfferStartWithTakerPays`,
//! AMMHelpers.h:267-310) takes in i = sqrt(I·O·rate) − I ≈ 9.2233715e18
//! drops — representable, but I + i passes int64 by about 5e11. alice pays
//! dan 2,000,000 USD (partial) for up to 10,000 XRP; the reverse pass of the
//! XRP → USD book consumes that AMM offer whole and checks the pool's
//! product on `{I + i, O − o}`.
//!
//! - fixCleanup3_5_0 off (rippled 3.4.1, and 3.5.0 without the fix): the
//!   int64 sum wraps negative, the new product is negative, the invariant
//!   fails, BookStep throws FlowException(tecINVARIANT_FAILED)
//!   (BookStep.cpp:1140-1147), and the strand fails (StrandFlow.h:307-310):
//!   tecPATH_DRY, nothing moves.
//! - fixCleanup3_5_0 on: XRPAmount::operator+= throws std::overflow_error
//!   (XRPAmount.cpp:14-24); tryConsumeOffer rethrows it without MPTokensV2
//!   (BookStep.cpp:1118-1129), as does execOffer once the callback ran
//!   (:1031-1048); flow() is left and RippleCalc answers tecINTERNAL
//!   (RippleCalc.cpp:95-103), nothing applied.
use crate::ledger::amendments as am;
use crate::ledger::header::LedgerHeader;
use crate::ledger::keylet;
use crate::ledger::sandbox::{apply_modifications, Sandbox};
use crate::ledger::state::LedgerState;
use crate::ledger::transactor::{Transactor, TxFields, TxResult};
use serde_json::{json, Value};
use xrpl_core::types::Hash256;

const ALICE: [u8; 20] = [0x11; 20];
const CAROL: [u8; 20] = [0x13; 20];
const DAN: [u8; 20] = [0x14; 20];
const AMM: [u8; 20] = [0x50; 20];
const LP: [u8; 20] = [0x60; 20];
const GW: [u8; 20] = [0xA0; 20];
/// 10,000 XRP.
const FUNDS: u64 = 10_000_000_000;
/// The pool's XRP: 1,000,000 XRP.
const POOL_XRP: u64 = 1_000_000_000_000;
const POOL_USD: &str = "1000000";
/// carol's TakerPays for 0.001 USD.
const CAROL_PAYS: &str = "85070600953606903";

fn usd() -> [u8; 20] {
    let mut c = [0u8; 20];
    c[12..15].copy_from_slice(b"USD");
    c
}

fn usd_amount(value: &str) -> Value {
    json!({"currency": "USD", "issuer": hex::encode(GW), "value": value})
}

fn put(state: &mut LedgerState, key: Hash256, v: &Value) {
    state.state_map.insert(key, serde_json::to_vec(v).unwrap()).unwrap();
}

const ZERO_TXN: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn account(state: &mut LedgerState, id: &[u8; 20], drops: u64) {
    put(state, keylet::account_root_key(id), &json!({
        "LedgerEntryType": "AccountRoot", "Account": hex::encode(id), "Balance": drops.to_string(),
        "Sequence": 1, "OwnerCount": 1, "Flags": 0, "PreviousTxnID": ZERO_TXN, "PreviousTxnLgrSeq": 0,
    }));
}

/// `holder`'s line for `cur` to `issuer`, holding `held` (from the holder's side). The Balance's issuer is
/// rippled's noAccount (…01), as on mainnet: libxrpl does not load a line whose Balance names the all-zero
/// account (the oracle bundles are this ledger, binary).
fn line(state: &mut LedgerState, holder: &[u8; 20], issuer: &[u8; 20], cur: [u8; 20], held: &str) {
    let (lo, hi) = if holder < issuer { (holder, issuer) } else { (issuer, holder) };
    let bal = if holder < issuer || held == "0" { held.to_string() } else { format!("-{held}") };
    let code = hex::encode_upper(cur);
    let (low_limit, high_limit) = if holder < issuer { ("100000000", "0") } else { ("0", "100000000") };
    put(state, keylet::ripple_state_key(holder, issuer, &cur), &json!({
        "LedgerEntryType": "RippleState", "Flags": 0,
        "Balance": {"currency": code, "issuer": "0000000000000000000000000000000000000001", "value": bal},
        "LowLimit": {"currency": code, "issuer": hex::encode(lo), "value": low_limit},
        "HighLimit": {"currency": code, "issuer": hex::encode(hi), "value": high_limit},
        "LowNode": "0", "HighNode": "0", "PreviousTxnID": ZERO_TXN, "PreviousTxnLgrSeq": 0,
    }));
}

/// carol's TakerPays for 0.001 USD: the order-book quality the AMM offer is anchored to.
/// - OVERFLOW: in ≈ 9.2233715e18, I + in past int64 by ~5e11;
/// - BELOW: in + I = int64 max − 1e12, the largest anchored offer clear of the overflow — its quality
///   still overflows getRate's `muldiv` (rate 0), and the payment goes ahead;
/// - CONTROL: 2 XRP a USD, an ordinary anchored slice.
const OVERFLOW: &str = CAROL_PAYS;
const BELOW: &str = "85070573283491542";
const CONTROL: &str = "2000";

fn setup(extra: &[&str]) -> LedgerState {
    setup_with(extra, OVERFLOW)
}

fn setup_with(extra: &[&str], carol_pays: &str) -> LedgerState {
    let mut state = LedgerState::new_unverified(LedgerHeader {
        sequence: 100, total_coins: 100_000_000_000_000_000, parent_hash: Hash256([0; 32]),
        transaction_hash: Hash256([0; 32]), account_hash: Hash256([0; 32]),
        parent_close_time: 0, close_time: 10, close_time_resolution: 10, close_flags: 0,
    });
    let mut rules = vec![am::FIX_CLEANUP_3_2_0, am::FIX_CLEANUP_3_3_0, am::FIX_CLEANUP_3_4_0];
    rules.extend(extra);
    put(&mut state, keylet::amendments_key(), &json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": rules}));
    for id in [ALICE, CAROL, DAN, GW, LP] {
        account(&mut state, &id, FUNDS);
    }
    line(&mut state, &ALICE, &GW, usd(), "0");
    line(&mut state, &CAROL, &GW, usd(), "1");
    line(&mut state, &DAN, &GW, usd(), "0");
    // The pool: its XRP on the AMM account (a pseudo-account: AMMID, lsfDisableMaster | lsfDefaultRipple
    // | lsfDepositAuth), its USD on the AMM's line.
    let amm_key = keylet::amm_key(&[0; 20], &[0; 20], &usd(), &GW);
    put(&mut state, keylet::account_root_key(&AMM), &json!({
        "LedgerEntryType": "AccountRoot", "Account": hex::encode(AMM), "Balance": POOL_XRP.to_string(),
        "Sequence": 0, "OwnerCount": 1, "Flags": 0x0190_0000u64, "AMMID": hex::encode_upper(amm_key.0),
        "PreviousTxnID": ZERO_TXN, "PreviousTxnLgrSeq": 0,
    }));
    line(&mut state, &AMM, &GW, usd(), POOL_USD);
    let lp_cur = keylet::amm_lpt_currency(&[0; 20], &usd());
    put(&mut state, amm_key, &json!({
        "LedgerEntryType": "AMM", "Account": hex::encode(AMM), "OwnerNode": "0", "Flags": 0,
        "Asset": {"currency": "XRP"}, "Asset2": {"currency": "USD", "issuer": hex::encode(GW)},
        "LPTokenBalance": {"currency": hex::encode_upper(lp_cur), "issuer": hex::encode(AMM), "value": "1000000000"},
    }));
    line(&mut state, &LP, &AMM, lp_cur, "1000000000");
    let mut sb = Sandbox::new(&state);
    let offer = crate::tx::offer::OfferCreateTransactor;
    let carol = TxFields {
        account: CAROL, tx_type: "OfferCreate".to_string(), fee: 10, sequence: 1, ticket_seq: None, last_ledger_seq: None,
        fields: json!({"TakerPays": carol_pays, "TakerGets": usd_amount("0.001")}),
        inner_batch: false,
    };
    assert_eq!(offer.do_apply(&carol, &mut sb), TxResult::Success, "carol's offer");
    let mods = sb.into_modifications();
    apply_modifications(&mut state, mods).unwrap();
    assert!(Sandbox::new(&state).exists(&keylet::offer_key(&CAROL, 1)), "carol's offer rests");
    state
}

fn payment() -> TxFields {
    TxFields {
        account: ALICE, tx_type: "Payment".to_string(), fee: 10, sequence: 1, ticket_seq: None, last_ledger_seq: None,
        fields: json!({
            "Destination": hex::encode(DAN),
            "Amount": usd_amount("2000000"),
            "SendMax": FUNDS.to_string(),
            "Paths": [[{"currency": "USD", "issuer": hex::encode(GW)}]],
            "Flags": 0x0002_0000u64,
        }),
        inner_batch: false,
    }
}

fn usd_held(sb: &Sandbox, holder: &[u8; 20]) -> String {
    let l: Value = serde_json::from_slice(&sb.read(&keylet::ripple_state_key(holder, &GW, &usd())).unwrap()).unwrap();
    l["Balance"]["value"].as_str().unwrap().to_string()
}

fn xrp_of(sb: &Sandbox, id: &[u8; 20]) -> String {
    let r: Value = serde_json::from_slice(&sb.read(&keylet::account_root_key(id)).unwrap()).unwrap();
    r["Balance"].as_str().unwrap().to_string()
}

/// The overflow variant, both rule states: nothing moves. libxrpl 3.4.1 and 3.5.0 (off) answer tecPATH_DRY,
/// 3.5.0 (on) tecINTERNAL, on the same ledger (~/xrpl-ops/port350/audits/bundles/r10_amm_xrp_overflow.json);
/// before this port the engine took the offer and delivered 9899.8 USD.
#[test]
fn an_amm_offer_whose_xrp_in_passes_int64_with_the_pool() {
    for (fix, want) in [(false, TxResult::PathDry), (true, TxResult::TecInternal)] {
        let extra: Vec<&str> = if fix { vec![am::FIX_CLEANUP_3_5_0] } else { vec![] };
        let state = setup(&extra);
        let mut sb = Sandbox::new(&state);
        assert_eq!(crate::flow::payment_flow::apply_ripple_payment(&payment(), &mut sb), want, "fixCleanup3_5_0 {fix}");
        assert_eq!(usd_held(&sb, &DAN), "0", "fix {fix}");
        assert_eq!(xrp_of(&sb, &AMM), POOL_XRP.to_string(), "fix {fix}: the pool is untouched");
        assert_eq!(xrp_of(&sb, &ALICE), FUNDS.to_string(), "fix {fix}");
        assert!(sb.exists(&keylet::offer_key(&CAROL, 1)), "fix {fix}");
    }
}

/// Clear of the overflow — the anchored offer's quality still overflows getRate (rate 0, offer kept), and an
/// ordinary anchored slice: the payment fills from the pool, alike in both rule states (libxrpl agrees, NOOP).
#[test]
fn an_amm_offer_clear_of_the_overflow_fills() {
    for pays in [BELOW, CONTROL] {
        for fix in [false, true] {
            let extra: Vec<&str> = if fix { vec![am::FIX_CLEANUP_3_5_0] } else { vec![] };
            let state = setup_with(&extra, pays);
            let mut sb = Sandbox::new(&state);
            assert_eq!(crate::flow::payment_flow::apply_ripple_payment(&payment(), &mut sb), TxResult::Success, "{pays} fix {fix}");
            assert_eq!(usd_held(&sb, &DAN), "9899.8137423529", "{pays} fix {fix}");
            assert_eq!(xrp_of(&sb, &AMM), "1009998800000", "{pays} fix {fix}");
            assert!(sb.exists(&keylet::offer_key(&CAROL, 1)), "{pays} fix {fix}: the pool alone fills it");
        }
    }
}

/// `AMMOffer::checkInvariant` alone: an XRP-in offer whose in plus the pool passes int64 fails it (the wrap
/// rippled had before the fix), and under the fix also throws; one drop less passes.
#[test]
fn check_invariant_on_the_int64_edge() {
    use crate::flow::amm::AmmOffer;
    use crate::flow::amounts::{EitherAmount, IouAmount};
    use crate::flow::steps::Asset;
    use crate::flow::quality_function::Quality;
    let pool = 1_000_000_000_000i128;
    let edge = i64::MAX as i128 - pool;
    let usd_out = IouAmount { negative: false, mantissa: 9_999_998_915_797_886, exponent: -10 };
    let offer = |amount_in: i128| AmmOffer {
        owner: AMM, asset_in: Asset::XRP, asset_out: Asset { currency: usd(), issuer: Some(GW) },
        amount_in: EitherAmount::Xrp(amount_in), amount_out: EitherAmount::Iou(usd_out),
        balances_in: EitherAmount::Xrp(pool),
        balances_out: EitherAmount::Iou(IouAmount { negative: false, mantissa: 1_000_000_000_000_000, exponent: -9 }),
        quality: Quality(0), tfee: 0, multi_path: false, consumed: false, stand: None,
    };
    for fix in [false, true] {
        let _g = super::exception::FlowGuard::enter(fix);
        let o = offer(edge);
        assert!(o.check_invariant(EitherAmount::Xrp(edge), EitherAmount::Iou(usd_out)), "fix {fix}: at int64 max");
        assert!(!super::exception::thrown());
        let o = offer(edge + 1);
        assert!(!o.check_invariant(EitherAmount::Xrp(edge + 1), EitherAmount::Iou(usd_out)), "fix {fix}: one past");
        assert_eq!(super::exception::thrown(), fix, "only the fix throws");
    }
}

/// getRate (STAmount.cpp:425-446) on a native numerator whose `muldiv` passes 64 bits files rate 0:
/// `rate_encode_native` answers None there, where it used to underflow (a panic in a debug build).
#[test]
fn a_rate_whose_muldiv_passes_64_bits_is_none() {
    use crate::ledger::keylet::rate_encode_native;
    // 9223371536854776000 drops for 999999.8915797886 USD: muldiv ≈ 9.2e19 > 2^64.
    assert_eq!(rate_encode_native(9_223_371_536_854_776_000, 0, true, 9_999_998_915_797_886, -10, false), None);
    // 1e17 drops (a ledger amount's ceiling) for the smallest normalised USD mantissa stays in range.
    assert!(rate_encode_native(100_000_000_000_000_000, 0, true, 1_000_000_000_000_000, -15, false).is_some());
    // Finding 276 is unchanged: 1e17 drops for 1e11 of an IOU, muldiv 1e19 + 5 in [2^63, 2^64), filed at
    // 8446744073709552e-10 (#106963823).
    assert_eq!(
        rate_encode_native(100_000_000_000_000_000, 0, true, 1_000_000_000_000_000, -4, false),
        Some((90u64 << 56) | 8_446_744_073_709_552)
    );
}

/// The oracle's pre-state: every object of each variant's ledger, binary, written to
/// `$AUDIT_BUNDLE_DIR/pre_<variant>.json` (the Amendments object is left out: the bundle carries mainnet's).
#[test]
#[ignore]
fn dump_oracle_pre_states() {
    let Ok(dir) = std::env::var("AUDIT_BUNDLE_DIR") else { return };
    for (name, pays) in [("overflow", OVERFLOW), ("below", BELOW), ("control", CONTROL)] {
        let state = setup_with(&[], pays);
        let mut pre = serde_json::Map::new();
        for k in state.state_map.keys_with_prefix(&[]) {
            if k == keylet::amendments_key() {
                continue;
            }
            let mut v: Value = serde_json::from_slice(state.state_map.lookup(&k).unwrap()).unwrap();
            if let Some(o) = v.as_object_mut() {
                o.remove("index");
                if matches!(o.get("LedgerEntryType").and_then(|t| t.as_str()), Some("Offer")) {
                    o.entry("PreviousTxnID").or_insert(json!(ZERO_TXN));
                    o.entry("PreviousTxnLgrSeq").or_insert(json!(0));
                }
            }
            crate::ledger::canon::canon_for_encode(&mut v);
            let bytes = xrpl_core::codec::encode::encode_transaction_json(&v).unwrap_or_else(|e| panic!("{name} {k:?}: {e:?} {v}"));
            pre.insert(hex::encode_upper(k.0), json!(hex::encode_upper(bytes)));
        }
        std::fs::write(format!("{dir}/pre_{name}.json"), serde_json::to_vec_pretty(&Value::Object(pre)).unwrap()).unwrap();
    }
}

/// Quality(0) end to end (mainnet today, both rule states): an AMM whose price getRate cannot represent. The
/// attacker GW issues FOO and BAR; the pool holds 1e-81 FOO and 1e20 BAR, a price of 1e-101 FOO per BAR, past
/// the STAmount floor, so `Quality{balances}` is getRate's 0 (STAmount.cpp:425-446 at 3.5.0).
/// - A Payment on the default path alone (one strand, so the pool is single-path): the pool's maxOffer is at
///   Quality(0), `composedQuality` keeps the strand's bound at Quality(0) (Quality.cpp:150-168), and the strand's
///   fill, 1e-81 FOO for 5e19 BAR, is itself Quality(0) (`Quality q(f.out, f.in)`, StrandFlow.h:813), which no
///   limit rejects: dan is paid. With a CLOB offer on the book, the pool's spot, Quality(0), beats it
///   (AMMLiquidity.cpp:150-158: neither `spotPriceQ <= clobQuality` nor `withinRelativeDistance`), and the pool
///   fills first.
/// - An OfferCreate giving 1 FOO for 5e19 BAR: an IOU/IOU crossing has two strands (the XRP bridge), so the pool is
///   ranked in multi-path mode, where its first Fibonacci offer is 0.00025 × 1e-81 FOO, under the IOU floor: "no
///   valid offer" (AMMLiquidity.cpp:206-217), no tip, the strand is dropped and nothing crosses; alice's offer rests.
/// libxrpl agrees on each (overflow_differential `q0_amm_*`).
mod q0_amm {
    use super::*;
    use crate::flow::amounts::EitherAmount;
    use crate::flow::steps::Asset;

    const BOB_LP: [u8; 20] = [0x61; 20];

    fn cur(code: &[u8; 3]) -> [u8; 20] {
        let mut c = [0u8; 20];
        c[12..15].copy_from_slice(code);
        c
    }

    fn amt(code: &str, value: &str) -> Value {
        json!({"currency": code, "issuer": hex::encode(GW), "value": value})
    }

    /// `holder` may hold up to 1e30 of `code`.
    fn open_limit(state: &mut LedgerState, holder: &[u8; 20], code: &[u8; 3]) {
        let k = keylet::ripple_state_key(holder, &GW, &cur(code));
        let mut l: Value = serde_json::from_slice(state.state_map.lookup(&k).unwrap()).unwrap();
        l["LowLimit"]["value"] = json!("1e30");
        put(state, k, &l);
    }

    pub(super) fn state(fix: bool, clob: bool) -> LedgerState {
        let mut state = LedgerState::new_unverified(LedgerHeader {
            sequence: 100, total_coins: 100_000_000_000_000_000, parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]), account_hash: Hash256([0; 32]),
            parent_close_time: 0, close_time: 10, close_time_resolution: 10, close_flags: 0,
        });
        let mut rules = vec![am::FIX_CLEANUP_3_2_0, am::FIX_CLEANUP_3_3_0, am::FIX_CLEANUP_3_4_0];
        if fix {
            rules.push(am::FIX_CLEANUP_3_5_0);
        }
        put(&mut state, keylet::amendments_key(), &json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": rules}));
        for id in [ALICE, CAROL, DAN, GW, BOB_LP] {
            account(&mut state, &id, FUNDS);
        }
        let (foo, bar) = (cur(b"FOO"), cur(b"BAR"));
        line(&mut state, &ALICE, &GW, foo, "1");
        line(&mut state, &ALICE, &GW, bar, "0");
        line(&mut state, &DAN, &GW, bar, "0");
        open_limit(&mut state, &ALICE, b"BAR");
        open_limit(&mut state, &DAN, b"BAR");
        line(&mut state, &CAROL, &GW, foo, "0");
        line(&mut state, &CAROL, &GW, bar, "10");
        let amm_key = keylet::amm_key(&foo, &GW, &bar, &GW);
        put(&mut state, keylet::account_root_key(&AMM), &json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(AMM), "Balance": "0",
            "Sequence": 0, "OwnerCount": 1, "Flags": 0x0190_0000u64, "AMMID": hex::encode_upper(amm_key.0),
            "PreviousTxnID": ZERO_TXN, "PreviousTxnLgrSeq": 0,
        }));
        line(&mut state, &AMM, &GW, foo, "1e-81");
        line(&mut state, &AMM, &GW, bar, "1e20");
        let lp_cur = keylet::amm_lpt_currency(&foo, &bar);
        put(&mut state, amm_key, &json!({
            "LedgerEntryType": "AMM", "Account": hex::encode(AMM), "OwnerNode": "0", "Flags": 0, "TradingFee": 0,
            "Asset": {"currency": "FOO", "issuer": hex::encode(GW)}, "Asset2": {"currency": "BAR", "issuer": hex::encode(GW)},
            "LPTokenBalance": {"currency": hex::encode_upper(lp_cur), "issuer": hex::encode(AMM), "value": "1e-30"},
        }));
        line(&mut state, &BOB_LP, &AMM, lp_cur, "1e-30");
        if clob {
            // carol sells 1 BAR for 1 FOO.
            let mut sb = Sandbox::new(&state);
            let carol = TxFields {
                account: CAROL, tx_type: "OfferCreate".to_string(), fee: 10, sequence: 1, ticket_seq: None, last_ledger_seq: None,
                fields: json!({"TakerPays": amt("FOO", "1"), "TakerGets": amt("BAR", "1")}),
                inner_batch: false,
            };
            assert_eq!(crate::tx::offer::OfferCreateTransactor.do_apply(&carol, &mut sb), TxResult::Success, "carol's offer");
            let mods = sb.into_modifications();
            apply_modifications(&mut state, mods).unwrap();
        }
        state
    }

    fn held(sb: &Sandbox, holder: &[u8; 20], code: &[u8; 3]) -> crate::tx::offer::Me {
        crate::tx::amm_swap::n_norm_pub(crate::tx::amm_swap::holds(sb, holder, &crate::tx::offer::Leg { xrp: false, cur: cur(code), issuer: GW }))
    }

    #[test]
    fn a_quality_zero_amm_offer_fills_a_single_strand_payment() {
        for clob in [false, true] {
            for fix in [false, true] {
                let st = state(fix, clob);
                let pool_bar = held(&Sandbox::new(&st), &AMM, b"BAR");
                let mut sb = Sandbox::new(&st);
                let pay = TxFields {
                    account: ALICE, tx_type: "Payment".to_string(), fee: 10, sequence: 1, ticket_seq: None, last_ledger_seq: None,
                    fields: json!({"Destination": hex::encode(DAN), "Amount": amt("BAR", "5e19"), "SendMax": amt("FOO", "1"), "Flags": 0x0002_0000u64}),
                    inner_batch: false,
                };
                assert_eq!(crate::flow::payment_flow::apply_ripple_payment(&pay, &mut sb), TxResult::Success, "clob {clob} fix {fix}");
                assert!(held(&sb, &DAN, b"BAR").0 > 0, "clob {clob} fix {fix}: dan is paid");
                assert!(held(&sb, &AMM, b"BAR") != pool_bar, "clob {clob} fix {fix}: from the pool");
                if clob {
                    assert!(sb.exists(&keylet::offer_key(&CAROL, 1)), "fix {fix}: the pool's better price fills it, carol's offer stays");
                }
            }
        }
    }

    #[test]
    fn an_iou_crossing_ranks_the_pool_in_multi_path_and_finds_no_offer() {
        let foo = Asset { currency: cur(b"FOO"), issuer: Some(GW) };
        let bar = Asset { currency: cur(b"BAR"), issuer: Some(GW) };
        let iou = |v: &str| {
            let (m, e) = crate::ledger::keylet::amount_mant_exp(&json!({"currency": "FOO", "issuer": hex::encode(GW), "value": v})).unwrap();
            EitherAmount::Iou(crate::flow::amounts::IouAmount::from_me(false, (m, e)))
        };
        for clob in [false, true] {
            for fix in [false, true] {
                for want in ["1000", "5e19"] {
                    let st = state(fix, clob);
                    let pool_bar = held(&Sandbox::new(&st), &AMM, b"BAR");
                    let mut sb = Sandbox::new(&st);
                    let r = crate::flow::offer_cross::flow_cross(&mut sb, &ALICE, foo, iou("1"), bar, iou(want), 0, None);
                    assert_eq!(r.actual_out.signum(), 0, "clob {clob} fix {fix} {want}: nothing crosses");
                    assert_eq!(held(&sb, &AMM, b"BAR"), pool_bar, "clob {clob} fix {fix} {want}: the pool is untouched");
                }
            }
        }
    }
    #[test]
    fn composition_and_get_rate_at_quality_zero() {
        use crate::flow::book_step::try_composed_quality;
        use crate::flow::quality_function::Quality;
        let one = Quality(crate::ledger::keylet::rate_encode_native(1, 0, false, 1, 0, false).unwrap());
        assert_eq!(try_composed_quality(Quality(0), one), Ok(Quality(0)), "lhs zero");
        assert_eq!(try_composed_quality(one, Quality(0)), Ok(Quality(0)), "rhs zero");
        assert_eq!(try_composed_quality(one, one), Ok(one));
        // getRate's exponent range: the pool's 1e-81 / 1e20 is under the floor (rate 0); in range it encodes.
        let spot = crate::tx::amm_swap::get_rate_pub((1_000_000_000_000_000, -96), (1_000_000_000_000_000, 5));
        assert_eq!(spot, 0);
        assert_eq!(crate::tx::amm_swap::get_rate_pub((1, 0), (1, 0)), one.0);
        assert_eq!(crate::tx::amm_swap::get_rate_pub((1_000_000_000_000_000, 80), (1, -81)), 0, "over the ceiling");
    }
}

/// fixAMMv1_2's fallback (AMMLiquidity.cpp:207-212 at 3.4.1, :184-189 at 3.5.0): when `changeSpotPriceQuality`
/// fails beside a CLOB tip, a single-path pool offers `maxOffer` if its amounts' quality beats the tip, and that
/// offer carries the pool's SPOT quality, `Quality{balances}`, as every maxOffer does (:141-142 / :118-119). The
/// spot is what the book step's tip is, and what flow()'s crossing check bounds a strand by (StrandFlow.h:708-713
/// at 3.4.1, :776-781 at 3.5.0).
///
/// The pool holds 1 USD and 1000000023 drops; carol's tip on the USD→XRP book sells 1 drop for 1e8 USD, 1e-17 of
/// the spot. XRP out, so getAMMOfferStartWithTakerGets (AMMHelpers.h:201-241 at 3.4.1): b = −2·O, c = O² − I·O/r,
/// and at sixteen digits b² = 4000000184000002e3, 4c = 4000000184000004e3, d < 0, solveQuadraticEqSmallest fails,
/// and the fallback's 990000022 drops (for 99.000… USD) are offered at the spot. At 1000000000 drops c rounds to
/// O², d = 0, and the anchored offer (the whole pool, reduced to 999900000 drops) is filed at its own quality.
/// maker4 sells 1e-10 EUR for 10 XRP. alice's crossing, 0.4 USD for 2e-9 EUR, has the XRP bridge alone (no
/// USD→EUR liquidity): its bound is the spot × maker4's price, 1e-8 EUR per USD, inside the limit (5e-9), and it
/// takes maker4's offer through the pool; at the fallback's amounts' quality (1e-10) the strand was skipped.
/// libxrpl 3.4.1 and 3.5.0 (fixCleanup3_5_0 off and on) agree (overflow_differential `ammmax_*`, 2026-12-05).
mod amm_max_offer {
    use super::*;
    use crate::flow::amm::{AmmContext, AmmLiquidity, SharedAmmContext};
    use crate::flow::amounts::{EitherAmount, IouAmount};
    use crate::flow::quality_function::Quality;
    use crate::flow::steps::Asset;
    use std::cell::RefCell;
    use std::rc::Rc;

    const EGW: [u8; 20] = [0xA1; 20];
    const MAKER4: [u8; 20] = [0x15; 20];
    /// d < 0: fixAMMv1_2's fallback.
    const FALLBACK: u64 = 1_000_000_023;
    /// d = 0: the anchored offer.
    const WHOLE_POOL: u64 = 1_000_000_000;

    fn eur() -> [u8; 20] {
        let mut c = [0u8; 20];
        c[12..15].copy_from_slice(b"EUR");
        c
    }

    fn eur_amount(value: &str) -> Value {
        json!({"currency": "EUR", "issuer": hex::encode(EGW), "value": value})
    }

    fn usd_asset() -> Asset {
        Asset { currency: usd(), issuer: Some(GW) }
    }

    fn iou(v: &Value) -> EitherAmount {
        EitherAmount::Iou(IouAmount::from_me(false, crate::ledger::keylet::amount_mant_exp(v).unwrap()))
    }

    fn place(state: &mut LedgerState, account: [u8; 20], pays: Value, gets: Value) {
        let mut sb = Sandbox::new(state);
        let tx = TxFields {
            account, tx_type: "OfferCreate".to_string(), fee: 10, sequence: 1, ticket_seq: None, last_ledger_seq: None,
            fields: json!({"TakerPays": pays, "TakerGets": gets}),
            inner_batch: false,
        };
        assert_eq!(crate::tx::offer::OfferCreateTransactor.do_apply(&tx, &mut sb), TxResult::Success, "a resting offer");
        let mods = sb.into_modifications();
        apply_modifications(state, mods).unwrap();
        assert!(Sandbox::new(state).exists(&keylet::offer_key(&account, 1)), "it rests");
    }

    fn state(pool_drops: u64) -> LedgerState {
        let mut state = LedgerState::new_unverified(LedgerHeader {
            sequence: 100, total_coins: 100_000_000_000_000_000, parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]), account_hash: Hash256([0; 32]),
            parent_close_time: 0, close_time: 10, close_time_resolution: 10, close_flags: 0,
        });
        let rules = vec![am::FIX_CLEANUP_3_2_0, am::FIX_CLEANUP_3_3_0, am::FIX_CLEANUP_3_4_0];
        put(&mut state, keylet::amendments_key(), &json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": rules}));
        for id in [ALICE, CAROL, MAKER4, GW, EGW, LP] {
            account(&mut state, &id, FUNDS);
        }
        line(&mut state, &ALICE, &GW, usd(), "100");
        line(&mut state, &ALICE, &EGW, eur(), "0");
        line(&mut state, &CAROL, &GW, usd(), "0");
        line(&mut state, &MAKER4, &EGW, eur(), "1");
        // The books first, so that placing them crosses nothing: carol 1 drop for 1e8 USD, maker4 1e-10 EUR for 10 XRP.
        place(&mut state, CAROL, usd_amount("1e8"), json!("1"));
        place(&mut state, MAKER4, json!("10000000"), eur_amount("1e-10"));
        let amm_key = keylet::amm_key(&[0; 20], &[0; 20], &usd(), &GW);
        put(&mut state, keylet::account_root_key(&AMM), &json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(AMM), "Balance": pool_drops.to_string(),
            "Sequence": 0, "OwnerCount": 1, "Flags": 0x0190_0000u64, "AMMID": hex::encode_upper(amm_key.0),
            "PreviousTxnID": ZERO_TXN, "PreviousTxnLgrSeq": 0,
        }));
        line(&mut state, &AMM, &GW, usd(), "1");
        let lp_cur = keylet::amm_lpt_currency(&[0; 20], &usd());
        put(&mut state, amm_key, &json!({
            "LedgerEntryType": "AMM", "Account": hex::encode(AMM), "OwnerNode": "0", "Flags": 0, "TradingFee": 0,
            "Asset": {"currency": "XRP"}, "Asset2": {"currency": "USD", "issuer": hex::encode(GW)},
            "LPTokenBalance": {"currency": hex::encode_upper(lp_cur), "issuer": hex::encode(AMM), "value": "31622.77660168379"},
        }));
        line(&mut state, &LP, &AMM, lp_cur, "31622.77660168379");
        state
    }

    /// `Quality{TAmounts{in, out}}` of USD in, drops out.
    fn quality(usd_in: (u128, i32), drops_out: u128) -> Quality {
        Quality(crate::ledger::keylet::rate_encode_native(usd_in.0, usd_in.1, false, drops_out, 0, true).unwrap())
    }

    #[test]
    fn the_fallback_max_offer_is_filed_at_the_spot() {
        // carol's tip: 1e8 USD for 1 drop.
        let tip = quality((1, 8), 1);
        for (pool, out) in [(FALLBACK, 990_000_022i128), (WHOLE_POOL, 999_900_000)] {
            let st = state(pool);
            let sb = Sandbox::new(&st);
            let ctx: SharedAmmContext = Rc::new(RefCell::new(AmmContext::new(ALICE, false)));
            let pool_offer = AmmLiquidity::discover(&sb, &ctx, &usd_asset(), &Asset::XRP).expect("the pool");
            let o = pool_offer.get_offer(&sb, Some(tip)).expect("an offer beside the tip");
            assert_eq!(o.amount_out, EitherAmount::Xrp(out), "pool {pool}");
            let EitherAmount::Iou(i) = o.amount_in else { panic!("USD in") };
            let own = quality((i.mantissa as u128, i.exponent), out as u128);
            let spot = quality((1, 0), pool as u128);
            assert!(own.0 < tip.0, "pool {pool}: the offer's own quality beats the tip");
            if pool == FALLBACK {
                // maxOffer: 99% of the pool, at the spot.
                assert_eq!(o.quality, spot, "the fallback is filed at Quality{{balances}}");
                assert_ne!(o.quality, own);
            } else {
                assert_eq!(o.quality, own, "the anchored offer is filed at Quality{{*amounts}}");
            }
        }
    }

    #[test]
    fn a_bridged_crossing_takes_the_pool_through_the_fallback() {
        let eur_asset = Asset { currency: eur(), issuer: Some(EGW) };
        for (pool, crosses) in [(FALLBACK, true), (WHOLE_POOL, false)] {
            let st = state(pool);
            let mut sb = Sandbox::new(&st);
            let r = crate::flow::offer_cross::flow_cross(&mut sb, &ALICE, usd_asset(), iou(&usd_amount("0.4")), eur_asset, iou(&eur_amount("2e-9")), 0, None);
            // flow() answers tecPATH_DRY for a crossing that takes nothing (StrandFlow.h's `actualOut == 0`); the
            // offer then rests whole.
            assert_eq!(r.ter, if crosses { TxResult::Success } else { TxResult::PathDry }, "pool {pool}");
            if crosses {
                // libxrpl 3.4.1 / 3.5.0: maker4's offer is taken; the pool parts with 1e7 drops for 0.0101… USD.
                assert_eq!(r.actual_out, iou(&eur_amount("1e-10")), "pool {pool}");
                assert_eq!(xrp_of(&sb, &AMM), "990000023");
                assert_eq!(usd_held(&sb, &AMM), "1.010101009866341");
                assert_eq!(usd_held(&sb, &ALICE), "99.98989899013366");
                assert!(!sb.exists(&keylet::offer_key(&MAKER4, 1)), "maker4's offer is taken");
            } else {
                assert_eq!(r.actual_out.signum(), 0, "pool {pool}: nothing crosses");
                assert_eq!(xrp_of(&sb, &AMM), pool.to_string());
                assert!(sb.exists(&keylet::offer_key(&MAKER4, 1)));
            }
        }
    }
}
