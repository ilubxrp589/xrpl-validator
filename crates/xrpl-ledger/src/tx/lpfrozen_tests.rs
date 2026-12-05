//! fixFrozenLPTokenTransfer (rippled 2.4; ON on mainnet): an AMM's LPToken is
//! frozen for a holder while either pool asset is (`isLPTokenFrozen`, 3.4.1
//! View.cpp:173-181, unchanged at 3.5.0). rippled reads it in two places:
//!
//! - `getLineIfUsable` (3.4.1 TokenHelpers.cpp:293-312): every `accountHolds`
//!   / `accountFunds` under ZeroIfFrozen — an offer owner's funds in the offer
//!   stream (live and cancelView), OfferCreate's preclaim and flowCross, the
//!   CheckCash and NFT funds checks, AMMCreate's funds check;
//! - `checkFreeze` (StepChecks.h:50-63): a DirectStep into an AMM account —
//!   the LPToken going back to its issuer — is terNO_LINE.
//!
//! The cases are LPTokenTransfer_test.cpp's (3.4.1 = 3.5.0 for these: testDirectStep,
//! testBookStep, testOfferCreation, testOfferCrossing, testCheck, testNFTOffers)
//! on `tx::lptoken_auth::tests::pool` (alice holds all 10000 LPTokens of the
//! USD/EUR pool; gw issues USD, gw2 EUR), each with the amendment OFF (the
//! ledger before it) and ON (mainnet today). "Frozen" is the pool asset's
//! issuer freezing alice's line (its side of the line) unless said otherwise.
//! The ported flow runs through `apply_ripple_payment` / `flow_cross`, or
//! through the pipeline with SingleAssetVault (which selects it, as in
//! `fix350_lptoken_tests`); the model engine through the pipeline without it.
use crate::flow::amounts::{EitherAmount, IouAmount};
use crate::flow::steps::Asset;
use crate::flow::view::{AuthHandling, FreezeHandling, StepCheckError};
use crate::ledger::amendments as am;
use crate::ledger::keylet;
use crate::ledger::sandbox::{apply_modifications, Sandbox};
use crate::ledger::state::LedgerState;
use crate::ledger::transactor::{Transactor, TxFields, TxResult};
use crate::tx::lptoken_auth::tests::*;
use crate::tx::offer::Me;
use serde_json::{json, Value};
use xrpl_core::types::Hash256;

/// The issuer's freeze on a holder's line (gw and gw2 sort above every holder).
const LSF_HIGH_FREEZE: u64 = 0x0080_0000;
/// The holder's own freeze and deep freeze on its side.
const LSF_LOW_FREEZE: u64 = 0x0040_0000;
const LSF_LOW_DEEP_FREEZE: u64 = 0x0200_0000;
const LSF_GLOBAL_FREEZE: u64 = 0x0040_0000;

fn rules(fix: bool, port: bool) -> Vec<&'static str> {
    let mut r = Vec::new();
    if fix {
        r.push(am::FIX_FROZEN_LP_TOKEN_TRANSFER);
    }
    if port {
        r.push(am::SINGLE_ASSET_VAULT);
    }
    r
}

/// The pool, bob and carol with empty LPToken lines.
fn world(fix: bool, port: bool) -> LedgerState {
    let mut st = pool(&rules(fix, port), false);
    for who in [BOB, CAROL] {
        line(&mut st, &who, &AMM_ACCT, lpt(), "0", 0);
    }
    st
}

/// gw2 freezes alice's EUR line (its side; the line stays authorized).
fn freeze_alice_eur(st: &mut LedgerState) {
    line(st, &ALICE, &GW2, cur("EUR"), "0", EUR_AUTH | LSF_HIGH_FREEZE);
}

fn unfreeze_alice_eur(st: &mut LedgerState) {
    line(st, &ALICE, &GW2, cur("EUR"), "0", EUR_AUTH);
}

fn tx(account: [u8; 20], tx_type: &str, sequence: u32, fields: Value) -> TxFields {
    TxFields {
        account,
        tx_type: tx_type.to_string(),
        fee: 10,
        sequence,
        ticket_seq: None,
        last_ledger_seq: None,
        fields,
        inner_batch: false,
    }
}

