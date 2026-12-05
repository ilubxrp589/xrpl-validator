//! rippled 3.5.0 `getLPTokenPoolAssets` and `checkLPTokenAuthorization`
//! (View.cpp:215-270, declared View.h:118-146; commit 9660c6069).
//!
//! Under fixCleanup3_5_0 an account may hold, receive or give an AMM's
//! LPToken only while it passes `requireAuth(…, WeakAuth)` for BOTH pool
//! assets. That is what AMMDeposit asks of a depositor (AMMDeposit.cpp:263).
//! Unlike `requireAuth`, a missing IOU pool-asset issuer fails closed with
//! tecNO_ISSUER.
//!
//! The helpers are not gated themselves. Their six callers gate on
//! fixCleanup3_5_0:
//! - the offer stream (OfferStream.cpp:56-62, :317-336), `flow::offer_stream`;
//! - `DirectStepI::check` (DirectStep.cpp:906-922), `flow::direct_step`;
//! - `OfferCreate::checkAcceptAsset` (OfferCreate.cpp:351-367), `tx::offer`;
//! - `nft::checkTrustlineAuthorized` (NFTokenHelpers.cpp:1054-1063), `tx::nftoken`;
//! - `AMMBid::preclaim` (AMMBid.cpp:139-150), `tx::amm`;
//! - CheckCash's flow, whose DirectSteps run the same check (`tx::check`).
use crate::ledger::keylet;
use crate::ledger::sandbox::Sandbox;
use crate::ledger::transactor::TxResult;
use crate::tx::mpt::{AuthType, HeldAsset};

/// An AMM's two pool assets, `(sfAsset, sfAsset2)`.
pub(crate) type PoolAssets = (HeldAsset, HeldAsset);

/// `getLPTokenPoolAssets(view, issue)` (View.cpp:215-235): the pool assets of
/// the AMM whose LPToken is the IOU `currency`/`issuer`.
///
/// - `Ok(None)` when `issuer` has no AccountRoot or no sfAMMID, or when the
///   issue is not the AMM's LPToken (`issue != LPTokenBalance.issue()`): a
///   pool-asset line of the AMM account, for instance.
/// - `Err(tecINTERNAL)` when the AMM account's AMM object is missing. rippled
///   marks that UNREACHABLE. An AMM object without a readable sfAsset or
///   sfAsset2 (both are SoeRequired) is treated the same way.
pub(crate) fn lp_token_pool_assets(
    sandbox: &Sandbox,
    currency: &[u8; 20],
    issuer: &[u8; 20],
) -> Result<Option<PoolAssets>, TxResult> {
    let Some(root) = json_at(sandbox, &keylet::account_root_key(issuer)) else { return Ok(None) };
    if root.get("AMMID").is_none() {
        return Ok(None);
    }
    // `keylet::amm(ammID)` is the AMM object at the id itself.
    let Some(amm) = crate::tx::mpt::key_field(&root, "AMMID").and_then(|k| json_at(sandbox, &k)) else {
        return Err(TxResult::TecInternal);
    };
    let lpt = amm.get("LPTokenBalance");
    let lpt_currency = lpt.and_then(crate::tx::offer::amount_currency20);
    let lpt_issuer = lpt.and_then(crate::tx::offer::amount_issuer20);
    if lpt_currency.as_ref() != Some(currency) || lpt_issuer.as_ref() != Some(issuer) {
        return Ok(None);
    }
    let asset = |field: &str| amm.get(field).and_then(crate::tx::mpt::parse_asset);
    match (asset("Asset"), asset("Asset2")) {
        (Some(a1), Some(a2)) => Ok(Some((a1, a2))),
        _ => Err(TxResult::TecInternal),
    }
}

/// `checkLPTokenAuthorization(view, account, issue)` (View.cpp:237-246): any
/// issue that is not an AMM's LPToken passes; an LPToken asks
/// [`check_pool_authorization`] of its pool assets.
pub(crate) fn check_lp_token_authorization(
    sandbox: &Sandbox,
    account: &[u8; 20],
    currency: &[u8; 20],
    issuer: &[u8; 20],
) -> TxResult {
    match lp_token_pool_assets(sandbox, currency, issuer) {
        Err(ter) => ter,
        Ok(None) => TxResult::Success,
        Ok(Some(pool)) => check_pool_authorization(sandbox, account, &pool),
    }
}

