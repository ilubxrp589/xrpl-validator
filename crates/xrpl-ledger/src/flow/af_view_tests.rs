//! The strand's `afView` ("original funds") over state_replay's binary
//! leaves (p350/audits, task 3).
//!
//! OfferStream decides "found unfunded" (permanent removal) against "became
//! unfunded" (stepped past) by comparing the owner's funds in the strand's
//! view with the same read on its `afView` (OfferStream.cpp:383-395 and
//! :432-446, `ownerFundsUnchanged` :461-473, the afView StrandFlow.h:142, all
//! at tag 3.5.0). `PaymentSandbox::af_read` answered a key the strand layer's
//! snapshot does not hold with a RAW base lookup; state_replay keeps its
//! leaves binary behind a `leaf_decoder`, so that read parsed as nothing and
//! the original funds came back 0.
//!
//! carol holds 10 USD behind two offers, A (10 USD for 10 XRP) and B (10 USD
//! for 10.5 XRP); dave's offer C sells 10 USD for 11 XRP. A strand through
//! the XRP → USD book takes A whole, which empties carol's line inside the
//! strand trial; B then reads funds 0 against original funds 10: "became
//! unfunded", stepped past (deleted in the trial's view only) and NOT put on
//! the permanent-removal list. With the raw read B's original funds were 0
//! as well, so B went on that list. The list is what a failed flow still
//! deletes (StrandFlow.h `ofrsToRmOnFail`; OfferCreate deletes
//! `removableOffers` after a failed crossing): alice's FillOrKill offer for
//! 25 USD finds only 20 and fails, and B — still funded, 10 USD — was
//! deleted, a DeletedNode rippled never writes. Live state is JSON, so only
//! the replay windows could see this.
use crate::flow::amounts::{EitherAmount, IouAmount};
use crate::flow::steps::Asset;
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
const DAVE: [u8; 20] = [0x15; 20];
const GW: [u8; 20] = [0xA0; 20];
/// 10,000 XRP.
const FUNDS: u64 = 10_000_000_000;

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

fn account(state: &mut LedgerState, id: &[u8; 20]) {
    put(state, keylet::account_root_key(id), &json!({
        "LedgerEntryType": "AccountRoot", "Account": hex::encode(id), "Balance": FUNDS.to_string(),
        "Sequence": 1, "OwnerCount": 1, "Flags": 0,
    }));
}

/// `holder`'s USD line to GW (every holder sorts below GW), holding `held`.
fn line(state: &mut LedgerState, holder: &[u8; 20], held: &str) {
    let cur = hex::encode_upper(usd());
    put(state, keylet::ripple_state_key(holder, &GW, &usd()), &json!({
        "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
        "Balance": {"currency": cur, "issuer": "0000000000000000000000000000000000000000", "value": held},
        "LowLimit": {"currency": cur, "issuer": hex::encode(holder), "value": "1000"},
        "HighLimit": {"currency": cur, "issuer": hex::encode(GW), "value": "0"},
        "LowNode": "0", "HighNode": "0",
    }));
}

fn usd_asset() -> Asset {
    Asset { currency: usd(), issuer: Some(GW) }
}

fn offer_create(account: [u8; 20], sequence: u32, taker_pays: Value, taker_gets: Value) -> TxFields {
    TxFields {
        account, tx_type: "OfferCreate".to_string(), fee: 10, sequence, ticket_seq: None, last_ledger_seq: None,
        fields: json!({"TakerPays": taker_pays, "TakerGets": taker_gets}),
        inner_batch: false,
    }
}