fn lpt_amount(value: &str) -> Value {
    json!({"currency": hex::encode_upper(lpt()), "issuer": hex::encode(AMM_ACCT), "value": value})
}

fn lpt_asset() -> Asset {
    Asset { currency: lpt(), issuer: Some(AMM_ACCT) }
}

fn lpt_iou(v: u64) -> EitherAmount {
    EitherAmount::Iou(IouAmount::from_me(false, (v as u128, 0)))
}

fn lpt_held(sb: &Sandbox, who: &[u8; 20]) -> Me {
    crate::tx::amm_swap::n_norm_pub(crate::tx::amm_swap::holds(sb, who, &crate::tx::offer::Leg { xrp: false, cur: lpt(), issuer: AMM_ACCT }))
}

fn me(v: u128) -> Me {
    crate::tx::amm_swap::n_norm_pub((v, 0))
}

type Mods = std::collections::HashMap<Hash256, crate::ledger::sandbox::SandboxEntry>;

fn commit(st: &mut LedgerState, mods: Mods) {
    apply_modifications(st, mods).unwrap();
}

/// The whole pipeline on `st`, kept when the transaction applied.
fn apply(st: &mut LedgerState, t: &TxFields) -> TxResult {
    let mut sb = Sandbox::new(st);
    let (r, _) = crate::tx::dispatch::apply_on_sandbox(t, &mut sb);
    let mods = sb.into_modifications();
    commit(st, mods);
    r
}

fn sequence(st: &LedgerState, who: &[u8; 20]) -> u32 {
    let b = Sandbox::new(st).read(&keylet::account_root_key(who)).unwrap();
    serde_json::from_slice::<Value>(&b).unwrap()["Sequence"].as_u64().unwrap() as u32
}

/// `owner` offers `gets` for `pays`, placed as it stands over an empty counter-book.
fn place_offer(st: &mut LedgerState, owner: [u8; 20], seq: u32, pays: Value, gets: Value) -> Hash256 {
    let mut sb = Sandbox::new(st);
    let t = tx(owner, "OfferCreate", seq, json!({"TakerPays": pays, "TakerGets": gets}));
    assert_eq!(crate::tx::offer::OfferCreateTransactor.do_apply(&t, &mut sb), TxResult::Success);
    let mods = sb.into_modifications();
    commit(st, mods);
    let key = keylet::offer_key(&owner, seq);
    assert!(Sandbox::new(st).exists(&key), "the offer rests");
    key
}

fn offer_gets(st: &LedgerState, key: &Hash256) -> Option<Me> {
    let b = Sandbox::new(st).read(key)?;
    let v: Value = serde_json::from_slice(&b).unwrap();
    Some(crate::tx::amm_swap::n_norm_pub(keylet::amount_mant_exp(&v["TakerGets"]).unwrap()))
}

fn pay_lpt(from: [u8; 20], to: [u8; 20], seq: u32, value: &str) -> TxFields {
    tx(from, "Payment", seq, json!({"Destination": hex::encode(to), "Amount": lpt_amount(value)}))
}

// ─── the helper: getLineIfUsable's arm and isLPTokenFrozen ───

