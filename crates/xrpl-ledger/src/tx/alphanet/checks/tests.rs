//! Each check passes what is right, and says what is wrong when one thing is.

use super::*;
use crate::ledger::invariants::testkit::{put, run, state_with, tx, Touch, NOW};
use crate::ledger::state::LedgerState;

const A: Id = [0xA1; 20];
const B: Id = [0xB2; 20];
const C: Id = [0xC3; 20];
const TES: &str = "tesSUCCESS";

fn h(id: &Id) -> String {
    hex::encode(id)
}

fn k(b: u8) -> Hash256 {
    Hash256([b; 32])
}

fn hk(key: &Hash256) -> String {
    hex::encode_upper(key.0)
}

fn usd(v: &str) -> Value {
    json!({"currency": "USD", "issuer": h(&C), "value": v})
}

fn as_(kind: &str, extra: Value) -> TxFields {
    let mut t = json!({"TransactionType": kind, "Account": h(&A), "Fee": "10", "Sequence": 1});
    t.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    tx(t)
}

/// The entry with these fields changed; null takes one away.
fn with(e: &Value, change: Value) -> Value {
    let mut e = e.clone();
    for (f, v) in change.as_object().unwrap() {
        if v.is_null() {
            e.as_object_mut().unwrap().remove(f);
        } else {
            e[f] = v.clone();
        }
    }
    e
}

fn new(key: Hash256, e: &Value) -> Touch {
    (key, None, Some(e.clone()), false)
}

fn turned(key: Hash256, was: &Value, now: &Value) -> Touch {
    (key, Some(was.clone()), Some(now.clone()), false)
}

fn gone(key: Hash256, e: &Value) -> Touch {
    (key, Some(e.clone()), Some(e.clone()), true)
}

fn right<I: Invariant>(st: &LedgerState, touches: &[Touch], t: &TxFields) {
    assert_eq!(run::<I>(st, touches, t, TES, 10), Ok(()), "{}", I::NAME);
}

fn wrong<I: Invariant>(st: &LedgerState, touches: &[Touch], t: &TxFields, why: &str) {
    let said = run::<I>(st, touches, t, TES, 10);
    assert!(said.as_ref().is_err_and(|e| e.contains(why)), "{}: want \"{why}\", got {said:?}", I::NAME);
}

#[test]
fn offers_taken_as_they_allow() {
    let st = state_with(&[]);
    let pay = as_("Payment", json!({}));
    let whole = json!({"LedgerEntryType": "Offer", "Account": h(&B), "Flags": 0x80000, "TakerGets": "100", "TakerPays": usd("5")});
    right::<ValidContingentOffers>(&st, &[turned(k(1), &whole, &whole), gone(k(2), &whole)], &pay);
    wrong::<ValidContingentOffers>(&st, &[turned(k(1), &whole, &with(&whole, json!({"TakerGets": "40"})))], &pay, "all-or-none");
    let least = with(&whole, json!({"Flags": 0, "TakerGets": usd("100"), "MinQuantity": usd("30")}));
    let left = |v: &str| with(&least, json!({"TakerGets": usd(v)}));
    right::<ValidContingentOffers>(&st, &[turned(k(1), &least, &left("70"))], &pay);
    wrong::<ValidContingentOffers>(&st, &[turned(k(1), &least, &left("70.5"))], &pay, "less was taken");
    // What is left of it may go, though it is less than that.
    right::<ValidContingentOffers>(&st, &[turned(k(1), &left("20"), &left("0"))], &pay);
}

#[test]
fn a_token_channels_sums() {
    let st = state_with(&[]);
    let t = as_("PaymentChannelClaim", json!({}));
    let ch = json!({"LedgerEntryType": "PayChannel", "Account": h(&A), "Amount": usd("100"), "Balance": usd("10")});
    right::<ValidPaymentChannel>(&st, &[new(k(1), &ch), turned(k(2), &ch, &with(&ch, json!({"Balance": usd("100")})))], &t);
    let to = |f: Value| [turned(k(1), &ch, &with(&ch, f))];
    wrong::<ValidPaymentChannel>(&st, &to(json!({"Balance": usd("101")})), &t, "more than it holds");
    wrong::<ValidPaymentChannel>(&st, &to(json!({"Balance": usd("9")})), &t, "fell");
    wrong::<ValidPaymentChannel>(&st, &to(json!({"Balance": "10"})), &t, "another asset");
    let xrp = with(&ch, json!({"Amount": "5", "Balance": "9"}));
    right::<ValidPaymentChannel>(&st, &[new(k(1), &xrp)], &t); // not this check's
}

