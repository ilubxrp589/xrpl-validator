//! What a reading beside xrpld 3.5.0 found that no ledger had shown: each test failed on the code before (findings F442 on).
use crate::ledger::amendments as am;
use crate::ledger::header::LedgerHeader;
use crate::ledger::keylet;
use crate::ledger::sandbox::{apply_modifications, Sandbox};
use crate::ledger::state::LedgerState;
use crate::ledger::transactor::{TxFields, TxResult};
use serde_json::{json, Value};
use xrpl_core::types::Hash256;

const ALICE: [u8; 20] = [0x11; 20];
const BOB: [u8; 20] = [0x12; 20];
const CAROL: [u8; 20] = [0x13; 20];
/// Above every holder: the high side of their lines.
const GW: [u8; 20] = [0xA0; 20];
const NOBODY: [u8; 20] = [0x77; 20];
const FIX_AMM_V1_3: &str = "7CA70A7674A26FA517412858659EBC7EDEEF7D2D608824464E6FDEFD06854E14";
const FIX_AMM_CLAWBACK_ROUNDING: &str = "5E9586DB3D765B4C5794658FB6BB385071E9838DF4016027E6E26820C8526724";
const REQUIRE_AUTH: u64 = 0x0004_0000;
const ALLOW_LOCKING: u64 = 0x4000_0000;
const HIGH_AUTH: u64 = 0x0008_0000;

fn put(state: &mut LedgerState, key: Hash256, v: &Value) {
    state.state_map.insert(key, serde_json::to_vec(v).unwrap()).unwrap();
}

fn get(state: &LedgerState, key: &Hash256) -> Option<Value> {
    Sandbox::new(state).read(key).map(|b| serde_json::from_slice(&b).unwrap())
}

/// A ledger of the accounts that these tests are about, 1,000 XRP each, under the main network's rules.
fn world() -> LedgerState {
    let mut state = LedgerState::new_unverified(LedgerHeader {
        sequence: 100, total_coins: 100_000_000_000_000_000, parent_hash: Hash256([0; 32]), transaction_hash: Hash256([0; 32]),
        account_hash: Hash256([0; 32]), parent_close_time: 0, close_time: 10, close_time_resolution: 10, close_flags: 0,
    });
    state.complete = true;
    let rules = [am::FIX_CLEANUP_3_2_0, am::FIX_CLEANUP_3_3_0, am::FIX_CLEANUP_3_4_0, am::SINGLE_ASSET_VAULT];
    put(&mut state, keylet::amendments_key(), &json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": rules}));
    for id in [ALICE, BOB, CAROL, GW] {
        account(&mut state, &id, 1_000_000_000, 0, 0);
    }
    state
}

fn account(state: &mut LedgerState, id: &[u8; 20], drops: u64, count: u64, flags: u64) {
    put(state, keylet::account_root_key(id), &json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode(id), "Balance": drops.to_string(),
        "Sequence": 5, "OwnerCount": count, "Flags": flags}));
}

fn root(state: &LedgerState, id: &[u8; 20]) -> Value {
    get(state, &keylet::account_root_key(id)).unwrap()
}

fn cur() -> [u8; 20] {
    let mut c = [0; 20];
    c[12..15].copy_from_slice(b"USD");
    c
}

fn usd(value: &str) -> Value {
    json!({"currency": "USD", "issuer": hex::encode(GW), "value": value})
}

fn line_key(holder: &[u8; 20]) -> Hash256 {
    keylet::ripple_state_key(holder, &GW, &cur())
}

/// The holder's line to GW, with so much on it (below zero: GW holds the holder's) and so much allowed.
fn line(state: &mut LedgerState, holder: &[u8; 20], held: &str, limit: &str, flags: u64) {
    let side = |id: &[u8; 20], v: &str| json!({"currency": hex::encode_upper(cur()), "issuer": hex::encode(id), "value": v});
    put(state, line_key(holder), &json!({"LedgerEntryType": "RippleState", "Flags": 0x0001_0000 | flags, "Balance": side(&[0; 20], held),
        "LowLimit": side(holder, limit), "HighLimit": side(&GW, "1000"), "LowNode": "0", "HighNode": "0"}));
}

/// The entry's page numbers 1 to n of things that are not there: a directory gets as long as a test needs it.
fn fill(state: &mut LedgerState, owner: &[u8; 20], keys: impl IntoIterator<Item = Hash256>) -> Vec<u64> {
    let mut sb = Sandbox::new(state);
    let pages = keys.into_iter().map(|k| crate::ledger::directory::owner_dir_insert(&mut sb, owner, &k)).collect();
    let mods = sb.into_modifications();
    apply_modifications(state, mods).unwrap();
    pages
}

fn tx(account: [u8; 20], kind: &str, fields: Value) -> TxFields {
    TxFields { account, tx_type: kind.into(), fee: 10, sequence: 5, ticket_seq: None, last_ledger_seq: None, fields, inner_batch: false }
}

/// Through dispatch: the result, whether the ledger takes it, and the ledger after.
fn apply(state: &LedgerState, tx: &TxFields) -> (TxResult, bool, LedgerState) {
    let mut sb = Sandbox::new(state);
    let (r, applied) = crate::tx::dispatch::apply_on_sandbox(tx, &mut sb);
    let mods = sb.into_modifications();
    let mut after = state.clone();
    apply_modifications(&mut after, mods).unwrap();
    (r, applied, after)
}

/// An escrow of 50 of GW's dollars from ALICE to `to`, which may be ended either way by now.
fn token_escrow(state: &mut LedgerState, to: &[u8; 20]) -> Hash256 {
    let key = keylet::escrow_key(&ALICE, 3);
    let mut e = json!({"LedgerEntryType": "Escrow", "Account": hex::encode(ALICE), "Destination": hex::encode(to), "Amount": usd("50"), "Flags": 0,
        "CancelAfter": 5, "OwnerNode": format!("{:x}", fill(state, &ALICE, [key])[0]), "IssuerNode": format!("{:x}", fill(state, &GW, [key])[0])});
    if to != &ALICE {
        e["DestinationNode"] = json!(format!("{:x}", fill(state, to, [key])[0]));
    }
    put(state, key, &e);
    let mut a = root(state, &ALICE);
    a["OwnerCount"] = json!(a["OwnerCount"].as_u64().unwrap() + 1);
    put(state, keylet::account_root_key(&ALICE), &a);
    key
}

fn cancel(by: [u8; 20]) -> TxFields {
    tx(by, "EscrowCancel", json!({"Owner": hex::encode(ALICE), "OfferSequence": 3}))
}

/// Finding 442: an escrow of a currency whose issuer has no account, and of one that the issuer owes the sender the other way round.
#[test]
fn an_escrow_asks_who_issues() {
    let create = |issuer: [u8; 20]| {
        let amount = json!({"currency": "USD", "issuer": hex::encode(issuer), "value": "1"});
        tx(ALICE, "EscrowCreate", json!({"Destination": hex::encode(BOB), "Amount": amount, "FinishAfter": 900}))
    };
    let mut state = world();
    account(&mut state, &GW, 1_000_000_000, 0, ALLOW_LOCKING);
    assert_eq!(apply(&state, &create(NOBODY)).0, TxResult::NoIssuer);
    for (held, want) in [("5", TxResult::Success), ("0", TxResult::InsufficientFunds), ("-5", TxResult::NoPermission)] {
        line(&mut state, &ALICE, held, "100", 0);
        assert_eq!(apply(&state, &create(GW)).0, want, "{held}");
    }
    // The other way round it is asked before the authorization.
    account(&mut state, &GW, 1_000_000_000, 0, ALLOW_LOCKING | REQUIRE_AUTH);
    assert_eq!(apply(&state, &create(GW)).0, TxResult::NoPermission);
}

/// Finding 443: a token escrow comes back to its owner only where a finish would bring it: onto a line, within its limit unless the owner cancels,
/// and with the issuer's authorization.
#[test]
fn a_cancelled_token_escrow_needs_a_line_that_takes_it() {
    let after = |by: [u8; 20], held: Option<(&str, u64)>, auth: bool| {
        let mut state = world();
        account(&mut state, &GW, 1_000_000_000, 0, ALLOW_LOCKING | if auth { REQUIRE_AUTH } else { 0 });
        if let Some((held, flags)) = held {
            line(&mut state, &ALICE, held, "100", flags);
        }
        token_escrow(&mut state, &BOB);
        let (r, _, after) = apply(&state, &cancel(by));
        (r, get(&after, &line_key(&ALICE)).map(|l| l["Balance"]["value"].as_str().unwrap().to_string()))
    };
    let has = |v: &str| Some(v.to_string());
    assert_eq!(after(CAROL, Some(("50", 0)), false), (TxResult::Success, has("100")), "just within the limit");
    assert_eq!(after(CAROL, Some(("51", 0)), false), (TxResult::LimitExceeded, has("51")));
    assert_eq!(after(ALICE, Some(("51", 0)), false), (TxResult::Success, has("101")), "the owner may");
    assert_eq!(after(CAROL, None, false), (TxResult::NoLine, None));
    assert_eq!(after(ALICE, None, false), (TxResult::Success, has("50")), "the owner gets a new line");
    assert_eq!(after(ALICE, None, true), (TxResult::NoLine, None));
    assert_eq!(after(ALICE, Some(("0", 0)), true), (TxResult::NoAuth, has("0")));
    assert_eq!(after(ALICE, Some(("0", HIGH_AUTH)), true), (TxResult::Success, has("50")));
}

/// Finding 444: an escrow leaves its parties' directories before what it held arrives: the line that begins with that takes its place on the page.
#[test]
fn an_ended_escrow_makes_room_for_the_line() {
    let others = || (0..31u8).map(|n| Hash256([n + 1; 32]));
    let node = |state: &LedgerState, who: &[u8; 20]| crate::tx::offer::dirnum(&get(state, &line_key(who)).expect("a line")["LowNode"]);
    let mut state = world();
    account(&mut state, &GW, 1_000_000_000, 0, ALLOW_LOCKING);
    let mut finished = state.clone();
    fill(&mut state, &ALICE, others());
    token_escrow(&mut state, &BOB);
    let (r, _, after) = apply(&state, &cancel(ALICE));
    assert_eq!((r, node(&after, &ALICE)), (TxResult::Success, 0));

    fill(&mut finished, &BOB, others());
    let key = token_escrow(&mut finished, &BOB);
    let mut e = get(&finished, &key).unwrap();
    e["CancelAfter"] = json!(900);
    put(&mut finished, key, &e);
    let (r, _, after) = apply(&finished, &tx(BOB, "EscrowFinish", json!({"Owner": hex::encode(ALICE), "OfferSequence": 3})));
    assert_eq!((r, node(&after, &BOB)), (TxResult::Success, 0));
}

/// A check of ALICE's for BOB over so many drops.
fn check(state: &mut LedgerState, n: u8, drops: u64) -> Value {
    let key = Hash256([n; 32]);
    fill(state, &ALICE, [key]);
    fill(state, &BOB, [key]);
    put(state, key, &json!({"LedgerEntryType": "Check", "Account": hex::encode(ALICE), "Destination": hex::encode(BOB), "SendMax": drops.to_string(),
        "Sequence": 1, "OwnerNode": "0", "DestinationNode": "0", "Flags": 0}));
    json!(hex::encode_upper(key.0))
}

/// Finding 445: what an account owned before one transaction of a Batch is nothing to the next: 3.1 XRP and two checks over 1 XRP, both cashed.
#[test]
fn a_batch_forgets_between_its_transactions() {
    let mut state = world();
    account(&mut state, &ALICE, 3_100_000, 2, 0);
    let ids = [check(&mut state, 0xC1, 1_000_000), check(&mut state, 0xC2, 1_000_000)];
    let inner = |(i, id): (usize, &Value)| {
        json!({"RawTransaction": {"TransactionType": "CheckCash", "Account": hex::encode(BOB), "CheckID": id, "Amount": "1000000", "Fee": "0",
            "Sequence": 6 + i, "Flags": 0x4000_0000u64, "SigningPubKey": ""}})
    };
    let raw: Vec<Value> = ids.iter().enumerate().map(inner).collect();
    let (r, _, after) = apply(&state, &tx(BOB, "Batch", json!({"Flags": 0x0008_0000, "RawTransactions": raw})));
    assert_eq!((r, crate::tx::batch::take_inner_results()), (TxResult::Success, vec!["tesSUCCESS".to_string(); 2]));
    assert_eq!(root(&after, &ALICE)["Balance"], json!("1100000"));
}