/// Which freezes make the LPToken unusable for alice: the pool asset issuer's
/// side of her line (either pool asset), its global freeze (no line needed);
/// not her own freeze or deep freeze on her side. Only with the amendment.
#[test]
fn which_freezes_make_an_lptoken_unusable() {
    for eur_first in [false, true] {
        for fix in [false, true] {
            let base = pool(&rules(fix, false), eur_first);
            let unusable = |st: &LedgerState, who: &[u8; 20]| crate::flow::view::lp_token_line_unusable(&Sandbox::new(st), who, &AMM_ACCT);
            assert!(!unusable(&base, &ALICE), "nothing frozen");

            let mut st = base.clone();
            freeze_alice_eur(&mut st);
            assert_eq!(unusable(&st, &ALICE), fix, "gw2 froze alice's EUR (eur_first {eur_first})");
            assert!(!unusable(&st, &BOB), "bob's own lines are not frozen");

            let mut st = base.clone();
            line(&mut st, &ALICE, &GW, cur("USD"), "0", LSF_HIGH_FREEZE);
            assert_eq!(unusable(&st, &ALICE), fix, "gw froze alice's USD");

            let mut st = base.clone();
            root(&mut st, &GW, LSF_GLOBAL_FREEZE, json!({}));
            assert_eq!(unusable(&st, &ALICE), fix, "gw's global freeze, alice has no USD line");
            assert_eq!(unusable(&st, &BOB), fix, "a global freeze is everyone's");

            let mut st = base.clone();
            line(&mut st, &ALICE, &GW2, cur("EUR"), "0", EUR_AUTH | LSF_LOW_FREEZE | LSF_LOW_DEEP_FREEZE);
            assert!(!unusable(&st, &ALICE), "alice's own freeze and deep freeze are not isFrozen");

            // An ordinary issuer is not an LPToken issuer; its line is judged as before.
            let mut st = base.clone();
            freeze_alice_eur(&mut st);
            assert!(!crate::flow::view::lp_token_line_unusable(&Sandbox::new(&st), &ALICE, &GW));
        }
    }
}

/// An XRP pool asset is never frozen; the IOU side still is.
#[test]
fn an_xrp_pool_asset_is_never_frozen() {
    for fix in [false, true] {
        let mut st = pool(&rules(fix, false), false);
        let mut amm: Value = serde_json::from_slice(&Sandbox::new(&st).read(&amm_key()).unwrap()).unwrap();
        amm["Asset"] = json!({"currency": "XRP"});
        put(&mut st, amm_key(), amm);
        root(&mut st, &GW, LSF_GLOBAL_FREEZE, json!({}));
        let unusable = |st: &LedgerState| crate::flow::view::lp_token_line_unusable(&Sandbox::new(st), &ALICE, &AMM_ACCT);
        assert!(!unusable(&st), "USD left the pool: gw's freeze is not the pool's");
        freeze_alice_eur(&mut st);
        assert_eq!(unusable(&st), fix);
    }
}

/// getLineIfUsable fails closed under the amendment: no issuer root, or an AMM
/// account without its AMM object, gives no line (TokenHelpers.cpp:299-310);
/// checkFreeze answers the missing AMM object tecINTERNAL (StepChecks.h:55-57)
/// and lets a missing destination root pass.
#[test]
fn a_missing_issuer_or_amm_object_fails_closed() {
    for fix in [false, true] {
        let mut st = pool(&rules(fix, false), false);
        st.state_map.delete(&amm_key()).unwrap();
        let sb = Sandbox::new(&st);
        assert_eq!(crate::flow::view::lp_token_line_unusable(&sb, &ALICE, &AMM_ACCT), fix);
        let want = if fix { Err(StepCheckError::Code(TxResult::TecInternal)) } else { Ok(()) };
        assert_eq!(crate::flow::view::check_freeze(&sb, &ALICE, &AMM_ACCT, &lpt()), want);
        let nobody = [0x77; 20];
        assert_eq!(crate::flow::view::lp_token_line_unusable(&sb, &ALICE, &nobody), fix, "no issuer root");
        assert_eq!(crate::flow::view::check_freeze(&sb, &ALICE, &nobody, &lpt()), Ok(()));
    }
}