#[test]
fn a_repos_terms() {
    let st = state_with(&[]);
    let t = as_("RepoAccept", json!({}));
    let r = json!({"LedgerEntryType": "Repo", "Account": h(&A), "Counterparty": h(&B), "CollateralAmount": "1000", "PurchasePrice": usd("5"),
        "InterestRate": 7, "MaturityDate": 90, "Expiration": 50, "GracePeriod": 60, "Amount": usd("5"), "StartDate": 40});
    let to = |f: Value| [turned(k(1), &r, &with(&r, f))];
    right::<ValidRepo>(&st, &[new(k(1), &r), turned(k(2), &with(&r, json!({"StartDate": null, "Amount": null})), &r)], &t);
    right::<ValidRepo>(&st, &[gone(k(1), &r)], &as_("RepoClose", json!({})));
    wrong::<ValidRepo>(&st, &[gone(k(1), &r)], &t, "deleted");
    for (f, why) in [
        (json!({"Counterparty": h(&A)}), "oneself"), (json!({"PurchasePrice": usd("0")}), "for nothing"), (json!({"CollateralAmount": usd("9")}), "secured by"),
        (json!({"MaturityDate": 50}), "ends before"), (json!({"Amount": usd("4")}), "less than its price"), (json!({"Amount": usd("6")}), "holds changed"),
        (json!({"Amount": null}), "holds changed"), (json!({"InterestRate": 8}), "terms changed"), (json!({"CollateralAmount": "999"}), "terms changed"),
        (json!({"StartDate": 41}), "start changed"), (json!({"StartDate": null}), "start changed"),
    ] {
        wrong::<ValidRepo>(&st, &to(f), &t, why);
    }
}

#[test]
fn a_subscriptions_balance() {
    let st = state_with(&[]);
    let t = as_("SubscriptionClaim", json!({}));
    let s = json!({"LedgerEntryType": "Subscription", "Account": h(&A), "Destination": h(&B), "Amount": usd("5"), "Balance": usd("5"), "NextClaimTime": 70});
    let to = |f: Value| [turned(k(1), &s, &with(&s, f))];
    right::<ValidSubscription>(&st, &to(json!({"Balance": usd("0"), "NextClaimTime": 90})), &t);
    for (f, why) in [(json!({"Balance": usd("-1")}), "below zero"), (json!({"Balance": "5"}), "another asset"), (json!({"Destination": h(&A)}), "oneself"), (json!({"NextClaimTime": 69}), "moved back")] {
        wrong::<ValidSubscription>(&st, &to(f), &t, why);
    }
    right::<ValidSubscription>(&st, &to(json!({"NextClaimTime": 69})), &as_("SubscriptionSet", json!({})));
}

#[test]
fn a_manifest_is_setmanifests() {
    let st = state_with(&[]);
    let m = json!({"LedgerEntryType": "Manifest", "Account": h(&A)});
    right::<ValidManifestEntry>(&st, &[new(k(1), &m)], &as_("SetManifest", json!({})));
    wrong::<ValidManifestEntry>(&st, &[gone(k(1), &m)], &as_("AccountDelete", json!({})), "another transaction");
}

#[test]
fn who_inherits() {
    let st = state_with(&[]);
    let (set, pay) = (as_("BeneficiarySet", json!({})), as_("Payment", json!({})));
    let e = json!({"LedgerEntryType": "Beneficiary", "Account": h(&A), "Beneficiary": h(&B), "TimeLock": 86400});
    let r = json!({"LedgerEntryType": "AccountRoot", "Account": h(&A), "Flags": 0, "LastInteraction": 50});
    let bare = with(&r, json!({"LastInteraction": null}));
    right::<ValidBeneficiary>(&st, &[new(k(1), &e), turned(k(2), &bare, &r)], &set);
    right::<ValidBeneficiary>(&st, &[gone(k(1), &e), turned(k(2), &r, &bare)], &set);
    wrong::<ValidBeneficiary>(&st, &[new(k(1), &e)], &set, "named without");
    wrong::<ValidBeneficiary>(&st, &[gone(k(1), &e)], &set, "went without");
    wrong::<ValidBeneficiary>(&st, &[gone(k(1), &e), turned(k(2), &r, &bare)], &pay, "taken away");
    wrong::<ValidBeneficiary>(&st, &[turned(k(2), &r, &with(&r, json!({"LastInteraction": 49})))], &pay, "moved back");
    let locked = [turned(k(2), &r, &with(&r, json!({"Flags": 0x10_0000})))];
    right::<ValidBeneficiary>(&st, &locked, &pay);
    wrong::<ValidBeneficiary>(&st, &locked, &set, "keys");
    for (f, why) in [(json!({"Beneficiary": h(&A)}), "itself"), (json!({"TimeLock": 0}), "time lock"), (json!({"TimeLock": 315_360_001}), "time lock"), (json!({"Account": h(&C)}), "whose heir")] {
        wrong::<ValidBeneficiary>(&st, &[turned(k(1), &e, &with(&e, f))], &set, why);
    }
}

