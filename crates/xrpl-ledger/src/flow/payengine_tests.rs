//! rippled 3.5.0's fixCleanup3_5_0 payment-engine arms P6 (7307ec804: strand
//! fills consistent with strand ranking) and P7 (4f1af6369, 0641a6607: keep
//! offers that look unfunded only because of earlier passes), each with the
//! amendment off (= mainnet today) and on, and three mainnet-today fixes found
//! beside them (OfferCreate's tecUNFUNDED_OFFER, `finishFlow`'s removable
//! offers, a deep-frozen owner's original funds).
//!
//! rippled 3.5.0 has no unit test of its own for these commits (none of
//! 7307ec804, 4f1af6369, 0641a6607 touches src/test); the scenarios here are
//! built from the code, and `xrpl-node/tests/overflow_differential.rs` runs the
//! same shapes against libxrpl.
use crate::flow::amounts::{EitherAmount, IouAmount};
use crate::flow::offer_cross::flow_cross;
use crate::flow::payment_sandbox::PaymentSandbox;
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
const TF_FILL_OR_KILL: u64 = 0x0004_0000;
const TF_IMMEDIATE_OR_CANCEL: u64 = 0x0002_0000;
/// The issuer's side of a holder's line (every issuer here sorts above every
/// holder, so it is the high side).
const LSF_HIGH_AUTH: u64 = 0x0008_0000;
const LSF_LOW_FREEZE: u64 = 0x0040_0000;
const LSF_LOW_DEEP_FREEZE: u64 = 0x0200_0000;
const LSF_REQUIRE_AUTH: u64 = 0x0004_0000;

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

fn xrp(drops: u64) -> Value {
    json!(drops.to_string())
}

fn put(state: &mut LedgerState, key: Hash256, v: &Value) {
    state.state_map.insert(key, serde_json::to_vec(v).unwrap()).unwrap();
}