/// The funds reads: accountHolds (the port's `account_holds_iou`, ZeroIfFrozen
/// only), the engine's `available`, and the vault transactors' `account_holds`.
#[test]
fn the_funds_reads_zero_a_frozen_lptoken() {
    for fix in [false, true] {
        let mut st = pool(&rules(fix, false), false);
        freeze_alice_eur(&mut st);
        let mut sb = Sandbox::new(&st);
        let held = if fix { IouAmount::ZERO } else { IouAmount::from_me(false, (10_000, 0)) };
        let lpt_h = crate::tx::mpt::HeldAsset::Iou { currency: lpt(), issuer: AMM_ACCT };
        let holding = crate::tx::holding::account_holds(&sb, &ALICE, &lpt_h, true, false);
        let holding_full = crate::tx::holding::account_holds_full(&sb, &ALICE, &lpt_h, true, false).unwrap();
        assert_eq!(holding.is_zero(), fix);
        assert_eq!(holding_full.is_zero(), fix);
        assert!(!crate::tx::holding::account_holds(&sb, &ALICE, &lpt_h, false, false).is_zero(), "IgnoreFreeze reads the line");
        let avail = crate::tx::offer::available(&sb, &ALICE, &crate::tx::offer::Leg { xrp: false, cur: lpt(), issuer: AMM_ACCT });
        assert_eq!(crate::tx::offer::me_is_zero(avail), fix);
        let ps = crate::flow::payment_sandbox::PaymentSandbox::new(&mut sb);
        assert_eq!(crate::flow::view::account_holds_iou(&ps, &ALICE, &lpt_asset(), FreezeHandling::ZeroIfFrozen, AuthHandling::IgnoreAuth), held);
        assert_eq!(
            crate::flow::view::account_holds_iou(&ps, &ALICE, &lpt_asset(), FreezeHandling::IgnoreFreeze, AuthHandling::IgnoreAuth),
            IouAmount::from_me(false, (10_000, 0))
        );
        let signed = crate::flow::view::account_holds_signed_iou(&ps, &ALICE, &lpt_asset(), FreezeHandling::ZeroIfFrozen);
        assert_eq!(signed, held);
    }
}

/// The offer stream's two reads of an LPToken offer's owner: live
/// (`ownerFunds_`) and on the cancelView (the afView once a strand layer is
/// open). Both zero under the amendment, so the offer is "found unfunded".
#[test]
fn the_offer_stream_reads_the_owner_unfunded_live_and_on_the_cancel_view() {
    for fix in [false, true] {
        let mut st = pool(&rules(fix, false), false);
        freeze_alice_eur(&mut st);
        let mut sb = Sandbox::new(&st);
        let mut ps = crate::flow::payment_sandbox::PaymentSandbox::new(&mut sb);
        ps.push();
        let funds = |ps: &crate::flow::payment_sandbox::PaymentSandbox, original| {
            crate::flow::offer_stream::offer_owner_funds(ps, &ALICE, &lpt_asset(), lpt_iou(100), original)
        };
        let want = if fix { lpt_iou(0) } else { lpt_iou(10_000) };
        assert_eq!((funds(&ps, false), funds(&ps, true)), (want, want));
        // The cancelView is the strand's opening state: a freeze the strand's
        // own layer lifted still counts there.
        ps.view().write(
            keylet::ripple_state_key(&ALICE, &GW2, &cur("EUR")),
            serde_json::to_vec(&json!({
                "LedgerEntryType": "RippleState", "Flags": EUR_AUTH,
                "Balance": {"currency": hex::encode_upper(cur("EUR")), "issuer": "0000000000000000000000000000000000000000", "value": "0"},
                "LowLimit": {"currency": hex::encode_upper(cur("EUR")), "issuer": hex::encode(ALICE), "value": "20000"},
                "HighLimit": {"currency": hex::encode_upper(cur("EUR")), "issuer": hex::encode(GW2), "value": "0"},
                "LowNode": "0", "HighNode": "0",
            }))
            .unwrap(),
        );
        assert_eq!((funds(&ps, false), funds(&ps, true)), (lpt_iou(10_000), want));
    }
}