#[test]
fn a_tokens_own_entry() {
    let st = state_with(&["TokenIssuance"]);
    let make = as_("TokenIssuanceCreate", json!({}));
    let (end, pay) = (as_("TokenIssuanceDestroy", json!({})), as_("Payment", json!({})));
    let e = json!({"LedgerEntryType": "TokenIssuance", "Issuer": h(&A), "Currency": "USD", "MaximumAmount": "100", "IssuedAmount": "40"});
    right::<ValidTokenIssuance>(&st, &[new(k(1), &e)], &make);
    right::<ValidTokenIssuance>(&st, &[turned(k(1), &e, &with(&e, json!({"IssuedAmount": "100"})))], &pay);
    right::<ValidTokenIssuance>(&st, &[gone(k(1), &with(&e, json!({"IssuedAmount": null})))], &end);
    wrong::<ValidTokenIssuance>(&st, &[new(k(1), &e)], &pay, "made by another");
    wrong::<ValidTokenIssuance>(&st, &[gone(k(1), &e)], &pay, "deleted by another");
    wrong::<ValidTokenIssuance>(&st, &[gone(k(1), &e)], &end, "some of it out");
    wrong::<ValidTokenIssuance>(&st, &[], &make, "made no entry");
    wrong::<ValidTokenIssuance>(&st, &[], &end, "deleted no entry");
    for (f, why) in [(json!({"MaximumAmount": "200"}), "fixed terms"), (json!({"Issuer": h(&B)}), "fixed terms"), (json!({"TokenScale": 3}), "fixed terms"), (json!({"IssuedAmount": "101"}), "more of a token")] {
        wrong::<ValidTokenIssuance>(&st, &[turned(k(1), &e, &with(&e, f))], &pay, why);
    }
}

#[test]
fn coupons_paid_from_what_came_in() {
    let mut st = state_with(&[]);
    let id = [7u8; 24];
    let bond = json!({"LedgerEntryType": "MPTokenIssuance", "Issuer": h(&A), "OutstandingAmount": "1000", "Flags": 0x100});
    put(&mut st, keylet::mpt_issuance_key(&id), &bond);
    let (pay, claim, other) = (as_("CouponPay", json!({})), as_("CouponClaim", json!({})), as_("Payment", json!({})));
    let s = json!({"LedgerEntryType": "CouponSchedule", "MPTokenIssuanceID": hex::encode_upper(id), "AccruedPerUnit": usd("1"), "PoolAmount": usd("100")});
    let to = |unit: &str, pool: &str| [turned(k(1), &s, &with(&s, json!({"AccruedPerUnit": usd(unit), "PoolAmount": usd(pool)})))];
    right::<ValidCouponSchedule>(&st, &to("1.5", "600"), &pay);
    wrong::<ValidCouponSchedule>(&st, &to("1.5", "599"), &pay, "promised more");
    wrong::<ValidCouponSchedule>(&st, &to("0.5", "100"), &pay, "earned changed");
    wrong::<ValidCouponSchedule>(&st, &to("1.5", "100"), &other, "earned changed");
    right::<ValidCouponSchedule>(&st, &to("1", "60"), &claim);
    wrong::<ValidCouponSchedule>(&st, &to("1", "60"), &other, "pool changed");
    wrong::<ValidCouponSchedule>(&st, &to("1", "-1"), &claim, "below zero");
    let held = json!({"LedgerEntryType": "MPToken", "Account": h(&B), "MPTokenIssuanceID": hex::encode_upper(id), "MPTAmount": "5", "CouponIndex": usd("1")});
    let holds = |f: Value| [turned(k(2), &held, &with(&held, f))];
    right::<ValidCouponSchedule>(&st, &holds(json!({"CouponIndex": usd("1.5")})), &other);
    wrong::<ValidCouponSchedule>(&st, &holds(json!({"CouponIndex": usd("0.5")})), &other, "place in the coupons moved back");
    wrong::<ValidCouponSchedule>(&st, &holds(json!({"CouponIndex": null})), &other, "is gone");
    wrong::<ValidCouponSchedule>(&st, &[gone(k(2), &with(&held, json!({"CouponAccrued": usd("1")})))], &other, "owed is gone");
}