/// Finding 446: a check is judged on what its writer had before the fee, which the writer may have paid as the casher's delegate.
#[test]
fn a_check_is_judged_before_the_writers_fee() {
    let mut state = world();
    account(&mut state, &ALICE, 3_000_000, 1, 0);
    let id = check(&mut state, 0xC1, 2_000_000);
    let may = json!([{"Permission": {"PermissionValue": "CheckCash"}}]);
    put(&mut state, keylet::delegate_key(&BOB, &ALICE), &json!({"LedgerEntryType": "Delegate", "Flags": 0, "Account": hex::encode_upper(BOB),
        "Authorize": hex::encode_upper(ALICE), "Permissions": may, "OwnerNode": "0", "DestinationNode": "0"}));
    let cash = tx(BOB, "CheckCash", json!({"CheckID": id, "Amount": "2000000", "Delegate": hex::encode(ALICE)}));
    assert_eq!(apply(&state, &cash).0, TxResult::UnfundedPayment);
    account(&mut state, &ALICE, 3_000_010, 1, 0);
    assert_eq!(apply(&state, &cash).0, TxResult::Success);
    account(&mut state, &ALICE, 2_999_999, 1, 0);
    assert_eq!(apply(&state, &cash).0, TxResult::PathPartial);
}

/// Finding 447: a channel for more than the fee has left takes the balance below zero, which the invariants find.
#[test]
fn a_channel_that_the_fee_has_undone() {
    let mut state = world();
    account(&mut state, &ALICE, 100_000_000, 0, 0);
    let mut open = tx(ALICE, "PaymentChannelCreate", json!({"Destination": hex::encode(BOB), "Amount": "98700000", "SettleDelay": 1,
        "PublicKey": format!("ED{}", "11".repeat(32))}));
    open.fee = 1_300_000;
    assert_eq!(apply(&state, &open).0, TxResult::Success, "nothing is left");
    open.fee = 1_300_001;
    let (r, claimed, after) = apply(&state, &open);
    assert_eq!((r, claimed, &root(&after, &ALICE)["Balance"]), (TxResult::InvariantFailed, true, &json!("98699999")));
}

/// A token of ALICE's, minted to be sold, and the offer that sells it for so many drops.
fn for_sale(drops: u64) -> (LedgerState, Value) {
    let (r, _, state) = apply(&world(), &tx(ALICE, "NFTokenMint", json!({"NFTokenTaxon": 0, "Flags": 8, "Amount": drops.to_string()})));
    assert_eq!(r, TxResult::Success);
    (state, json!(hex::encode_upper(keylet::nft_offer_key(&ALICE, 5).0)))
}

/// Finding 448: a buyer whom the fee has left with less than the price does not pay with what there is.
#[test]
fn a_token_is_not_sold_for_less() {
    let (mut state, offer) = for_sale(98_700_000);
    account(&mut state, &BOB, 100_000_000, 0, 0);
    let mut buy = tx(BOB, "NFTokenAcceptOffer", json!({"NFTokenSellOffer": offer}));
    buy.fee = 1_300_001;
    let (r, claimed, after) = apply(&state, &buy);
    assert_eq!((r, claimed, &root(&after, &ALICE)["Balance"]), (TxResult::TecFailedProcessing, true, &root(&state, &ALICE)["Balance"]));
}

/// Finding 449: a page of 32 tokens that are alike in their last 96 bits takes no 33rd.
#[test]
fn a_page_of_like_tokens_is_full() {
    use crate::ledger::nftpage::max_page_key;
    let mint = tx(ALICE, "NFTokenMint", json!({"NFTokenTaxon": 0, "Flags": 8}));
    let (r, _, minted) = apply(&world(), &mint);
    assert_eq!(r, TxResult::Success);
    let page = get(&minted, &max_page_key(&ALICE)).unwrap();
    let id = hex::decode(page["NFTokens"][0]["NFToken"]["NFTokenID"].as_str().unwrap()).unwrap();
    let like = |n: u8| {
        let mut other = id.clone();
        other[4..20].fill(n);
        json!({"NFToken": {"NFTokenID": hex::encode_upper(other)}})
    };
    let full = |who: &[u8; 20], state: &mut LedgerState| {
        put(state, max_page_key(who), &json!({"LedgerEntryType": "NFTokenPage", "Flags": 0, "NFTokens": (1..33).map(like).collect::<Vec<_>>()}));
        account(state, who, 1_000_000_000, 1, 0);
    };
    let mut state = world();
    full(&ALICE, &mut state);
    let (r, claimed, after) = apply(&state, &mint);
    assert_eq!((r.code_str(), claimed), ("tecNO_SUITABLE_NFTOKEN_PAGE", true));
    assert!(root(&after, &ALICE).get("MintedNFTokens").is_none(), "nothing but the fee");
    // Nor by way of a sale.
    let (mut state, offer) = for_sale(1);
    full(&BOB, &mut state);
    let (r, _, after) = apply(&state, &tx(BOB, "NFTokenAcceptOffer", json!({"NFTokenSellOffer": offer})));
    assert_eq!(r.code_str(), "tecNO_SUITABLE_NFTOKEN_PAGE");
    assert!(get(&after, &max_page_key(&ALICE)).is_some(), "the seller still has it");
}

/// Finding 450: a token that is burnt takes 500 of its offers with it, on each page the last ones first: of 501, the first of the last page stays.
#[test]
fn a_burnt_tokens_last_page_goes_from_its_end() {
    let (r, _, mut state) = apply(&world(), &tx(ALICE, "NFTokenMint", json!({"NFTokenTaxon": 0, "Flags": 8})));
    assert_eq!(r, TxResult::Success);
    let page = get(&state, &crate::ledger::nftpage::max_page_key(&ALICE)).unwrap();
    let id = page["NFTokens"][0]["NFToken"]["NFTokenID"].clone();
    account(&mut state, &BOB, 1_000_000_000, 0, 0);
    let mut sb = Sandbox::new(&state);
    let mut keys = Vec::new();
    for n in 0..501 {
        let mut offer = tx(BOB, "NFTokenCreateOffer", json!({"NFTokenID": id, "Owner": hex::encode(ALICE), "Amount": "1", "Flags": 0}));
        offer.sequence = 5 + n;
        assert_eq!(crate::tx::dispatch::apply_on_sandbox(&offer, &mut sb).0, TxResult::Success);
        keys.push(keylet::nft_offer_key(&BOB, 5 + n));
    }
    let mut burn = tx(ALICE, "NFTokenBurn", json!({"NFTokenID": id}));
    burn.sequence = 6;
    assert_eq!(crate::tx::dispatch::apply_on_sandbox(&burn, &mut sb).0, TxResult::Success);
    let left: Vec<_> = keys.iter().filter(|k| sb.exists(k)).collect();
    let first = keys[480..].iter().min_by_key(|k| k.0).unwrap();
    assert_eq!(left, [first]);
}

/// The id of a page's first token, and one that stands so much higher in the page order.
fn token_of(state: &LedgerState, who: &[u8; 20]) -> Hash256 {
    let page = get(state, &crate::ledger::nftpage::max_page_key(who)).unwrap();
    Hash256(hex::decode(page["NFTokens"][0]["NFToken"]["NFTokenID"].as_str().unwrap()).unwrap().try_into().unwrap())
}

/// A page for `who` that ends at `bound`, with one token and no links.
fn lone_page(state: &mut LedgerState, who: &[u8; 20], bound: [u8; 12], id: &Hash256) -> Hash256 {
    let key = crate::ledger::nftpage::page_key(who, &bound);
    put(state, key, &json!({"LedgerEntryType": "NFTokenPage", "Flags": 0, "NFTokens": [{"NFToken": {"NFTokenID": hex::encode_upper(id.0)}}]}));
    key
}

/// Finding 480: a token's page is the next key after its own (`view.succ`), whatever the links say. Two accounts of the main network have had a gap
/// in their links since before fixNFTokenPageLinks: what is below it is still theirs, to sell, to burn, and to put more beside it.
#[test]
fn a_token_below_a_gap_in_the_links_is_found() {
    use crate::ledger::nftpage::{low96, max_page_key, page_key};
    let (mut state, offer) = for_sale(1_000_000);
    let id = token_of(&state, &ALICE);
    let (mut above, mut other, mut bound) = (id, id, low96(&id));
    above.0[20] = 0xF0;
    other.0[19] ^= 1;
    bound[11] += 1;
    // Seller and buyer have each a page that ends above the token, and a last one that knows nothing of it.
    let low = lone_page(&mut state, &ALICE, bound, &id);
    lone_page(&mut state, &ALICE, [0xFF; 12], &above);
    let his = lone_page(&mut state, &BOB, bound, &other);
    lone_page(&mut state, &BOB, [0xFF; 12], &above);
    account(&mut state, &BOB, 1_000_000_000, 2, 0);
    let mut a = root(&state, &ALICE);
    a["OwnerCount"] = json!(3);
    put(&mut state, keylet::account_root_key(&ALICE), &a);

    let sold = done(&state, BOB, "NFTokenAcceptOffer", json!({"NFTokenSellOffer": offer}));
    assert_eq!((get(&sold, &low), &root(&sold, &ALICE)["OwnerCount"]), (None, &json!(1)));
    let count = |key: Hash256| get(&sold, &key).map_or(0, |p| p["NFTokens"].as_array().unwrap().len());
    assert_eq!((count(his), count(max_page_key(&BOB))), (2, 1));

    let burnt = done(&state, ALICE, "NFTokenBurn", json!({"NFTokenID": hex::encode_upper(id.0)}));
    assert_eq!((get(&burnt, &low), get(&burnt, &max_page_key(&ALICE)).is_some()), (None, true));

    // And one who has nothing but a page that is not the last has tokens too.
    let mut state = world();
    state.header.sequence = 1000;
    lone_page(&mut state, &ALICE, bound, &id);
    assert!(get(&state, &page_key(&ALICE, &[0xFF; 12])).is_none());
    let mut delete = tx(ALICE, "AccountDelete", json!({"Destination": hex::encode(BOB)}));
    delete.fee = 200_000;
    assert_eq!(apply(&state, &delete).0, TxResult::HasObligations);
}

/// Finding 451: bytes are no number. A DID's data 31 that becomes 0031 (or 31E0) has changed, and the ledger holds the new one.
#[test]
fn bytes_made_of_digits_are_not_a_number() {
    let set = |field: &str, v: &str| tx(ALICE, "DIDSet", json!({field: v}));
    for field in ["Data", "URI", "DIDDocument"] {
        let (r, _, state) = apply(&world(), &set(field, "31"));
        assert_eq!(r, TxResult::Success);
        for new in ["0031", "31E0", "3100"] {
            let (r, _, after) = apply(&state, &set(field, new));
            assert_eq!((r, &get(&after, &keylet::did_key(&ALICE)).unwrap()[field]), (TxResult::Success, &json!(new)), "{field}");
        }
    }
    // What is a number is still compared as one.
    use crate::ledger::threading::semantically_equal;
    let same = |a: Value, b: Value| semantically_equal(&serde_json::to_vec(&a).unwrap(), &serde_json::to_vec(&b).unwrap());
    assert!(same(json!({"Balance": "100"}), json!({"Balance": "0100"})));
    assert!(same(json!({"MPTAmount": "100"}), json!({"MPTAmount": "0100"})));
    assert!(same(json!({"TakerPays": usd("10")}), json!({"TakerPays": usd("1e1")})));
    assert!(!same(json!({"Domain": "00"}), json!({"Domain": "0000"})));
}

/// Finding 452: an account that keeps its last transaction's id and names its own expired credential when it wants to be deleted: the credential
/// goes, and with it one from what the account owns; the id stays what it was.
#[test]
fn an_expired_credential_goes_from_an_account_that_keeps_its_last_id() {
    let mut state = world();
    let id = keylet::credential_key(&ALICE, &GW, &[0xAB]);
    let was = "77".repeat(32);
    let mut a = root(&state, &ALICE);
    (a["OwnerCount"], a["AccountTxnID"]) = (json!(1), json!(was));
    put(&mut state, keylet::account_root_key(&ALICE), &a);
    state.header.sequence = 1000;
    fill(&mut state, &ALICE, [id]);
    fill(&mut state, &GW, [id]);
    put(&mut state, id, &json!({"LedgerEntryType": "Credential", "Subject": hex::encode(ALICE), "Issuer": hex::encode(GW), "CredentialType": "AB",
        "Flags": 0x0001_0000, "Expiration": 5, "IssuerNode": "0", "SubjectNode": "0"}));
    let mut delete = tx(ALICE, "AccountDelete", json!({"Destination": hex::encode(BOB), "CredentialIDs": [hex::encode_upper(id.0)], "hash": "99".repeat(32)}));
    delete.fee = 200_000;
    let (r, claimed, after) = apply(&state, &delete);
    let a = root(&after, &ALICE);
    assert_eq!((r, claimed, get(&after, &id)), (TxResult::Expired, true, None));
    assert_eq!((&a["OwnerCount"], &a["AccountTxnID"], &a["Balance"]), (&json!(0), &json!(was), &json!("999800000")));
}