/// checkFreeze's arm: a hop INTO the AMM account by a holder whose pool asset
/// is frozen. The other direction (the AMM issuing to her), a holder that is
/// not frozen, and a hop between ordinary accounts pass.
#[test]
fn check_freeze_refuses_a_hop_into_the_amm_account() {
    for fix in [false, true] {
        let mut st = pool(&rules(fix, false), false);
        freeze_alice_eur(&mut st);
        let sb = Sandbox::new(&st);
        let check = |src: &[u8; 20], dst: &[u8; 20], c: [u8; 20]| crate::flow::view::check_freeze(&sb, src, dst, &c);
        assert_eq!(check(&ALICE, &AMM_ACCT, lpt()), if fix { Err(StepCheckError::NoLine) } else { Ok(()) });
        // Whatever the currency: StepChecks.h never compares it.
        assert_eq!(check(&ALICE, &AMM_ACCT, cur("USD")), if fix { Err(StepCheckError::NoLine) } else { Ok(()) });
        assert_eq!(check(&AMM_ACCT, &ALICE, lpt()), Ok(()));
        assert_eq!(check(&BOB, &AMM_ACCT, lpt()), Ok(()));
        assert_eq!(check(&ALICE, &BOB, lpt()), Ok(()));
        // The model's checkFreeze.
        assert_eq!(crate::tx::direct_step::hop_frozen_parts(&sb, &ALICE, &AMM_ACCT, &lpt()), fix);
        assert!(!crate::tx::direct_step::hop_frozen_parts(&sb, &BOB, &AMM_ACCT, &lpt()));
    }
}

// ─── LPTokenTransfer_test.cpp ───

/// testDirectStep: alice, frozen on EUR, cannot send the LPToken (tecPATH_DRY:
/// the DirectStep alice → AMM is terNO_LINE); bob can still send it to her.
/// The ported flow, the pipeline through the port, and the model engine.
#[test]
fn direct_step_a_frozen_holder_cannot_send_the_lptoken() {
    for fix in [false, true] {
        let mut st = world(fix, false);
        freeze_alice_eur(&mut st);
        let mut sb = Sandbox::new(&st);
        let r = crate::flow::payment_flow::apply_ripple_payment(&pay_lpt(ALICE, BOB, 1, "5"), &mut sb);
        if fix {
            assert_eq!((r, lpt_held(&sb, &BOB)), (TxResult::PathDry, (0, 0)));
        } else {
            assert_eq!((r, lpt_held(&sb, &BOB)), (TxResult::Success, me(5)));
        }
        // bob → alice: the hop into the AMM is bob's.
        line(&mut st, &BOB, &AMM_ACCT, lpt(), "10", 0);
        let mut sb = Sandbox::new(&st);
        assert_eq!(crate::flow::payment_flow::apply_ripple_payment(&pay_lpt(BOB, ALICE, 1, "5"), &mut sb), TxResult::Success);
        assert_eq!(lpt_held(&sb, &ALICE), me(10_005));
    }
    for port in [true, false] {
        for fix in [false, true] {
            let mut st = world(fix, port);
            freeze_alice_eur(&mut st);
            let r = apply(&mut st, &pay_lpt(ALICE, BOB, 1, "5"));
            let held = lpt_held(&Sandbox::new(&st), &BOB);
            if fix {
                assert_eq!((r, held), (TxResult::PathDry, (0, 0)), "port {port}");
                assert_eq!(sequence(&st, &ALICE), 2, "the fee is claimed");
            } else {
                assert_eq!((r, held), (TxResult::Success, me(5)), "port {port}");
            }
        }
    }
}

/// testBookStep: carol (here alice), frozen on EUR, offers 10 LPTokens for 10
/// XRP; bob's partial payment of 10 LPTokens to carol for up to 10 XRP is
/// tecPATH_DRY and her offer stays; unfrozen, it is consumed. Without the
/// amendment it is consumed while frozen.
#[test]
fn book_step_a_frozen_owners_lptoken_offer_is_unfunded() {
    for port in [true, false] {
        for fix in [false, true] {
            let mut st = world(fix, port);
            let offer = place_offer(&mut st, ALICE, 1, json!("10000000"), lpt_amount("10"));
            freeze_alice_eur(&mut st);
            let pay = tx(BOB, "Payment", 1, json!({
                "Destination": hex::encode(CAROL), "Amount": lpt_amount("10"), "SendMax": "10000000", "Flags": 0x0002_0000u64,
            }));
            let r = apply(&mut st, &pay);
            if fix {
                assert_eq!(r, TxResult::PathDry, "port {port}");
                assert_eq!(offer_gets(&st, &offer), Some(me(10)), "the offer stays");
                unfreeze_alice_eur(&mut st);
                let pay2 = tx(BOB, "Payment", 2, pay.fields.clone());
                assert_eq!(apply(&mut st, &pay2), TxResult::Success, "port {port}");
            } else {
                assert_eq!(r, TxResult::Success, "port {port}");
            }
            assert_eq!(offer_gets(&st, &offer), None, "consumed (port {port}, fix {fix})");
            assert_eq!(lpt_held(&Sandbox::new(&st), &CAROL), me(10));
        }
    }
}