#[test]
fn a_published_key_is_at_its_id() {
    let mut st = state_with(&[]);
    put(&mut st, keylet::account_root_key(&A), &json!({"LedgerEntryType": "AccountRoot", "Account": h(&A)}));
    let t = as_("PQKeySet", json!({}));
    let e = json!({"LedgerEntryType": "PQPublicKey", "Owner": h(&A), "PQPublicKeyType": 1, "PQPublicKeyData": "AB".repeat(60)});
    let at = keys::key(&keys::id_of(&[&[0xF0, 1][..], &[0xAB; 60]].concat()));
    right::<ValidPQPublicKey>(&st, &[new(at, &e)], &t);
    wrong::<ValidPQPublicKey>(&st, &[new(k(1), &e)], &t, "where its id says");
    wrong::<ValidPQPublicKey>(&st, &[new(at, &with(&e, json!({"Owner": h(&B)})))], &t, "no owner");
}

#[test]
fn a_proposal_and_its_ticket() {
    let mut st = state_with(&[]);
    let signer = |id: &Id| json!({"Signer": {"Account": h(id), "SigningPubKey": "ED", "TxnSignature": "00"}});
    let p = |more: Value| {
        let proposed = with(&json!({"TransactionType": "Payment", "Account": h(&B), "TicketSequence": 9}), more);
        json!({"LedgerEntryType": "TransactionProposal", "Owner": h(&A), "ProposedTransaction": proposed})
    };
    let (e, at) = (p(json!({})), proposals::key(&B, 9));
    let ticket = json!({"LedgerEntryType": "Ticket", "Account": h(&B), "TicketSequence": 9});
    let its = keylet::ticket_key(&B, 9);
    let (make, cancel, pay) = (as_("TransactionProposalCreate", json!({})), as_("TransactionProposalCancel", json!({})), as_("Payment", json!({})));
    right::<ValidTransactionProposal>(&st, &[new(at, &e)], &make);
    right::<ValidTransactionProposal>(&st, &[gone(at, &e)], &cancel);
    right::<ValidTransactionProposal>(&st, &[gone(at, &e), gone(its, &ticket)], &pay);
    right::<ValidTransactionProposal>(&st, &[turned(at, &e, &with(&e, json!({"Sponsor": h(&C)})))], &as_("SponsorshipTransfer", json!({})));
    let by_another = "made, changed or deleted by another";
    wrong::<ValidTransactionProposal>(&st, &[], &make, by_another);
    wrong::<ValidTransactionProposal>(&st, &[new(at, &e)], &pay, by_another);
    wrong::<ValidTransactionProposal>(&st, &[gone(at, &e)], &pay, by_another);
    wrong::<ValidTransactionProposal>(&st, &[turned(at, &e, &e)], &pay, by_another);
    wrong::<ValidTransactionProposal>(&st, &[gone(at, &e), gone(its, &ticket)], &cancel, by_another);
    right::<ValidTransactionProposal>(&st, &[new(at, &p(json!({"Signers": [signer(&A), signer(&C)]})))], &make);
    wrong::<ValidTransactionProposal>(&st, &[new(at, &p(json!({"Signers": [signer(&C), signer(&A)]})))], &make, "in order");
    let beside = json!({"SponsorSignature": {"Signers": [signer(&A), signer(&A)]}});
    wrong::<ValidTransactionProposal>(&st, &[new(at, &p(beside))], &make, "in order");
    put(&mut st, at, &e);
    wrong::<ValidTransactionProposal>(&st, &[gone(its, &ticket)], &pay, "outlived its ticket");
}