/// Finding 453: a signer whose account field is empty is the account of all zeros, and the list says so.
#[test]
fn an_empty_signer_is_nobody() {
    let entries = json!([{"SignerEntry": {"Account": "", "SignerWeight": 1}}, {"SignerEntry": {"Account": hex::encode(BOB), "SignerWeight": 1}}]);
    let (r, _, after) = apply(&world(), &tx(ALICE, "SignerListSet", json!({"SignerQuorum": 1, "SignerEntries": entries})));
    let list = get(&after, &keylet::signers_key(&ALICE)).expect("a list");
    assert_eq!((r, &list["SignerEntries"][0]["SignerEntry"]["Account"]), (TxResult::Success, &json!("00".repeat(20))));
}

/// Finding 454: every page of the directory is looked at before an account goes, also behind a thousand.
#[test]
fn an_obligation_is_found_on_any_page() {
    let mut state = world();
    state.header.sequence = 1000;
    let dir = keylet::owner_dir_key(&ALICE);
    let entry = |n: u64| Hash256(core::array::from_fn(|i| if i < 8 { n.to_be_bytes()[i] } else { 0x5A }));
    const LAST: u64 = 1001;
    for page in 0..=LAST {
        let held = if page == 0 { vec![] } else { vec![hex::encode_upper(entry(page).0)] };
        let next = if page == LAST { 0 } else { page + 1 };
        let prev = if page == 0 { LAST } else { page - 1 };
        let key = if page == 0 { dir } else { keylet::dir_page_key(&dir, page) };
        put(&mut state, key, &json!({"LedgerEntryType": "DirectoryNode", "Flags": 0, "RootIndex": hex::encode_upper(dir.0),
            "Owner": hex::encode(ALICE), "Indexes": held, "IndexNext": format!("{next:x}"), "IndexPrevious": format!("{prev:x}")}));
        if page > 0 {
            let kind = if page == LAST { "Escrow" } else { "Ticket" };
            put(&mut state, entry(page), &json!({"LedgerEntryType": kind, "Account": hex::encode(ALICE), "Flags": 0}));
        }
    }
    let mut delete = tx(ALICE, "AccountDelete", json!({"Destination": hex::encode(BOB)}));
    delete.fee = 200_000;
    assert_eq!(apply(&state, &delete).0, TxResult::HasObligations);
}

/// Finding 455: the currency 0x00…01, which JSON spells "1", is one like any other: a line, a payment, an offer, a pool and a clawback in it.
#[test]
fn a_currency_that_is_spelled_as_one() {
    const CLAWBACK_AND_RIPPLE: u64 = 0x8000_0000 | 0x0080_0000;
    let one: [u8; 20] = core::array::from_fn(|i| u8::from(i == 19));
    let of = |issuer: &[u8; 20], v: &str| json!({"currency": "1", "issuer": hex::encode(issuer), "value": v});
    let mut state = world();
    account(&mut state, &GW, 1_000_000_000, 0, CLAWBACK_AND_RIPPLE);
    let mut seq = 5;
    let mut now = |state: &LedgerState, who: [u8; 20], kind: &str, fields: Value| {
        let mut t = tx(who, kind, fields);
        t.sequence = root(state, &who)["Sequence"].as_u64().unwrap() as u32;
        seq += 1;
        let (r, _, after) = apply(state, &t);
        assert_eq!(r, TxResult::Success, "{kind}");
        after
    };
    let held = |state: &LedgerState, who: &[u8; 20]| {
        get(state, &keylet::ripple_state_key(who, &GW, &one)).map(|l| l["Balance"]["value"].as_str().unwrap().to_string())
    };
    for who in [ALICE, BOB] {
        state = now(&state, who, "TrustSet", json!({"LimitAmount": of(&GW, "1000"), "Flags": 0}));
        assert_eq!(held(&state, &who).as_deref(), Some("0"));
    }
    state = now(&state, GW, "Payment", json!({"Destination": hex::encode(ALICE), "Amount": of(&GW, "100"), "Flags": 0}));
    state = now(&state, ALICE, "OfferCreate", json!({"TakerPays": "1000000", "TakerGets": of(&GW, "10"), "Flags": 0}));
    state = now(&state, BOB, "Payment", json!({"Destination": hex::encode(BOB), "Amount": of(&GW, "4"), "SendMax": "900000", "Flags": 0,
        "Paths": [[{"currency": "1", "issuer": hex::encode(GW), "type": 48}]]}));
    assert_eq!((held(&state, &ALICE).as_deref(), held(&state, &BOB).as_deref()), (Some("96"), Some("4")));
    state = now(&state, GW, "Clawback", json!({"Amount": of(&BOB, "1"), "Flags": 0}));
    assert_eq!(held(&state, &BOB).as_deref(), Some("3"));
    let mut create = tx(ALICE, "AMMCreate", json!({"Amount": of(&GW, "50"), "Amount2": "5000000", "TradingFee": 0, "Flags": 0}));
    create.sequence = root(&state, &ALICE)["Sequence"].as_u64().unwrap() as u32;
    create.fee = 200_000;
    let (r, _, state) = apply(&state, &create);
    assert_eq!((r, held(&state, &ALICE).as_deref()), (TxResult::Success, Some("46")));
    assert!(get(&state, &keylet::amm_key(&one, &GW, &[0; 20], &[0; 20])).is_some(), "the pool's place");
}

// ---- payments and offers ----------------------------------------------------

const DEPOSIT_AUTH: u64 = 0x0100_0000;
const NO_DIRECT: u64 = 0x0001_0000;
const PARTIAL: u64 = 0x0002_0000;
const IMMEDIATE_OR_CANCEL: u64 = 0x0002_0000;
const FILL_OR_KILL: u64 = 0x0004_0000;
const SELL: u64 = 0x0008_0000;
const HYBRID: u64 = 0x0010_0000;

fn iou(code: &str, issuer: &[u8; 20], value: &str) -> Value {
    json!({"currency": code, "issuer": hex::encode(issuer), "value": value})
}

/// As the account's next one.
fn next(state: &LedgerState, who: [u8; 20], kind: &str, fields: Value) -> TxFields {
    let mut t = tx(who, kind, fields);
    t.sequence = root(state, &who)["Sequence"].as_u64().unwrap() as u32;
    t
}

fn done(state: &LedgerState, who: [u8; 20], kind: &str, fields: Value) -> LedgerState {
    let (r, _, after) = apply(state, &next(state, who, kind, fields));
    assert_eq!(r, TxResult::Success, "{kind}");
    after
}

/// A credential of GW's for `who`, accepted; and a domain of GW's that takes these kinds.
fn credential(state: &mut LedgerState, who: &[u8; 20], kind: u8, ends: u64) -> Hash256 {
    let key = keylet::credential_key(who, &GW, &[kind]);
    fill(state, who, [key]);
    fill(state, &GW, [key]);
    put(state, key, &json!({"LedgerEntryType": "Credential", "Subject": hex::encode(who), "Issuer": hex::encode(GW), "CredentialType": format!("{kind:02X}"),
        "Flags": 0x0001_0000, "Expiration": ends, "IssuerNode": "0", "SubjectNode": "0"}));
    let mut a = root(state, who);
    a["OwnerCount"] = json!(a["OwnerCount"].as_u64().unwrap() + 1);
    put(state, keylet::account_root_key(who), &a);
    key
}

fn domain(state: &mut LedgerState, kinds: &[u8]) -> Value {
    let key = keylet::permissioned_domain_key(&GW, 1);
    let accepted: Vec<Value> = kinds.iter().map(|k| json!({"Credential": {"Issuer": hex::encode(GW), "CredentialType": format!("{k:02X}")}})).collect();
    put(state, key, &json!({"LedgerEntryType": "PermissionedDomain", "Flags": 0, "Owner": hex::encode(GW), "Sequence": 1, "AcceptedCredentials": accepted, "OwnerNode": "0"}));
    json!(hex::encode_upper(key.0))
}

/// Finding 456: what an inner transaction of a Batch comes to where one alone would be in no ledger.
#[test]
fn a_batchs_transactions_that_are_not_applied() {
    let mut state = world();
    line(&mut state, &ALICE, "50", "100", 0);
    line(&mut state, &BOB, "0", "100", 0);
    let inner = |kind: &str, fields: Value| {
        let mut t = tx(ALICE, kind, fields);
        (t.fee, t.inner_batch) = (0, true);
        t
    };
    // An offer that wants to cancel one that comes after it; said before it says that it has expired.
    for (seq, want) in [(4, TxResult::Success), (5, TxResult::BadSequence), (6, TxResult::BadSequence)] {
        let mut offer = json!({"TakerPays": "1000000", "TakerGets": usd("1"), "OfferSequence": seq, "Flags": 0});
        assert_eq!(apply(&state, &inner("OfferCreate", offer.clone())).0, want, "{seq}");
        offer["Expiration"] = json!(5);
        let want = if seq == 4 { TxResult::Expired } else { want };
        assert_eq!(apply(&state, &inner("OfferCreate", offer)).0, want, "{seq}, expired");
    }
    // A partial payment makes no account.
    let pay = |to: [u8; 20], paths: Value| inner("Payment", json!({"Destination": hex::encode(to), "Amount": "50000000", "SendMax": usd("5"), "Paths": paths, "Flags": PARTIAL}));
    let step = || json!([{"currency": "XRP"}]);
    let (r, applied, _) = apply(&state, &pay(NOBODY, json!([step()])));
    assert_eq!((r.code_str(), applied), ("tefNO_DST_PARTIAL", false));
    let long = |n: usize| Value::Array((0..n).map(|_| json!({"currency": "XRP"})).collect());
    for paths in [Value::Array((0..7).map(|_| step()).collect()), json!([long(9)])] {
        let (r, applied, _) = apply(&state, &pay(BOB, paths.clone()));
        assert_eq!((r.code_str(), applied), ("tefBAD_PATH_COUNT", false));
    }
    let mut alone = pay(BOB, Value::Array((0..7).map(|_| step()).collect()));
    (alone.fee, alone.inner_batch) = (10, false);
    assert_eq!(apply(&state, &alone).0, TxResult::PathDry, "alone it is in a ledger, for what it comes to");
    assert!(apply(&state, &pay(BOB, json!([long(8)]))).0.code_str() != "tefBAD_PATH_COUNT");
}

/// Finding 458: a hybrid offer stays in the open book when its owner's credential for the domain has expired.
#[test]
fn a_hybrid_offer_outlives_its_credential_in_the_open_book() {
    let mut state = world();
    line(&mut state, &ALICE, "0", "100", 0);
    line(&mut state, &BOB, "50", "100", 0);
    let id = domain(&mut state, &[0xAB]);
    let mut paper = credential(&mut state, &BOB, 0xAB, 900);
    state = done(&state, BOB, "OfferCreate", json!({"TakerPays": "10000000", "TakerGets": usd("10"), "DomainID": id, "Flags": HYBRID}));
    let mut c = get(&state, &paper).unwrap();
    c["Expiration"] = json!(5);
    put(&mut state, paper, &c);
    let open = done(&state, ALICE, "OfferCreate", json!({"TakerPays": usd("10"), "TakerGets": "10000000", "Flags": 0}));
    assert_eq!(get(&open, &line_key(&ALICE)).unwrap()["Balance"]["value"], json!("10"));
    // In the domain's own book it does not.
    paper = credential(&mut state, &ALICE, 0xAB, 900);
    assert!(get(&state, &paper).is_some());
    let closed = done(&state, ALICE, "OfferCreate", json!({"TakerPays": usd("10"), "TakerGets": "10000000", "DomainID": id, "Flags": 0}));
    assert_eq!(get(&closed, &line_key(&ALICE)).unwrap()["Balance"]["value"], json!("0"));
}

/// Finding 459: an offer that is killed gives back what it had deleted on the way: an expired credential is still there.
#[test]
fn a_killed_offer_leaves_the_credentials() {
    let mut state = world();
    line(&mut state, &ALICE, "50", "100", 0);
    let id = domain(&mut state, &[0xAB, 0xAC]);
    let (old, _) = (credential(&mut state, &ALICE, 0xAB, 5), credential(&mut state, &ALICE, 0xAC, 900));
    for kind in [IMMEDIATE_OR_CANCEL, FILL_OR_KILL] {
        let offer = next(&state, ALICE, "OfferCreate", json!({"TakerPays": "1000000", "TakerGets": usd("1"), "DomainID": id, "Flags": kind}));
        let (r, _, after) = apply(&state, &offer);
        assert_eq!((r, get(&after, &old).is_some(), &root(&after, &ALICE)["OwnerCount"]), (TxResult::Killed, true, &json!(2)));
    }
}

