//! fixCleanup3_5_0 arms P8, P9 and P10 (rippled 3.5.0), each with the
//! amendment OFF (today's behaviour) and ON.
//!
//! - P8, 9660c6069 + 0641a6607: an AMM's LPToken may be held, received or
//!   given only by an account authorized for both pool assets. The cases are
//!   LPTokenTransfer_test.cpp's testRequireAuth* at tag 3.5.0, on its
//!   `setupRequireAuthPool` (alice's USD/EUR pool, gw2's EUR under
//!   lsfRequireAuth: `tx::lptoken_auth::tests::pool`).
//! - P9, f342fbfbf: AMMBid's price or burn rounding to zero is
//!   tecPRECISION_LOSS (AMM_test.cpp testBid's zero-fee and tiny bids, which
//!   3.5.0 runs without fixCleanup3_4_0 and fixCleanup3_5_0).
//! - P10, 291be0270: AMMBid may not burn the LPToken balance below
//!   sqrt(a·b)/10000 (AMM_test.cpp's "burn all the LPTokens through a AMMBid
//!   transaction", which 3.5.0 runs without fixCleanup3_5_0).
//!
//! The payment-engine cases run the ported flow (`flow::payment_flow`,
//! `flow::offer_cross`) directly, at the Small Number scale. The pipeline
//! cases go through `apply_on_sandbox`; a Payment or OfferCreate there takes
//! the ported flow only with SingleAssetVault enabled (`port_enabled`), which
//! rippled's `all` includes too.
use crate::flow::amounts::{EitherAmount, IouAmount};
use crate::flow::steps::Asset;
use crate::ledger::amendments as am;
use crate::ledger::keylet;
use crate::ledger::sandbox::{apply_modifications, Sandbox};
use crate::ledger::state::LedgerState;
use crate::ledger::transactor::{Transactor, TxFields, TxResult};
use crate::tx::lptoken_auth::tests::*;
use crate::tx::offer::Me;
use serde_json::{json, Value};
use xrpl_core::types::Hash256;