/// testBookStep's second half: an offer to BUY the LPToken is consumed though
/// its owner is frozen on EUR (isDeepFrozen of the LPToken line is the only
/// in-side test, OfferStream.cpp:251).
#[test]
fn book_step_a_frozen_owners_bid_for_the_lptoken_is_consumed() {
    for fix in [false, true] {
        let mut st = world(fix, true);
        line(&mut st, &BOB, &AMM_ACCT, lpt(), "10", 0);
        let bid = place_offer(&mut st, ALICE, 1, lpt_amount("10"), json!("10000000"));
        freeze_alice_eur(&mut st);
        let pay = tx(BOB, "Payment", 1, json!({
            "Destination": hex::encode(CAROL), "Amount": "10000000", "SendMax": lpt_amount("10"), "Flags": 0x0002_0000u64,
        }));
        assert_eq!(apply(&mut st, &pay), TxResult::Success, "fix {fix}");
        assert_eq!(offer_gets(&st, &bid), None);
        assert_eq!(lpt_held(&Sandbox::new(&st), &ALICE), me(10_010));
    }
}

/// testOfferCreation: frozen on EUR, alice cannot offer her LPTokens
/// (tecUNFUNDED_OFFER, claimed); unfrozen she can. She can always bid for them.
#[test]
fn offer_create_a_frozen_holder_cannot_sell_the_lptoken() {
    for port in [true, false] {
        for fix in [false, true] {
            let mut st = world(fix, port);
            freeze_alice_eur(&mut st);
            let sell = tx(ALICE, "OfferCreate", 1, json!({"TakerPays": "10000000", "TakerGets": lpt_amount("10"), "Flags": 0x0001_0000u64}));
            assert_eq!(crate::tx::offer::OfferCreateTransactor.preclaim(&sell, &Sandbox::new(&st)), if fix { TxResult::UnfundedOffer } else { TxResult::Success });
            let r = apply(&mut st, &sell);
            let mut seq = 2;
            if fix {
                assert_eq!(r, TxResult::UnfundedOffer, "port {port}");
                assert!(!Sandbox::new(&st).exists(&keylet::offer_key(&ALICE, 1)));
                unfreeze_alice_eur(&mut st);
                let again = tx(ALICE, "OfferCreate", 2, sell.fields.clone());
                assert_eq!(apply(&mut st, &again), TxResult::Success);
                assert!(Sandbox::new(&st).exists(&keylet::offer_key(&ALICE, 2)));
                freeze_alice_eur(&mut st);
                seq = 3;
            } else {
                assert_eq!(r, TxResult::Success, "port {port}");
                assert!(Sandbox::new(&st).exists(&keylet::offer_key(&ALICE, 1)));
            }
            let buy = tx(ALICE, "OfferCreate", seq, json!({"TakerPays": lpt_amount("10"), "TakerGets": "5000000", "Flags": 0x0001_0000u64}));
            assert_eq!(apply(&mut st, &buy), TxResult::Success, "port {port} fix {fix}");
            assert!(Sandbox::new(&st).exists(&keylet::offer_key(&ALICE, seq)));
        }
    }
}