/// Findings 460 and 467: a payment in XRP asks for its domain first, then for the money (of which the fee may take more than the reserve is), and
/// then whether the destination takes it.
#[test]
fn what_a_payment_in_xrp_asks_for_first() {
    let mut state = world();
    account(&mut state, &ALICE, 2_000_000, 0, 0);
    let id = domain(&mut state, &[0xAB]);
    let pay = |state: &LedgerState, drops: u64, more: Value| {
        let mut f = json!({"Destination": hex::encode(BOB), "Amount": drops.to_string(), "Flags": 0});
        more.as_object().unwrap().iter().for_each(|(k, v)| f[k] = v.clone());
        next(state, ALICE, "Payment", f)
    };
    credential(&mut state, &BOB, 0xAB, 900);
    let poor = pay(&state, 5_000_000, json!({"DomainID": id}));
    assert_eq!(apply(&state, &poor).0, TxResult::NoPermission);
    let old = credential(&mut state, &ALICE, 0xAB, 5);
    let (r, _, after) = apply(&state, &poor);
    assert_eq!((r, get(&after, &old)), (TxResult::Expired, None));

    let mut state = world();
    account(&mut state, &ALICE, 10_000_000, 0, 0);
    account(&mut state, &BOB, 1_000_000_000, 0, DEPOSIT_AUTH);
    let mut dear = pay(&state, 8_000_000, json!({}));
    dear.fee = 2_000_000;
    assert_eq!(apply(&state, &dear).0, TxResult::NoPermission);
    dear.fee = 2_000_001;
    assert_eq!(apply(&state, &dear).0, TxResult::UnfundedPayment);
    dear.fee = 10;
    dear.fields["Amount"] = json!("9000001");
    assert_eq!(apply(&state, &dear).0, TxResult::UnfundedPayment);
}

/// Finding 461: a payment in dollars to a pool's account is refused like any deposit there: after the credentials it brings, an expired one first.
#[test]
fn a_payment_to_a_pool_brings_its_credentials() {
    let mut state = world();
    line(&mut state, &ALICE, "50", "100", 0);
    line(&mut state, &BOB, "50", "100", 0);
    account(&mut state, &BOB, 1_000_000_000, 0, DEPOSIT_AUTH);
    let mut pool = root(&state, &BOB);
    pool["AMMID"] = json!("55".repeat(32));
    put(&mut state, keylet::account_root_key(&BOB), &pool);
    let old = credential(&mut state, &ALICE, 0xAB, 5);
    let pay = |amount: Value, papers: bool| {
        let mut f = json!({"Destination": hex::encode(BOB), "Amount": amount, "Flags": 0});
        if papers {
            f["CredentialIDs"] = json!([hex::encode_upper(old.0)]);
        }
        apply(&state, &next(&state, ALICE, "Payment", f)).0
    };
    assert_eq!((pay(usd("1"), true), pay(usd("1"), false)), (TxResult::Expired, TxResult::NoPermission));
    assert_eq!((pay(json!("5000000"), true), pay(json!("5000000"), false)), (TxResult::NoPermission, TxResult::NoPermission), "XRP is refused before");
}

/// Finding 462: an offer whose owner owes the gateway is found unfunded, also while the owner gets some in the same payment: gone for good.
#[test]
fn an_offer_of_one_who_owes_is_found_unfunded() {
    let mut state = world();
    line(&mut state, &BOB, "50", "100", 0);
    state = done(&state, BOB, "OfferCreate", json!({"TakerPays": "10000000", "TakerGets": usd("10"), "Flags": 0}));
    let old = keylet::offer_key(&BOB, 5);
    let mut l = get(&state, &line_key(&BOB)).unwrap();
    (l["Balance"]["value"], l["Flags"]) = (json!("-3"), json!(0x0003_0000));
    put(&mut state, line_key(&BOB), &l);
    assert!(get(&state, &old).is_some());
    let after = done(&state, BOB, "OfferCreate", json!({"TakerPays": usd("10"), "TakerGets": "20000000", "Flags": 0}));
    assert_eq!((get(&after, &old).is_some(), get(&after, &keylet::offer_key(&BOB, 6)).is_some()), (false, true));
}

/// Finding 463: whether an offer's owner may hold what it asks for is read from before the pass. CAROL sells all her dollars in the first book, which
/// ends her line, and buys dollars in the second.
#[test]
fn an_owners_authorization_is_that_of_before() {
    let mut state = world();
    account(&mut state, &GW, 1_000_000_000, 0, REQUIRE_AUTH | 0x0080_0000);
    account(&mut state, &CAROL, 1_000_000_000, 1, 0);
    line(&mut state, &CAROL, "5", "0", HIGH_AUTH | 0x0010_0000); // with NoRipple, as an account without DefaultRipple has it: it ends at zero
    let other = NOBODY;
    account(&mut state, &other, 1_000_000_000, 0, 0x0080_0000);
    for who in [BOB, CAROL] {
        state = done(&state, who, "TrustSet", json!({"LimitAmount": iou("EUR", &other, "1000"), "Flags": 0}));
    }
    state = done(&state, other, "Payment", json!({"Destination": hex::encode(CAROL), "Amount": iou("EUR", &other, "50"), "Flags": 0}));
    state = done(&state, CAROL, "OfferCreate", json!({"TakerPays": "10000000", "TakerGets": usd("10"), "Flags": 0}));
    state = done(&state, CAROL, "OfferCreate", json!({"TakerPays": usd("10"), "TakerGets": iou("EUR", &other, "10"), "Flags": 0}));
    let path = json!([[{"currency": "USD", "issuer": hex::encode(GW)}, {"currency": "EUR", "issuer": hex::encode(other)}]]);
    let after = done(&state, ALICE, "Payment", json!({"Destination": hex::encode(BOB), "Amount": iou("EUR", &other, "10"), "SendMax": "50000000", "Paths": path,
        "Flags": PARTIAL | NO_DIRECT}));
    let bobs = get(&after, &keylet::ripple_state_key(&BOB, &other, &crate::tx::offer::currency20("EUR").unwrap())).unwrap();
    assert_eq!(bobs["Balance"]["value"].as_str().unwrap().trim_start_matches('-'), "5");
}

/// Finding 464: an amount that the limit on the quality would allow, and no XRP amount can be, is thrown: claimed as tecINTERNAL.
#[test]
fn a_limit_beyond_all_xrp_throws() {
    let mut state = world();
    account(&mut state, &GW, 1_000_000_000, 0, 0x0080_0000);
    for who in [ALICE, BOB, CAROL] {
        state = done(&state, who, "TrustSet", json!({"LimitAmount": iou("BAR", &GW, "1e30"), "Flags": 0}));
        state = done(&state, who, "TrustSet", json!({"LimitAmount": iou("FOO", &GW, "1e30"), "Flags": 0}));
    }
    for (who, code, value) in [(CAROL, "BAR", "2000"), (CAROL, "FOO", "2e15"), (ALICE, "BAR", "20")] {
        state = done(&state, GW, "Payment", json!({"Destination": hex::encode(who), "Amount": iou(code, &GW, value), "Flags": 0}));
    }
    state = done(&state, CAROL, "AMMCreate", json!({"Amount": iou("BAR", &GW, "1000"), "Amount2": iou("FOO", &GW, "1e15"), "TradingFee": 0, "Flags": 0}));
    state = done(&state, BOB, "OfferCreate", json!({"TakerPays": iou("FOO", &GW, "100"), "TakerGets": "100000000", "Flags": 0}));
    let path = json!([[{"currency": "FOO", "issuer": hex::encode(GW)}, {"currency": "XRP"}]]);
    let pay = next(&state, ALICE, "Payment", json!({"Destination": hex::encode(BOB), "Amount": "10000000", "SendMax": iou("BAR", &GW, "10"), "Paths": path,
        "Flags": NO_DIRECT | 0x0004_0000}));
    assert_eq!(apply(&state, &pay).0, TxResult::TecInternal);
}

/// Finding 465: a killed offer takes at most a thousand of the dead offers that it met with it, those with the lowest keys.
#[test]
fn a_killed_offer_removes_a_thousand() {
    let mut state = world();
    account(&mut state, &GW, 1_000_000_000, 0, 0x0080_0000);
    account(&mut state, &BOB, 1_000_000_000_000, 0, 0);
    line(&mut state, &ALICE, "50", "100", 0);
    line(&mut state, &BOB, "50", "100", 0);
    for who in [ALICE, BOB] {
        state = done(&state, who, "TrustSet", json!({"LimitAmount": iou("EUR", &GW, "1000"), "Flags": 0}));
    }
    state = done(&state, GW, "Payment", json!({"Destination": hex::encode(BOB), "Amount": iou("EUR", &GW, "1"), "Flags": 0}));
    let mut sb = Sandbox::new(&state);
    let first = root(&state, &BOB)["Sequence"].as_u64().unwrap() as u32;
    let mut keys = Vec::new();
    for n in 0..1200u32 {
        let pays = if n < 600 { usd("1") } else { json!("1000000") };
        let mut offer = tx(BOB, "OfferCreate", json!({"TakerPays": pays, "TakerGets": iou("EUR", &GW, "1"), "Flags": 0}));
        offer.sequence = first + n;
        assert_eq!(crate::tx::dispatch::apply_on_sandbox(&offer, &mut sb).0, TxResult::Success);
        keys.push(keylet::offer_key(&BOB, first + n));
    }
    let mods = sb.into_modifications();
    apply_modifications(&mut state, mods).unwrap();
    let k = keylet::ripple_state_key(&BOB, &GW, &crate::tx::offer::currency20("EUR").unwrap());
    let mut l = get(&state, &k).unwrap();
    l["Balance"]["value"] = json!("0");
    put(&mut state, k, &l);
    // Somebody sells XRP for dollars, so that the way by XRP is walked too.
    state = done(&state, CAROL, "TrustSet", json!({"LimitAmount": usd("1000"), "Flags": 0}));
    state = done(&state, CAROL, "OfferCreate", json!({"TakerPays": usd("100"), "TakerGets": "200000000", "Flags": 0}));
    let kill = next(&state, ALICE, "OfferCreate", json!({"TakerPays": iou("EUR", &GW, "5"), "TakerGets": usd("20"), "Flags": FILL_OR_KILL}));
    let (r, _, after) = apply(&state, &kill);
    keys.sort_by_key(|k| k.0);
    let left: Vec<_> = keys.iter().filter(|k| get(&after, k).is_some()).collect();
    assert_eq!((r, left.len()), (TxResult::Killed, 200));
    assert_eq!(left, keys[1000..].iter().collect::<Vec<_>>());
    // Finding 488: the most entries that a transaction may write are counted before, with all that it met.
    let (r, _, after) = crate::ledger::post_apply::with_cap(1100, || apply(&state, &kill));
    assert_eq!((r, keys.iter().filter(|k| get(&after, k).is_some()).count()), (TxResult::Oversize, 200));
}

/// Finding 466: a tick size may round an offer's other side to nothing, which is a success that costs the fee, or beyond what an amount can be,
/// which throws.
#[test]
fn what_a_tick_size_can_round_to() {
    let mut state = world();
    let mut gw = root(&state, &GW);
    gw["TickSize"] = json!(5);
    put(&mut state, keylet::account_root_key(&GW), &gw);
    line(&mut state, &ALICE, "50", "100", 0);
    for flags in [0, IMMEDIATE_OR_CANCEL, FILL_OR_KILL] {
        let buy = next(&state, ALICE, "OfferCreate", json!({"TakerPays": "1234567", "TakerGets": usd("1e-81"), "Flags": flags}));
        let (r, _, after) = apply(&state, &buy);
        assert_eq!((r, get(&after, &keylet::offer_key(&ALICE, 5)).is_some()), (TxResult::Success, false), "{flags:#x}");
    }
    let sell = next(&state, ALICE, "OfferCreate", json!({"TakerPays": "99999999999999999", "TakerGets": usd("3"), "Flags": SELL}));
    let (r, applied, _) = apply(&state, &sell);
    assert_eq!((r, applied), (TxResult::TefException, false));
}

// ---- pools --------------------------------------------------------------------

const LP_TOKEN: u64 = 0x0001_0000;
const WITHDRAW_ALL: u64 = 0x0002_0000;
const ONE_ASSET_WITHDRAW_ALL: u64 = 0x0004_0000;
const SINGLE_ASSET: u64 = 0x0008_0000;
const TWO_ASSET: u64 = 0x0010_0000;
const ONE_ASSET_LP_TOKEN: u64 = 0x0020_0000;
const LIMIT_LP_TOKEN: u64 = 0x0040_0000;