/// An exchange of dollars with 100 in cash, a market in lots of 5, and two who hold 10 against each other.
fn exchange() -> (LedgerState, [Value; 5]) {
    let mut st = state_with(&["PerpetualFutures"]);
    let x = json!({"LedgerEntryType": "PerpExchange", "Account": h(&B), "Asset": {"currency": "USD", "issuer": h(&C)}, "AssetsTotal": "130", "CashTotal": "100",
        "InsuranceFund": "20", "CoverAvailable": "15", "BadDebt": "5"});
    let m = json!({"LedgerEntryType": "PerpMarket", "LotSize": "5", "MarketStatus": 0, "OpenInterestLong": "10", "OpenInterestShort": "10"});
    let a = json!({"LedgerEntryType": "MarginAccount", "Account": h(&A), "ExchangeID": hk(&k(1)), "Cash": "60", "Markets": [hk(&k(2))]});
    let p = json!({"LedgerEntryType": "MarginPosition", "MarketID": hk(&k(2)), "Size": "10"});
    let line = json!({"LedgerEntryType": "RippleState", "Flags": 0, "Balance": {"currency": "USD", "issuer": h(&[0; 20]), "value": "130"},
        "LowLimit": {"currency": "USD", "issuer": h(&B), "value": "0"}, "HighLimit": {"currency": "USD", "issuer": h(&C), "value": "0"}});
    put(&mut st, k(1), &x);
    put(&mut st, k(2), &m);
    put(&mut st, keylet::account_root_key(&B), &json!({"LedgerEntryType": "AccountRoot", "Account": h(&B), "Balance": "0", "PerpExchangeID": hk(&k(1))}));
    let currency = crate::tx::offer::amount_currency20(&usd("1")).unwrap();
    put(&mut st, keylet::ripple_state_key(&B, &C, &currency), &line);
    (st, [x, m, a, p, line])
}

#[test]
fn an_exchanges_books() {
    let (st, [x, m, a, p, _]) = exchange();
    let t = as_("PerpOrderCreate", json!({}));
    let books = |f: Value| [turned(k(1), &x, &with(&x, f))];
    right::<ValidPerp>(&st, &[turned(k(1), &x, &x), turned(k(2), &m, &m), turned(k(3), &a, &a), turned(k(4), &p, &p)], &t);
    // Money of a margin account goes to the insurance.
    let paid = [turned(k(1), &x, &with(&x, json!({"CashTotal": "90", "InsuranceFund": "30"}))), turned(k(3), &a, &with(&a, json!({"Cash": "50"})))];
    right::<ValidPerp>(&st, &paid, &t);
    wrong::<ValidPerp>(&st, &paid[..1], &t, "cash is not its accounts'");
    wrong::<ValidPerp>(&st, &paid[1..], &t, "cash is not its accounts'");
    wrong::<ValidPerp>(&st, &books(json!({"InsuranceFund": "-1"})), &t, "below zero");
    wrong::<ValidPerp>(&st, &books(json!({"InsuranceFund": "21"})), &t, "do not add up");
    wrong::<ValidPerp>(&st, &books(json!({"InsuranceFund": "21", "AssetsTotal": "131"})), &t, "does not hold");
    for (f, why) in [(json!({"Cash": "-1", "Markets": []}), "below zero"), (json!({"WaterfallCredit": "-1"}), "below zero"), (json!({"Markets": vec![hk(&k(2)); 17]}), "too many")] {
        wrong::<ValidPerp>(&st, &[turned(k(3), &a, &with(&a, f))], &t, why);
    }
    wrong::<ValidPerp>(&st, &[gone(k(3), &a)], &t, "deleted with something");
}