/// testOfferCrossing: alice's LPToken offer rests, then gw2 freezes her EUR.
/// bob's matching offer no longer crosses it: her offer is found unfunded and
/// removed, his rests. Without the amendment they cross. The ported crossing
/// directly, and the pipeline (port and model).
#[test]
fn offer_crossing_a_frozen_owners_lptoken_offer_is_removed() {
    for fix in [false, true] {
        let mut st = world(fix, false);
        let offer = place_offer(&mut st, ALICE, 1, json!("100000000"), lpt_amount("100"));
        freeze_alice_eur(&mut st);
        let mut sb = Sandbox::new(&st);
        let r = crate::flow::offer_cross::flow_cross(&mut sb, &BOB, Asset::XRP, EitherAmount::Xrp(100_000_000), lpt_asset(), lpt_iou(100), 0, None);
        if fix {
            assert_eq!(r.removed, vec![offer]);
            assert!(r.actual_out.is_zero());
            assert!(!sb.exists(&offer));
            assert_eq!(lpt_held(&sb, &BOB), (0, 0));
        } else {
            assert_eq!(r.ter, TxResult::Success);
            assert!(r.removed.is_empty());
            assert_eq!(lpt_held(&sb, &BOB), me(100));
        }
    }
    for port in [true, false] {
        for fix in [false, true] {
            let mut st = world(fix, port);
            let offer = place_offer(&mut st, ALICE, 1, json!("100000000"), lpt_amount("100"));
            freeze_alice_eur(&mut st);
            let take = tx(BOB, "OfferCreate", 1, json!({"TakerPays": lpt_amount("100"), "TakerGets": "100000000"}));
            assert_eq!(apply(&mut st, &take), TxResult::Success, "port {port} fix {fix}");
            let sb = Sandbox::new(&st);
            assert!(!sb.exists(&offer), "port {port} fix {fix}");
            if fix {
                assert!(sb.exists(&keylet::offer_key(&BOB, 1)), "bob's offer rests (port {port})");
                assert_eq!((lpt_held(&sb, &BOB), lpt_held(&sb, &ALICE)), ((0, 0), me(10_000)));
            } else {
                assert!(!sb.exists(&keylet::offer_key(&BOB, 1)), "fully crossed (port {port})");
                assert_eq!((lpt_held(&sb, &BOB), lpt_held(&sb, &ALICE)), (me(100), me(9_900)));
            }
        }
    }
}

/// testCheck: alice may write an LPToken check while frozen, but bob cannot
/// cash it (tecPATH_PARTIAL: her accountFunds is zero, CheckCash.cpp:173-192);
/// she can still cash bob's.
#[test]
fn check_cash_a_frozen_writers_lptoken_check_cannot_be_cashed() {
    for port in [true, false] {
        for fix in [false, true] {
            let mut st = world(fix, port);
            line(&mut st, &BOB, &AMM_ACCT, lpt(), "100", 0);
            freeze_alice_eur(&mut st);
            let create = tx(ALICE, "CheckCreate", 1, json!({"Destination": hex::encode(BOB), "SendMax": lpt_amount("10")}));
            assert_eq!(apply(&mut st, &create), TxResult::Success);
            let id = keylet::check_key(&ALICE, 1);
            let cash = tx(BOB, "CheckCash", 1, json!({"CheckID": hex::encode_upper(id.0), "Amount": lpt_amount("10")}));
            let r = apply(&mut st, &cash);
            if fix {
                assert_eq!(r, TxResult::PathPartial, "port {port}");
                assert!(Sandbox::new(&st).exists(&id), "the check stands");
                assert_eq!(lpt_held(&Sandbox::new(&st), &BOB), me(100));
            } else {
                assert_eq!(r, TxResult::Success, "port {port}");
                assert_eq!(lpt_held(&Sandbox::new(&st), &BOB), me(110));
            }
            let create = tx(BOB, "CheckCreate", 2, json!({"Destination": hex::encode(ALICE), "SendMax": lpt_amount("10")}));
            assert_eq!(apply(&mut st, &create), TxResult::Success);
            let id = keylet::check_key(&BOB, 2);
            let cash = tx(ALICE, "CheckCash", 2, json!({"CheckID": hex::encode_upper(id.0), "Amount": lpt_amount("10")}));
            assert_eq!(apply(&mut st, &cash), TxResult::Success, "port {port} fix {fix}");
        }
    }
}