/// `checkLPTokenAuthorization(view, account, poolAssets)` (View.cpp:248-270):
/// for `sfAsset`, then `sfAsset2`, the first failure of:
/// - an IOU whose issuer has no AccountRoot: tecNO_ISSUER ("Unlike
///   requireAuth, fail closed on a missing IOU issuer");
/// - `requireAuth(view, asset, account, AuthType::WeakAuth)`: for an IOU,
///   tecNO_LINE without a line and tecNO_AUTH on an unauthorized line, both
///   only under the issuer's lsfRequireAuth (RippleStateHelpers.cpp:570-600).
///   For an MPT, the MPTokenHelpers.cpp:374-477 rule.
pub(crate) fn check_pool_authorization(sandbox: &Sandbox, account: &[u8; 20], pool: &PoolAssets) -> TxResult {
    let authorized = |asset: &HeldAsset| -> TxResult {
        if let HeldAsset::Iou { issuer, .. } = asset {
            if !sandbox.exists(&keylet::account_root_key(issuer)) {
                return TxResult::NoIssuer;
            }
        }
        // WeakAuth, as in AMMDeposit.
        crate::tx::holding::require_auth(sandbox, asset, account, AuthType::WeakAuth)
    };
    match authorized(&pool.0) {
        TxResult::Success => authorized(&pool.1),
        ter => ter,
    }
}

fn json_at(sandbox: &Sandbox, key: &xrpl_core::types::Hash256) -> Option<serde_json::Value> {
    sandbox.read(key).and_then(|b| serde_json::from_slice(&b).ok())
}

#[cfg(test)]
pub(crate) mod tests {
    //! Ledger fixtures for the LPToken authorization arms, shared by the
    //! callers' tests: rippled's `setupRequireAuthPool` (LPTokenTransfer_test.cpp
    //! at 3.5.0) as ledger entries — gw issues USD, gw2 issues EUR under
    //! lsfRequireAuth, and alice's USD/EUR pool is the AMM.
    use super::*;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::state::LedgerState;
    use serde_json::{json, Value};
    use xrpl_core::types::Hash256;

    pub const GW: [u8; 20] = [0xA0; 20];
    pub const GW2: [u8; 20] = [0xA2; 20];
    pub const ALICE: [u8; 20] = [0x11; 20];
    pub const BOB: [u8; 20] = [0x12; 20];
    pub const CAROL: [u8; 20] = [0x13; 20];
    /// The AMM's pseudo-account; it sorts above every holder and below both
    /// issuers, so the holders are always the low side of an LPToken line.
    pub const AMM_ACCT: [u8; 20] = [0x50; 20];
    pub const LSF_REQUIRE_AUTH: u64 = 0x0004_0000;
    pub const LSF_HIGH_AUTH: u64 = 0x0008_0000;

    pub fn cur(code: &str) -> [u8; 20] {
        let mut c = [0u8; 20];
        c[12..15].copy_from_slice(code.as_bytes());
        c
    }

    /// The USD/EUR pool's AMM object, at `keylet::amm(USD, EUR)`.
    pub fn amm_key() -> Hash256 {
        keylet::amm_key(&cur("USD"), &GW, &cur("EUR"), &GW2)
    }

    /// The pool's LPToken currency (`ammLPTCurrency(USD, EUR)`).
    pub fn lpt() -> [u8; 20] {
        keylet::amm_lpt_currency(&cur("USD"), &cur("EUR"))
    }

    pub fn put(st: &mut LedgerState, k: Hash256, v: Value) {
        st.state_map.insert(k, serde_json::to_vec(&v).unwrap()).unwrap();
    }