#[test]
fn a_markets_two_sides() {
    let (st, [_, m, _, p, _]) = exchange();
    let t = as_("PerpOrderCreate", json!({}));
    let size = |n: &str| with(&p, json!({"Size": n}));
    let open = |n: &str| turned(k(2), &m, &with(&m, json!({"OpenInterestLong": n, "OpenInterestShort": n})));
    right::<ValidPerp>(&st, &[open("15"), turned(k(4), &p, &size("15")), turned(k(5), &size("-10"), &size("-15"))], &t);
    wrong::<ValidPerp>(&st, &[turned(k(4), &p, &size("15"))], &t, "open interest");
    wrong::<ValidPerp>(&st, &[open("15"), turned(k(4), &p, &size("15"))], &t, "open interest");
    let long = turned(k(2), &m, &with(&m, json!({"OpenInterestLong": "15"})));
    wrong::<ValidPerp>(&st, &[long, turned(k(4), &p, &size("15"))], &t, "nobody lost");
    wrong::<ValidPerp>(&st, &[turned(k(4), &p, &size("12"))], &t, "multiple of the lot");
    wrong::<ValidPerp>(&st, &[new(k(6), &json!({"LedgerEntryType": "PerpOrder", "MarketID": hk(&k(2)), "Size": "3"}))], &t, "multiple of the lot");
    wrong::<ValidPerp>(&st, &[gone(k(4), &p)], &t, "deleted with something");
    wrong::<ValidPerp>(&st, &[turned(k(2), &with(&m, json!({"LossIndexLong": "2"})), &with(&m, json!({"LossIndexLong": "1"})))], &t, "loss index fell");
    let settled = with(&m, json!({"MarketStatus": 2, "IndexPrice": "7", "OpenInterestLong": "10", "OpenInterestShort": "0"}));
    let paid_out = with(&settled, json!({"OpenInterestLong": "0"}));
    right::<ValidPerp>(&st, &[turned(k(2), &settled, &paid_out), turned(k(4), &p, &size("0"))], &t);
    let half = with(&settled, json!({"OpenInterestLong": "5"}));
    wrong::<ValidPerp>(&st, &[turned(k(2), &settled, &half), turned(k(4), &p, &size("5"))], &t, "in a settled market");
    wrong::<ValidPerp>(&st, &[turned(k(2), &settled, &with(&settled, json!({"IndexPrice": "8"})))], &t, "price changed");
}

#[test]
fn a_manager_and_the_mandate() {
    let mut st = state_with(&["ManagedVault"]);
    let of = k(1);
    let euro = json!({"currency": "EUR", "issuer": h(&C)});
    let v = json!({"LedgerEntryType": "Vault", "Owner": h(&C), "Account": h(&[9; 20]), "Asset": {"currency": "XRP"}, "ManagedPositionCount": 1});
    let m = json!({"LedgerEntryType": "VaultManager", "VaultID": hk(&of), "Manager": h(&A), "Valuer": h(&B), "Guardian": h(&[0xD4; 20]), "DeployedMaximum": "100",
        "Timelock": 60, "Mandate": [{"MandateEntry": {"Asset": euro}}]});
    let p = json!({"LedgerEntryType": "VaultPosition", "VaultID": hk(&of), "Asset": euro, "MarkPrice": "2", "CostBasis": "4", "LastMarkTime": 50});
    let asset = crate::tx::mpt::parse_asset(&euro).unwrap();
    let (at, boss) = (position_key(&of, &asset), manager_key(&of));
    put(&mut st, of, &v);
    put(&mut st, boss, &m);
    put(&mut st, at, &p);
    let (mark, trade, set, deposit) =
        (as_("VaultMark", json!({"VaultID": hk(&of)})), as_("VaultTrade", json!({})), as_("VaultManagerSet", json!({})), as_("VaultDeposit", json!({"VaultID": hk(&of)})));
    let to = |f: Value| [turned(at, &p, &with(&p, f))];
    right::<ValidVaultPositions>(&st, &to(json!({"MarkPrice": "3", "LastMarkTime": 60})), &mark);
    wrong::<ValidVaultPositions>(&st, &to(json!({"MarkPrice": "3"})), &set, "outside VaultMark");
    wrong::<ValidVaultPositions>(&st, &to(json!({"LastMarkTime": 40})), &mark, "moved back");
    wrong::<ValidVaultPositions>(&st, &to(json!({"MarkPrice": "0"})), &mark, "without a price");
    wrong::<ValidVaultPositions>(&st, &to(json!({"CostBasis": "5"})), &mark, "cost changed");
    wrong::<ValidVaultPositions>(&st, &[new(at, &p)], &mark, "outside a trade");
    wrong::<ValidVaultPositions>(&st, &to(json!({"Asset": {"currency": "JPY", "issuer": h(&C)}})), &mark, "not in the mandate");
    wrong::<ValidVaultPositions>(&st, &[gone(at, &p)], &trade, "count of positions");
    right::<ValidVaultPositions>(&st, &[gone(at, &p), turned(of, &v, &with(&v, json!({"ManagedPositionCount": 0})))], &trade);
    wrong::<ValidVaultPositions>(&st, &[turned(of, &v, &with(&v, json!({"MarkHaltUntil": 9})))], &deposit, "halt");
    wrong::<ValidVaultPositions>(&st, &[], &deposit, "dealt in it");
    let into = |f: Value| [turned(boss, &m, &with(&m, f))];
    right::<ValidVaultPositions>(&st, &into(json!({"PendingUpdate": {"DeployedMaximum": "200"}, "PendingUntil": NOW + 60})), &set);
    wrong::<ValidVaultPositions>(&st, &into(json!({"PendingUpdate": {"DeployedMaximum": "50"}, "PendingUntil": NOW + 60})), &set, "binds a manager more");
    wrong::<ValidVaultPositions>(&st, &into(json!({"Valuer": h(&A)})), &set, "two parts");
    wrong::<ValidVaultPositions>(&st, &into(json!({"Guardian": h(&C)})), &set, "two parts");
    let next = h(&[0xE5; 20]);
    wrong::<ValidVaultPositions>(&st, &into(json!({"Manager": next})), &set, "before its time");
    let waiting = |until: u32| with(&m, json!({"PendingUpdate": {"Manager": next}, "PendingUntil": until}));
    right::<ValidVaultPositions>(&st, &[turned(boss, &waiting(NOW), &with(&m, json!({"Manager": next})))], &set);
    wrong::<ValidVaultPositions>(&st, &[turned(boss, &waiting(NOW + 1), &with(&m, json!({"Manager": next})))], &set, "before its time");
}