fn nft_mint(sb: &mut Sandbox, who: [u8; 20], seq: u32) -> String {
    let mint = tx(who, "NFTokenMint", seq, json!({"NFTokenTaxon": 0, "Flags": 8}));
    assert_eq!(crate::tx::nftoken::NFTokenMintTransactor.do_apply(&mint, sb), TxResult::Success);
    let page: Value = serde_json::from_slice(&sb.read(&crate::ledger::nftpage::max_page_key(&who)).unwrap()).unwrap();
    page["NFTokens"].as_array().unwrap().last().unwrap()["NFToken"]["NFTokenID"].as_str().unwrap().to_string()
}

/// testNFTOffers: bob sells an NFT for 10 LPTokens; alice, frozen on EUR,
/// cannot accept it (tecINSUFFICIENT_FUNDS, NFTokenAcceptOffer.cpp:198) nor
/// offer to buy with the LPToken (tecUNFUNDED_OFFER, NFTokenHelpers.cpp:878).
#[test]
fn nft_offers_a_frozen_buyer_cannot_pay_in_the_lptoken() {
    for fix in [false, true] {
        let mut st = world(fix, false);
        let mut sb = Sandbox::new(&st);
        let id = nft_mint(&mut sb, BOB, 1);
        let key = keylet::nft_offer_key(&BOB, 2);
        let offer = json!({
            "LedgerEntryType": "NFTokenOffer", "Owner": hex::encode(BOB), "NFTokenID": id,
            "Amount": lpt_amount("10"), "Flags": 1,
        });
        sb.write(key, serde_json::to_vec(&offer).unwrap());
        let mods = sb.into_modifications();
        commit(&mut st, mods);
        freeze_alice_eur(&mut st);
        let accept = tx(ALICE, "NFTokenAcceptOffer", 1, json!({"NFTokenSellOffer": hex::encode_upper(key.0)}));
        let got = crate::tx::nftoken::NFTokenAcceptOfferTransactor.preclaim(&accept, &Sandbox::new(&st));
        assert_eq!(got, if fix { TxResult::InsufficientFunds } else { TxResult::Success });
        let buy = tx(ALICE, "NFTokenCreateOffer", 1, json!({"NFTokenID": id, "Amount": lpt_amount("10"), "Owner": hex::encode(BOB)}));
        let got = crate::tx::nftoken::NFTokenCreateOfferTransactor.preclaim(&buy, &Sandbox::new(&st));
        assert_eq!(got, if fix { TxResult::UnfundedOffer } else { TxResult::Success });
        unfreeze_alice_eur(&mut st);
        assert_eq!(crate::tx::nftoken::NFTokenAcceptOfferTransactor.preclaim(&accept, &Sandbox::new(&st)), TxResult::Success);
    }
}

/// AMMCreate checks funds (ZeroIfFrozen) before refusing an LPToken asset
/// (AMMCreate.cpp:159-186): a frozen LP offering its LPTokens as a pool asset
/// is tecUNFUNDED_AMM under the amendment, tecAMM_INVALID_TOKENS without.
#[test]
fn amm_create_with_a_frozen_lptoken_is_unfunded_first() {
    for fix in [false, true] {
        let mut st = world(fix, false);
        // Both issuers with lsfDefaultRipple, past the terNO_RIPPLE test (:132-146).
        const LSF_DEFAULT_RIPPLE: u64 = 0x0080_0000;
        root(&mut st, &GW, LSF_DEFAULT_RIPPLE, json!({}));
        root(&mut st, &AMM_ACCT, LSF_DEFAULT_RIPPLE, json!({"AMMID": hex::encode_upper(amm_key().0)}));
        line(&mut st, &ALICE, &GW, cur("USD"), "1000", 0);
        freeze_alice_eur(&mut st);
        let create = tx(ALICE, "AMMCreate", 1, json!({
            "Amount": lpt_amount("100"), "Amount2": {"currency": "USD", "issuer": hex::encode(GW), "value": "100"}, "TradingFee": 0,
        }));
        let got = crate::tx::amm::AMMCreateTransactor.preclaim(&create, &Sandbox::new(&st));
        assert_eq!(got, if fix { TxResult::UnfundedAmm } else { TxResult::AmmInvalidTokens });
    }
}
