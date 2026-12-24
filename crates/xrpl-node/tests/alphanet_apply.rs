//! Feature `pq`: the exam. The engine applies 912 ledgers of XRPLF's code for AlphaNet (nine private networks of 23 December
//! 2026, `vectors/alphanet_exam`), and leaves every entry as that code left it, byte for byte, for each type listed here.
//! The list only grows; `docs/post-quantum/alphanet-apply-2026-12-23.md`.
//!   cargo test -p xrpl-node --features pq --test alphanet_apply -- --nocapture
#![cfg(feature = "pq")]

use xrpl_node::alphanet_exam::sit;

/// The types of AlphaNet's own that the engine applies.
const DONE: &[&str] = &[
    "AMMCreate", "AMMDeposit", "AMMWithdraw", "AMMVote", "AMMBinCreate", "AMMBinDestroy", "AMMCollectFees", "AMMPositionTransfer",
    "BeneficiarySet",
    "CouponScheduleCreate", "CouponScheduleSet", "CouponScheduleDelete", "CouponPay", "CouponClaim",
    "MarginDeposit", "MarginWithdraw",
    "LoanBrokerSet", "LoanPay", "LoanSet", "LoanTransfer",
    "MPTokenIssuanceCreate", "OfferCreate",
    "OptionPairCreate", "OptionCreate", "OptionSettle",
    "PQKeySet",
    "PaymentChannelClawback", "PaymentChannelCreate", "PaymentChannelFund",
    "PerpExchangeSet", "PerpExchangeDelete", "PerpMarketSet", "PerpMarketDelete", "PerpRefresh",
    "PerpOrderCreate", "PerpOrderCancel", "PerpLiquidate",
    "RepoCreate", "RepoAccept", "RepoCancel", "RepoClose", "RepoDefault",
    "SubscriptionSet", "SubscriptionCancel", "SubscriptionClaim",
    "VaultCreate", "VaultSet", "VaultDeposit",
    "VaultManagerSet", "VaultManagerDelete", "VaultManagerCover", "VaultManagerClaim", "VaultMark", "VaultTrade",
    "TokenIssuanceCreate", "TokenIssuanceSet", "TokenIssuanceDestroy", "TokenConvert",
];
/// The ledgers that are the same to the byte, at least.
const LEDGERS: usize = 902;

#[test]
fn as_xrpld_left_them() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/alphanet_exam");
    let mut paths: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    paths.sort();
    let r = sit(&paths, None, 400);
    let bad: Vec<String> = DONE
        .iter()
        .filter_map(|kind| {
            let m = r.marks.get(*kind)?;
            let lines = r.said.iter().filter(|s| s.contains(&format!(" {kind} "))).take(6).cloned().collect::<Vec<_>>().join("\n  ");
            (m.entries != m.all).then(|| format!("{kind}: {} of {}\n  {lines}", m.entries, m.all))
        })
        .collect();
    println!("{} of {} ledgers the same to the byte", r.same, r.ledgers);
    assert_eq!(r.ledgers, 912);
    assert!(bad.is_empty(), "{}", bad.join("\n"));
    assert!(r.same >= LEDGERS, "{} ledgers, {LEDGERS} before", r.same);
}