#[test]
fn a_leases_account() {
    let mut st = state_with(&["AccountLeasing"]);
    let loan = json!({"LedgerEntryType": "Loan", "Flags": 0x80000, "Account": h(&B), "Borrower": h(&A)});
    put(&mut st, k(1), &loan);
    let base = fees::reserve_base(&Sandbox::new(&st));
    let (drops, at) = (|n: u64| (n * base).to_string(), keylet::account_root_key(&B));
    let r = json!({"LedgerEntryType": "AccountRoot", "Account": h(&B), "LoanID": hk(&k(1)), "Balance": drops(3), "SponsoringAccountCount": 1});
    put(&mut st, at, &r);
    let (pay, repay) = (as_("Payment", json!({})), as_("LoanPay", json!({})));
    let to = |f: Value| [turned(at, &r, &with(&r, f))];
    right::<ValidLease>(&st, &to(json!({"SponsoringAccountCount": 2})), &pay);
    right::<ValidLease>(&st, &to(json!({"Balance": drops(1)})), &repay);
    wrong::<ValidLease>(&st, &to(json!({"Balance": (base - 1).to_string()})), &repay, "what its accounts need");
    wrong::<ValidLease>(&st, &to(json!({"Balance": drops(2)})), &pay, "moved by another");
    wrong::<ValidLease>(&st, &to(json!({"SponsoringAccountCount": 4})), &pay, "it cannot");
    wrong::<ValidLease>(&st, &to(json!({"SponsoringAccountCount": 2})), &repay, "it cannot");
    wrong::<ValidLease>(&st, &to(json!({"OwnerCount": 1})), &pay, "owns something");
    wrong::<ValidLease>(&st, &to(json!({"LoanID": hk(&k(9))})), &pay, "without its loan");
    let child = json!({"LedgerEntryType": "AccountRoot", "Account": h(&C), "Balance": "1", "Sponsor": h(&B)});
    right::<ValidLease>(&st, &[new(k(3), &child)], &pay);
    wrong::<ValidLease>(&st, &[turned(k(3), &with(&child, json!({"Sponsor": null})), &child)], &pay, "not made by a payment");
    let l = |f: Value| [turned(k(1), &loan, &with(&loan, f))];
    wrong::<ValidLease>(&st, &l(json!({"Account": h(&C)})), &repay, "terms changed");
    wrong::<ValidLease>(&st, &l(json!({"LeaseClaimVault": "5"})), &repay, "without its default");
    right::<ValidLease>(&st, &l(json!({"LeaseClaimVault": "5", "Flags": 0x90000})), &repay);
    let end = as_("LoanDelete", json!({}));
    wrong::<ValidLease>(&st, &[gone(k(1), &loan)], &end, "its account is not");
    right::<ValidLease>(&st, &[gone(k(1), &loan), gone(at, &r)], &end);
}