fn get(state: &LedgerState, key: &Hash256) -> Value {
    serde_json::from_slice(&Sandbox::new(state).read(key).expect("entry")).unwrap()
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

fn account(state: &mut LedgerState, id: &[u8; 20]) {
    put(state, keylet::account_root_key(id), &json!({
        "LedgerEntryType": "AccountRoot", "Account": hex::encode(id), "Balance": FUNDS.to_string(),
        "Sequence": 1, "OwnerCount": 1, "Flags": 0,
    }));
}

/// `holder`'s line to `issuer` in `code`, holding `held` under a 1000 limit.
fn line(state: &mut LedgerState, holder: &[u8; 20], issuer: &[u8; 20], code: &[u8; 3], held: &str, extra_flags: u64) {
    let c = cur(code);
    let ch = hex::encode_upper(c);
    let low = holder < issuer;
    let (lo, hi) = if low { (*holder, *issuer) } else { (*issuer, *holder) };
    let balance = if low || held == "0" { held.to_string() } else { format!("-{held}") };
    let reserve: u64 = if low { 0x0001_0000 } else { 0x0002_0000 };
    put(state, keylet::ripple_state_key(holder, issuer, &c), &json!({
        "LedgerEntryType": "RippleState", "Flags": reserve | extra_flags,
        "Balance": {"currency": ch, "issuer": "0000000000000000000000000000000000000000", "value": balance},
        "LowLimit": {"currency": ch, "issuer": hex::encode(lo), "value": if low { "1000" } else { "0" }},
        "HighLimit": {"currency": ch, "issuer": hex::encode(hi), "value": if low { "0" } else { "1000" }},
        "LowNode": "0", "HighNode": "0",
    }));
}

fn offer_tx(account: [u8; 20], sequence: u32, taker_pays: Value, taker_gets: Value, flags: u64) -> TxFields {
    TxFields {
        account, tx_type: "OfferCreate".to_string(), fee: 10, sequence, ticket_seq: None, last_ledger_seq: None,
        fields: json!({"TakerPays": taker_pays, "TakerGets": taker_gets, "Flags": flags}),
        inner_batch: false,
    }
}

/// Places resting offers `(owner, sequence, pays, gets)`, none of which
/// crosses, and commits them.
fn place(state: &mut LedgerState, offers: &[([u8; 20], u32, Value, Value)]) {
    let mut sb = Sandbox::new(state);
    for (owner, seq, pays, gets) in offers {
        let r = crate::tx::offer::OfferCreateTransactor.do_apply(&offer_tx(*owner, *seq, pays.clone(), gets.clone(), 0), &mut sb);
        assert_eq!(r, TxResult::Success, "offer {}/{seq}", hex::encode(&owner[..1]));
    }
    let mods = sb.into_modifications();
    apply_modifications(state, mods).unwrap();
    for (owner, seq, _, _) in offers {
        assert!(Sandbox::new(state).exists(&keylet::offer_key(owner, *seq)), "offer placed");
    }
}

fn payment(amount: Value, send_max: Value, paths: Value) -> TxFields {
    TxFields {
        account: ALICE, tx_type: "Payment".to_string(), fee: 10, sequence: 1, ticket_seq: None, last_ledger_seq: None,
        fields: json!({"Destination": hex::encode(BOB), "Amount": amount, "SendMax": send_max, "Paths": paths, "Flags": 0}),
        inner_batch: false,
    }
}

fn direct_path() -> Value {
    json!([{"currency": "EUR", "issuer": hex::encode(EGW)}])
}

fn bridge_path() -> Value {
    json!([{"currency": "XRP"}, {"currency": "EUR", "issuer": hex::encode(EGW)}])
}

fn has_offer(sb: &Sandbox, owner: &[u8; 20], seq: u32) -> bool {
    sb.exists(&keylet::offer_key(owner, seq))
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
    Asset::iou(cur(b"USD"), GW)
}

fn eur_asset() -> Asset {
    Asset::iou(cur(b"EUR"), EGW)
}

fn amt(v: &str) -> EitherAmount {
    EitherAmount::Iou(iou(v))
}

/// The whole transaction through dispatch, its result and the ledger after.
/// SingleAssetVault selects the ported engine (`payment_flow::port_enabled`),
/// as the overflow and ceil_out tests do.
fn apply(state: &LedgerState, tx: &TxFields) -> ((TxResult, bool), LedgerState) {
    let mut sb = Sandbox::new(state);
    let r = crate::tx::dispatch::apply_on_sandbox(tx, &mut sb);
    let mods = sb.into_modifications();
    let mut after = state.clone();
    apply_modifications(&mut after, mods).unwrap();
    (r, after)
}

/// A path that comes to the destination twice is malformed (`temBAD_PATH_LOOP`), unless the step that closes the loop is refused for another
/// reason, which xrpld asks first: then the payment is claimed. Here the second gateway does not let its lines ripple.
#[test]
fn a_loop_is_asked_after_no_ripple() {
    const HIGH_NO_RIPPLE: u64 = 0x0020_0000;
    for (flags, want) in [(HIGH_NO_RIPPLE, TxResult::PathDry), (0, TxResult::BadPath)] {
        let mut state = base(false, &[am::SINGLE_ASSET_VAULT]);
        [ALICE, BOB, GW, EGW].iter().for_each(|id| account(&mut state, id));
        line(&mut state, &ALICE, &GW, b"USD", "50", 0);
        line(&mut state, &BOB, &GW, b"USD", "5", 0);
        line(&mut state, &BOB, &EGW, b"USD", "5", flags);
        let theirs = json!({"currency": "USD", "issuer": hex::encode(EGW), "value": "1"});
        let pay = payment(theirs, usd("9"), json!([[{"account": hex::encode(BOB)}]]));
        assert_eq!(apply(&state, &pay).0 .0, want, "{flags:#x}");
    }
}

/// A path may name a token (MPT) though no book has one before `MPTokensV2`: the payment goes another way, or is claimed; it is not malformed.
#[test]
fn a_token_in_a_path_is_an_empty_book() {
    const CAN_TRADE: u64 = 0x10;
    let id = |issuer: &[u8; 20]| [&[0, 0, 0, 5][..], issuer].concat();
    let step = |issuer: &[u8; 20]| json!([[{"mpt_issuance_id": hex::encode_upper(id(issuer))}]]);
    let world = |flags: u64| {
        let mut state = base(false, &[am::SINGLE_ASSET_VAULT]);
        [ALICE, BOB, GW, EGW].iter().for_each(|who| account(&mut state, who));
        line(&mut state, &ALICE, &GW, b"USD", "50", 0);
        line(&mut state, &BOB, &GW, b"USD", "5", 0);
        line(&mut state, &BOB, &EGW, b"EUR", "5", 0);
        let key = keylet::mpt_issuance_key(&id(&GW).try_into().unwrap());
        put(&mut state, key, &json!({"LedgerEntryType": "MPTokenIssuance", "Issuer": hex::encode(GW), "Sequence": 5, "Flags": flags, "OutstandingAmount": "0"}));
        state
    };
    let said = |state: &LedgerState, amount: Value, paths: Value| apply(state, &payment(amount, usd("9"), paths)).0 .0;
    // Nothing sells euros: the token's empty book does not either (without the partial-payment flag that is `tecPATH_PARTIAL`).
    assert_eq!(said(&world(CAN_TRADE), eur("1"), step(&GW)), TxResult::PathPartial);
    // Somebody does: the payment goes that way, and the token's strand is no obstacle.
    let mut sells = world(CAN_TRADE);
    account(&mut sells, &MAKER1);
    line(&mut sells, &MAKER1, &GW, b"USD", "0", 0);
    line(&mut sells, &MAKER1, &EGW, b"EUR", "50", 0);
    place(&mut sells, &[(MAKER1, 2, usd("10"), eur("10"))]);
    assert_eq!(said(&sells, eur("1"), step(&GW)), TxResult::Success);
    // Dollars that become a token and dollars again are a loop.
    assert_eq!(said(&world(CAN_TRADE), usd("1"), step(&GW)), TxResult::BadPath);
    // By that path alone (`tfNoRippleDirect`): a token that may not be traded, and one of an issuer that is not there.
    let alone = |state: &LedgerState, paths: Value| {
        let mut tx = payment(eur("1"), usd("9"), paths);
        tx.fields["Flags"] = json!(0x0001_0000);
        apply(state, &tx).0 .0
    };
    assert_eq!(alone(&world(CAN_TRADE), step(&GW)), TxResult::PathPartial);
    assert_eq!(alone(&world(0), step(&GW)), TxResult::NoPermission);
    assert_eq!(alone(&world(CAN_TRADE), step(&[0x77; 20])), TxResult::NoIssuer);
    // One whose id names nobody at all is asked for itself: nobody's account "exists" (`issuerExists`), as XRP's does.
    assert_eq!(alone(&world(CAN_TRADE), step(&[0; 20])), TxResult::ObjectNotFound);
    // With another account's name beside it.
    let other = json!([[{"mpt_issuance_id": hex::encode_upper(id(&GW)), "issuer": hex::encode(EGW)}]]);
    assert_eq!(said(&world(CAN_TRADE), eur("1"), other), TxResult::BadPath);
    // After a token no account can hand on.
    let then = json!([[{"mpt_issuance_id": hex::encode_upper(id(&GW))}, {"account": hex::encode(EGW)}]]);
    assert_eq!(said(&world(CAN_TRADE), eur("1"), then), TxResult::BadPath);
}

/// A currency that nobody issues is malformed (`isConsistent`), and with it the whole payment: after XRP or a token a path has to name the issuer.
#[test]
fn a_currency_without_its_issuer_is_malformed() {
    let token = hex::encode_upper([&[0, 0, 0, 5][..], &GW].concat());
    let mut state = base(false, &[am::SINGLE_ASSET_VAULT]);
    [ALICE, BOB, GW, EGW].iter().for_each(|id| account(&mut state, id));
    line(&mut state, &ALICE, &GW, b"USD", "50", 0);
    line(&mut state, &BOB, &EGW, b"EUR", "5", 0);
    let key = keylet::mpt_issuance_key(&hex::decode(&token).unwrap().try_into().unwrap());
    put(&mut state, key, &json!({"LedgerEntryType": "MPTokenIssuance", "Issuer": hex::encode(GW), "Sequence": 5, "Flags": 0x10, "OutstandingAmount": "0"}));
    let to_eur = json!({"currency": "EUR", "issuer": hex::encode(EGW)});
    for (send_max, path) in [(usd("9"), json!([[{"currency": "XRP"}, {"currency": "USD"}]])), (xrp(9_000_000), json!([[{"currency": "USD"}]])),
        (usd("9"), json!([[{"mpt_issuance_id": token}, {"currency": "JPY"}, to_eur]]))] {
        assert_eq!(apply(&state, &payment(eur("1"), send_max, path.clone())).0 .0, TxResult::BadPath, "{path}");
    }
}

/// The step that toStrand adds behind the last offer is not told that it is the last: what the destination credits above par for the offer's issuer
/// counts there. EGW takes GW's euros at 1.1, so 1.1 of its own cost one of GW's.
#[test]
fn the_implied_step_after_an_offer_keeps_its_quality() {
    let mut state = base(false, &[am::SINGLE_ASSET_VAULT]);
    [ALICE, GW, EGW, MAKER1].iter().for_each(|id| account(&mut state, id));
    line(&mut state, &MAKER1, &GW, b"EUR", "50", 0);
    line(&mut state, &EGW, &GW, b"EUR", "0", 0);
    let key = keylet::ripple_state_key(&EGW, &GW, &cur(b"EUR"));
    let mut trusts = get(&state, &key);
    trusts["HighQualityIn"] = json!(1_100_000_000);
    put(&mut state, key, &trusts);
    let gws = |v: &str| json!({"currency": "EUR", "issuer": hex::encode(GW), "value": v});
    place(&mut state, &[(MAKER1, 2, xrp(10_000_000), gws("10"))]);
    let mut pay = payment(eur("1.1"), xrp(9_000_000), json!([[{"currency": "EUR", "issuer": hex::encode(GW)}]]));
    pay.fields["Destination"] = json!(hex::encode(EGW));
    let (r, after) = apply(&state, &pay);
    assert_eq!((r.0, held(&Sandbox::new(&after), &MAKER1, &GW, b"EUR")), (TxResult::Success, iou("49")));
    assert_eq!(get(&after, &keylet::account_root_key(&ALICE))["Balance"], json!((FUNDS - 1_000_000 - 10).to_string()));
}

/// Finding 435: a step asks the one before it in every pass whether it redeems or issues. EGW holds 11 of GW's euros and GW takes EGW's too, so a
/// payment of 30 by way of both goes in two passes: 11 are redeemed, and give 10 after GW's fee; 20 more are issued, for which GW takes none.
#[test]
fn a_line_that_changes_sides_between_two_passes_pays_no_fee_after() {
    let mut state = base(false, &[am::SINGLE_ASSET_VAULT]);
    [ALICE, BOB, GW, EGW].iter().for_each(|id| account(&mut state, id));
    let mut gw = get(&state, &keylet::account_root_key(&GW));
    gw["TransferRate"] = json!(1_100_000_000);
    put(&mut state, keylet::account_root_key(&GW), &gw);
    line(&mut state, &ALICE, &EGW, b"EUR", "50", 0);
    line(&mut state, &BOB, &GW, b"EUR", "5", 0);
    line(&mut state, &EGW, &GW, b"EUR", "11", 0);
    let key = keylet::ripple_state_key(&EGW, &GW, &cur(b"EUR"));
    let mut both = get(&state, &key);
    (both["Flags"], both["LowLimit"]["value"]) = (json!(0x0003_0000), json!("1000"));
    put(&mut state, key, &both);
    let gws = json!({"currency": "EUR", "issuer": hex::encode(GW), "value": "30"});
    let mut pay = payment(gws, eur("50"), json!([]));
    pay.fields.as_object_mut().unwrap().remove("Paths");
    let (r, after) = apply(&state, &pay);
    let sb = Sandbox::new(&after);
    assert_eq!((r.0, held(&sb, &BOB, &GW, b"EUR")), (TxResult::Success, iou("35")));
    assert_eq!((held(&sb, &EGW, &GW, b"EUR"), held(&sb, &ALICE, &EGW, b"EUR")), (iou("-20"), iou("19")));
}

/// Finding 427 for a destination that is not there yet: the credentials that come along are looked at first here too, and one that has expired goes.
#[test]
fn an_expired_credential_goes_before_the_missing_path() {
    let mut state = base(false, &[am::SINGLE_ASSET_VAULT]);
    [ALICE, GW].iter().for_each(|id| account(&mut state, id));
    line(&mut state, &ALICE, &GW, b"USD", "50", 0);
    let id = Hash256([0xCD; 32]);
    put(&mut state, id, &json!({"LedgerEntryType": "Credential", "Subject": hex::encode(ALICE), "Issuer": hex::encode(GW), "CredentialType": "AB",
        "Flags": 0x0001_0000, "Expiration": 5, "IssuerNode": "0", "SubjectNode": "0"}));
    let mut pay = payment(xrp(50_000_000), usd("9"), json!([]));
    pay.fields.as_object_mut().unwrap().remove("Paths");
    (pay.fields["Flags"], pay.fields["CredentialIDs"]) = (json!(0x0001_0000), json!([hex::encode_upper(id.0)]));
    let ((r, claimed), after) = apply(&state, &pay);
    let sb = Sandbox::new(&after);
    assert_eq!((r, claimed, sb.exists(&id), sb.exists(&keylet::account_root_key(&BOB))), (TxResult::Expired, true, false, false));
}

/// Finding 427: a payment that forbids the direct way and names no other is malformed, but not where the destination takes no deposit from the
/// sender: that is asked first, and claimed.
#[test]
fn a_deposit_is_asked_before_the_missing_path() {
    const DEPOSIT_AUTH: u64 = 0x0100_0000;
    for (flags, want) in [(0, TxResult::RippleEmpty), (DEPOSIT_AUTH, TxResult::NoPermission)] {
        let mut state = base(false, &[am::SINGLE_ASSET_VAULT]);
        [ALICE, BOB, GW].iter().for_each(|id| account(&mut state, id));
        let mut bob = get(&state, &keylet::account_root_key(&BOB));
        bob["Flags"] = json!(flags);
        put(&mut state, keylet::account_root_key(&BOB), &bob);
        line(&mut state, &ALICE, &GW, b"USD", "50", 0);
        line(&mut state, &BOB, &GW, b"USD", "5", 0);
        let mut pay = payment(usd("1"), usd("9"), json!([]));
        pay.fields.as_object_mut().unwrap().remove("Paths");
        pay.fields["Flags"] = json!(0x0001_0000);
        assert_eq!(apply(&state, &pay).0 .0, want, "{flags:#x}");
    }
}

/// A ledger with a check of ALICE's for BOB over `send_max`, and BOB's transaction that cashes it for `fields`.
fn a_check(state: &mut LedgerState, to: &[u8; 20], send_max: Value, fields: Value) -> TxFields {
    let id = Hash256([0xCC; 32]);
    put(state, id, &json!({"LedgerEntryType": "Check", "Account": hex::encode(ALICE), "Destination": hex::encode(to), "SendMax": send_max,
        "Sequence": 1, "OwnerNode": "0", "DestinationNode": "0", "Flags": 0}));
    let mut tx = payment(json!(null), json!(null), json!(null));
    (tx.account, tx.tx_type, tx.fields) = (*to, "CheckCash".to_string(), fields);
    tx.fields["CheckID"] = json!(hex::encode(id.0));
    tx
}

/// Finding 432: a check is cashed by the payment engine. The gateway holds 20 of BOB's own dollars, so the first 20 redeem those; the check still
/// gives what its SendMax buys. Cashed by the gateway itself it takes the SendMax, not all that ALICE holds.
#[test]
fn a_check_is_cashed_by_the_payment_engine() {
    let mut state = base(false, &[]);
    [ALICE, BOB, GW].iter().for_each(|id| account(&mut state, id));
    line(&mut state, &ALICE, &GW, b"USD", "50", 0);
    line(&mut state, &BOB, &GW, b"USD", "-20", 0);
    let key = keylet::ripple_state_key(&BOB, &GW, &cur(b"USD"));
    let mut both = get(&state, &key);
    (both["Flags"], both["HighLimit"]["value"]) = (json!(0x0003_0000), json!("1000"));
    put(&mut state, key, &both);
    let tx = a_check(&mut state, &BOB, usd("30"), json!({"DeliverMin": usd("25")}));
    let (r, after) = apply(&state, &tx);
    assert_eq!(r.0, TxResult::Success);
    let sb = Sandbox::new(&after);
    assert_eq!((held(&sb, &ALICE, &GW, b"USD"), held(&sb, &BOB, &GW, b"USD")), (iou("20"), iou("10")));

    let tx = a_check(&mut state, &GW, usd("30"), json!({"DeliverMin": usd("2")}));
    let (r, after) = apply(&state, &tx);
    assert_eq!((r.0, held(&Sandbox::new(&after), &ALICE, &GW, b"USD")), (TxResult::Success, iou("20")));
}

/// Nobody catches what `flow()` throws when a check is cashed (a payment's is caught, and claimed): `tefEXCEPTION`, in no ledger. BOB credits GW's
/// dollars at 0.4, so "as much as there is" is a number out of range on GW's side of the line.
#[test]
fn a_check_whose_flow_throws_is_not_applied() {
    let mut state = base(false, &[]);
    [ALICE, BOB, GW].iter().for_each(|id| account(&mut state, id));
    line(&mut state, &ALICE, &GW, b"USD", "50", 0);
    line(&mut state, &BOB, &GW, b"USD", "5", 0);
    let key = keylet::ripple_state_key(&BOB, &GW, &cur(b"USD"));
    let mut trusts = get(&state, &key);
    trusts["LowQualityIn"] = json!(400_000_000);
    put(&mut state, key, &trusts);
    let tx = a_check(&mut state, &BOB, usd("30"), json!({"DeliverMin": usd("1")}));
    assert_eq!(apply(&state, &tx).0, (TxResult::TefException, false));
}

/// Finding 431: another currency or another issuer than the check's is malformed.
#[test]
fn a_check_is_cashed_in_its_own_currency() {
    let mut state = base(false, &[]);
    [ALICE, BOB, GW, EGW].iter().for_each(|id| account(&mut state, id));
    line(&mut state, &ALICE, &GW, b"USD", "50", 0);
    line(&mut state, &BOB, &GW, b"USD", "0", 0);
    let others = json!({"currency": "USD", "issuer": hex::encode(EGW), "value": "1"});
    for (amount, want) in [(usd("1"), TxResult::Success), (others, TxResult::Malformed), (eur("1"), TxResult::Malformed), (xrp(5), TxResult::Malformed)] {
        let tx = a_check(&mut state, &BOB, usd("30"), json!({"Amount": amount}));
        assert_eq!(apply(&state, &tx).0 .0, want, "{:?}", tx.fields["Amount"]);
    }
}

/// Finding 434: a token is sold for 4 dollars. The sale ends where one side is below zero after it: a seller who owes the gateway 20 (3 is fine), or
/// a buyer who can't pay the gateway's fee on top.
#[test]
fn a_token_sale_leaves_nobody_below_zero() {
    for (sellers, rate, buyers, want) in [("-3", 0u64, "50", TxResult::Success), ("-20", 0, "50", TxResult::InsufficientFunds),
        ("5", 1_010_000_000, "4", TxResult::InsufficientFunds), ("5", 1_010_000_000, "4.04", TxResult::Success)] {
        let mut state = base(false, &[]);
        [ALICE, BOB, GW].iter().for_each(|id| account(&mut state, id));
        if rate > 0 {
            let mut gw = get(&state, &keylet::account_root_key(&GW));
            gw["TransferRate"] = json!(rate);
            put(&mut state, keylet::account_root_key(&GW), &gw);
        }
        line(&mut state, &ALICE, &GW, b"USD", buyers, 0);
        line(&mut state, &BOB, &GW, b"USD", sellers, 0);
        let tx = |who: [u8; 20], kind: &str, fields: Value| {
            let mut tx = payment(json!(null), json!(null), json!(null));
            (tx.account, tx.tx_type, tx.fields) = (who, kind.to_string(), fields);
            tx.sequence = 1;
            tx
        };
        let (r, state) = apply(&state, &tx(BOB, "NFTokenMint", json!({"NFTokenTaxon": 0, "Flags": 8})));
        assert_eq!(r.0, TxResult::Success);
        let page = get(&state, &crate::ledger::nftpage::max_page_key(&BOB));
        let id = page["NFTokens"][0]["NFToken"]["NFTokenID"].clone();
        let mut offer = tx(ALICE, "NFTokenCreateOffer", json!({"NFTokenID": id, "Owner": hex::encode(BOB), "Amount": usd("4"), "Flags": 0}));
        offer.sequence = get(&state, &keylet::account_root_key(&ALICE))["Sequence"].as_u64().unwrap() as u32;
        let (r, state) = apply(&state, &offer);
        assert_eq!(r.0, TxResult::Success);
        let mut accept = tx(BOB, "NFTokenAcceptOffer", json!({"NFTokenBuyOffer": hex::encode(keylet::nft_offer_key(&ALICE, offer.sequence).0)}));
        accept.sequence = get(&state, &keylet::account_root_key(&BOB))["Sequence"].as_u64().unwrap() as u32;
        assert_eq!(apply(&state, &accept).0 .0, want, "{sellers} {rate} {buyers}");
    }
}

// ---- P6: a stale ranked tip -------------------------------------------------

/// Two strands: USD→EUR (the direct book) and USD→XRP→EUR. The direct book's
/// tip, 10 USD for 10 EUR (quality 1), belongs to maker1, who holds no EUR;
/// behind it maker2 asks 20 USD for 10 EUR (quality 2). The bridge asks 1.5
/// (maker3 15 USD → 15 XRP, maker4 15 XRP → 10 EUR).
///
/// Before fixCleanup3_5_0 the strands are ranked by the raw tips, the direct
/// book first; its stream removes maker1's offer and fills at maker2's 2.
/// Under it (P6) the direct strand's first usable offer is in a worse
/// directory than the tip it was ranked by, after removals: it fills nothing,
/// maker1's offer is removed, the next pass ranks again and the bridge (1.5)
/// fills.
fn stale_tip_world(fix: bool, extra: &[&str], require_auth: bool) -> LedgerState {
    let mut state = base(fix, extra);
    for id in [GW, EGW, ALICE, BOB, MAKER1, MAKER2, MAKER3, MAKER4] {
        account(&mut state, &id);
    }
    line(&mut state, &ALICE, &GW, b"USD", "100", 0);
    line(&mut state, &ALICE, &EGW, b"EUR", "0", 0);
    line(&mut state, &BOB, &EGW, b"EUR", "0", 0);
    for m in [MAKER1, MAKER2, MAKER3] {
        line(&mut state, &m, &GW, b"USD", "0", 0);
    }
    for m in [MAKER1, MAKER2, MAKER4] {
        line(&mut state, &m, &EGW, b"EUR", "10", 0);
    }
    place(&mut state, &[
        (MAKER1, 1, usd("10"), eur("10")),
        (MAKER2, 1, usd("20"), eur("10")),
        (MAKER3, 1, usd("15"), xrp(15_000_000)),
        (MAKER4, 1, xrp(15_000_000), eur("10")),
    ]);
    if require_auth {
        // USD's issuer requires authorization; every USD holder is authorized
        // but maker1, who therefore may not receive USD: BookStep removes its
        // (funded) offer (`requireAuth`, BookStep.cpp:854-868).
        let k = keylet::account_root_key(&GW);
        let mut gw = get(&state, &k);
        gw["Flags"] = json!(LSF_REQUIRE_AUTH);
        put(&mut state, k, &gw);
        line(&mut state, &ALICE, &GW, b"USD", "100", LSF_HIGH_AUTH);
        line(&mut state, &MAKER2, &GW, b"USD", "0", LSF_HIGH_AUTH);
        line(&mut state, &MAKER3, &GW, b"USD", "0", LSF_HIGH_AUTH);
    } else {
        // maker1 sold its EUR elsewhere: its offer is found unfunded.
        line(&mut state, &MAKER1, &EGW, b"EUR", "0", 0);
    }
    state
}

#[test]
fn p6_a_stale_tip_ranks_the_strands_again() {
    for require_auth in [false, true] {
        for fix in [false, true] {
            let state = stale_tip_world(fix, &[], require_auth);
            let mut sb = Sandbox::new(&state);
            let tx = payment(eur("10"), usd("30"), json!([direct_path(), bridge_path()]));
            assert_eq!(crate::flow::payment_flow::apply_ripple_payment(&tx, &mut sb), TxResult::Success);
            let ctx = format!("fix={fix} require_auth={require_auth}");
            assert_eq!(held(&sb, &BOB, &EGW, b"EUR"), iou("10"), "{ctx}");
            assert!(!has_offer(&sb, &MAKER1, 1), "{ctx}: maker1's offer is removed either way");
            if fix {
                assert_eq!(held(&sb, &ALICE, &GW, b"USD"), iou("85"), "{ctx}: through the bridge at 1.5");
                assert!(has_offer(&sb, &MAKER2, 1), "{ctx}");
                assert!(!has_offer(&sb, &MAKER3, 1) && !has_offer(&sb, &MAKER4, 1), "{ctx}");
            } else {
                assert_eq!(held(&sb, &ALICE, &GW, b"USD"), iou("80"), "{ctx}: maker2's offer at 2");
                assert!(!has_offer(&sb, &MAKER2, 1), "{ctx}");
                assert!(has_offer(&sb, &MAKER3, 1) && has_offer(&sb, &MAKER4, 1), "{ctx}");
            }
        }
    }
}

/// "A single strand is not ranked and runs as before": the same books, the
/// direct path only — maker2 fills at 2 in both rule states.
#[test]
fn p6_a_single_strand_is_not_ranked() {
    for fix in [false, true] {
        let state = stale_tip_world(fix, &[], false);
        let mut sb = Sandbox::new(&state);
        let tx = payment(eur("10"), usd("30"), json!([direct_path()]));
        assert_eq!(crate::flow::payment_flow::apply_ripple_payment(&tx, &mut sb), TxResult::Success, "fix={fix}");
        assert_eq!(held(&sb, &ALICE, &GW, b"USD"), iou("80"), "fix={fix}");
        assert!(!has_offer(&sb, &MAKER1, 1) && !has_offer(&sb, &MAKER2, 1), "fix={fix}");
        assert!(has_offer(&sb, &MAKER3, 1) && has_offer(&sb, &MAKER4, 1), "fix={fix}");
    }
}

/// The same books crossed by alice's OfferCreate (10 EUR for up to 30 USD; an
/// IOU/IOU crossing runs the default path and the XRP bridge): the crossing
/// takes 20 USD before fixCleanup3_5_0, 15 under it.
#[test]
fn p6_a_crossing_ranks_its_strands_again() {
    for fix in [false, true] {
        let state = stale_tip_world(fix, &[], false);
        let mut sb = Sandbox::new(&state);
        let r = flow_cross(&mut sb, &ALICE, usd_asset(), amt("30"), eur_asset(), amt("10"), 0, None);
        assert_eq!(r.ter, TxResult::Success, "fix={fix}");
        assert_eq!(r.actual_out, amt("10"), "fix={fix}");
        assert_eq!(r.actual_in, amt(if fix { "15" } else { "20" }), "fix={fix}");
        assert_eq!(has_offer(&sb, &MAKER2, 1), fix, "fix={fix}");
        assert!(!has_offer(&sb, &MAKER1, 1), "fix={fix}");
    }
}

// ---- P7: offers that look unfunded only because of earlier passes --------

/// One EUR/USD book (takers pay USD): maker1's 10 USD for 10 EUR (quality 1),
/// maker2's 12 for 10 (1.2), maker1's second offer 15 for 10 (1.5), maker3's 20
/// for 10 (2). Each maker holds 10 EUR, so maker1 covers one of its offers.
///
/// A crossing that wants 40 EUR takes maker1's first offer in pass 1 (maker1
/// now holds nothing), maker2's in pass 2 — where the stream, its view already
/// holding pass 1, finds maker1's second offer unfunded and removes it — and
/// maker3's in pass 3. 30 EUR: a tfFillOrKill crossing fails.
fn drained_world(fix: bool, extra: &[&str], expired_second: bool) -> LedgerState {
    let mut state = base(fix, extra);
    for id in [GW, EGW, ALICE, BOB, MAKER1, MAKER2, MAKER3] {
        account(&mut state, &id);
    }
    line(&mut state, &ALICE, &GW, b"USD", "100", 0);
    line(&mut state, &ALICE, &EGW, b"EUR", "0", 0);
    line(&mut state, &BOB, &EGW, b"EUR", "0", 0);
    for m in [MAKER1, MAKER2, MAKER3] {
        line(&mut state, &m, &GW, b"USD", "0", 0);
        line(&mut state, &m, &EGW, b"EUR", "10", 0);
    }
    place(&mut state, &[
        (MAKER1, 1, usd("10"), eur("10")),
        (MAKER2, 1, usd("12"), eur("10")),
        (MAKER1, 2, usd("15"), eur("10")),
        (MAKER3, 1, usd("20"), eur("10")),
    ]);
    if expired_second {
        // Expired at the parent close time (10).
        let k = keylet::offer_key(&MAKER1, 2);
        let mut o = get(&state, &k);
        o["Expiration"] = json!(5);
        put(&mut state, k, &o);
    }
    state
}

/// P7 (StrandFlow.h:841-845, :883-896): the removal in pass 2 is judged
/// against the flow's base view, where maker1 still holds its 10 EUR — the
/// offer is unfunded only because of pass 1, which the failed crossing rolls
/// back, so fixCleanup3_5_0 keeps it out of `ofrsToRmOnFail`. Before, the
/// failed crossing removed a funded offer.
#[test]
fn p7_a_failed_crossing_keeps_an_offer_a_prior_pass_drained() {
    for fix in [false, true] {
        let state = drained_world(fix, &[], false);
        let mut sb = Sandbox::new(&state);
        let r = flow_cross(&mut sb, &ALICE, usd_asset(), amt("100"), eur_asset(), amt("40"), TF_FILL_OR_KILL, None);
        assert_eq!(r.ter, TxResult::PathPartial, "fix={fix}");
        let second = keylet::offer_key(&MAKER1, 2);
        assert_eq!(r.removed.contains(&second), !fix, "fix={fix}: removable offers {:?}", r.removed);
        assert_eq!(has_offer(&sb, &MAKER1, 2), fix, "fix={fix}");
        // Nothing crossed: the flow's view is gone.
        for (m, s) in [(MAKER1, 1), (MAKER2, 1), (MAKER3, 1)] {
            assert!(has_offer(&sb, &m, s), "fix={fix}");
        }
        assert_eq!(held(&sb, &MAKER1, &EGW, b"EUR"), iou("10"), "fix={fix}");
    }
}

/// The whole OfferCreate: tecKILLED; the kill keeps the removals flowCross
/// made in psbCancel, and Transactor re-applies them (Transactor.cpp, tecKILLED
/// collects ltOFFER deletions). maker1's second offer is gone before the
/// amendment, kept under it.
#[test]
fn p7_a_killed_offer_create_keeps_an_offer_a_prior_pass_drained() {
    for fix in [false, true] {
        let state = drained_world(fix, &[am::SINGLE_ASSET_VAULT], false);
        let ((r, applied), after) = apply(&state, &offer_tx(ALICE, 1, eur("40"), usd("100"), TF_FILL_OR_KILL));
        assert_eq!((r, applied), (TxResult::Killed, true), "fix={fix}");
        let sb = Sandbox::new(&after);
        assert_eq!(has_offer(&sb, &MAKER1, 2), fix, "fix={fix}");
        assert!(has_offer(&sb, &MAKER1, 1) && has_offer(&sb, &MAKER2, 1) && has_offer(&sb, &MAKER3, 1), "fix={fix}");
        assert!(!has_offer(&sb, &ALICE, 1), "fix={fix}");
    }
}

/// "An expired offer is removable whatever the funds are": the same, maker1's
/// second offer expired — removed in both rule states.
#[test]
fn p7_an_expired_offer_is_removed_whatever_the_funds() {
    for fix in [false, true] {
        let state = drained_world(fix, &[], true);
        let mut sb = Sandbox::new(&state);
        let r = flow_cross(&mut sb, &ALICE, usd_asset(), amt("100"), eur_asset(), amt("40"), TF_FILL_OR_KILL, None);
        assert_eq!(r.ter, TxResult::PathPartial, "fix={fix}");
        assert!(r.removed.contains(&keylet::offer_key(&MAKER1, 2)), "fix={fix}");
        assert!(!has_offer(&sb, &MAKER1, 2), "fix={fix}");
    }
}

/// A Payment does not read `removableOffers` (only flowCross does): the same
/// failed flow as a non-partial payment changes nothing in either rule state.
#[test]
fn p7_a_failed_payment_removes_nothing_either_way() {
    for fix in [false, true] {
        let state = drained_world(fix, &[], false);
        let mut sb = Sandbox::new(&state);
        let tx = payment(eur("40"), usd("100"), json!([direct_path()]));
        assert_eq!(crate::flow::payment_flow::apply_ripple_payment(&tx, &mut sb), TxResult::PathPartial, "fix={fix}");
        for (m, s) in [(MAKER1, 1), (MAKER2, 1), (MAKER1, 2), (MAKER3, 1)] {
            assert!(has_offer(&sb, &m, s), "fix={fix}");
        }
    }
}

/// `isRemovalCausedByPriorPasses` itself, over a flow's layer (the base view
/// beneath it): funds that differ, funds that do not, an expired offer, a key
/// that is no offer, and the rule off.
#[test]
fn p7_is_removal_caused_by_prior_passes() {
    use crate::flow::strand_flow::is_removal_caused_by_prior_passes as caused;
    for fix in [false, true] {
        let state = drained_world(fix, &[], false);
        let mut sandbox = Sandbox::new(&state);
        let mut ps = PaymentSandbox::new(&mut sandbox);
        ps.push();
        let first = keylet::offer_key(&MAKER1, 1);
        let second = keylet::offer_key(&MAKER1, 2);
        assert!(!caused(&ps, &second), "fix={fix}: nothing moved yet");
        // A pass took maker1's EUR.
        let k = keylet::ripple_state_key(&MAKER1, &EGW, &cur(b"EUR"));
        let mut l: Value = serde_json::from_slice(&ps.read(&k).unwrap()).unwrap();
        l["Balance"]["value"] = json!("0");
        let bytes = serde_json::to_vec(&l).unwrap();
        ps.view().write(k, bytes);
        assert_eq!(caused(&ps, &second), fix, "fix={fix}");
        assert_eq!(caused(&ps, &first), fix, "fix={fix}");
        assert!(!caused(&ps, &keylet::offer_key(&MAKER2, 1)), "fix={fix}: maker2's funds did not move");
        assert!(!caused(&ps, &k), "fix={fix}: not an offer");
        assert!(!caused(&ps, &keylet::offer_key(&MAKER1, 9)), "fix={fix}: not in the base view");
        ps.discard();
    }
    // Expired in the base view: removable whatever the funds.
    let state = drained_world(true, &[], true);
    let mut sandbox = Sandbox::new(&state);
    let mut ps = PaymentSandbox::new(&mut sandbox);
    ps.push();
    let k = keylet::ripple_state_key(&MAKER1, &EGW, &cur(b"EUR"));
    ps.view().delete(k);
    assert!(!caused(&ps, &keylet::offer_key(&MAKER1, 2)));
    assert!(caused(&ps, &keylet::offer_key(&MAKER1, 1)));
}

/// 0641a6607's half of `isRemovalCausedByPriorPasses` (StrandFlow.h:490-501):
/// alice's offer sells the pool's LPToken; her funds do not move, but a pass
/// took away her EUR line under gw2's RequireAuth, so she is authorized for the
/// pool assets in the base view and not in the flow's.
#[test]
fn p7_lost_lptoken_authorization_is_caused_by_prior_passes() {
    use crate::flow::strand_flow::is_removal_caused_by_prior_passes as caused;
    use crate::tx::lptoken_auth::tests as lp;
    for fix in [false, true] {
        let rules: &[&str] = if fix { &[am::FIX_CLEANUP_3_5_0] } else { &[] };
        let mut st = lp::pool(rules, false);
        let key = keylet::offer_key(&lp::ALICE, 7);
        put(&mut st, key, &json!({
            "LedgerEntryType": "Offer", "Account": hex::encode(lp::ALICE), "Sequence": 7, "Flags": 0,
            "TakerPays": "1000000",
            "TakerGets": {"currency": hex::encode_upper(lp::lpt()), "issuer": hex::encode(lp::AMM_ACCT), "value": "100"},
            "BookDirectory": "00".repeat(32), "BookNode": "0", "OwnerNode": "0",
        }));
        let mut sandbox = Sandbox::new(&st);
        let mut ps = PaymentSandbox::new(&mut sandbox);
        ps.push();
        assert!(!caused(&ps, &key), "fix={fix}");
        ps.view().delete(keylet::ripple_state_key(&lp::ALICE, &lp::GW2, &lp::cur("EUR")));
        assert_eq!(caused(&ps, &key), fix, "fix={fix}: authorized before the passes, not after");
    }
}

// ---- mainnet today ----------------------------------------------------------

/// flowCross's tecUNFUNDED_OFFER (3.4.1 OfferCreate.cpp:388-409, returned by
/// applyGuts :773, :794-798). alice sells XRP and sponsors 50 objects: on
/// OwnerCounts::count() (xrpLiquid) her balance is under the reserve, on
/// OwnerCount alone (the engine's `available()`) it is not. The port answered
/// flow_cross's tecUNFUNDED_OFFER with a resting offer (or tecKILLED for
/// tfImmediateOrCancel); it is the fee only. Both rule states, also when the
/// strand is refused (issuer-side NoRipple on nothing here: XRP → USD).
#[test]
fn offer_create_honors_flow_cross_unfunded() {
    for fix in [false, true] {
        for flags in [0, TF_IMMEDIATE_OR_CANCEL] {
            let mut state = base(fix, &[am::SINGLE_ASSET_VAULT]);
            for id in [GW, ALICE, MAKER1] {
                account(&mut state, &id);
            }
            line(&mut state, &ALICE, &GW, b"USD", "0", 0);
            line(&mut state, &MAKER1, &GW, b"USD", "100", 0);
            place(&mut state, &[(MAKER1, 1, xrp(100_000_000), usd("10"))]);
            let reserve2 = crate::ledger::fees::account_reserve(&Sandbox::new(&state), 2);
            let k = keylet::account_root_key(&ALICE);
            let mut a = get(&state, &k);
            a["Balance"] = json!((reserve2 + 1_000_000).to_string());
            a["SponsoringOwnerCount"] = json!(50);
            put(&mut state, k, &a);
            let ((r, applied), after) = apply(&state, &offer_tx(ALICE, 1, usd("1"), xrp(10_000_000), flags));
            assert_eq!((r, applied), (TxResult::UnfundedOffer, true), "fix={fix} flags={flags:x}");
            let sb = Sandbox::new(&after);
            assert!(!has_offer(&sb, &ALICE, 1));
            assert!(has_offer(&sb, &MAKER1, 1));
            let alice = get(&after, &k);
            assert_eq!(alice["Balance"], json!((reserve2 + 1_000_000 - 10).to_string()), "only the fee");
        }
    }
}

/// `finishFlow` (Flow.cpp:22-41) hands out `removableOffers` only when the
/// flow failed. alice's tfImmediateOrCancel buy of 1000 USD for 1000 EUR: the
/// book's tip (maker1, 1 USD for 0.5 EUR) is found unfunded and removed, and
/// maker2's dust (1e-20 USD for 1e-20 EUR) fills — a successful flow whose
/// fill rounds back to alice's amounts, so nothing "crossed" and the offer is
/// killed (finding 357's shape). rippled's psbCancel never saw maker1's
/// removal: the kill keeps maker1's offer. The port re-deleted it.
#[test]
fn a_killed_crossing_keeps_the_offers_a_successful_flow_removed() {
    for fix in [false, true] {
        let world = |extra: &[&str]| {
            let mut state = base(fix, extra);
            for id in [GW, EGW, ALICE, MAKER1, MAKER2] {
                account(&mut state, &id);
            }
            line(&mut state, &ALICE, &GW, b"USD", "0", 0);
            line(&mut state, &ALICE, &EGW, b"EUR", "100", 0);
            line(&mut state, &MAKER1, &GW, b"USD", "1", 0);
            line(&mut state, &MAKER1, &EGW, b"EUR", "0", 0);
            line(&mut state, &MAKER2, &GW, b"USD", "10", 0);
            line(&mut state, &MAKER2, &EGW, b"EUR", "0", 0);
            place(&mut state, &[(MAKER1, 1, eur("0.5"), usd("1")), (MAKER2, 1, eur("1e-20"), usd("1e-20"))]);
            line(&mut state, &MAKER1, &GW, b"USD", "0", 0);
            state
        };
        let state = world(&[]);
        let mut sb = Sandbox::new(&state);
        let r = flow_cross(&mut sb, &ALICE, eur_asset(), amt("1000"), usd_asset(), amt("1000"), TF_IMMEDIATE_OR_CANCEL, None);
        assert_eq!(r.ter, TxResult::Success, "fix={fix}");
        assert_eq!(r.actual_out, amt("1e-20"), "fix={fix}");
        assert_eq!((r.after_in, r.after_out), (amt("1000"), amt("1000")), "fix={fix}: rounds back");
        assert!(r.removed.is_empty(), "fix={fix}: {:?}", r.removed);
        assert!(!has_offer(&sb, &MAKER1, 1), "fix={fix}: the flow's view removed it");

        let state = world(&[am::SINGLE_ASSET_VAULT]);
        let ((r, applied), after) = apply(&state, &offer_tx(ALICE, 1, usd("1000"), eur("1000"), TF_IMMEDIATE_OR_CANCEL));
        assert_eq!((r, applied), (TxResult::Killed, true), "fix={fix}");
        let sb = Sandbox::new(&after);
        assert!(has_offer(&sb, &MAKER1, 1), "fix={fix}: the kill keeps maker1's offer");
        assert!(has_offer(&sb, &MAKER2, 1), "fix={fix}");
    }
}

/// An offer whose owner froze and deep-froze its own side of the line it
/// sells on: `getLineIfUsable` gives no line through either view
/// (`isDeepFrozen`, either bit), so the stream finds it unfunded and removes
/// it for good. The stream's original-funds read skipped the deep-freeze test:
/// the offer only "became" unfunded and a crossing that found nothing kept it.
#[test]
fn a_deep_frozen_owners_offer_is_found_unfunded() {
    for fix in [false, true] {
        let mut state = base(fix, &[]);
        for id in [GW, EGW, ALICE, MAKER1] {
            account(&mut state, &id);
        }
        line(&mut state, &ALICE, &GW, b"USD", "100", 0);
        line(&mut state, &ALICE, &EGW, b"EUR", "0", 0);
        line(&mut state, &MAKER1, &GW, b"USD", "0", 0);
        line(&mut state, &MAKER1, &EGW, b"EUR", "10", 0);
        place(&mut state, &[(MAKER1, 1, usd("10"), eur("10"))]);
        line(&mut state, &MAKER1, &EGW, b"EUR", "10", LSF_LOW_FREEZE | LSF_LOW_DEEP_FREEZE);
        let mut sb = Sandbox::new(&state);
        let r = flow_cross(&mut sb, &ALICE, usd_asset(), amt("10"), eur_asset(), amt("10"), 0, None);
        assert_eq!(r.ter, TxResult::PathDry, "fix={fix}");
        assert_eq!(r.removed, vec![keylet::offer_key(&MAKER1, 1)], "fix={fix}");
        assert!(!has_offer(&sb, &MAKER1, 1), "fix={fix}");
    }
}