/// The book, on JSON leaves (the live form).
fn setup() -> LedgerState {
    let mut state = LedgerState::new_unverified(LedgerHeader {
        sequence: 100, total_coins: 100_000_000_000_000_000, parent_hash: Hash256([0; 32]),
        transaction_hash: Hash256([0; 32]), account_hash: Hash256([0; 32]),
        parent_close_time: 0, close_time: 10, close_time_resolution: 10, close_flags: 0,
    });
    let rules = [am::FIX_CLEANUP_3_2_0, am::FIX_CLEANUP_3_3_0, am::FIX_CLEANUP_3_4_0];
    put(&mut state, keylet::amendments_key(), &json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": rules}));
    for id in [ALICE, CAROL, DAN, DAVE, GW] {
        account(&mut state, &id);
    }
    line(&mut state, &ALICE, "0");
    line(&mut state, &CAROL, "10");
    line(&mut state, &DAN, "0");
    line(&mut state, &DAVE, "10");
    let mut sb = Sandbox::new(&state);
    let offer = crate::tx::offer::OfferCreateTransactor;
    for (who, seq, pays) in [(CAROL, 1, "10000000"), (CAROL, 2, "10500000"), (DAVE, 1, "11000000")] {
        let r = offer.do_apply(&offer_create(who, seq, json!(pays), usd_amount("10")), &mut sb);
        assert_eq!(r, TxResult::Success, "offer {seq} of {}", hex::encode(&who[..1]));
    }
    let mods = sb.into_modifications();
    apply_modifications(&mut state, mods).unwrap();
    state
}

/// The same entries, each stored as 0x00 ‖ JSON — "binary" to everything
/// but the decoder, which state_replay installs the same way.
fn binary_leaves(json_state: &LedgerState) -> LedgerState {
    fn decode(_: &Hash256, d: &[u8]) -> Option<Vec<u8>> {
        d.get(1..).map(<[u8]>::to_vec)
    }
    let mut st = LedgerState::new_unverified(json_state.header.clone());
    for k in json_state.state_map.keys_with_prefix(&[]) {
        let mut leaf = vec![0u8];
        leaf.extend(json_state.state_map.lookup(&k).unwrap());
        st.state_map.insert(k, leaf).unwrap();
    }
    st.leaf_decoder = Some(decode);
    st
}

/// alice pays dan 15 USD through the book: A whole, B stepped past, then C
/// for the last 5 USD in the next iteration. The applied strand's view
/// deleted B as it stepped past it, so B is gone either way.
fn payment() -> TxFields {
    TxFields {
        account: ALICE, tx_type: "Payment".to_string(), fee: 10, sequence: 1, ticket_seq: None, last_ledger_seq: None,
        fields: json!({
            "Destination": hex::encode(DAN),
            "Amount": usd_amount("15"),
            "SendMax": "100000000",
            "Paths": [[{"currency": "USD", "issuer": hex::encode(GW)}]],
        }),
        inner_batch: false,
    }
}

fn usd_held(sb: &Sandbox, holder: &[u8; 20]) -> IouAmount {
    let l: Value = serde_json::from_slice(&sb.read(&keylet::ripple_state_key(holder, &GW, &usd())).unwrap()).unwrap();
    let (neg, me) = crate::tx::offer::signed_value(&l["Balance"]);
    IouAmount::from_me(neg && me.0 > 0, me)
}

fn iou(value: &str) -> IouAmount {
    let (neg, me) = crate::tx::offer::signed_value(&json!({"value": value}));
    IouAmount::from_me(neg, me)
}

fn states() -> [(&'static str, LedgerState); 2] {
    let json_state = setup();
    let bin_state = binary_leaves(&json_state);
    assert_eq!(bin_state.state_map.lookup(&keylet::ripple_state_key(&CAROL, &GW, &usd())).unwrap()[0], 0, "binary leaf");
    [("json", json_state), ("binary", bin_state)]
}

#[test]
fn a_failed_fill_or_kill_crossing_keeps_an_offer_that_became_unfunded_in_the_strand() {
    let b = keylet::offer_key(&CAROL, 2);
    for (name, state) in states() {
        let mut sb = Sandbox::new(&state);
        // alice: 25 USD for at most 100 XRP, tfFillOrKill. 20 USD is there.
        let r = crate::flow::offer_cross::flow_cross(
            &mut sb, &ALICE, Asset::XRP, EitherAmount::Xrp(100_000_000), usd_asset(), EitherAmount::Iou(iou("25")), 0x0004_0000, None,
        );
        assert_eq!(r.ter, TxResult::PathPartial, "{name}");
        assert!(r.removed.is_empty(), "{name}: nothing was found unfunded, so nothing is removed: {:?}", r.removed);
        assert!(sb.exists(&b), "{name}: B (funded, 10 USD) stays on the book");
        assert_eq!(usd_held(&sb, &CAROL), iou("10"), "{name}");
    }
}

#[test]
fn a_payment_through_the_book_is_the_same_on_binary_leaves() {
    for (name, state) in states() {
        let mut sb = Sandbox::new(&state);
        assert_eq!(crate::flow::payment_flow::apply_ripple_payment(&payment(), &mut sb), TxResult::Success, "{name}");
        assert_eq!(usd_held(&sb, &DAN), iou("15"), "{name}");
        assert_eq!(usd_held(&sb, &CAROL), IouAmount::ZERO, "{name}");
        assert_eq!(usd_held(&sb, &DAVE), iou("5"), "{name}");
        assert!(!sb.exists(&keylet::offer_key(&CAROL, 1)), "{name}: A is consumed");
        assert!(!sb.exists(&keylet::offer_key(&CAROL, 2)), "{name}: B, stepped past in the applied strand");
        assert!(sb.exists(&keylet::offer_key(&DAVE, 1)), "{name}: C partly taken");
    }
}