#[test]
fn interest_by_the_second_is_the_loans() {
    let st = state_with(&[]);
    let (pay, deposit, other, manage) = (as_("LoanPay", json!({})), as_("VaultDeposit", json!({})), as_("Payment", json!({})), as_("LoanManage", json!({})));
    let v = json!({"LedgerEntryType": "Vault", "Asset": {"currency": "XRP"}, "AccountingMethod": 2, "AssetsTotal": "1000", "AssetsAvailable": "500", "AccrualRate": "0.5",
        "UnearnedInterest": "40", "AccrualAnchor": "9"});
    let l = json!({"LedgerEntryType": "Loan", "LastAccrualTime": 50, "AccruedInterest": "3"});
    let vault = |f: Value| turned(k(1), &v, &with(&v, f));
    let loan = |f: Value| turned(k(2), &l, &with(&l, f));
    right::<ValidVaultAccrual>(&st, &[vault(json!({"AssetsTotal": "1010", "UnearnedInterest": "33"})), loan(json!({"LastAccrualTime": 60, "AccruedInterest": "12"}))], &pay);
    wrong::<ValidVaultAccrual>(&st, &[vault(json!({"AssetsTotal": "1011"})), loan(json!({"LastAccrualTime": 60, "AccruedInterest": "12"}))], &pay, "no clock");
    right::<ValidVaultAccrual>(&st, &[vault(json!({"AssetsTotal": "1021", "AssetsAvailable": "520"}))], &pay);
    wrong::<ValidVaultAccrual>(&st, &[loan(json!({"LastAccrualTime": 49}))], &pay, "clock moved back");
    wrong::<ValidVaultAccrual>(&st, &[loan(json!({"LastAccrualTime": 51}))], &other, "settled by another");
    wrong::<ValidVaultAccrual>(&st, &[vault(json!({"AccrualRate": "-1"}))], &pay, "below zero");
    wrong::<ValidVaultAccrual>(&st, &[vault(json!({"AccrualAnchor": "8"}))], &deposit, "without a loan");
    right::<ValidVaultAccrual>(&st, &[vault(json!({"StruckPrice": "1.1", "StruckUntil": 90}))], &deposit);
    wrong::<ValidVaultAccrual>(&st, &[vault(json!({"StruckPrice": "1.1"}))], &deposit, "struck twice");
    wrong::<ValidVaultAccrual>(&st, &[vault(json!({"StruckPrice": "1.1", "StruckUntil": 90}))], &other, "by another transaction");
    right::<ValidVaultAccrual>(&st, &[vault(json!({"StruckPrice": "1.1"}))], &manage);
    let struck = with(&v, json!({"StruckUntil": 90}));
    wrong::<ValidVaultAccrual>(&st, &[turned(k(1), &struck, &v)], &deposit, "moved back");
}

#[test]
fn a_ballot_counts_each_vote() {
    let st = state_with(&[]);
    let (cast, end) = (as_("BallotCastVote", json!({})), as_("BallotFinalize", json!({})));
    let b = json!({"LedgerEntryType": "Ballot", "Flags": 0, "OptionCount": 2, "EncryptedTally": [{}, {}], "VoteCount": 3});
    let vote = json!({"LedgerEntryType": "BallotVote", "Account": h(&A), "BallotID": hk(&k(1))});
    let to = |f: Value| turned(k(1), &b, &with(&b, f));
    right::<ValidBallot>(&st, &[to(json!({"VoteCount": 4})), new(k(2), &vote)], &cast);
    wrong::<ValidBallot>(&st, &[to(json!({"VoteCount": 4}))], &cast, "other votes");
    wrong::<ValidBallot>(&st, &[to(json!({"VoteCount": 2}))], &cast, "other votes");
    wrong::<ValidBallot>(&st, &[to(json!({})), new(k(2), &vote)], &cast, "other votes");
    wrong::<ValidBallot>(&st, &[new(k(2), &vote)], &cast, "did not count");
    wrong::<ValidBallot>(&st, &[to(json!({"EncryptedTally": [{}]}))], &cast, "tally");
    right::<ValidBallot>(&st, &[to(json!({"Flags": 1, "Results": [{}, {}]}))], &end);
    wrong::<ValidBallot>(&st, &[to(json!({"Results": [{}, {}]}))], &end, "results");
    wrong::<ValidBallot>(&st, &[to(json!({"Flags": 1, "Results": [{}]}))], &end, "results");
}