    pub fn blank(amendments: &[&str]) -> LedgerState {
        let mut st = LedgerState::new_unverified(LedgerHeader {
            sequence: 100,
            total_coins: 100_000_000_000_000_000,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 10,
            close_time: 10,
            close_time_resolution: 10,
            close_flags: 0,
        });
        put(&mut st, keylet::amendments_key(), json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": amendments}));
        st
    }

    pub fn root(st: &mut LedgerState, id: &[u8; 20], flags: u64, extra: Value) {
        let mut v = json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(id), "Balance": "30000000000",
            "Sequence": 1, "OwnerCount": 2, "Flags": flags,
        });
        if let (Some(o), Some(e)) = (v.as_object_mut(), extra.as_object()) {
            for (k, x) in e {
                o.insert(k.clone(), x.clone());
            }
        }
        put(st, keylet::account_root_key(id), v);
    }

    /// `holder` holds `value` of `c` issued by `issuer`, limit 20000 on the
    /// holder's side; `flags` are the line's flags.
    pub fn line(st: &mut LedgerState, holder: &[u8; 20], issuer: &[u8; 20], c: [u8; 20], value: &str, flags: u64) {
        line_limit(st, holder, issuer, c, value, flags, "20000");
    }

    /// [`line`] with the holder's `limit` (an AMM's pool lines carry 0).
    pub fn line_limit(st: &mut LedgerState, holder: &[u8; 20], issuer: &[u8; 20], c: [u8; 20], value: &str, flags: u64, limit: &str) {
        let (lo, hi) = if holder < issuer { (holder, issuer) } else { (issuer, holder) };
        let v = if holder < issuer || value == "0" { value.to_string() } else { format!("-{value}") };
        let code = hex::encode_upper(c);
        let (lo_lim, hi_lim) = if holder < issuer { (limit, "0") } else { ("0", limit) };
        put(
            st,
            keylet::ripple_state_key(holder, issuer, &c),
            json!({
                "LedgerEntryType": "RippleState", "Flags": flags,
                "Balance": {"currency": code, "issuer": "0000000000000000000000000000000000000000", "value": v},
                "LowLimit": {"currency": code, "issuer": hex::encode(lo), "value": lo_lim},
                "HighLimit": {"currency": code, "issuer": hex::encode(hi), "value": hi_lim},
                "LowNode": "0", "HighNode": "0",
            }),
        );
    }

    /// gw2's authorization of `holder`'s EUR line: the ISSUER's side of the
    /// auth flags (gw2 sorts above every holder, so lsfHighAuth).
    pub const EUR_AUTH: u64 = LSF_HIGH_AUTH;

    /// The USD/EUR pool with `eur_first` putting EUR in sfAsset. alice holds
    /// all 10000 LPTokens, gw2 requires authorization, alice's EUR line is
    /// authorized.
    pub fn pool(amendments: &[&str], eur_first: bool) -> LedgerState {
        let mut st = blank(amendments);
        root(&mut st, &GW, 0, json!({}));
        root(&mut st, &GW2, LSF_REQUIRE_AUTH, json!({}));
        for id in [ALICE, BOB, CAROL] {
            root(&mut st, &id, 0, json!({}));
        }
        root(&mut st, &AMM_ACCT, 0, json!({"AMMID": hex::encode_upper(amm_key().0)}));
        line(&mut st, &ALICE, &GW2, cur("EUR"), "0", EUR_AUTH);
        line_limit(&mut st, &AMM_ACCT, &GW, cur("USD"), "10000", 0, "0");
        line_limit(&mut st, &AMM_ACCT, &GW2, cur("EUR"), "10000", 0, "0");
        line(&mut st, &ALICE, &AMM_ACCT, lpt(), "10000", 0);
        let usd = json!({"currency": "USD", "issuer": hex::encode(GW)});
        let eur = json!({"currency": "EUR", "issuer": hex::encode(GW2)});
        let (a1, a2) = if eur_first { (eur, usd) } else { (usd, eur) };
        put(
            &mut st,
            amm_key(),
            json!({
                "LedgerEntryType": "AMM", "Account": hex::encode(AMM_ACCT), "Asset": a1, "Asset2": a2,
                "LPTokenBalance": {"currency": hex::encode_upper(lpt()), "issuer": hex::encode(AMM_ACCT), "value": "10000"},
                "TradingFee": 0, "Flags": 0,
            }),
        );
        st
    }

    fn usd_h() -> HeldAsset {
        HeldAsset::Iou { currency: cur("USD"), issuer: GW }
    }
    fn eur_h() -> HeldAsset {
        HeldAsset::Iou { currency: cur("EUR"), issuer: GW2 }
    }

    #[test]
    fn the_pool_assets_of_an_lptoken_and_nothing_for_any_other_issue() {
        for eur_first in [false, true] {
            let st = pool(&[], eur_first);
            let sb = Sandbox::new(&st);
            let want = if eur_first { (eur_h(), usd_h()) } else { (usd_h(), eur_h()) };
            assert_eq!(lp_token_pool_assets(&sb, &lpt(), &AMM_ACCT), Ok(Some(want)));
            // A pool-asset line of the AMM account: issued by the AMM account
            // in USD, which is not its LPToken.
            assert_eq!(lp_token_pool_assets(&sb, &cur("USD"), &AMM_ACCT), Ok(None));
            // An ordinary issuer, and an issuer that does not exist.
            assert_eq!(lp_token_pool_assets(&sb, &cur("USD"), &GW), Ok(None));
            assert_eq!(lp_token_pool_assets(&sb, &lpt(), &[0x99; 20]), Ok(None));
        }
    }

    #[test]
    fn a_missing_amm_object_is_tecinternal() {
        let mut st = pool(&[], false);
        st.state_map.delete(&amm_key()).unwrap();
        let sb = Sandbox::new(&st);
        assert_eq!(lp_token_pool_assets(&sb, &lpt(), &AMM_ACCT), Err(TxResult::TecInternal));
        assert_eq!(check_lp_token_authorization(&sb, &BOB, &lpt(), &AMM_ACCT), TxResult::TecInternal);
    }

    /// LPTokenTransfer_test.cpp testRequireAuthPayment's three states of bob's
    /// EUR line, in both pool-asset positions so each requireAuth branch of
    /// `checkLPTokenAuthorization` rejects at least once.
    #[test]
    fn a_holder_needs_requireauth_for_both_pool_assets() {
        for eur_first in [false, true] {
            let mut st = pool(&[], eur_first);
            let check = |st: &LedgerState, who: &[u8; 20]| check_lp_token_authorization(&Sandbox::new(st), who, &lpt(), &AMM_ACCT);
            assert_eq!(check(&st, &BOB), TxResult::NoLine, "no EUR line");
            line(&mut st, &BOB, &GW2, cur("EUR"), "0", 0);
            assert_eq!(check(&st, &BOB), TxResult::NoAuth, "an unauthorized EUR line");
            line(&mut st, &BOB, &GW2, cur("EUR"), "0", EUR_AUTH);
            assert_eq!(check(&st, &BOB), TxResult::Success, "authorized");
            assert_eq!(check(&st, &ALICE), TxResult::Success);
            // The pool-asset issuers pass for their own asset; gw needs EUR.
            assert_eq!(check(&st, &GW2), TxResult::Success);
            assert_eq!(check(&st, &GW), TxResult::NoLine);
            // Without lsfRequireAuth nobody needs a line.
            root(&mut st, &GW2, 0, json!({}));
            assert_eq!(check(&st, &CAROL), TxResult::Success);
        }
    }

    /// testRequireAuthPoolAssetStep's direct calls: gw has no EUR line, so it
    /// fails only for the LPToken, never for the AMM account's USD.
    #[test]
    fn a_pool_asset_issue_of_the_amm_account_is_not_gated() {
        let st = pool(&[], false);
        let sb = Sandbox::new(&st);
        assert_eq!(check_lp_token_authorization(&sb, &GW, &cur("USD"), &AMM_ACCT), TxResult::Success);
        assert_eq!(check_lp_token_authorization(&sb, &GW, &lpt(), &AMM_ACCT), TxResult::NoLine);
    }

    /// testRequireAuthMissingIssuer: either issuer erased fails closed with
    /// tecNO_ISSUER, though bob is authorized for EUR and USD asks nothing.
    #[test]
    fn a_missing_pool_asset_issuer_fails_closed() {
        let mut st = pool(&[], false);
        line(&mut st, &BOB, &GW2, cur("EUR"), "0", EUR_AUTH);
        assert_eq!(check_lp_token_authorization(&Sandbox::new(&st), &BOB, &lpt(), &AMM_ACCT), TxResult::Success);
        for issuer in [GW, GW2] {
            let mut gone = st.clone();
            gone.state_map.delete(&keylet::account_root_key(&issuer)).unwrap();
            assert_eq!(check_lp_token_authorization(&Sandbox::new(&gone), &BOB, &lpt(), &AMM_ACCT), TxResult::NoIssuer);
        }
    }

    /// An XRP pool asset asks nothing; the IOU side still does.
    #[test]
    fn an_xrp_pool_asset_needs_no_authorization() {
        let st = pool(&[], false);
        let sb = Sandbox::new(&st);
        let pool = (HeldAsset::Xrp, eur_h());
        assert_eq!(check_pool_authorization(&sb, &BOB, &pool), TxResult::NoLine);
        assert_eq!(check_pool_authorization(&sb, &ALICE, &pool), TxResult::Success);
        assert_eq!(check_pool_authorization(&sb, &BOB, &(HeldAsset::Xrp, usd_h())), TxResult::Success);
    }
}