fn rules(fix: bool, extra: &[&'static str]) -> Vec<&'static str> {
    let mut r = extra.to_vec();
    if fix {
        r.push(am::FIX_CLEANUP_3_5_0);
    }
    r
}

fn set_rules(st: &mut LedgerState, rules: &[&str]) {
    put(st, keylet::amendments_key(), json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": rules}));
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

/// What `who` holds of the pool's LPToken.
fn lpt_held(sb: &Sandbox, who: &[u8; 20]) -> Me {
    crate::tx::amm_swap::n_norm_pub(crate::tx::amm_swap::holds(
        sb,
        who,
        &crate::tx::offer::Leg { xrp: false, cur: lpt(), issuer: AMM_ACCT },
    ))
}

fn me(v: u128) -> Me {
    crate::tx::amm_swap::n_norm_pub((v, 0))
}

type Mods = std::collections::HashMap<Hash256, crate::ledger::sandbox::SandboxEntry>;

/// Fold a sandbox's changes into the state: `commit(st, sb.into_modifications())` once the sandbox is done.
fn commit(st: &mut LedgerState, mods: Mods) {
    apply_modifications(st, mods).unwrap();
}

/// The whole pipeline (preflight, preclaim, fee and sequence, doApply) on a
/// copy of `st`, kept when the transaction applied.
fn apply(st: &mut LedgerState, t: &TxFields) -> (TxResult, bool) {
    let mut sb = Sandbox::new(st);
    let r = crate::tx::dispatch::apply_on_sandbox(t, &mut sb);
    let mods = sb.into_modifications();
    commit(st, mods);
    r
}

fn sequence(st: &LedgerState, who: &[u8; 20]) -> u32 {
    let b = Sandbox::new(st).read(&keylet::account_root_key(who)).unwrap();
    serde_json::from_slice::<Value>(&b).unwrap()["Sequence"].as_u64().unwrap() as u32
}

/// An offer placed as it stands (OfferCreate's doApply over an empty
/// counter-book): `owner` gives `gets` for `pays`.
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

fn drop_eur_line(st: &mut LedgerState, who: &[u8; 20]) {
    st.state_map.delete(&keylet::ripple_state_key(who, &GW2, &cur("EUR"))).unwrap();
}

/// bob may hold the LPToken: gw2 authorizes his EUR line, and he has an
/// LPToken line (`authorizeForPool`).
fn authorize_for_pool(st: &mut LedgerState, who: &[u8; 20]) {
    line(st, who, &GW2, cur("EUR"), "0", EUR_AUTH);
    line(st, who, &AMM_ACCT, lpt(), "0", 0);
}

fn pay_lpt(from: [u8; 20], to: [u8; 20], value: &str) -> TxFields {
    tx(from, "Payment", 1, json!({"Destination": hex::encode(to), "Amount": lpt_amount(value)}))
}

// ─── P8: the payment engine's DirectStep (DirectStep.cpp:906-922) ───

/// testRequireAuthPayment: the receiver needs both pool assets — no EUR line
/// is tecNO_LINE, an unauthorized one tecNO_AUTH (tec codes the payment
/// keeps, not tecPATH_DRY), an authorized one receives. Both pool-asset
/// positions. Without the amendment the LPToken moves at once.
#[test]
fn p8_an_lptoken_payment_needs_the_receiver_authorized_for_both_pool_assets() {
    for eur_first in [false, true] {
        for fix in [false, true] {
            let mut st = pool(&rules(fix, &[]), eur_first);
            line(&mut st, &BOB, &AMM_ACCT, lpt(), "0", 0);
            let pay = |st: &LedgerState| {
                let mut sb = Sandbox::new(st);
                let r = crate::flow::payment_flow::apply_ripple_payment(&pay_lpt(ALICE, BOB, "100"), &mut sb);
                (r, lpt_held(&sb, &BOB))
            };
            if fix {
                assert_eq!(pay(&st), (TxResult::NoLine, (0, 0)), "bob has no EUR line");
                assert_eq!(TxResult::NoLine.code_str(), "tecNO_LINE");
                line(&mut st, &BOB, &GW2, cur("EUR"), "0", 0);
                assert_eq!(pay(&st), (TxResult::NoAuth, (0, 0)), "an unauthorized EUR line is not enough");
                line(&mut st, &BOB, &GW2, cur("EUR"), "0", EUR_AUTH);
            }
            assert_eq!(pay(&st), (TxResult::Success, me(100)), "eur_first {eur_first} fix {fix}");
        }
    }
}

/// testRequireAuthDivestPayment: a payment that GIVES the LPToken is refused
/// too once the sender lost a pool asset's authorization (alice deleted her
/// empty EUR line); the DirectStep alice → AMM judges alice.
#[test]
fn p8_an_unauthorized_holder_cannot_pay_the_lptoken_away() {
    for fix in [false, true] {
        let mut st = pool(&rules(fix, &[]), false);
        authorize_for_pool(&mut st, &BOB);
        drop_eur_line(&mut st, &ALICE);
        let mut sb = Sandbox::new(&st);
        let r = crate::flow::payment_flow::apply_ripple_payment(&pay_lpt(ALICE, BOB, "100"), &mut sb);
        if fix {
            assert_eq!(r, TxResult::NoLine);
            assert_eq!(lpt_held(&sb, &ALICE), me(10_000));
        } else {
            assert_eq!(r, TxResult::Success);
            assert_eq!((lpt_held(&sb, &BOB), lpt_held(&sb, &ALICE)), (me(100), me(9_900)));
        }
    }
}

/// testRequireAuthPoolAssetStep: a hop on one of the AMM account's
/// pool-asset lines moves no LPToken, so it is not gated — gw (no EUR line)
/// paying USD through the AMM account is dry because the AMM's line limit is
/// zero, not tecNO_LINE.
#[test]
fn p8_a_pool_asset_hop_through_the_amm_account_is_not_gated() {
    for fix in [false, true] {
        let mut st = pool(&rules(fix, &[]), false);
        line(&mut st, &BOB, &GW, cur("USD"), "20000", 0);
        let mut sb = Sandbox::new(&st);
        let t = tx(GW, "Payment", 1, json!({
            "Destination": hex::encode(BOB),
            "Amount": {"currency": "USD", "issuer": hex::encode(GW), "value": "10"},
            "Paths": [[{"account": hex::encode(AMM_ACCT)}]],
            "Flags": 0x0001_0000u64,
        }));
        assert_eq!(crate::flow::payment_flow::apply_ripple_payment(&t, &mut sb), TxResult::PathDry, "fix {fix}");
    }
}

/// A step's terNO_LINE / terNO_AUTH is still a retry the payment answers
/// tecPATH_DRY: bob's LPToken line is missing, which DirectIPaymentStep's own
/// check reports as terNO_LINE (DirectStep.cpp derived check).
#[test]
fn p8_a_ter_from_a_step_is_still_tecpath_dry() {
    for fix in [false, true] {
        let mut st = pool(&rules(fix, &[]), false);
        line(&mut st, &BOB, &GW2, cur("EUR"), "0", EUR_AUTH);
        let mut sb = Sandbox::new(&st);
        assert_eq!(crate::flow::payment_flow::apply_ripple_payment(&pay_lpt(ALICE, BOB, "100"), &mut sb), TxResult::PathDry);
    }
    for (r, code) in [(TxResult::TerNoLine, "terNO_LINE"), (TxResult::TerNoAuth, "terNO_AUTH")] {
        assert_eq!(r.code_str(), code);
        assert!(!r.is_claimed(), "{code} is a retry");
    }
}

// ─── P8: the offer stream (OfferStream.cpp:317-336) ───

/// testRequireAuthSellOffer: alice offers her LPTokens, then deletes her
/// (empty) EUR line. bob's crossing finds her offer on the book's OUT side:
/// with the amendment it is removed for good and nothing moves.
#[test]
fn p8_the_offer_stream_removes_an_unauthorized_sellers_offer() {
    for fix in [false, true] {
        let mut st = pool(&rules(fix, &[]), false);
        authorize_for_pool(&mut st, &BOB);
        let alice_offer = place_offer(&mut st, ALICE, 5, json!("100000000"), lpt_amount("100"));
        drop_eur_line(&mut st, &ALICE);
        let mut sb = Sandbox::new(&st);
        let r = crate::flow::offer_cross::flow_cross(&mut sb, &BOB, Asset::XRP, EitherAmount::Xrp(100_000_000), lpt_asset(), lpt_iou(100), 0, None);
        assert!(!sb.exists(&alice_offer), "consumed or removed");
        if fix {
            assert_eq!(r.removed, vec![alice_offer]);
            assert!(r.actual_out.is_zero());
            assert_eq!((lpt_held(&sb, &BOB), lpt_held(&sb, &ALICE)), ((0, 0), me(10_000)));
        } else {
            assert_eq!(r.ter, TxResult::Success);
            assert_eq!((lpt_held(&sb, &BOB), lpt_held(&sb, &ALICE)), (me(100), me(9_900)));
        }
    }
}

/// The book's IN side: alice's bid for the LPToken (crossThenRevokeEur2 with
/// alice receiving it). bob sells into it; with the amendment her offer is
/// removed and bob keeps his LPTokens.
#[test]
fn p8_the_offer_stream_removes_an_unauthorized_buyers_offer() {
    for fix in [false, true] {
        let mut st = pool(&rules(fix, &[]), false);
        authorize_for_pool(&mut st, &BOB);
        line(&mut st, &BOB, &AMM_ACCT, lpt(), "300", 0);
        line(&mut st, &ALICE, &AMM_ACCT, lpt(), "9700", 0);
        let alice_offer = place_offer(&mut st, ALICE, 5, lpt_amount("100"), json!("100000000"));
        drop_eur_line(&mut st, &ALICE);
        let mut sb = Sandbox::new(&st);
        let r = crate::flow::offer_cross::flow_cross(&mut sb, &BOB, lpt_asset(), lpt_iou(100), Asset::XRP, EitherAmount::Xrp(100_000_000), 0, None);
        if fix {
            assert_eq!(r.removed, vec![alice_offer]);
            assert!(!sb.exists(&alice_offer));
            assert_eq!((lpt_held(&sb, &BOB), lpt_held(&sb, &ALICE)), (me(300), me(9_700)));
        } else {
            assert_eq!(r.ter, TxResult::Success);
            assert_eq!((lpt_held(&sb, &BOB), lpt_held(&sb, &ALICE)), (me(200), me(9_800)));
        }
    }
}

/// 0641a6607: the owner is judged on the cancelView — the strand's afView,
/// the entries as they stood when the strand opened — not on the strand's
/// own sandbox. A line the strand trial deleted still authorizes there.
#[test]
fn p8_the_owner_is_judged_on_the_afview() {
    let st = pool(&rules(true, &[]), false);
    let mut sb = Sandbox::new(&st);
    let mut ps = crate::flow::payment_sandbox::PaymentSandbox::new(&mut sb);
    let pool_assets = crate::tx::lptoken_auth::lp_token_pool_assets(ps.sandbox(), &lpt(), &AMM_ACCT).unwrap().unwrap();
    ps.push();
    ps.view().delete(keylet::ripple_state_key(&ALICE, &GW2, &cur("EUR")));
    let live = crate::tx::lptoken_auth::check_pool_authorization(ps.sandbox(), &ALICE, &pool_assets);
    let af = crate::tx::lptoken_auth::check_pool_authorization(&ps.af_sandbox(), &ALICE, &pool_assets);
    assert_eq!((live, af), (TxResult::NoLine, TxResult::Success));
}

// ─── P8: the DirectStep in offer crossing ───

/// testRequireAuthSellOfferUnauthorized: alice, already unauthorized, offers
/// her LPTokens against bob's resting bid. The DirectStep alice → AMM refuses
/// the strand, so with the amendment nothing crosses and both offers stay.
#[test]
fn p8_an_unauthorized_holder_cannot_sell_into_a_resting_bid() {
    for fix in [false, true] {
        let mut st = pool(&rules(fix, &[]), false);
        authorize_for_pool(&mut st, &BOB);
        let bob_offer = place_offer(&mut st, BOB, 5, lpt_amount("100"), json!("100000000"));
        drop_eur_line(&mut st, &ALICE);
        let mut sb = Sandbox::new(&st);
        let r = crate::flow::offer_cross::flow_cross(&mut sb, &ALICE, lpt_asset(), lpt_iou(100), Asset::XRP, EitherAmount::Xrp(100_000_000), 0, None);
        if fix {
            assert_eq!(r.ter, TxResult::NoLine);
            assert!(r.actual_out.is_zero() && r.removed.is_empty());
            assert!(sb.exists(&bob_offer));
            assert_eq!(lpt_held(&sb, &BOB), (0, 0));
        } else {
            assert_eq!(r.ter, TxResult::Success);
            assert!(!sb.exists(&bob_offer));
            assert_eq!(lpt_held(&sb, &BOB), me(100));
        }
    }
}

// ─── P8: OfferCreate (OfferCreate.cpp:351-367) ───

/// testRequireAuthOffer, amendment ON: an offer to acquire the LPToken is
/// refused in preclaim — tecNO_AUTH for bob's unauthorized EUR line,
/// tecNO_LINE for carol, who has none. OFF, both pass.
#[test]
fn p8_offercreate_refuses_to_acquire_the_lptoken_unauthorized() {
    for fix in [false, true] {
        let mut st = pool(&rules(fix, &[]), false);
        line(&mut st, &BOB, &AMM_ACCT, lpt(), "0", 0);
        line(&mut st, &BOB, &GW2, cur("EUR"), "0", 0);
        let sb = Sandbox::new(&st);
        let offer = |who| tx(who, "OfferCreate", 1, json!({"TakerPays": lpt_amount("100"), "TakerGets": "100000000"}));
        let got = [BOB, CAROL].map(|who| crate::tx::offer::OfferCreateTransactor.preclaim(&offer(who), &sb));
        if fix {
            assert_eq!(got, [TxResult::NoAuth, TxResult::NoLine]);
        } else {
            assert_eq!(got, [TxResult::Success, TxResult::Success]);
        }
        // Selling the LPToken asks nothing of the taker here (TakerGets is not checked).
        let sell = tx(ALICE, "OfferCreate", 1, json!({"TakerPays": "100000000", "TakerGets": lpt_amount("100")}));
        assert_eq!(crate::tx::offer::OfferCreateTransactor.preclaim(&sell, &sb), TxResult::Success);
    }
}

/// testRequireAuthOffer, amendment OFF then ON, through the pipeline: bob's
/// bid for the LPToken rests while the amendment is off; once it is on,
/// alice's offer meets it and the offer stream removes it — bob gets nothing
/// and alice's offer rests.
#[test]
fn p8_a_resting_offer_of_an_unauthorized_owner_is_removed_once_the_amendment_is_on() {
    let mut st = pool(&rules(false, &[am::SINGLE_ASSET_VAULT]), false);
    line(&mut st, &BOB, &AMM_ACCT, lpt(), "0", 0);
    line(&mut st, &BOB, &GW2, cur("EUR"), "0", 0);
    let bid = tx(BOB, "OfferCreate", 1, json!({"TakerPays": lpt_amount("100"), "TakerGets": "100000000"}));
    assert_eq!(apply(&mut st, &bid), (TxResult::Success, true));
    assert!(Sandbox::new(&st).exists(&keylet::offer_key(&BOB, 1)), "bob's offer rests");

    set_rules(&mut st, &rules(true, &[am::SINGLE_ASSET_VAULT]));
    let ask = tx(ALICE, "OfferCreate", 1, json!({"TakerPays": "100000000", "TakerGets": lpt_amount("100")}));
    assert_eq!(apply(&mut st, &ask), (TxResult::Success, true));
    let sb = Sandbox::new(&st);
    assert!(!sb.exists(&keylet::offer_key(&BOB, 1)), "removed by the offer stream");
    assert!(sb.exists(&keylet::offer_key(&ALICE, 1)), "alice's offer rests");
    assert_eq!((lpt_held(&sb, &BOB), lpt_held(&sb, &ALICE)), ((0, 0), me(10_000)));

    // ON from the start, the same bid is refused in preclaim (a claimed tec).
    let mut st = pool(&rules(true, &[am::SINGLE_ASSET_VAULT]), false);
    line(&mut st, &BOB, &AMM_ACCT, lpt(), "0", 0);
    line(&mut st, &BOB, &GW2, cur("EUR"), "0", 0);
    assert_eq!(apply(&mut st, &bid), (TxResult::NoAuth, true));
    assert!(!Sandbox::new(&st).exists(&keylet::offer_key(&BOB, 1)));
    assert_eq!(sequence(&st, &BOB), 2, "the fee and sequence are claimed");
}

/// The same pipeline with a Payment: the port's tecNO_LINE is the result
/// of record, claimed (testRequireAuthPayment through `apply_on_sandbox`).
#[test]
fn p8_an_lptoken_payment_through_the_pipeline_claims_tecno_line() {
    for fix in [false, true] {
        let mut st = pool(&rules(fix, &[am::SINGLE_ASSET_VAULT]), false);
        line(&mut st, &BOB, &AMM_ACCT, lpt(), "0", 0);
        let r = apply(&mut st, &pay_lpt(ALICE, BOB, "100"));
        let held = lpt_held(&Sandbox::new(&st), &BOB);
        if fix {
            assert_eq!((r, held), ((TxResult::NoLine, true), (0, 0)));
        } else {
            assert_eq!((r, held), ((TxResult::Success, true), me(100)));
        }
    }
}

// ─── P8: CheckCash (its flow's DirectSteps) ───

/// testRequireAuthPayment's check: "A check is cashed through the same
/// payment engine" — bob's unauthorized EUR line makes cashing alice's
/// LPToken check tecNO_AUTH. OFF it cashes.
#[test]
fn p8_cashing_an_lptoken_check_needs_the_casher_authorized() {
    for fix in [false, true] {
        let mut st = pool(&rules(fix, &[]), false);
        line(&mut st, &BOB, &AMM_ACCT, lpt(), "0", 0);
        line(&mut st, &BOB, &GW2, cur("EUR"), "0", 0);
        let create = tx(ALICE, "CheckCreate", 1, json!({"Destination": hex::encode(BOB), "SendMax": lpt_amount("100")}));
        assert_eq!(apply(&mut st, &create), (TxResult::Success, true));
        let check_id = keylet::check_key(&ALICE, 1);
        let cash = tx(BOB, "CheckCash", 1, json!({"CheckID": hex::encode_upper(check_id.0), "Amount": lpt_amount("100")}));
        let r = apply(&mut st, &cash);
        let sb = Sandbox::new(&st);
        if fix {
            assert_eq!(r, (TxResult::NoAuth, true));
            assert_eq!(lpt_held(&sb, &BOB), (0, 0));
            assert!(sb.exists(&check_id), "the check stands");
        } else {
            assert_eq!(r, (TxResult::Success, true));
            assert_eq!(lpt_held(&sb, &BOB), me(100));
        }
    }
}

/// The strand's order (toStrand checks each DirectStep as it adds it; DirectStepI::check, DirectStep.cpp:825-924
/// at 3.5.0): hop 2 (the AMM to bob) is judged for its freeze before its LPToken check. bob has set GlobalFreeze
/// and holds no EUR line: rippled refuses the hop for the freeze, terNO_LINE, not applied, with or without the
/// fix; under it, a bob who is not frozen is refused by the LPToken check instead (tecNO_LINE, claimed).
#[test]
fn p8_a_check_cash_hop_is_judged_for_its_freeze_before_its_lptoken_check() {
    const LSF_GLOBAL_FREEZE: u64 = 0x0040_0000;
    for fix in [false, true] {
        for frozen in [true, false] {
            let mut st = pool(&rules(fix, &[]), false);
            if frozen {
                root(&mut st, &BOB, LSF_GLOBAL_FREEZE, json!({}));
            }
            line(&mut st, &BOB, &AMM_ACCT, lpt(), "0", 0);
            let create = tx(ALICE, "CheckCreate", 1, json!({"Destination": hex::encode(BOB), "SendMax": lpt_amount("100")}));
            assert_eq!(apply(&mut st, &create), (TxResult::Success, true));
            let check_id = keylet::check_key(&ALICE, 1);
            let cash = tx(BOB, "CheckCash", 1, json!({"CheckID": hex::encode_upper(check_id.0), "Amount": lpt_amount("100")}));
            let r = apply(&mut st, &cash);
            let want = match (frozen, fix) {
                (true, _) => (TxResult::TerNoLine, false),
                (false, true) => (TxResult::NoLine, true),
                (false, false) => (TxResult::Success, true),
            };
            assert_eq!(r, want, "frozen {frozen} fix {fix}");
            let sb = Sandbox::new(&st);
            assert_eq!(sb.exists(&check_id), want.0 != TxResult::Success, "frozen {frozen} fix {fix}: the check");
        }
    }
}

// ─── P8: NFTs (NFTokenHelpers.cpp:1054-1063) ───

fn nft_mint(sb: &mut Sandbox, who: [u8; 20], seq: u32) -> String {
    let mint = tx(who, "NFTokenMint", seq, json!({"NFTokenTaxon": 0, "Flags": 8}));
    assert_eq!(crate::tx::nftoken::NFTokenMintTransactor.do_apply(&mint, sb), TxResult::Success);
    let page: Value = serde_json::from_slice(&sb.read(&crate::ledger::nftpage::max_page_key(&who)).unwrap()).unwrap();
    page["NFTokens"].as_array().unwrap().last().unwrap()["NFToken"]["NFTokenID"].as_str().unwrap().to_string()
}

/// testRequireAuthNFTOffer: carol, never authorized for EUR, cannot offer an
/// NFT priced in the LPToken (the offer would pay her LPTokens); once
/// authorized she can. OFF the offer is created freely.
#[test]
fn p8_an_nft_sell_offer_priced_in_the_lptoken_needs_the_seller_authorized() {
    for fix in [false, true] {
        let mut st = pool(&rules(fix, &[]), false);
        line(&mut st, &CAROL, &AMM_ACCT, lpt(), "0", 0);
        let mut sb = Sandbox::new(&st);
        let id = nft_mint(&mut sb, CAROL, 1);
        let mods = sb.into_modifications();
        commit(&mut st, mods);
        let offer = tx(CAROL, "NFTokenCreateOffer", 2, json!({"NFTokenID": id, "Amount": lpt_amount("10"), "Flags": 1}));
        let got = crate::tx::nftoken::NFTokenCreateOfferTransactor.preclaim(&offer, &Sandbox::new(&st));
        assert_eq!(got, if fix { TxResult::NoLine } else { TxResult::Success });
        line(&mut st, &CAROL, &GW2, cur("EUR"), "0", EUR_AUTH);
        assert_eq!(crate::tx::nftoken::NFTokenCreateOfferTransactor.preclaim(&offer, &Sandbox::new(&st)), TxResult::Success);
    }
}

/// testRequireAuthNFTOffer's resting offer, and testRequireAuthNFTPayer: a
/// sell offer priced in the LPToken that is accepted once the amendment is
/// on — refused while the seller (carol) is unauthorized, and refused when
/// the payer (alice, her EUR line deleted) is.
#[test]
fn p8_accepting_an_lptoken_priced_nft_offer_needs_both_parties_authorized() {
    for fix in [false, true] {
        let mut st = pool(&rules(fix, &[]), false);
        line(&mut st, &CAROL, &AMM_ACCT, lpt(), "0", 0);
        let mut sb = Sandbox::new(&st);
        let id = nft_mint(&mut sb, CAROL, 1);
        let key = keylet::nft_offer_key(&CAROL, 2);
        let offer = json!({
            "LedgerEntryType": "NFTokenOffer", "Owner": hex::encode(CAROL), "NFTokenID": id,
            "Amount": lpt_amount("10"), "Flags": 1,
        });
        sb.write(key, serde_json::to_vec(&offer).unwrap());
        let mods = sb.into_modifications();
        commit(&mut st, mods);
        let accept = tx(ALICE, "NFTokenAcceptOffer", 1, json!({"NFTokenSellOffer": hex::encode_upper(key.0)}));
        let preclaim = |st: &LedgerState| crate::tx::nftoken::NFTokenAcceptOfferTransactor.preclaim(&accept, &Sandbox::new(st));
        assert_eq!(preclaim(&st), if fix { TxResult::NoLine } else { TxResult::Success }, "carol unauthorized");
        line(&mut st, &CAROL, &GW2, cur("EUR"), "0", EUR_AUTH);
        assert_eq!(preclaim(&st), TxResult::Success, "carol authorized");
        drop_eur_line(&mut st, &ALICE);
        assert_eq!(preclaim(&st), if fix { TxResult::NoLine } else { TxResult::Success }, "alice, the payer, unauthorized");
    }
}

// ─── P8: AMMBid (AMMBid.cpp:139-150) ───

/// testRequireAuthBid's pool after bob's deposit and alice's first bid:
/// 11000/11000, 10900 LPTokens (alice 9900, bob 1000), alice holding the
/// slot for 100 in its first interval; bob is authorized for EUR.
fn bid_pool(fix: bool) -> LedgerState {
    let mut st = pool(&rules(fix, &[]), false);
    line_limit(&mut st, &AMM_ACCT, &GW, cur("USD"), "11000", 0, "0");
    line_limit(&mut st, &AMM_ACCT, &GW2, cur("EUR"), "11000", 0, "0");
    line(&mut st, &ALICE, &AMM_ACCT, lpt(), "9900", 0);
    line(&mut st, &BOB, &AMM_ACCT, lpt(), "1000", 0);
    line(&mut st, &BOB, &GW2, cur("EUR"), "0", EUR_AUTH);
    let mut amm: Value = serde_json::from_slice(&Sandbox::new(&st).read(&amm_key()).unwrap()).unwrap();
    amm["LPTokenBalance"]["value"] = json!("10900");
    amm["AuctionSlot"] = json!({"Account": hex::encode(ALICE), "Expiration": 10 + 86_400, "Price": lpt_amount("100")});
    put(&mut st, amm_key(), amm);
    st
}

fn bid(who: [u8; 20], bid_min: &str) -> TxFields {
    tx(who, "AMMBid", 1, json!({
        "Asset": {"currency": "USD", "issuer": hex::encode(GW)},
        "Asset2": {"currency": "EUR", "issuer": hex::encode(GW2)},
        "BidMin": lpt_amount(bid_min),
    }))
}

fn lpt_balance(st: &LedgerState, key: &Hash256) -> Me {
    let amm: Value = serde_json::from_slice(&Sandbox::new(st).read(key).unwrap()).unwrap();
    crate::tx::amm_swap::n_norm_pub(keylet::amount_mant_exp(&amm["LPTokenBalance"]).unwrap())
}

/// testRequireAuthBid: once alice deletes her EUR line, bob outbids her in
/// the first interval and she is still refunded 95 of her 100 ("burning the
/// refund would seize funds it paid") with or without the amendment; but
/// with it she cannot bid again herself (tecNO_LINE).
#[test]
fn p8_an_unauthorized_lp_cannot_bid_but_is_still_refunded() {
    for fix in [false, true] {
        let mut st = bid_pool(fix);
        drop_eur_line(&mut st, &ALICE);
        assert_eq!(apply(&mut st, &bid(BOB, "200")), (TxResult::Success, true));
        let sb = Sandbox::new(&st);
        assert_eq!((lpt_held(&sb, &ALICE), lpt_held(&sb, &BOB)), (me(9_995), me(800)));
        assert_eq!(lpt_balance(&st, &amm_key()), me(10_795));
        let again = crate::tx::amm::AMMBidTransactor.preclaim(&bid(ALICE, "300"), &Sandbox::new(&st));
        assert_eq!(again, if fix { TxResult::NoLine } else { TxResult::Success });
    }
}

// ─── P9 and P10: AMMBid's price, burn and floor ───

/// AMM_test.cpp's XRP/USD pools: gw issues USD; `holder` holds all `lpt`
/// LPTokens; `slot_owner` holds the slot in its first interval at price 0
/// (the creator's slot) when given.
const XAMM: [u8; 20] = [0x51; 20];

fn xrp_usd_lpt() -> [u8; 20] {
    keylet::amm_lpt_currency(&[0u8; 20], &cur("USD"))
}

fn xrp_usd_key() -> Hash256 {
    keylet::amm_key(&[0u8; 20], &[0u8; 20], &cur("USD"), &GW)
}

fn xrp_usd_amount(value: &str) -> Value {
    json!({"currency": hex::encode_upper(xrp_usd_lpt()), "issuer": hex::encode(XAMM), "value": value})
}

fn xrp_usd_pool(rules: &[&str], drops: &str, usd: &str, lpt_total: &str, holder: [u8; 20], fee: u16, slot_owner: Option<[u8; 20]>) -> LedgerState {
    let mut st = blank(rules);
    root(&mut st, &GW, 0, json!({}));
    root(&mut st, &ALICE, 0, json!({}));
    root(&mut st, &XAMM, 0, json!({"AMMID": hex::encode_upper(xrp_usd_key().0), "Balance": drops}));
    line_limit(&mut st, &XAMM, &GW, cur("USD"), usd, 0, "0");
    line(&mut st, &holder, &XAMM, xrp_usd_lpt(), lpt_total, 0);
    let mut amm = json!({
        "LedgerEntryType": "AMM", "Account": hex::encode(XAMM),
        "Asset": {"currency": "XRP"}, "Asset2": {"currency": "USD", "issuer": hex::encode(GW)},
        "LPTokenBalance": xrp_usd_amount(lpt_total), "TradingFee": fee, "Flags": 0,
    });
    if let Some(owner) = slot_owner {
        amm["AuctionSlot"] = json!({"Account": hex::encode(owner), "Expiration": 10 + 86_400, "Price": xrp_usd_amount("0"), "DiscountedFee": fee / 10});
    }
    put(&mut st, xrp_usd_key(), amm);
    st
}

fn xrp_usd_bid(who: [u8; 20], bid_min: Option<&str>) -> TxFields {
    let mut f = json!({"Asset": {"currency": "XRP"}, "Asset2": {"currency": "USD", "issuer": hex::encode(GW)}});
    if let Some(b) = bid_min {
        f["BidMin"] = xrp_usd_amount(b);
    }
    tx(who, "AMMBid", 1, f)
}

fn slot_price(st: &LedgerState) -> Me {
    let amm: Value = serde_json::from_slice(&Sandbox::new(st).read(&xrp_usd_key()).unwrap()).unwrap();
    crate::tx::amm_swap::n_norm_pub(keylet::amount_mant_exp(&amm["AuctionSlot"]["Price"]).unwrap())
}

/// AMM_test.cpp testBid "Zero-fee bid without an explicit price", without
/// fixCleanup3_4_0: the price is zero, so the bidder takes the slot for
/// free and nothing is burned (OFF); fixCleanup3_5_0 refuses it,
/// tecPRECISION_LOSS. With fixCleanup3_4_0 too the price is its floor,
/// lpt × 1e-5 / 25 = 4, and the bid stands.
#[test]
fn p9_a_zero_price_bid_is_tecprecision_loss() {
    for fix in [false, true] {
        let mut st = xrp_usd_pool(&rules(fix, &[]), "10000000000", "10000", "10000000", ALICE, 0, None);
        let r = apply(&mut st, &xrp_usd_bid(ALICE, None));
        if fix {
            assert_eq!(r, (TxResult::PrecisionLoss, true));
            assert_eq!(TxResult::PrecisionLoss.code_str(), "tecPRECISION_LOSS");
            let amm: Value = serde_json::from_slice(&Sandbox::new(&st).read(&xrp_usd_key()).unwrap()).unwrap();
            assert!(amm.get("AuctionSlot").is_none(), "no slot taken");
        } else {
            assert_eq!(r, (TxResult::Success, true));
            assert_eq!(slot_price(&st), (0, 0));
        }
        assert_eq!(lpt_balance(&st, &xrp_usd_key()), me(10_000_000));
    }
    let mut st = xrp_usd_pool(&rules(true, &[am::FIX_CLEANUP_3_4_0]), "10000000000", "10000", "10000000", ALICE, 0, None);
    assert_eq!(apply(&mut st, &xrp_usd_bid(ALICE, None)), (TxResult::Success, true));
    assert_eq!((slot_price(&st), lpt_balance(&st, &xrp_usd_key())), (me(4), me(9_999_996)));
}

/// AMM_test.cpp testBid "Bid tiny amount" without fixCleanup3_4_0: a BidMin
/// of 1e-81 is a non-zero price whose burn rounds to nothing against 1e7
/// LPTokens — OFF the slot is taken and nothing burned, ON
/// tecPRECISION_LOSS.
#[test]
fn p9_a_burn_that_rounds_to_zero_is_tecprecision_loss() {
    for fix in [false, true] {
        let mut st = xrp_usd_pool(&rules(fix, &[]), "10000000000", "10000", "10000000", ALICE, 0, None);
        let r = apply(&mut st, &xrp_usd_bid(ALICE, Some("1e-81")));
        assert_eq!(r, if fix { (TxResult::PrecisionLoss, true) } else { (TxResult::Success, true) });
        assert_eq!(lpt_balance(&st, &xrp_usd_key()), me(10_000_000), "nothing burned either way");
        if !fix {
            assert_eq!(slot_price(&st), crate::tx::amm_swap::n_norm_pub((1, -81)));
        }
    }
}

/// AMM_test.cpp "burn all the LPTokens through a AMMBid transaction" (3.5.0
/// runs it without fixCleanup3_5_0): gw's 1000 XRP / 1000 USD pool holds
/// 1e6 LPTokens, all gw's, and gw holds the slot. Bidding 999999 burns all
/// but one: OFF that stands; ON the floor is sqrt(1e9 · 1000) / 10000 = 100
/// LPTokens, tecAMM_FAILED. Exactly 100 left passes; a hair under fails.
#[test]
fn p10_a_bid_may_not_burn_the_lptoken_balance_below_the_floor() {
    let pool_of = |fix: bool| xrp_usd_pool(&rules(fix, &[]), "1000000000", "1000", "1000000", GW, 1000, Some(GW));
    for fix in [false, true] {
        let mut st = pool_of(fix);
        let r = apply(&mut st, &xrp_usd_bid(GW, Some("999999")));
        if fix {
            assert_eq!(r, (TxResult::AmmFailed, true));
            assert_eq!(TxResult::AmmFailed.code_str(), "tecAMM_FAILED");
            assert_eq!(lpt_balance(&st, &xrp_usd_key()), me(1_000_000));
        } else {
            assert_eq!(r, (TxResult::Success, true));
            assert_eq!((slot_price(&st), lpt_balance(&st, &xrp_usd_key())), (me(999_999), me(1)));
        }
    }
    let mut st = pool_of(true);
    assert_eq!(apply(&mut st, &xrp_usd_bid(GW, Some("999900"))), (TxResult::Success, true));
    assert_eq!(lpt_balance(&st, &xrp_usd_key()), me(100), "exactly the floor");
    let mut st = pool_of(true);
    assert_eq!(apply(&mut st, &xrp_usd_bid(GW, Some("999900.0000000001"))), (TxResult::AmmFailed, true));
}