/// CAROL's pools, 1,000 XRP with 1,000 dollars and 1,000 dollars with 1,000 euros, all of GW's, who may claw back; ALICE and BOB hold some of each.
fn pools(fee: u64) -> LedgerState {
    let mut state = world();
    account(&mut state, &GW, 1_000_000_000_000, 0, 0x8000_0000 | 0x0080_0000);
    account(&mut state, &CAROL, 10_000_000_000, 0, 0);
    for who in [ALICE, BOB, CAROL] {
        for code in ["USD", "EUR"] {
            state = done(&state, who, "TrustSet", json!({"LimitAmount": iou(code, &GW, "1e20"), "Flags": 0}));
            state = done(&state, GW, "Payment", json!({"Destination": hex::encode(who), "Amount": iou(code, &GW, "5000"), "Flags": 0}));
        }
    }
    state = done(&state, CAROL, "AMMCreate", json!({"Amount": "1000000000", "Amount2": usd("1000"), "TradingFee": fee, "Flags": 0}));
    state = done(&state, CAROL, "AMMCreate", json!({"Amount": usd("1000"), "Amount2": iou("EUR", &GW, "1000"), "TradingFee": fee, "Flags": 0}));
    // SingleAssetVault gives Number its longer digits, and the main network has not got it.
    let rules = [am::FIX_CLEANUP_3_2_0, am::FIX_CLEANUP_3_3_0, am::FIX_CLEANUP_3_4_0, FIX_AMM_V1_3, FIX_AMM_CLAWBACK_ROUNDING];
    put(&mut state, keylet::amendments_key(), &json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": rules}));
    state
}

fn pool_of(state: &LedgerState, with_xrp: bool) -> (Hash256, Value) {
    let c = |code: &str| crate::tx::offer::currency20(code).unwrap();
    let key = if with_xrp { keylet::amm_key(&[0; 20], &[0; 20], &c("USD"), &GW) } else { keylet::amm_key(&c("EUR"), &GW, &c("USD"), &GW) };
    (key, get(state, &key).expect("a pool"))
}

fn sides(with_xrp: bool) -> (Value, Value) {
    let of = |code: &str| json!({"currency": code, "issuer": hex::encode(GW)});
    (if with_xrp { json!({"currency": "XRP"}) } else { of("EUR") }, of("USD"))
}

/// So many of the pool's own tokens.
fn shares(state: &LedgerState, with_xrp: bool, value: &str) -> Value {
    let mut lp = pool_of(state, with_xrp).1["LPTokenBalance"].clone();
    lp["value"] = json!(value);
    lp
}

fn at_pool(state: &LedgerState, who: [u8; 20], kind: &str, with_xrp: bool, flags: u64, more: Value) -> TxFields {
    let (asset, asset2) = sides(with_xrp);
    let mut f = json!({"Asset": asset, "Asset2": asset2, "Flags": flags});
    more.as_object().unwrap().iter().for_each(|(k, v)| f[k] = v.clone());
    next(state, who, kind, f)
}

/// The line of one who holds a pool's tokens, and the same with another balance.
fn share_line(state: &LedgerState, with_xrp: bool, who: &[u8; 20]) -> (Hash256, [u8; 20]) {
    let lp = pool_of(state, with_xrp).1["LPTokenBalance"].clone();
    let issuer = crate::tx::offer::amount_issuer20(&lp).unwrap();
    (keylet::ripple_state_key(who, &issuer, &crate::tx::offer::amount_currency20(&lp).unwrap()), issuer)
}

fn set_shares(state: &mut LedgerState, with_xrp: bool, who: &[u8; 20], value: &str) {
    let (key, issuer) = share_line(state, with_xrp, who);
    let mut l = get(state, &key).unwrap();
    l["Balance"]["value"] = json!(if who < &issuer { value.to_string() } else { format!("-{value}") });
    put(state, key, &l);
}

/// Findings 468 to 470: what a deposit would take beyond all that an amount can be is thrown in its sizing: tecAMM_FAILED, and in the sizing by
/// tokens tecINTERNAL.
#[test]
fn a_deposit_beyond_all_amounts() {
    let state = pools(0);
    let said = |who: [u8; 20], flags: u64, more: Value| apply(&state, &at_pool(&state, who, "AMMDeposit", true, flags, more));
    let (r, _, after) = said(ALICE, ONE_ASSET_LP_TOKEN, json!({"Amount": "1", "LPTokenOut": shares(&state, true, "1e12")}));
    assert_eq!((r, &pool_of(&after, true).1["LPTokenBalance"]), (TxResult::AmmFailed, &pool_of(&state, true).1["LPTokenBalance"]));
    assert_eq!(said(GW, TWO_ASSET, json!({"Amount": usd("1e15"), "Amount2": "10000000"})).0, TxResult::AmmFailed);
    assert_eq!(said(GW, TWO_ASSET, json!({"Amount": usd("1e10"), "Amount2": "10000000"})).0, TxResult::Success, "a large one is only a maximum");
    assert_eq!(said(ALICE, LP_TOKEN, json!({"LPTokenOut": shares(&state, true, "1e20")})).0, TxResult::TecInternal);
    assert_eq!(said(ALICE, LIMIT_LP_TOKEN, json!({"Amount": "0", "EPrice": "32000000"})).0, TxResult::AmmFailed);
    let dear = pools(1000);
    let out = at_pool(&dear, CAROL, "AMMWithdraw", true, LIMIT_LP_TOKEN, json!({"Amount": "0", "EPrice": shares(&dear, true, "1e-10")}));
    assert_eq!(apply(&dear, &out).0, TxResult::AmmFailed);
}

/// Finding 471: the last to leave cannot take the pool with it while somebody else holds the least bit of it, nor take more than all of it.
#[test]
fn a_pool_with_a_crumb_left_is_not_deleted() {
    let mut state = pools(0);
    state = done_at(&state, at_pool(&state, BOB, "AMMDeposit", false, TWO_ASSET, json!({"Amount": usd("1"), "Amount2": iou("EUR", &GW, "1")})));
    set_shares(&mut state, false, &BOB, "4e-13");
    let (key, mut pool) = pool_of(&state, false);
    let all = pool["LPTokenBalance"]["value"].as_str().unwrap().to_string();
    set_shares(&mut state, false, &CAROL, &all);
    let claw = |state: &LedgerState| {
        let mut f = json!({"Holder": hex::encode(CAROL), "Asset": sides(false).1, "Asset2": sides(false).0, "Flags": 0});
        f["Flags"] = json!(0);
        apply(state, &next(state, GW, "AMMClawback", f)).0
    };
    let leave = |state: &LedgerState| apply(state, &at_pool(state, CAROL, "AMMWithdraw", false, WITHDRAW_ALL, json!({}))).0;
    assert_eq!((leave(&state), claw(&state)), (TxResult::TecInternal, TxResult::TecInternal));
    pool["LPTokenBalance"]["value"] = json!("1000");
    put(&mut state, key, &pool);
    assert_eq!((leave(&state), claw(&state)), (TxResult::TecInternal, TxResult::TecInternal));
}

fn done_at(state: &LedgerState, t: TxFields) -> LedgerState {
    let (r, _, after) = apply(state, &t);
    assert_eq!(r, TxResult::Success, "{}", t.tx_type);
    after
}

/// Finding 472: one who takes everything in one asset is asked too whether the rest still covers the others' tokens.
#[test]
fn one_who_leaves_with_one_asset_leaves_enough() {
    let mut state = pools(0);
    state = done_at(&state, at_pool(&state, BOB, "AMMDeposit", false, TWO_ASSET, json!({"Amount": usd("1"), "Amount2": iou("EUR", &GW, "1")})));
    let (key, mut pool) = pool_of(&state, false);
    pool["LPTokenBalance"]["value"] = json!("1000");
    put(&mut state, key, &pool);
    let (_, issuer) = share_line(&state, false, &CAROL);
    for code in ["USD", "EUR"] {
        let k = keylet::ripple_state_key(&issuer, &GW, &crate::tx::offer::currency20(code).unwrap());
        let mut l = get(&state, &k).unwrap();
        l["Balance"]["value"] = json!(if issuer < GW { "1000" } else { "-1000" });
        put(&mut state, k, &l);
    }
    // BOB keeps a few hundredths of the 1,000 tokens: what CAROL's rounded share leaves behind covers them, or she does not get it.
    let mut lost = 0;
    for n in 1..60u32 {
        let keeps = f64::from(n) * 0.001_371_234_567;
        set_shares(&mut state, false, &BOB, &format!("{keeps:.12}"));
        set_shares(&mut state, false, &CAROL, &format!("{:.12}", 1000.0 - keeps));
        let leave = at_pool(&state, CAROL, "AMMWithdraw", false, ONE_ASSET_WITHDRAW_ALL, json!({"Amount": usd("0")}));
        let (r, _, after) = apply(&state, &leave);
        if r == TxResult::PrecisionLoss {
            lost += 1;
            continue;
        }
        let side = |code: &str| {
            let l = get(&after, &keylet::ripple_state_key(&issuer, &GW, &crate::tx::offer::currency20(code).unwrap())).unwrap();
            l["Balance"]["value"].as_str().unwrap().trim_start_matches('-').parse::<f64>().unwrap()
        };
        let out = pool_of(&after, false).1["LPTokenBalance"]["value"].as_str().unwrap().parse::<f64>().unwrap();
        assert!(r == TxResult::Success && (side("USD") * side("EUR")).sqrt() >= out * (1.0 - 2e-11), "{keeps}: {r:?}");
    }
    assert!(lost > 0, "some do not");
}

/// Findings 473 and 474: a withdrawal whose tokens come to nothing.
#[test]
fn a_withdrawal_for_no_tokens() {
    let state = pools(0);
    let said = |flags: u64, more: Value| apply(&state, &at_pool(&state, CAROL, "AMMWithdraw", false, flags, more)).0;
    assert_eq!(said(TWO_ASSET, json!({"Amount": usd("1e-14"), "Amount2": iou("EUR", &GW, "10")})), TxResult::AmmInvalidTokens);
    assert_eq!(said(SINGLE_ASSET, json!({"Amount": usd("7e-13")})), TxResult::AmmInvalidTokens);
    assert_eq!(said(SINGLE_ASSET, json!({"Amount": usd("7")})), TxResult::Success);
}

/// A withdrawal of both assets is sized by them alone: that one of them would buy no tokens by itself (finding 474) is nothing to it.
#[test]
fn a_little_of_both() {
    let mut state = pools(0);
    let (key, mut pool) = pool_of(&state, true);
    pool["LPTokenBalance"]["value"] = json!("900000");
    put(&mut state, key, &pool);
    set_shares(&mut state, true, &CAROL, "900000");
    for n in 3..60 {
        let most = json!({"Amount": usd(&format!("{n}e-13")), "Amount2": "10000000"});
        assert_eq!(apply(&state, &at_pool(&state, CAROL, "AMMWithdraw", true, TWO_ASSET, most)).0, TxResult::Success, "{n}");
    }
}

/// Finding 478: a pool's tokens are counted as any amount is (`STAmount::operator-`): of a million less than half of the last digit is nothing.
#[test]
fn a_crumb_leaves_the_count_as_it_is() {
    let mut state = pools(0);
    state = done_at(&state, at_pool(&state, BOB, "AMMDeposit", true, TWO_ASSET, json!({"Amount": usd("1"), "Amount2": "1000000"})));
    let (key, mut pool) = pool_of(&state, true);
    pool["LPTokenBalance"]["value"] = json!("1000000");
    put(&mut state, key, &pool);
    for (crumb, left) in [("4e-10", "1000000"), ("0.5", "999999.5")] {
        set_shares(&mut state, true, &BOB, crumb);
        let after = done_at(&state, at_pool(&state, BOB, "AMMWithdraw", true, ONE_ASSET_WITHDRAW_ALL, json!({"Amount": usd("0")})));
        assert_eq!(keylet::amount_mant_exp(&pool_of(&after, true).1["LPTokenBalance"]), keylet::amount_mant_exp(&shares(&state, true, left)), "{crumb}");
    }
}

/// Finding 479: what is left of a price when the broker has their part is an amount less an amount too (`amount -= cut`): of a thousand less than half
/// of the last digit is nothing, so the seller who asks for a thousand has it.
#[test]
fn a_brokers_crumb_leaves_the_price_as_it_is() {
    let mut state = pools(0);
    line(&mut state, &ALICE, "0", "1e20", 0);
    state = done(&state, ALICE, "NFTokenMint", json!({"NFTokenTaxon": 0, "Flags": 8, "Amount": usd("1000")}));
    let page = get(&state, &crate::ledger::nftpage::max_page_key(&ALICE)).unwrap();
    let id = page["NFTokens"][0]["NFToken"]["NFTokenID"].clone();
    let offers = |state: &LedgerState, who: &[u8; 20]| json!(hex::encode_upper(keylet::nft_offer_key(who, root(state, who)["Sequence"].as_u64().unwrap() as u32 - 1).0));
    let sell = offers(&state, &ALICE);
    state = done(&state, BOB, "NFTokenCreateOffer", json!({"NFTokenID": id, "Owner": hex::encode(ALICE), "Amount": usd("1000"), "Flags": 0}));
    let sale = json!({"NFTokenSellOffer": sell, "NFTokenBuyOffer": offers(&state, &BOB), "NFTokenBrokerFee": usd("4e-13")});
    state = done(&state, CAROL, "NFTokenAcceptOffer", sale);
    let has = get(&state, &line_key(&ALICE)).unwrap()["Balance"].clone();
    assert_eq!(keylet::amount_mant_exp(&has), keylet::amount_mant_exp(&usd("1000")));
}

const DAVE: [u8; 20] = [0x14; 20];

/// The offer for a token that `who` has just made.
fn last_offer(state: &LedgerState, who: &[u8; 20]) -> Value {
    json!(hex::encode_upper(keylet::nft_offer_key(who, root(state, who)["Sequence"].as_u64().unwrap() as u32 - 1).0))
}

/// The pools' world, and a token that ALICE has minted for so much of a transfer fee and that belongs to `owner`.
fn token(fee: u64, owner: &[u8; 20]) -> (LedgerState, Value) {
    let mut state = pools(0);
    account(&mut state, &DAVE, 1_000_000_000, 0, 0);
    state = done(&state, ALICE, "NFTokenMint", json!({"NFTokenTaxon": 0, "Flags": 8, "TransferFee": fee}));
    let id = json!(hex::encode_upper(token_of(&state, &ALICE).0));
    if owner != &ALICE {
        state = done(&state, ALICE, "NFTokenCreateOffer", json!({"NFTokenID": id, "Amount": "0", "Destination": hex::encode(owner), "Flags": 1}));
        let gift = last_offer(&state, &ALICE);
        state = done(&state, *owner, "NFTokenAcceptOffer", json!({"NFTokenSellOffer": gift}));
    }
    (state, id)
}

fn rate(state: &mut LedgerState, rate: u64) {
    let mut g = root(state, &GW);
    g["TransferRate"] = json!(rate);
    put(state, keylet::account_root_key(&GW), &g);
}

/// Finding 481: a buyer whose first payment has ended their line owes the second one: tecINSUFFICIENT_FUNDS, not a sale that nobody pays.
#[test]
fn a_buyer_whose_line_is_gone_does_not_buy() {
    // The broker's 80 cost the buyer the 100 that they have.
    let (mut state, id) = token(0, &ALICE);
    rate(&mut state, 1_250_000_000);
    line(&mut state, &BOB, "100", "0", 0x0010_0000);
    state = done(&state, ALICE, "NFTokenCreateOffer", json!({"NFTokenID": id, "Amount": usd("10"), "Flags": 1}));
    state = done(&state, BOB, "NFTokenCreateOffer", json!({"NFTokenID": id, "Owner": hex::encode(ALICE), "Amount": usd("100"), "Flags": 0}));
    let sale = json!({"NFTokenSellOffer": last_offer(&state, &ALICE), "NFTokenBuyOffer": last_offer(&state, &BOB), "NFTokenBrokerFee": usd("80")});
    let (r, claimed, after) = apply(&state, &next(&state, CAROL, "NFTokenAcceptOffer", sale));
    assert_eq!((r, claimed, get(&after, &line_key(&BOB))), (TxResult::InsufficientFunds, true, get(&state, &line_key(&BOB))));
    // And the minter's half, without a broker.
    let (mut state, id) = token(50_000, &CAROL);
    rate(&mut state, 2_000_000_000);
    line(&mut state, &BOB, "100", "0", 0x0010_0000);
    state = done(&state, CAROL, "NFTokenCreateOffer", json!({"NFTokenID": id, "Amount": usd("100"), "Flags": 1}));
    let sale = json!({"NFTokenSellOffer": last_offer(&state, &CAROL)});
    assert_eq!(apply(&state, &next(&state, BOB, "NFTokenAcceptOffer", sale)).0, TxResult::InsufficientFunds);
}

/// Finding 482: a balance beyond all that an amount can be is thrown, and nothing of the transaction stands; it does not become zero.
#[test]
fn a_balance_beyond_all_amounts() {
    let thrown = |state: &LedgerState, t: TxFields| {
        let (r, claimed, after) = apply(state, &t);
        assert_eq!((r, claimed, &root(&after, &t.account)["Balance"]), (TxResult::TefException, false, &root(state, &t.account)["Balance"]), "{}", t.tx_type);
    };
    // What the seller of a token gets, and what it costs the buyer with the transfer rate.
    for (sellers, price, fee_rate) in [("6e95", "5e95", 1_000_000_000), ("0", "6e95", 2_000_000_000)] {
        let (mut state, id) = token(0, &ALICE);
        rate(&mut state, fee_rate);
        line(&mut state, &ALICE, sellers, "1000", 0);
        line(&mut state, &BOB, "6e95", "1000", 0);
        state = done(&state, ALICE, "NFTokenCreateOffer", json!({"NFTokenID": id, "Amount": usd(price), "Flags": 1}));
        let sale = json!({"NFTokenSellOffer": last_offer(&state, &ALICE)});
        thrown(&state, next(&state, BOB, "NFTokenAcceptOffer", sale));
    }
    // What an escrow gives, to the one or back to the other.
    let mut state = world();
    let key = token_escrow(&mut state, &BOB);
    let mut e = get(&state, &key).unwrap();
    e["Amount"] = usd("6e95");
    put(&mut state, key, &e);
    line(&mut state, &ALICE, "6e95", "9e95", 0);
    line(&mut state, &BOB, "6e95", "9e95", 0);
    thrown(&state, cancel(ALICE));
    thrown(&state, cancel(CAROL));
    e["FinishAfter"] = json!(5);
    e.as_object_mut().unwrap().remove("CancelAfter");
    put(&mut state, key, &e);
    thrown(&state, tx(BOB, "EscrowFinish", json!({"Owner": hex::encode(ALICE), "OfferSequence": 3})));
}

/// The account of the pool of euros and dollars.
fn its_account(state: &LedgerState) -> [u8; 20] {
    hex::decode(pool_of(state, false).1["Account"].as_str().unwrap()).unwrap().try_into().unwrap()
}

/// `who` holds so much of GW's now.
fn hold(state: &mut LedgerState, who: &[u8; 20], code: &str, value: &str) {
    let key = keylet::ripple_state_key(who, &GW, &crate::tx::offer::currency20(code).unwrap());
    let mut l = get(state, &key).unwrap();
    l["Balance"]["value"] = json!(if who < &GW { value.to_string() } else { format!("-{value}") });
    put(state, key, &l);
}

/// The pool of euros and dollars with so much in it, and so many tokens out, all of them CAROL's.
fn pool_with(eur: &str, usd: &str, tokens: &str) -> LedgerState {
    let mut state = pools(0);
    let its = its_account(&state);
    hold(&mut state, &its, "EUR", eur);
    hold(&mut state, &its, "USD", usd);
    let (key, mut pool) = pool_of(&state, false);
    pool["LPTokenBalance"]["value"] = json!(tokens);
    put(&mut state, key, &pool);
    set_shares(&mut state, false, &CAROL, tokens);
    state
}

/// What a deposit to it, or a withdrawal, comes to, and the ledger after.
fn at(state: &LedgerState, who: [u8; 20], kind: &str, flags: u64, more: Value) -> (TxResult, LedgerState) {
    let (r, _, after) = apply(state, &at_pool(state, who, kind, false, flags, more));
    (r, after)
}

/// Finding 485: an amount that the wished price leads to, and that is beyond all amounts, is thrown: tecAMM_FAILED.
#[test]
fn a_price_that_leads_beyond_all_amounts() {
    let state = pool_with("1000", "1000", "1000");
    assert_eq!(at(&state, BOB, "AMMDeposit", LIMIT_LP_TOKEN, json!({"Amount": usd("0"), "EPrice": usd("1e60")})).0, TxResult::AmmFailed);
    let state = pool_with("1e16", "1e4", "1e10");
    let price = shares(&state, false, "1e-60");
    assert_eq!(at(&state, CAROL, "AMMWithdraw", LIMIT_LP_TOKEN, json!({"Amount": usd("0"), "EPrice": price})).0, TxResult::AmmInvalidTokens, "far below nothing");
    let price = shares(&state, false, "1e-81");
    assert_eq!(at(&state, CAROL, "AMMWithdraw", LIMIT_LP_TOKEN, json!({"Amount": usd("0"), "EPrice": price})).0, TxResult::AmmFailed);
}

/// Finding 486: a deposit of next to nothing is adjusted with signed numbers. What comes to less than nothing on both sides has a price too, and when
/// that is over the wished one the solution for the wished one is deposited.
#[test]
fn a_deposit_of_next_to_nothing() {
    let state = pool_with("25000", "1000", "5000");
    let (r, after) = at(&state, BOB, "AMMDeposit", LIMIT_LP_TOKEN, json!({"Amount": usd("8e-13"), "EPrice": usd("0.6")}));
    assert_eq!((r, keylet::amount_mant_exp(&pool_of(&after, false).1["LPTokenBalance"])), (TxResult::Success, keylet::amount_mant_exp(&usd("10000"))));
    // Tokens there are, but fewer than asked for.
    let few = json!({"Amount": usd("1.4e-12"), "LPTokenOut": shares(&state, false, "1")});
    assert_eq!(at(&state, BOB, "AMMDeposit", SINGLE_ASSET, few).0, TxResult::AmmFailed);
}

/// Finding 487: a share that is less than the smallest amount is none.
#[test]
fn a_share_too_small_to_be_an_amount() {
    let state = pool_with("1e-70", "1000", "3.16e-34");
    let few = shares(&state, false, "3.16e-46");
    assert_eq!(at(&state, CAROL, "AMMWithdraw", LP_TOKEN, json!({"LPTokenIn": few})).0, TxResult::AmmFailed);
    let claw = json!({"Holder": hex::encode(CAROL), "Amount": iou("EUR", &GW, "1e-81")});
    let its = its_account(&state);
    let mut state = pool_with("1000", "1e-70", "3.16e-34");
    assert_eq!(at(&state, GW, "AMMClawback", 0, claw.clone()).0, TxResult::AmmInvalidTokens);
    hold(&mut state, &its, "EUR", "1e-68");
    assert_eq!(at(&state, GW, "AMMClawback", 0, claw).0, TxResult::AmmFailed, "a hundredth of the smallest amount in dollars");
}

/// Finding 489: a deposit that comes to nothing of an asset is temBAD_AMOUNT, which a Batch shows; the fewest tokens asked for are looked at first.
#[test]
fn a_deposit_of_nothing() {
    let state = pool_with("25000", "1000", "5000");
    let one = |more: Value| at(&state, BOB, "AMMDeposit", SINGLE_ASSET, more).0;
    assert_eq!(one(json!({"Amount": usd("2e-13")})), TxResult::BadAmount);
    assert_eq!(one(json!({"Amount": usd("2e-13"), "LPTokenOut": shares(&state, false, "1")})), TxResult::AmmFailed);
    let few = json!({"Amount": usd("1"), "LPTokenOut": shares(&state, false, "1e-12")});
    assert_eq!(at(&state, BOB, "AMMDeposit", ONE_ASSET_LP_TOKEN, few).0, TxResult::BadAmount);
}

/// Finding 490: also a deposit leaves a pool that covers its tokens, or none is made.
#[test]
fn a_deposit_to_a_pool_that_does_not_cover_its_tokens() {
    let (good, bad) = (pool_with("1000", "1000", "1000"), pool_with("1000", "1000", "1001"));
    for (flags, more) in [(SINGLE_ASSET, json!({"Amount": usd("1")})), (LP_TOKEN, json!({"LPTokenOut": shares(&good, false, "1")})), (TWO_ASSET, json!({"Amount": usd("1"), "Amount2": iou("EUR", &GW, "1")}))] {
        let of = |state: &LedgerState| at(state, BOB, "AMMDeposit", flags, more.clone()).0;
        assert_eq!((of(&good), of(&bad)), (TxResult::Success, TxResult::PrecisionLoss), "{flags:x}");
    }
}

/// Finding 491: one who owes the issuer has less than nothing, also where nothing is asked for.
#[test]
fn one_who_owes_does_not_deposit_nothing() {
    let mut state = pool_with("1000", "1000", "1000");
    line(&mut state, &BOB, "-5", "1000", 0);
    let price = |e: &str| json!({"Amount": usd("0"), "EPrice": usd(e)});
    assert_eq!(at(&state, BOB, "AMMDeposit", LIMIT_LP_TOKEN, price("0.0001")).0, TxResult::UnfundedAmm);
    hold(&mut state, &BOB, "USD", "0");
    assert_eq!(at(&state, BOB, "AMMDeposit", LIMIT_LP_TOKEN, price("0.0001")).0, TxResult::AmmFailed);
}

/// Finding 492: an issuer who has dropped the transfer rate since an escrow was made charges nothing now, which is less than the locked rate.
#[test]
fn an_escrow_after_the_rate_was_dropped() {
    for (now, gets) in [(None, "50"), (Some(1_250_000_000u64), "40"), (Some(2_000_000_000), "40")] {
        let mut state = world();
        let key = token_escrow(&mut state, &BOB);
        let mut e = get(&state, &key).unwrap();
        e["TransferRate"] = json!(1_250_000_000u64);
        e["FinishAfter"] = json!(5);
        e.as_object_mut().unwrap().remove("CancelAfter");
        put(&mut state, key, &e);
        line(&mut state, &BOB, "0", "1000", 0);
        if let Some(now) = now {
            rate(&mut state, now);
        }
        let after = done(&state, BOB, "EscrowFinish", json!({"Owner": hex::encode(ALICE), "OfferSequence": 3}));
        let has = crate::tx::offer::signed_value(&get(&after, &line_key(&BOB)).unwrap()["Balance"]).1;
        assert!(crate::tx::offer::me_cmp(has, keylet::amount_mant_exp(&usd(gets)).unwrap()).is_eq(), "{now:?}: {has:?}");
    }
}

/// GW's TOK, 200 of it for ALICE and BOB each, and a tick size; the engine as the live validator runs it.
fn with_tok<R>(tick: u64, f: impl FnOnce(LedgerState) -> R) -> R {
    let mut state = pools(0);
    for who in [ALICE, BOB] {
        state = done(&state, who, "TrustSet", json!({"LimitAmount": iou("TOK", &GW, "1e20"), "Flags": 0}));
        state = done(&state, GW, "Payment", json!({"Destination": hex::encode(who), "Amount": iou("TOK", &GW, "200"), "Flags": 0}));
    }
    if tick > 0 {
        let mut g = root(&state, &GW);
        g["TickSize"] = json!(tick);
        put(&mut state, keylet::account_root_key(&GW), &g);
    }
    crate::flow::payment_flow::with_port(|| f(state))
}

/// What `who` has offered with the last transaction.
fn offered(state: &LedgerState, who: &[u8; 20]) -> Value {
    get(state, &keylet::offer_key(who, root(state, who)["Sequence"].as_u64().unwrap() as u32 - 1)).expect("an offer")
}

fn same(a: &Value, b: &str) -> bool {
    crate::tx::offer::me_cmp(keylet::amount_mant_exp(a).unwrap(), keylet::amount_mant_exp(&usd(b)).unwrap()).is_eq()
}

/// Finding 493: more XRP than sixteen digits hold is held to the drop: in what is left of an offer that was partly taken, and where a tick size rounds
/// what is paid for it.
#[test]
fn an_offer_of_seventeen_digits() {
    let drops = "12345678901234567";
    with_tok(0, |state| {
        let state = done(&state, BOB, "OfferCreate", json!({"TakerPays": "1000000", "TakerGets": iou("TOK", &GW, "0.000406"), "Flags": 0}));
        let after = done(&state, ALICE, "OfferCreate", json!({"TakerPays": iou("TOK", &GW, "5000000"), "TakerGets": drops, "Flags": SELL}));
        let left = offered(&after, &ALICE);
        assert_eq!(left["TakerGets"], json!("12345678900234567"));
        assert!(same(&left["TakerPays"], "4999999.999595000"), "{left}");
    });
    with_tok(5, |state| {
        let after = done(&state, ALICE, "OfferCreate", json!({"TakerPays": iou("TOK", &GW, "5000000"), "TakerGets": drops, "Flags": SELL}));
        let left = offered(&after, &ALICE);
        assert_eq!(left["TakerGets"], json!(drops));
        assert!(same(&left["TakerPays"], "5000123.411789013"), "{left}");
    });
}

/// Finding 494: a quotient past 63 bits is read as less than nothing. A tick size then leaves an issuer who offers less than nothing, which they
/// have not got, and with anybody else, as with what is left of a partly taken offer, "Cross left offer negative!".
#[test]
fn an_offer_that_comes_to_less_than_nothing() {
    let all = "100000000000000000";
    with_tok(5, |state| {
        let offer = |who| apply(&state, &next(&state, who, "OfferCreate", json!({"TakerPays": all, "TakerGets": iou("TOK", &GW, "99"), "Flags": 0}))).0;
        assert_eq!((offer(GW), offer(ALICE)), (TxResult::UnfundedOffer, TxResult::TefInternal));
        // With somebody to take from it crosses, without a limit, and what is left is priced as if nothing had been wrong.
        let state = done(&state, BOB, "OfferCreate", json!({"TakerPays": iou("TOK", &GW, "0.000000001"), "TakerGets": "2000000", "Flags": 0}));
        let after = done(&state, ALICE, "OfferCreate", json!({"TakerPays": all, "TakerGets": iou("TOK", &GW, "99"), "Flags": 0}));
        assert_eq!(offered(&after, &ALICE)["TakerPays"], json!("99999999998000000"));
    });
    with_tok(0, |state| {
        let state = done(&state, BOB, "OfferCreate", json!({"TakerPays": "1000000", "TakerGets": iou("TOK", &GW, "0.01"), "Flags": 0}));
        let sell = json!({"TakerPays": iou("TOK", &GW, "9.5"), "TakerGets": "99000000000000000", "Flags": SELL});
        assert_eq!(apply(&state, &next(&state, ALICE, "OfferCreate", sell)).0, TxResult::TefInternal);
    });
}

/// Finding 502: an issuer has as much of their own as an amount can be.
#[test]
fn an_issuer_makes_a_pool_of_any_amount() {
    let state = pools(0);
    for much in ["1e50", "1e60", "9e95"] {
        let pool = json!({"Amount": iou("TOK", &GW, much), "Amount2": iou("KOT", &GW, much), "TradingFee": 0, "Flags": 0});
        assert_eq!(apply(&state, &next(&state, GW, "AMMCreate", pool)).0, TxResult::Success, "{much}");
    }
}

/// Finding 495: more than 63 bits are cut by a digit before the last ones are rounded.
#[test]
fn a_token_payment_less_its_fee() {
    assert_eq!(crate::tx::mpt::mpt_divide_rate(100_000_000_000_000_037, 1_010_000_000), Some(99_009_900_990_099_046));
}

/// Finding 496: a part that is rounded away from nothing is the smallest amount.
#[test]
fn a_part_of_the_smallest_amount() {
    use crate::flow::{amounts::{EitherAmount, IouAmount}, view::mul_ratio_either};
    let least = |negative| EitherAmount::Iou(IouAmount { negative, mantissa: 1_000_000_000_000_000, exponent: -96 });
    let part = |a, up| mul_ratio_either(a, 1_000_000_000, 1_100_000_000, up);
    assert_eq!((part(least(false), true), part(least(false), false).signum()), (least(false), 0));
    assert_eq!((part(least(true), false), part(least(true), true).signum()), (least(true), 0));
}

/// The pool of XRP and dollars with 10 XRP and next to no dollars.
fn dust_pool(dollars: &str, tokens: &str) -> LedgerState {
    let mut state = pools(0);
    let (key, mut pool) = pool_of(&state, true);
    let its: [u8; 20] = hex::decode(pool["Account"].as_str().unwrap()).unwrap().try_into().unwrap();
    hold(&mut state, &its, "USD", dollars);
    let mut a = root(&state, &its);
    a["Balance"] = json!("10000000");
    put(&mut state, keylet::account_root_key(&its), &a);
    pool["LPTokenBalance"]["value"] = json!(tokens);
    put(&mut state, key, &pool);
    set_shares(&mut state, true, &CAROL, tokens);
    state
}

/// Findings 498 and 499: what a pool would have left is an amount too. Below the smallest one it is nothing, and the pool offers no such thing.
#[test]
fn a_pool_with_next_to_nothing_to_sell() {
    let state = dust_pool("5e-80", "7.071e-37");
    let pay = json!({"Destination": hex::encode(BOB), "Amount": usd("1"), "SendMax": "1000000", "Flags": PARTIAL});
    assert_eq!(crate::flow::payment_flow::with_port(|| apply(&state, &next(&state, ALICE, "Payment", pay))).0, TxResult::PathDry);
    use crate::tx::amm_swap::{st_iou, to_amount, Rnd};
    for rnd in [Rnd::Up, Rnd::Down, Rnd::Near] {
        assert_eq!((to_amount((75, -83), false, rnd).0, st_iou((75, -83), rnd).0), (0, 0));
        assert!(to_amount((1, -81), false, rnd).0 > 0 && st_iou((1, -81), rnd).0 > 0);
    }
}

/// Finding 500: a hundredth of a pool's tokens for a part of its dollars that is less than the smallest amount: the tokens go, and nothing comes.
#[test]
fn a_withdrawal_of_less_than_the_smallest_amount() {
    let state = dust_pool("1e-80", "3.162e-37");
    let its: [u8; 20] = hex::decode(pool_of(&state, true).1["Account"].as_str().unwrap()).unwrap().try_into().unwrap();
    let few = json!({"Amount": usd("0"), "LPTokenIn": shares(&state, true, "3.162e-39")});
    let after = done_at(&state, at_pool(&state, CAROL, "AMMWithdraw", true, ONE_ASSET_LP_TOKEN, few));
    assert_eq!(get(&after, &line_key(&its)), get(&state, &line_key(&its)));
    assert_ne!(pool_of(&after, true).1["LPTokenBalance"], pool_of(&state, true).1["LPTokenBalance"]);
}

/// Finding 501: a pool's tokens and the ones asked for, together beyond all amounts, are thrown where the deposit is sized by them: tecINTERNAL.
#[test]
fn a_deposit_for_tokens_beyond_all_amounts() {
    let state = pool_with("1e80", "1e80", "1e80");
    let all = json!({"LPTokenOut": shares(&state, false, "9999999999999999e80")});
    assert_eq!(at(&state, BOB, "AMMDeposit", LP_TOKEN, all).0, TxResult::TecInternal);
}

/// Finding 503: and so is a pool's fraction beyond all amounts, though what comes of it would fit.
#[test]
fn a_deposit_for_too_many_times_a_pool() {
    let state = pool_with("1e-10", "1e-10", "1e-10");
    let all = json!({"LPTokenOut": shares(&state, false, "1e90")});
    assert_eq!(at(&state, GW, "AMMDeposit", LP_TOKEN, all).0, TxResult::TecInternal);
}

/// Finding 504: what a pool would hold after a payment is an amount too: beyond all amounts it is thrown out of the payment.
#[test]
fn a_pool_that_would_hold_too_much() {
    let mut state = pool_with("1e80", "5e-80", "2.236");
    hold(&mut state, &ALICE, "EUR", "9e95");
    let pay = json!({"Destination": hex::encode(BOB), "Amount": usd("1"), "SendMax": iou("EUR", &GW, "9e95"), "Flags": PARTIAL});
    assert_eq!(crate::flow::payment_flow::with_port(|| apply(&state, &next(&state, ALICE, "Payment", pay))).0, TxResult::TecInternal);
}

/// Finding 505: an offer that may not cross, because the issuer lets nothing ripple through the seller's line, is filed as it is.
#[test]
fn an_offer_that_may_not_cross() {
    with_tok(0, |mut state| {
        let key = keylet::ripple_state_key(&ALICE, &GW, &crate::tx::offer::currency20("TOK").unwrap());
        let mut l = get(&state, &key).unwrap();
        l["Balance"]["value"] = json!("0.1234567890123456");
        l["Flags"] = json!(l["Flags"].as_u64().unwrap() | 0x0020_0000);
        put(&mut state, key, &l);
        for flags in [SELL, 0] {
            let after = done(&state, ALICE, "OfferCreate", json!({"TakerPays": "1000000", "TakerGets": iou("TOK", &GW, "1e24"), "Flags": flags}));
            let left = offered(&after, &ALICE);
            assert!(left["TakerPays"] == "1000000" && same(&left["TakerGets"], "1e24"), "{left}");
        }
    });
}

/// Finding 506: one who leaves a pool for a share that is nothing has to have the reserve for its line all the same.
#[test]
fn one_who_leaves_for_nothing_needs_the_reserve() {
    let mut state = dust_pool("1e-80", "3.162e-37");
    account(&mut state, &DAVE, 1_000_000_000, 0, 0);
    state = done(&state, DAVE, "TrustSet", json!({"LimitAmount": shares(&state, true, "1"), "Flags": 0}));
    state = done(&state, DAVE, "TicketCreate", json!({"TicketCount": 2}));
    set_shares(&mut state, true, &DAVE, "3.162e-39");
    let leave = |state: &LedgerState| apply(state, &at_pool(state, DAVE, "AMMWithdraw", true, ONE_ASSET_WITHDRAW_ALL, json!({"Amount": usd("0")}))).0;
    assert_eq!(leave(&state), TxResult::Success);
    let mut d = root(&state, &DAVE);
    d["Balance"] = json!("1500000");
    put(&mut state, keylet::account_root_key(&DAVE), &d);
    assert_eq!(leave(&state), TxResult::InsufficientReserve);
}

/// Finding 482, where a pool catches it: tecAMM_FAILED, and tecINTERNAL in what is sized by the pool's tokens alone.
#[test]
fn a_pools_balance_beyond_all_amounts() {
    let mut state = pools(0);
    let its = its_account(&state);
    hold(&mut state, &its, "USD", "6e95");
    hold(&mut state, &BOB, "USD", "7e95");
    let all = shares(&state, false, "1000");
    let of = |state: &LedgerState, kind: &str, flags: u64, more: Value| apply(state, &at_pool(state, BOB, kind, false, flags, more)).0;
    assert_eq!(of(&state, "AMMDeposit", TWO_ASSET, json!({"Amount": usd("6e95"), "Amount2": iou("EUR", &GW, "1000")})), TxResult::AmmFailed);
    assert_eq!(of(&state, "AMMDeposit", LP_TOKEN, json!({"LPTokenOut": all})), TxResult::TecInternal);
    // The one who withdraws has too much as it is.
    state = done_at(&state, at_pool(&state, BOB, "AMMDeposit", false, TWO_ASSET, json!({"Amount": usd("1e95"), "Amount2": iou("EUR", &GW, "1000")})));
    hold(&mut state, &its, "USD", "8e95");
    hold(&mut state, &BOB, "USD", "96e94");
    assert_eq!(of(&state, "AMMWithdraw", TWO_ASSET, json!({"Amount": usd("1e95"), "Amount2": iou("EUR", &GW, "1000")})), TxResult::AmmFailed);
    assert_eq!(of(&state, "AMMWithdraw", WITHDRAW_ALL, json!({})), TxResult::TecInternal);
    // Clawed back, all of it catches and a part of it does not.
    let claw = |more: Value| {
        let mut f = json!({"Holder": hex::encode(BOB)});
        more.as_object().unwrap().iter().for_each(|(k, v)| f[k] = v.clone());
        apply(&state, &at_pool(&state, GW, "AMMClawback", false, 0, f)).0
    };
    assert_eq!((claw(json!({})), claw(json!({"Amount": iou("EUR", &GW, "100")}))), (TxResult::TecInternal, TxResult::TefException));
}

/// Finding 483: a part of a price that is less than the smallest amount is none. The seller has it all; and a broker's sale still looks at the
/// minter, whose nothing it is.
#[test]
fn a_part_too_small_to_be_an_amount() {
    let (mut state, id) = token(25_000, &CAROL);
    line(&mut state, &ALICE, "0", "1000", 0);
    line(&mut state, &CAROL, "0", "1000", 0);
    state = done(&state, CAROL, "NFTokenCreateOffer", json!({"NFTokenID": id, "Amount": usd("1e-81"), "Flags": 1}));
    let sell = last_offer(&state, &CAROL);
    let sold = done(&state, BOB, "NFTokenAcceptOffer", json!({"NFTokenSellOffer": sell}));
    let has = |who: &[u8; 20]| crate::tx::offer::signed_value(&get(&sold, &line_key(who)).unwrap()["Balance"]).1;
    assert!(has(&ALICE).0 == 0 && crate::tx::offer::me_cmp(has(&CAROL), (1, -81)).is_eq(), "{:?} {:?}", has(&ALICE), has(&CAROL));

    state = done(&state, BOB, "NFTokenCreateOffer", json!({"NFTokenID": id, "Owner": hex::encode(CAROL), "Amount": usd("1e-81"), "Flags": 0}));
    let sale = json!({"NFTokenSellOffer": sell, "NFTokenBuyOffer": last_offer(&state, &BOB)});
    assert_eq!(apply(&state, &next(&state, DAVE, "NFTokenAcceptOffer", sale.clone())).0, TxResult::Success);
    line(&mut state, &ALICE, "-5", "1000", 0);
    assert_eq!(apply(&state, &next(&state, DAVE, "NFTokenAcceptOffer", sale)).0, TxResult::InsufficientFunds);
}

/// Finding 484: what an expired paper's removal does to a directory page stays also when an earlier transaction of the same Batch made the page.
#[test]
fn a_new_page_keeps_what_an_expired_paper_leaves() {
    let state = world();
    let (key, other) = (Hash256([0x31; 32]), Hash256([0x32; 32]));
    let page = |previous: &str| serde_json::to_vec(&json!({"LedgerEntryType": "DirectoryNode", "Flags": 0, "IndexPrevious": previous})).unwrap();
    let line = |balance: &str| serde_json::to_vec(&json!({"LedgerEntryType": "RippleState", "Flags": 0, "Balance": usd(balance)})).unwrap();
    let mut sb = Sandbox::new(&state);
    sb.write(key, page("1"));
    sb.write(other, line("1"));
    let before = sb.snapshot();
    sb.write(key, page("0"));
    sb.write(other, line("2"));
    crate::ledger::apply::settle_expired(&mut sb, before);
    assert_eq!((sb.read(&key), sb.read(&other)), (Some(page("0")), Some(line("1"))));
}

/// Finding 475: a pool is not made of XRP that the fee has taken.
#[test]
fn a_pool_that_the_fee_has_undone() {
    let mut state = world();
    account(&mut state, &GW, 1_000_000_000, 0, 0x0080_0000);
    line(&mut state, &ALICE, "50", "100", 0);
    account(&mut state, &ALICE, 100_000_000, 1, 0);
    let mut create = next(&state, ALICE, "AMMCreate", json!({"Amount": "98600000", "Amount2": usd("10"), "TradingFee": 0, "Flags": 0}));
    create.fee = 1_400_000;
    assert_eq!(apply(&state, &create).0, TxResult::Success, "nothing is left");
    create.fee = 1_400_001;
    let (r, claimed, after) = apply(&state, &create);
    assert_eq!((r, claimed, &root(&after, &ALICE)["Balance"]), (TxResult::TecFailedProcessing, true, &json!("98599999")));
}

/// Finding 476: at most 512 entries of a pool's directory go in one transaction. The last withdrawal leaves an empty pool with the rest of the
/// lines, and AMMDelete takes them, 512 at a time.
#[test]
fn a_pool_with_many_lines_goes_in_parts() {
    let mut state = pools(0);
    let (_, pool) = pool_of(&state, false);
    let (_, issuer) = share_line(&state, false, &CAROL);
    let code = crate::tx::offer::amount_currency20(&pool["LPTokenBalance"]).unwrap();
    let lp = |id: &[u8; 20], v: &str| json!({"currency": hex::encode_upper(code), "issuer": hex::encode(id), "value": v});
    let mut lines = Vec::new();
    for n in 0..1100u32 {
        let who: [u8; 20] = core::array::from_fn(|i| if i < 4 { (0x0100_0000 + n).to_be_bytes()[i] } else { 0x33 });
        let key = keylet::ripple_state_key(&who, &issuer, &code);
        let low = who < issuer;
        account(&mut state, &who, 1_000_000_000, 1, 0);
        fill(&mut state, &who, [key]);
        let node = format!("{:x}", fill(&mut state, &issuer, [key])[0]);
        put(&mut state, key, &json!({"LedgerEntryType": "RippleState", "Flags": if low { 0x0001_0000 } else { 0x0002_0000 }, "Balance": lp(&[0; 20], "0"),
            "LowLimit": if low { lp(&who, "1") } else { lp(&issuer, "0") }, "HighLimit": if low { lp(&issuer, "0") } else { lp(&who, "1") },
            "LowNode": if low { "0".to_string() } else { node.clone() }, "HighNode": if low { node } else { "0".to_string() }}));
        lines.push((key, who));
    }
    let left = |state: &LedgerState| lines.iter().filter(|(k, _)| get(state, k).is_some()).count();
    state = done_at(&state, at_pool(&state, CAROL, "AMMWithdraw", false, WITHDRAW_ALL, json!({})));
    let first = left(&state);
    assert!((1100 - 512..=1100 - 509).contains(&first), "{first}");
    assert_eq!(pool_of(&state, false).1["LPTokenBalance"]["value"], json!("0"));
    assert!(lines.iter().all(|(k, who)| root(&state, who)["OwnerCount"] == json!(u8::from(get(&state, k).is_some()))));
    let more = at_pool(&state, ALICE, "AMMDelete", false, 0, json!({}));
    let (r, claimed, after) = apply(&state, &more);
    assert_eq!((r.code_str(), claimed), ("tecINCOMPLETE", true));
    assert_eq!((left(&after), pool_of(&after, false).1), (first - 511, pool_of(&state, false).1), "512 with the pool's own entry");
    let after = done_at(&after, at_pool(&after, ALICE, "AMMDelete", false, 0, json!({})));
    assert_eq!((left(&after), get(&after, &pool_of(&state, false).0), get(&after, &keylet::account_root_key(&issuer))), (0, None, None));
}

/// Findings 456 and 477: a pool's tokens that are not the pool's, and a clawback of more than there can be.
#[test]
fn tokens_of_another_pool() {
    let state = pools(0);
    let other = |v: &str| shares(&state, true, v);
    let said = |kind: &str, flags: u64, more: Value| apply(&state, &at_pool(&state, CAROL, kind, false, flags, more)).0.code_str();
    let bad = "temBAD_AMM_TOKENS";
    assert_eq!(said("AMMDeposit", LP_TOKEN, json!({"LPTokenOut": other("1")})), bad);
    assert_eq!(said("AMMDeposit", SINGLE_ASSET, json!({"Amount": usd("1"), "LPTokenOut": other("0.1")})), bad);
    assert_eq!(said("AMMWithdraw", LP_TOKEN, json!({"LPTokenIn": other("1")})), bad);
    assert_eq!(said("AMMWithdraw", LP_TOKEN, json!({"LPTokenIn": other("1e9")})), bad, "before it is too much");
    assert_eq!(said("AMMWithdraw", LIMIT_LP_TOKEN, json!({"Amount": usd("0"), "EPrice": other("2")})), bad);
    assert_eq!(said("AMMBid", 0, json!({"BidMin": other("1")})), bad);
    assert_eq!(said("AMMBid", 0, json!({"BidMax": other("1e9")})), bad);
    assert_eq!(said("AMMBid", 0, json!({"BidMin": shares(&state, false, "1")})), "tesSUCCESS");

    let claw = |v: &str| {
        let f = json!({"Holder": hex::encode(CAROL), "Asset": sides(true).1, "Asset2": sides(true).0, "Amount": usd(v), "Flags": 0});
        let (r, applied, _) = apply(&state, &next(&state, GW, "AMMClawback", f));
        (r, applied)
    };
    assert_eq!((claw("9e95"), claw("9e80")), ((TxResult::TefException, false), (TxResult::Success, true)));
}

/// Finding 508: "no account" is the number one, `rrrrrrrrrrrrrrrrrrrrBZbvji`, and the account of all ones is one like any other. What the first
/// issued cannot be paid for its form; what the second did is claimed, for there is no way to it.
#[test]
fn nobody_is_the_account_with_the_number_one() {
    let mut one = [0u8; 20];
    one[19] = 1;
    let state = world();
    let said = |issuer: [u8; 20], more: Value| {
        let mut pay = json!({"Destination": hex::encode(BOB), "Amount": {"currency": "USD", "issuer": hex::encode(issuer), "value": "1"}});
        pay.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        crate::flow::payment_flow::with_port(|| apply(&state, &next(&state, ALICE, "Payment", pay))).0
    };
    assert_eq!(said([0xFF; 20], json!({})), TxResult::PathDry);
    assert_eq!(said(one, json!({})), TxResult::BadPath);
    let max = |id: [u8; 20]| json!({"SendMax": {"currency": "EUR", "issuer": hex::encode(id), "value": "1"}});
    assert_eq!((said(GW, max(one)), said(GW, max([0xFF; 20]))), (TxResult::BadPath, TxResult::PathDry));
    assert_eq!(said([0xFF; 20], json!({"SendMax": "1000"})), TxResult::NoIssuer);
    let by = |id: [u8; 20]| json!({"SendMax": "1000", "Paths": [[{"account": hex::encode(id)}]]});
    assert_eq!(said(GW, by(one)), TxResult::BadPath);
}
