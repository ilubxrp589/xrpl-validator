//! AMM (Automated Market Maker) transaction types.
//!
//! AMMCreate, AMMDeposit, AMMWithdraw, AMMVote, AMMBid, AMMDelete.
//! XRPL's native AMM allows liquidity provision for any token pair.
//!
//! # DEAD CODE WARNING
//!
//! This module is **not called** by the live validator. Production transaction
//! application is delegated to rippled's C++ engine via FFI — see
//! `crates/xrpl-ffi/src/lib.rs` and `crates/xrpl-node/src/ffi_engine.rs`.
//!
//! This code is retained as a reference implementation / learning artifact.
//! Tests in this module prove the code works in isolation; they do NOT prove
//! the validator is correct.
//!
//! If you are adding a new amendment or tx type: add it to the FFI path,
//! not here. See `ffi/ARCHITECTURE.md` for the architectural decision record.

use crate::ledger::keylet;
use crate::ledger::sandbox::Sandbox;
use crate::ledger::transactor::{Transactor, TxFields, TxResult};

/// Compute a deterministic key for an AMM instance.
/// AMM key = SHA512Half(0x0041 || issue1_currency(20) || issue1_issuer(20) || issue2_currency(20) || issue2_issuer(20))
/// For XRP, issuer is all zeros and currency is all zeros.
fn amm_key(tx: &TxFields) -> Option<[u8; 32]> {
    // AlphaNet: a pool of two assets may be there once for each kind of curve.
    if let Some(curve) = tx.fields.get("CurveType").and_then(|c| c.as_u64()).filter(|c| *c != 0) {
        return crate::tx::alphanet::pools::key_of(tx, curve as u32).map(|k| k.0);
    }
    let asset1 = tx.fields.get("Asset")?;
    let asset2 = tx.fields.get("Asset2")?;
    if has_token(tx) {
        return crate::tx::alphanet::pools::key_of(tx, 0).map(|k| k.0);
    }
    // rippled keylet::amm orders the issues and serializes account-first —
    // delegate to the verified keylet implementation.
    let mut b1 = Vec::with_capacity(40);
    encode_asset_to_buf(&mut b1, asset1);
    let mut b2 = Vec::with_capacity(40);
    encode_asset_to_buf(&mut b2, asset2);
    let (c1, i1): ([u8; 20], [u8; 20]) =
        (b1[..20].try_into().ok()?, b1[20..40].try_into().ok()?);
    let (c2, i2): ([u8; 20], [u8; 20]) =
        (b2[..20].try_into().ok()?, b2[20..40].try_into().ok()?);
    Some(crate::ledger::keylet::amm_key(&c1, &i1, &c2, &i2).0)
}

fn encode_asset_to_buf(buf: &mut Vec<u8>, asset: &serde_json::Value) {
    if asset.is_object() {
        // IOU: currency(20 bytes) + issuer(20 bytes)
        let currency_str = asset.get("currency").and_then(|c| c.as_str()).unwrap_or("");
        let issuer_str = asset.get("issuer").and_then(|i| i.as_str()).unwrap_or("");

        // XRP asset is encoded even inside an object as all zeros (the currency
        // code "XRP" is the zero currency, NOT the ASCII bytes X/R/P). Mainnet
        // sends XRP as {"currency":"XRP"} with no issuer.
        if currency_str == "XRP" && issuer_str.is_empty() {
            buf.extend_from_slice(&[0u8; 40]);
            return;
        }

        buf.extend_from_slice(&crate::tx::offer::currency20(currency_str).unwrap_or_default());

        // Issuer: hex (internal) OR base58 classic address (mainnet JSON).
        let mut issuer = [0u8; 20];
        if let Ok(bytes) = hex::decode(issuer_str) {
            if bytes.len() == 20 { issuer.copy_from_slice(&bytes); }
        } else if let Ok(id) = xrpl_core::types::AccountId::from_address(issuer_str) {
            issuer = id.0;
        }
        buf.extend_from_slice(&issuer);
    } else {
        // XRP: 20 zero bytes (currency) + 20 zero bytes (issuer)
        buf.extend_from_slice(&[0u8; 40]);
    }
}

/// Whether a transaction names a token where tokens do not trade (`checkExtraFeatures`).
fn token_but_no_trade(tx: &TxFields, rules: &Sandbox) -> bool {
    let token = |f: &str| tx.fields[f].get("mpt_issuance_id").is_some();
    ["Asset", "Asset2", "Amount", "Amount2"].into_iter().any(token) && !crate::flow::tokens::enabled(rules)
}

/// Whether one of the pool's two assets is a token (`MPTokensV2`).
fn has_token(tx: &TxFields) -> bool {
    ["Asset", "Asset2"].iter().any(|f| tx.fields[*f].get("mpt_issuance_id").is_some())
}

fn read_amm_key_from_fields(tx: &TxFields) -> Option<xrpl_core::types::Hash256> {
    let key_bytes = amm_key(tx)?;
    Some(xrpl_core::types::Hash256(key_bytes))
}

/// For AMMDeposit/Withdraw/Vote/Bid/Delete — read the AMM key from Asset+Asset2
/// An `Asset`/`Asset2` field ({"currency"[, "issuer"]}) as a walk leg: XRP
/// when it names XRP, else the 160-bit currency with its issuer.
fn asset_leg(v: &serde_json::Value) -> Option<crate::tx::offer::Leg> {
    let cur = v.get("currency").and_then(|c| c.as_str())?;
    if cur == "XRP" && v.get("issuer").is_none() {
        return Some(crate::tx::offer::Leg { xrp: true, cur: [0u8; 20], issuer: [0u8; 20] });
    }
    let issuer_s = v.get("issuer").and_then(|i| i.as_str())?;
    let issuer = crate::tx::offer::decode20(issuer_s)?;
    Some(crate::tx::offer::Leg { xrp: false, cur: asset_currency20(v), issuer })
}

/// Whether an amount is of these tokens (`STAmount::asset()`).
fn same_asset(amount: &serde_json::Value, leg: &crate::tx::offer::Leg) -> bool {
    crate::tx::offer::leg_of(amount).is_some_and(|l| !l.xrp && l.cur == leg.cur && l.issuer == leg.issuer)
}

fn amm_key_from_asset_fields(tx: &TxFields) -> Option<xrpl_core::types::Hash256> {
    read_amm_key_from_fields(tx)
}

// ─── AMMCreate ───

pub struct AMMCreateTransactor;

impl Transactor for AMMCreateTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "AMMCreate" { return TxResult::Malformed; }
        if tx.fee_missing() { return TxResult::BadFee; }
        if tx.fields.get("Amount").is_none() || tx.fields.get("Amount2").is_none() {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    /// With a token in the pool, only where tokens trade.
    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        if token_but_no_trade(tx, rules) { TxResult::Disabled } else { self.preflight(tx) }
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let curve = crate::tx::alphanet::pools::curve(tx, sandbox);
        if curve != 0 || crate::tx::alphanet::token_pools::ours(tx, curve) {
            return crate::tx::alphanet::pools::create_preclaim(tx, sandbox, curve);
        }
        use crate::tx::offer as ox;
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) { return TxResult::NoAccount; }
        // AMMCreate::preclaim, in rippled's order (AMMCreate.cpp:100-186).
        let (Some(a1), Some(a2)) = (tx.fields.get("Amount"), tx.fields.get("Amount2")) else {
            return TxResult::Malformed;
        };
        let (Some(l1), Some(l2)) = (ox::leg_of(a1), ox::leg_of(a2)) else {
            return TxResult::Malformed;
        };
        // 1. A pool for this pair already exists — tecDUPLICATE (:101-106).
        //    The probe hydrates the existing pool for AMMCreate exactly so
        //    this is decidable; absence (fresh pair) is the normal case.
        //    #106118993 D98E76D5 recreates XRP/USD rvYAfWj5 — mainnet says
        //    tecDUPLICATE where we answered tecNO_PERMISSION.
        let pool = keylet::amm_key(&l1.cur, &l1.issuer, &l2.cur, &l2.issuer);
        if sandbox.exists(&pool) {
            return TxResult::Duplicate;
        }
        // 2. requireAuth (the default Legacy check) on Amount then Amount2,
        //    checkFrozen on Amount then Amount2, then an issuer without
        //    lsfDefaultRipple is terNO_RIPPLE (:107-146) — all before the
        //    reserve and funds. #108008726 34C1C80B45F6: a PLX/BEEP create
        //    by an account whose BEEP line its issuer froze — mainnet
        //    tecFROZEN, we skipped the freeze check and called it
        //    tecUNFUNDED_AMM (frozen funds count as zero).
        for leg in [&l1, &l2] {
            if let Some(t) = ox::require_auth_ter(sandbox, leg, &tx.account, false) {
                if t != TxResult::Success { return t; }
            }
        }
        for leg in [&l1, &l2] {
            // `isFrozen` (RippleStateHelpers.cpp:136-138) reads the issuer's
            // lsfGlobalFreeze BEFORE its `issuer != account` branch: an issuer
            // pooling its own globally frozen IOU is tecFROZEN too.
            // `frozen_ter` passes the issuer outright, so test that here.
            if !leg.xrp
                && leg.issuer == tx.account
                && ox::json_at(sandbox, &keylet::account_root_key(&leg.issuer))
                    .is_some_and(|r| r["Flags"].as_u64().unwrap_or(0) & 0x0040_0000 != 0)
            {
                return TxResult::Frozen;
            }
            if let Some(t) = ox::frozen_ter(sandbox, leg, &tx.account) {
                if t != TxResult::Success { return t; }
            }
        }
        const LSF_DEFAULT_RIPPLE: u64 = 0x0080_0000;
        if [&l1, &l2].iter().any(|leg| {
            !leg.xrp
                && ox::json_at(sandbox, &keylet::account_root_key(&leg.issuer))
                    .is_some_and(|r| r["Flags"].as_u64().unwrap_or(0) & LSF_DEFAULT_RIPPLE == 0)
        }) {
            return TxResult::NoRipple;
        }
        let Some(acct) = ox::json_at(sandbox, &acct_key) else {
            return TxResult::NoAccount;
        };
        let bal: u128 =
            acct["Balance"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
        // 3. The creator must clear the reserve WITH the LPToken line it is
        //    about to open: xrpLiquid(account, +1) ≤ 0 is
        //    tecINSUF_RESERVE_LINE (:150-157). Preclaim runs pre-fee, which
        //    IS rippled's view of it.
        let liquid = bal
            .saturating_sub(crate::tx::sponsor::reserve(sandbox, &acct, 1, 0) as u128);
        if liquid == 0 {
            return TxResult::InsufReserveLine;
        }
        // 4. Funds (:159-175): the XRP side against that same liquid; an IOU
        //    side via accountFunds under ZeroIfFrozen — offer::available's
        //    exact semantics (ZeroIfUnauthorized is not modeled; require-auth
        //    issuers do not appear on the corpora). Falling short is
        //    tecUNFUNDED_AMM. #106071927 3CCED155: a DRGN/BURN create whose
        //    creator cannot fund a side — we built the whole pool, 10
        //    mutations against mainnet's fee.
        for (v, leg) in [(a1, &l1), (a2, &l2)] {
            let Some(amt) = keylet::amount_mant_exp(v) else { continue };
            if amt.0 == 0 {
                continue;
            }
            let short = if leg.xrp {
                liquid < ox::me_rescale(amt, 0, false)
            } else {
                ox::me_cmp(ox::available(sandbox, &tx.account, leg), amt).is_lt()
            };
            if short {
                return TxResult::UnfundedAmm;
            }
        }
        // 5. Neither side may itself be an LP token: an issuer whose
        //    AccountRoot carries AMMID refuses with tecAMM_INVALID_TOKENS
        //    (:177-186). Only a READABLE issuer condemns (collect_issuers
        //    hydrates every named issuer).
        for leg in [&l1, &l2] {
            if leg.xrp {
                continue;
            }
            if ox::json_at(sandbox, &keylet::account_root_key(&leg.issuer))
                .map(|r| r.get("AMMID").is_some())
                .unwrap_or(false)
            {
                return TxResult::AmmInvalidTokens;
            }
        }
        // 6. G18 — under SingleAssetVault (AMMCreate.cpp:188-193): when none
        //    of the pool account's 256 candidate addresses is free the create
        //    is terADDRESS_COLLISION here, a retry, instead of doApply's
        //    tecDUPLICATE. The other half of that block (:194-211,
        //    tecWRONG_ASSET for an MPT issued by a pseudo-account — a vault
        //    share) needs an MPT pool asset, which `checkExtraFeatures`
        //    (:45-47) refuses without MPTokensV2; this engine has no MPT pools.
        if crate::ledger::amendments::enabled(sandbox, crate::ledger::amendments::SINGLE_ASSET_VAULT)
            && crate::tx::misc::pseudo_account_address(sandbox, &pool).is_none()
        {
            return TxResult::AddressCollision;
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let curve = crate::tx::alphanet::pools::curve(tx, sandbox);
        if curve != 0 || crate::tx::alphanet::token_pools::ours(tx, curve) {
            return crate::tx::alphanet::pools::create(tx, sandbox, curve);
        }
        // Compute AMM key from the asset pair
        // AMMCreate uses Amount/Amount2, but the AMM object key uses Asset/Asset2
        // We derive asset info from the Amount fields
        let amount1 = &tx.fields["Amount"];
        let amount2 = &tx.fields["Amount2"];

        // Build asset pair for key computation
        let asset1 = if amount1.is_string() {
            serde_json::json!({"currency": "XRP"})
        } else {
            serde_json::json!({
                "currency": amount1.get("currency").unwrap_or(&serde_json::Value::Null),
                "issuer": amount1.get("issuer").unwrap_or(&serde_json::Value::Null),
            })
        };
        let asset2 = if amount2.is_string() {
            serde_json::json!({"currency": "XRP"})
        } else {
            serde_json::json!({
                "currency": amount2.get("currency").unwrap_or(&serde_json::Value::Null),
                "issuer": amount2.get("issuer").unwrap_or(&serde_json::Value::Null),
            })
        };

        // Compute AMM key (rippled keylet::amm: ordered issues, account-first)
        let mut b1 = Vec::with_capacity(40);
        encode_asset_to_buf(&mut b1, &asset1);
        let mut b2 = Vec::with_capacity(40);
        encode_asset_to_buf(&mut b2, &asset2);
        let (Ok(c1), Ok(i1), Ok(c2), Ok(i2)) = (
            <[u8; 20]>::try_from(&b1[..20]),
            <[u8; 20]>::try_from(&b1[20..40]),
            <[u8; 20]>::try_from(&b2[..20]),
            <[u8; 20]>::try_from(&b2[20..40]),
        ) else {
            return TxResult::Malformed;
        };
        let amm_hash = crate::ledger::keylet::amm_key(&c1, &i1, &c2, &i2);

        // rippled orders the pool pair (std::minmax on Issue — currency,
        // then issuer): the OBJECT's Asset/Asset2 carry the sorted pair just
        // like the keylet input does, regardless of the tx's Amount/Amount2
        // order. #106674486: ours were swapped with everything else already
        // byte-equal.
        let (asset1, asset2) =
            if (&c1, &i1) <= (&c2, &i2) { (asset1, asset2) } else { (asset2, asset1) };

        // Bug 4: Check for duplicate AMM
        if sandbox.exists(&amm_hash) {
            return TxResult::NoPermission;
        }

        use crate::tx::offer as ox;
        // The AMM operating account is derived ripesha-style from the PARENT
        // ledger hash and the AMM keylet (rippled `pseudoAccountAddress`):
        // attempt 0 — mainnet-verified against #105666951 (rNgZoYRTk…) —
        // unless an account already sits there, then the next free of 256.
        // With none free `createPseudoAccount` is tecDUPLICATE
        // (AccountRootHelpers.cpp:563-567, returned by AMMCreate's
        // applyCreate); under SingleAssetVault preclaim caught it first.
        // `createPseudoAccount(view, ammKeylet.key, sfAMMID)` (AMMCreate.cpp
        // applyCreate): lsfDisableMaster | lsfDepositAuth | lsfDefaultRipple,
        // Sequence = the ledger being built (view.seq(), parent + 1) until
        // SingleAssetVault or LendingProtocol makes it 0
        // (AccountRootHelpers.cpp:581-589; devnet #5488138 77C8DE46, Finding
        // 350 — mainnet has neither yet). The one function Vault and
        // LoanBroker share.
        let amm_acct = match crate::tx::misc::create_pseudo_account(sandbox, &amm_hash, crate::tx::misc::PseudoOwner::Amm) {
            Ok(account) => account,
            Err(ter) => return ter,
        };
        crate::tx::alphanet::pools::shares_may_lock(sandbox, &amm_acct);

        // Mint the creator's LP tokens: `ammLPTokens` = sqrt(Amount * Amount2),
        // XRP counted in DROPS. This was a hardcoded 1e7 placeholder, which
        // every later deposit and withdrawal on the pool then inherited — 23 of
        // the 83 value divergences at gate 46, and the largest by magnitude
        // (#105666951 minted 10000000 against mainnet's 31622.77660168379).
        let lpt = keylet::amm_lpt_currency(&c1, &c2);
        let lp_leg = crate::tx::offer::Leg { xrp: false, cur: lpt, issuer: amm_acct };
        let minted: crate::tx::offer::Me =
            match (keylet::amount_mant_exp(amount1), keylet::amount_mant_exp(amount2)) {
                (Some(a), Some(b)) => crate::tx::amm_swap::amm_lp_tokens(a, b),
                _ => (0, 0),
            };

        // Create AMM ledger entry. rippled dirLinks the AMM object into the
        // AMM account's own owner directory (AMMCreate.cpp:263, no reserve /
        // OwnerCount) and the object carries the resulting OwnerNode plus an
        // explicit zero Flags — #106674486's gate counted exactly those 14
        // missing bytes and the absent directory entry.
        let amm_owner_node = crate::ledger::directory::owner_dir_insert(sandbox, &amm_acct, &amm_hash);
        let amm_obj = serde_json::json!({
            "LedgerEntryType": "AMM",
            "Flags": 0,
            "Account": hex::encode(amm_acct),
            "OwnerNode": format!("{amm_owner_node:x}"),
            "Asset": asset1,
            "Asset2": asset2,
            "LPTokenBalance": {
                "currency": hex::encode_upper(lpt),
                "issuer": hex::encode(amm_acct),
                "value": ox::me_to_value_string(minted),
            },
            "TradingFee": tx.fields.get("TradingFee").and_then(|f| f.as_u64()).unwrap_or(0),
            "AuctionSlot": {},
            "VoteSlots": [],
        });
        sandbox.write(amm_hash, serde_json::to_vec(&amm_obj).unwrap());

        // rippled AMMCreate.cpp:260 initializes the fee, auction slot and
        // vote slots on the freshly created object; the placeholders above
        // were all a created AMM ever got until 2026-08-31 (live shadow
        // #106674486: ours 205B vs canonical 333B — the missing 128 bytes
        // ARE the AuctionSlot + VoteEntry). The helper already carried the
        // faithful port for the deposit-revival path.
        let tfee = tx.fields.get("TradingFee").and_then(|f| f.as_u64()).unwrap_or(0) as u16;
        initialize_fee_auction_vote(sandbox, &amm_hash, &tx.account, tfee, &lp_leg);

        // Finding 419 (#107572028 AC9F1F115224): rippled's applyCreate links the AMM object into the AMM
        // account's directory, sends the creator its LP tokens, then Amount, then Amount2 (AMMCreate.cpp).
        // The order decides the pages when the lines share a directory: an issuer pooling its own tokens
        // files all three in its own, and at a page's last slot the LP line must be the one that takes it.
        ox::move_leg(sandbox, &amm_acct, &tx.account, &lp_leg, minted);
        // Fund the pool: both amounts creator → AMM account (XRP moves the
        // Balance, IOUs create the AMM's trust lines + directory entries).
        for v in [amount1, amount2] {
            if let (Some(leg), Some(amt)) = (ox::leg_of(v), keylet::amount_mant_exp(v)) {
                if amt.0 > 0 {
                    // Finding 475: `accountSend` of more XRP than there is; preclaim saw it before the fee.
                    if leg.xrp && !ox::json_at(sandbox, &keylet::account_root_key(&tx.account))
                        .and_then(|a| a["Balance"].as_str()?.parse::<u128>().ok())
                        .is_some_and(|has| ox::me_cmp((has, 0), amt).is_ge())
                    {
                        return TxResult::TecFailedProcessing;
                    }
                    ox::move_leg(sandbox, &tx.account, &amm_acct, &leg, amt);
                    // rippled AMMCreate sendAndTrustSet: every non-XRP asset
                    // line of the pool is stamped lsfAMMNode (AMMCreate.cpp:
                    // 288-300). The LP-token line is NOT stamped — the live
                    // shadow's #106674486 gate showed both asset lines a bit
                    // short (0x00010000 vs 0x01010000) and the LP line clean.
                    if !leg.xrp {
                        let lk = keylet::ripple_state_key(&amm_acct, &leg.issuer, &leg.cur);
                        if let Some(mut line) = ox::json_at(sandbox, &lk) {
                            let f = line["Flags"].as_u64().unwrap_or(0) | 0x0100_0000;
                            line["Flags"] = serde_json::json!(f);
                            ox::put_json(sandbox, lk, &line);
                        }
                    }
                }
            }
        }

        TxResult::Success
    }
}

/// 20-byte currency from an Asset spec (`{"currency": "XRP" | ISO | hex40}`).
fn asset_currency20(v: &serde_json::Value) -> [u8; 20] {
    v.get("currency").and_then(|x| x.as_str()).and_then(crate::tx::offer::currency20).unwrap_or_default()
}

/// rippled answers a missing AMM pool with terNO_AMM, a retry (AMMDeposit.cpp:186, AMMWithdraw.cpp:192,
/// AMMVote.cpp:65, AMMBid.cpp:111, AMMClawback.cpp:116).
/// - We give that answer only on a complete state: the native shadow's mirror
///   (`LedgerState::complete`).
/// - On a partial pre-state (the probe's), a pool that reads as missing may just not be loaded, so
///   each site keeps its older answer, `partial`.
fn missing_pool(sandbox: &Sandbox, partial: TxResult) -> TxResult {
    if sandbox.base().complete {
        TxResult::NoAmm
    } else {
        partial
    }
}

/// Resolve the AMM object key, its operating account, and the LP-token leg
/// (0x03-currency issued by the AMM account) for a Deposit/Withdraw.
fn amm_ctx(
    tx: &TxFields,
    sandbox: &Sandbox,
) -> Option<(xrpl_core::types::Hash256, [u8; 20], crate::tx::offer::Leg)> {
    let key = amm_key_from_asset_fields(tx)?;
    let obj: serde_json::Value = serde_json::from_slice(&sandbox.read(&key)?).ok()?;
    let acct_hex = obj.get("Account").and_then(|v| v.as_str())?;
    let acct_b = hex::decode(acct_hex).ok()?;
    let acct = <[u8; 20]>::try_from(acct_b.as_slice()).ok()?;
    let cur_a = asset_currency20(tx.fields.get("Asset")?);
    let cur_b = asset_currency20(tx.fields.get("Asset2")?);
    let mut lpt = keylet::amm_lpt_currency(&cur_a, &cur_b);
    if obj.get("CurveType").is_some() || has_token(tx) {
        // AlphaNet: a pool with another curve, or with a token in it, has a token of its own.
        lpt = obj.get("LPTokenBalance").and_then(crate::tx::offer::amount_currency20)?;
    }
    Some((key, acct, crate::tx::offer::Leg { xrp: false, cur: lpt, issuer: acct }))
}

/// fixAMMv1_1 `verifyAndAdjustLPTokenBalance` (AMMUtils.cpp), run by
/// AMMWithdraw before anything is sized: the last LP's trust line and the
/// AMM's LPTokenBalance drift apart by rounding dust over the pool's life,
/// so when the withdrawer is the ONLY liquidity provider — no other
/// account holds an LPToken line in the AMM account's owner directory
/// (`isOnlyLiquidityProvider`) — the object's LPTokenBalance is snapped to
/// the LP's line balance, provided the two are within 1e-3 relative
/// distance (`withinRelativeDistance`, else tecAMM_INVALID_TOKENS).
///
/// #106696868 DFC7A0F4 (finding 63, tfTwoAsset by the sole LP): the line
/// held 507670.4691518975 against an object balance of 507670.469151897.
/// Sized from the object, every step — tokens UP, adjustLPTokens, SCRATCH
/// DOWN — lands one ulp off (…392 for …394 tokens, …620 for …619
/// SCRATCH) and the object and line end 5 ulps apart (…578 / …583);
/// snapped first, both end at mainnet's …581.
pub(crate) fn verify_and_adjust_lp_token_balance(
    sandbox: &mut Sandbox,
    amm_key: &xrpl_core::types::Hash256,
    amm_acct: &[u8; 20],
    lp: &[u8; 20],
    lp_leg: &crate::tx::offer::Leg,
    lp_tokens: crate::tx::offer::Me,
) -> Result<(), TxResult> {
    use crate::tx::offer as ox;
    // isOnlyLiquidityProvider: any LPToken line in the AMM's owner
    // directory whose other party is not this LP is another LP.
    let dir_root = keylet::owner_dir_key(amm_acct);
    let mut page_key = dir_root;
    let lp_cur = hex::encode_upper(lp_leg.cur);
    loop {
        let Some(page) = ox::json_at(sandbox, &page_key) else { break };
        for idx in page.get("Indexes").and_then(|v| v.as_array()).into_iter().flatten() {
            let Some(k) = idx
                .as_str()
                .and_then(|s| hex::decode(s).ok())
                .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
            else {
                continue;
            };
            let Some(obj) = ox::json_at(sandbox, &xrpl_core::types::Hash256(k)) else { continue };
            if obj["LedgerEntryType"].as_str() != Some("RippleState") {
                continue;
            }
            if !obj["LowLimit"]["currency"].as_str().unwrap_or("").eq_ignore_ascii_case(&lp_cur) {
                continue;
            }
            let low = obj["LowLimit"]["issuer"].as_str().and_then(ox::decode20);
            let high = obj["HighLimit"]["issuer"].as_str().and_then(ox::decode20);
            if low != Some(*lp) && high != Some(*lp) {
                return Ok(()); // another LP holds LPTokens: no snap
            }
        }
        let next = page
            .get("IndexNext")
            .and_then(|v| v.as_u64().or_else(|| v.as_str().and_then(|s| u64::from_str_radix(s, 16).ok())))
            .unwrap_or(0);
        if next == 0 {
            break;
        }
        page_key = keylet::dir_page_key(&dir_root, next);
    }
    let Some(mut obj) = ox::json_at(sandbox, amm_key) else { return Ok(()) };
    let Some(cur) = obj["LPTokenBalance"]["value"]
        .as_str()
        .and_then(|v| keylet::amount_mant_exp(&serde_json::Value::String(v.to_string())))
    else {
        return Ok(());
    };
    if ox::me_cmp(cur, lp_tokens).is_eq() {
        return Ok(());
    }
    // withinRelativeDistance: (max - min) / max < 1e-3
    let (lo, hi) = if ox::me_cmp(cur, lp_tokens).is_lt() { (cur, lp_tokens) } else { (lp_tokens, cur) };
    let ratio = ox::st_divide(ox::me_sub(hi, lo), hi, false);
    if !ox::me_cmp(ratio, (1_000_000_000_000_000, -18)).is_lt() {
        return Err(TxResult::AmmInvalidTokens);
    }
    if std::env::var("DX_AMMWD").is_ok() {
        eprintln!("DX_AMMWD only-LP snap: LPTokenBalance {cur:?} -> line {lp_tokens:?}");
    }
    obj["LPTokenBalance"]["value"] = serde_json::Value::String(ox::me_to_value_string(lp_tokens));
    ox::put_json(sandbox, *amm_key, &obj);
    Ok(())
}

/// Adjust the AMM object's LPTokenBalance value (magnitude only — parity
/// compares keys; the oracle corrects the number downstream).
fn bump_lp_balance(
    sandbox: &mut Sandbox,
    amm_key: &xrpl_core::types::Hash256,
    delta: crate::tx::offer::Me,
    add: bool,
) {
    use crate::tx::offer as ox;
    let Some(mut obj) = ox::json_at(sandbox, amm_key) else { return };
    let cur = obj["LPTokenBalance"]
        .as_object()
        .and_then(|o| o.get("value"))
        .and_then(|v| v.as_str())
        .and_then(|s| keylet::amount_mant_exp(&serde_json::Value::String(s.to_string())))
        .unwrap_or((0, 0));
    // Finding 478: and it is `STAmount`'s own operator, whose last digit at a power of ten is not the exact difference's.
    let (neg, mag) = ox::stamount_signed_add(false, cur, !add, delta);
    // Finding 36 (#106644320 749D3E45, tfTwoAsset deposit): the minted LP
    // amount was already byte-exact (receipts: minted 251769204.3826585 ==
    // truth to all 16 digits) — the divergence is THE ADD: the exact sum
    // 279228264.81815046 must 16-digit-round NEAREST (truth keeps …1505;
    // both the old exact-string path and a downward round give …1504).
    // Number's plain addition semantics — half-even on the shed remainder.
    // F84 — the burn is the same Number subtraction: nearest on BOTH sides.
    // #106702692 6F7C52C0 (tfWithdrawAll): 29320.99190061032 − 993.427226328693
    // = 28327.564674281627 → mainnet 28327.56467428163, ours truncated …62.
    let sign = if neg && mag.0 > 0 { "-" } else { "" };
    obj["LPTokenBalance"]["value"] =
        serde_json::Value::String(format!("{}{}", sign, ox::me_to_value_string(mag)));
    ox::put_json(sandbox, *amm_key, &obj);
}


use crate::tx::offer as ox;

/// rippled `multiply(balance, frac, rm)` — the exact product rounded to 16
/// significant digits in ONE direction (`Number::upward` / `downward`), as
/// opposed to `st_multiply`'s half-even. XRP is integral, so it rounds to whole
/// drops instead.
/// Is the amendment with this 64-hex feature id active in THIS state? Read
/// straight off the Amendments singleton, so every world — probe hydration,
/// full-state replay, the live mirror — answers for its own era. The census
/// taught the need: #105880685 (pre-fixAMMv1_3) demands the legacy withdraw
/// fraction while #106629215 (post) demands the ceil; rippled's own code
/// splits on rules().enabled(fixAMMv1_3).
#[allow(dead_code)] // first amendment-reading helper; gates will want it
fn amendment_enabled(sandbox: &Sandbox, id_hex: &str) -> bool {
    ox::json_at(sandbox, &keylet::amendments_key())
        .and_then(|o| o.get("Amendments").cloned())
        .and_then(|a| a.as_array().cloned())
        .map(|a| a.iter().any(|v| v.as_str().is_some_and(|s| s.eq_ignore_ascii_case(id_hex))))
        .unwrap_or(false)
}

#[allow(dead_code)]
const FIX_AMM_V1_3: &str = "7CA70A7674A26FA517412858659EBC7EDEEF7D2D608824464E6FDEFD06854E14";
/// fixAMMClawbackRounding — mainnet since 2026-01-27: AMMClawback rounds like
/// AMMWithdraw (getRoundedLPTokens / getRoundedAsset) and snaps the last LP.
const FIX_AMM_CLAWBACK_ROUNDING: &str = "5E9586DB3D765B4C5794658FB6BB385071E9838DF4016027E6E26820C8526724";


/// `multiply(amount, frac, rm)`: an amount, so below the smallest one it is nothing (finding 487). One beyond the largest is the caller's to refuse.
fn mul_directed(a: ox::Me, b: ox::Me, up: bool, xrp: bool) -> ox::Me {
    let product = mul_directed_any(a, b, up, xrp);
    if !xrp && ox::norm16(product).1 < -96 { (0, 0) } else { product }
}

fn mul_directed_any(a: ox::Me, b: ox::Me, up: bool, xrp: bool) -> ox::Me {
    if a.0 == 0 || b.0 == 0 {
        return (0, 0);
    }
    if crate::tx::number::mantissa_scale() != crate::tx::number::MantissaScale::Small {
        // Large330: `multiply(amount, frac, rm)` as written (AMMHelpers.cpp:
        // 292-298) — the Number product under `rm`, then `toSTAmount` under
        // the same guard (drops through `operator rep()`, an IOU's nineteen
        // digits to sixteen).
        use crate::tx::amm_swap::{n_mul, to_amount, Rnd};
        let rm = if up { Rnd::Up } else { Rnd::Down };
        let product = n_mul(a, b, rm);
        // More drops than an int64 holds stay too many, for the caller to refuse (finding 469), and do not become none.
        if xrp && crate::tx::amm_swap::n_cmp(product, (i64::MAX as u128, 0)).is_gt() {
            return (i64::MAX as u128, 0);
        }
        return to_amount(product, xrp, rm);
    }
    let (am, ae) = ox::norm16(a);
    let (bm, be) = ox::norm16(b);
    // Both mantissas are < 1e16, so the product is < 1e32 and fits a u128.
    let prod = am * bm;
    let e = ae + be;
    if xrp {
        if e >= 0 {
            return (prod.saturating_mul(10u128.saturating_pow(e.min(38) as u32)), 0);
        }
        let d = 10u128.saturating_pow(((-e).min(38)) as u32);
        let (q, r) = (prod / d, prod % d);
        return (if up && r != 0 { q + 1 } else { q }, 0);
    }
    let mut k = 0u32;
    let mut t = prod;
    while t >= 10_000_000_000_000_000 {
        t /= 10;
        k += 1;
    }
    let d = 10u128.pow(k);
    let (q, r) = (prod / d, prod % d);
    let m = if up && r != 0 { q + 1 } else { q };
    ox::norm16((m, e + k as i32))
}

/// rippled `adjustLPTokens(lptAMMBalance, lpTokens, IsDeposit::Yes)` —
/// `(lptAMMBalance + lpTokens) - lptAMMBalance` with rounding forced DOWNWARD,
/// which quantises the token count to what is actually representable once it
/// joins the pool balance (AMMHelpers.cpp:173-184).
/// `adjustLPTokens` — see `amm_swap::adjust_lp_tokens`. rippled forces
/// DOWNWARD on both steps (`SaveNumberRoundMode`); this used to route through
/// `stamount_signed_add`, which is half-even, and so could land a ulp high.
fn adjust_lp_tokens(lpt_balance: ox::Me, tokens: ox::Me) -> ox::Me {
    crate::tx::amm_swap::adjust_lp_tokens(lpt_balance, tokens, true)
}

/// rippled `AMMDeposit::equalDepositLimit` (AMMDeposit.cpp:721-787), the
/// tfTwoAsset path. Both Amount and Amount2 are MAXIMA, not the amounts
/// deposited: the pool ratio decides one side from the other.
///
///   frac      = amount / amountBalance                      (Number, 16 digits)
///   tokensAdj = adjustLPTokens(lpt, multiply(lpt, frac, DOWNWARD))
///   frac      = tokensAdj / lpt                             (adjustFracByTokens)
///   amt2Dep   = multiply(amount2Balance, frac, UPWARD)
///   if amt2Dep <= amount2      -> deposit (amount, amt2Dep)
///   ...otherwise repeat led by amount2, and if THAT overshoots amount too,
///   the transaction fails with tecAMM_FAILED.
///
/// The rounding directions are not incidental — LP tokens minimize on deposit
/// and assets maximize, "to ensure AMM invariant sqrt(poolAsset1 * poolAsset2)
/// >= LPTokensBalance" (AMMHelpers.h:651-668). Nor is the 16-digit
/// quantisation of `frac` itself: `Number` IS a 16-digit type, and computing
/// frac exactly instead lands #105869720 878CD973C64F exactly ON the boundary
/// and admits it. rippled needs 3.235503279094233 QQ1 where the transaction
/// offered 3.235503279094231 (2 ulp short), and 10000001 drops where it
/// offered 10000000 (1 drop short), so BOTH directions miss.
///
/// Returns the (Amount, Amount2, tokens) actually to be moved, or the
/// transaction's verdict: tecAMM_FAILED when neither direction fits, and —
/// finding 247 — tecAMM_INVALID_TOKENS the moment a lead direction rounds to
/// ZERO LP tokens (`tokensAdj == beast::zero` under fixAMMv1_3,
/// AMMDeposit.cpp:735-741 and :762-767), which is judged before that
/// direction's fit and ends the search. #106894782 ED009182D8E8: 7e-13 589
/// and 6e-13 PLX into the 589/PLX pool; fee-only either way, so a
/// result-code receipt.
fn equal_deposit_limit(
    amount_balance: ox::Me,
    amount2_balance: ox::Me,
    lpt_balance: ox::Me,
    amount: ox::Me,
    amount2: ox::Me,
    amount_xrp: bool,
    amount2_xrp: bool,
) -> Result<(ox::Me, ox::Me, ox::Me), TxResult> {
    if amount_balance.0 == 0 || amount2_balance.0 == 0 || lpt_balance.0 == 0 {
        return Err(TxResult::AmmFailed);
    }
    // Finding 469: tokens or an amount beyond all that there can be are thrown at once, before the other side is tried (tecAMM_FAILED).
    let led = |num: ox::Me, den: ox::Me, out_balance: ox::Me, out_xrp: bool|
     -> Result<(ox::Me, ox::Me), TxResult> {
        let frac = ox::st_divide(num, den, false);
        let tokens = mul_directed(lpt_balance, frac, false, false);
        let tokens = adjust_lp_tokens(lpt_balance, ox::as_stamount(tokens, false).map_err(|()| TxResult::AmmFailed)?);
        if tokens.0 == 0 {
            return Err(TxResult::AmmInvalidTokens);
        }
        let frac = ox::st_divide(tokens, lpt_balance, false);
        let out = ox::as_stamount(mul_directed(out_balance, frac, true, out_xrp), out_xrp).map_err(|()| TxResult::AmmFailed)?;
        Ok((out, tokens))
    };
    let (a2, t) = led(amount, amount_balance, amount2_balance, amount2_xrp)?;
    if ox::me_cmp(a2, amount2).is_le() {
        return Ok((amount, a2, t));
    }
    let (a1, t) = led(amount2, amount2_balance, amount_balance, amount_xrp)?;
    if ox::me_cmp(a1, amount).is_le() {
        return Ok((a1, amount2, t));
    }
    Err(TxResult::AmmFailed)
}

/// rippled `AMMWithdraw::equalWithdrawLimit` (AMMWithdraw.cpp:899), the
/// tfTwoAsset path — the MIRROR of `equal_deposit_limit`, and the rounding
/// mirrors with it:
///
///   frac      = amount / amountBalance
///   tokensAdj = adjustLPTokens(lpt, multiply(lpt, frac, UPWARD), IsDeposit::No)
///   frac      = tokensAdj / lpt
///   amt2Out   = multiply(amount2Balance, frac, DOWNWARD)
///   if amt2Out <= amount2   -> withdraw (amount, amt2Out)
///   else re-lead from amount2 and require the derived side to fit.
///
/// LP tokens round UP on a withdrawal and assets DOWN — the opposite of a
/// deposit, both directions chosen to hold `sqrt(a*b) >= LPTokensBalance`
/// (`getLPTokenRounding`/`getAssetRounding`, AMMHelpers.h:595-612).
#[allow(clippy::too_many_arguments)]
fn equal_withdraw_limit(
    amount_balance: ox::Me,
    amount2_balance: ox::Me,
    lpt_balance: ox::Me,
    amount: ox::Me,
    amount2: ox::Me,
    amount_xrp: bool,
    amount2_xrp: bool,
) -> Result<(ox::Me, ox::Me, ox::Me), TxResult> {
    if amount_balance.0 == 0 || amount2_balance.0 == 0 || lpt_balance.0 == 0 {
        return Err(TxResult::AmmFailed);
    }
    // Finding 473: tokens that round to none end it at once (tecAMM_INVALID_TOKENS); the other side is not tried.
    let led = |num: ox::Me, den: ox::Me, out_balance: ox::Me, out_xrp: bool|
     -> Result<(ox::Me, ox::Me), TxResult> {
        let frac = ox::st_divide(num, den, false);
        let tokens = crate::tx::amm_swap::adjust_lp_tokens(
            lpt_balance,
            mul_directed(lpt_balance, frac, true, false),
            false,
        );
        if tokens.0 == 0 {
            return Err(TxResult::AmmInvalidTokens);
        }
        let frac = ox::st_divide(tokens, lpt_balance, false);
        let out = mul_directed(out_balance, frac, false, out_xrp);
        if std::env::var("DX_AMMWD").is_ok() {
            eprintln!("DX_AMMWD led num={num:?} den={den:?} tokens={tokens:?} frac={frac:?} out={out:?} (out_balance={out_balance:?})");
        }
        Ok((out, tokens))
    };
    let (a2, t) = led(amount, amount_balance, amount2_balance, amount2_xrp)?;
    if ox::me_cmp(a2, amount2).is_le() {
        return Ok((amount, a2, t));
    }
    let (a1, t) = led(amount2, amount2_balance, amount_balance, amount_xrp)?;
    if ox::me_cmp(a1, amount).is_le() {
        return Ok((a1, amount2, t));
    }
    Err(TxResult::AmmFailed)
}

// ─── Campaign 16 (testnet, rippled 3.4.0): structural ports ───
//
// Findings 383-388. Each helper below is the rippled function it names,
// translated line for line: the same operation order, the same `Number`
// rounding modes, the same result codes in the same order, on the SIGNED
// `Number` port (`tx::number`). The unsigned `n_*` helpers of `amm_swap`
// clamp a negative intermediate to zero, which is exactly how finding 384
// died — `singleDepositEPrice`'s `c1` is negative in every binding case.
// fixAMMv1_3 is taken as enabled, as everywhere else in this file (mainnet
// and testnet both run it).

use crate::tx::number::{Number, NumberError, Rounding};

/// A `Number` throw inside AMMDeposit/AMMWithdraw `applyGuts` is caught as
/// `std::runtime_error` and answered tecAMM_FAILED (the fixCleanup3_4_0
/// arm; before it the exception escapes as tefEXCEPTION, which no ledger
/// records). Only degenerate inputs reach it.
fn nerr(_: NumberError) -> TxResult {
    TxResult::AmmFailed
}

/// `Number{STAmount}` of a non-negative engine amount (XRP counts in drops,
/// as `XRPAmount`'s conversion does).
fn num(m: ox::Me) -> Result<Number, NumberError> {
    Number::from_parts(false, m.0, m.1, Rounding::ToNearest)
}

/// `Number{rep}` of a small integer constant.
fn num_i(v: i64) -> Number {
    Number::new(v, 0, Rounding::ToNearest).unwrap_or(Number::ZERO)
}

/// The engine magnitude of a `Number` (callers have ruled out negatives).
///
/// The pair is the engine's 16-digit amount, so this is where a `Number`
/// becomes an STAmount (`IOUAmount::fromNumber`): its own fields at the
/// Small scale, a rounding to sixteen digits at Large330 — exact when the
/// value already passed `to_st_amount`.
fn me_of(n: Number) -> ox::Me {
    match n.iou_parts(Rounding::ToNearest) {
        Ok((false, m, e)) if m != 0 => (m as u128, e),
        _ => (0, 0),
    }
}

/// An asset amount back in the engine's shape: whole drops at exponent 0
/// for XRP (the Number is already integral, `to_st_amount`), else `me_of`.
fn me_amount(n: Number, xrp: bool) -> ox::Me {
    if !xrp {
        return me_of(n);
    }
    match n.to_drops(Rounding::ToNearest) {
        Ok(d) if d > 0 => (d as u128, 0),
        _ => (0, 0),
    }
}

/// `Number`'s ordering (`operator<`): sign, then exponent, then mantissa.
fn ncmp(a: Number, b: Number) -> std::cmp::Ordering {
    let sign = |n: Number| if n.is_zero() { 0 } else if n.negative { -1 } else { 1 };
    let (sa, sb) = (sign(a), sign(b));
    if sa != sb || sa == 0 {
        return sa.cmp(&sb);
    }
    let mag = (a.exponent, a.mantissa).cmp(&(b.exponent, b.mantissa));
    if sa > 0 { mag } else { mag.reverse() }
}

/// `getFee(tfee)` = `Number{tfee} / kAuctionSlotFeeScaleFactor` (AMMCore.h:88-92).
fn get_fee(tfee: u16) -> Result<Number, NumberError> {
    num_i(i64::from(tfee)).div(num_i(100_000), Rounding::ToNearest)
}

/// `feeMult(tfee)` = `1 - getFee(tfee)` (AMMCore.h:109-113).
fn fee_mult(tfee: u16) -> Result<Number, NumberError> {
    num_i(1).sub(get_fee(tfee)?, Rounding::ToNearest)
}

/// `feeMultHalf(tfee)` = `1 - getFee(tfee) / 2` (AMMCore.h:119-123).
fn fee_mult_half(tfee: u16) -> Result<Number, NumberError> {
    let r = Rounding::ToNearest;
    num_i(1).sub(get_fee(tfee)?.div(num_i(2), r)?, r)
}

/// `solveQuadraticEq(a, b, c)` = `(-b + root2(b * b - 4 * a * c)) / (2 * a)`
/// (AMMHelpers.cpp:269-273).
fn solve_quadratic_eq(a: Number, b: Number, c: Number) -> Result<Number, NumberError> {
    let r = Rounding::ToNearest;
    let disc = b.mul(b, r)?.sub(num_i(4).mul(a, r)?.mul(c, r)?, r)?;
    b.negated().add(disc.root2(r)?, r)?.div(num_i(2).mul(a, r)?, r)
}

/// `toSTAmount(asset, n, rm)` (AmountConversions.h:152-183): an IOU keeps the
/// `Number`; XRP becomes whole drops through `operator rep()` under `rm`.
///
/// At the Small scale an IOU's Number already has an STAmount's sixteen
/// digits. At Large330 `STAmount(asset, n)` rounds nineteen to sixteen under
/// the AMBIENT rounding mode — `toAmount` installs `rm` for integral assets
/// only (AmountConversions.h:155-157) — and both callers here sit inside a
/// guard of the same `rm` (`multiply`'s, AMMHelpers.cpp:292-298; the
/// Downward guard of `getRoundedAsset`), so `rm` it is.
fn to_st_amount(n: Number, rm: Rounding, xrp: bool) -> Result<Number, NumberError> {
    if xrp {
        // Finding 470: past 1e17 drops STAmount's constructor throws, as an int64 does past its own end.
        let drops = n.to_drops(rm)?;
        if drops > 100_000_000_000_000_000 {
            return Err(NumberError::Overflow);
        }
        Number::new(drops, 0, rm)
    } else {
        // `IOUAmount::fromNumber`: too large throws and too small is nothing (finding 485).
        match n.iou_parts(rm)? {
            (_, _, e) if n.is_zero() || e < -96 => Ok(Number::ZERO),
            (_, _, e) if e > 80 => Err(NumberError::Overflow),
            (negative, m, e) => Ok(Number::from_iou(negative, m, e)),
        }
    }
}

/// `multiply(amount, frac, rm)` (AMMHelpers.cpp:292-298): the product under
/// `rm`, then `toSTAmount` under `rm`.
fn multiply_n(amount: Number, frac: Number, rm: Rounding, xrp: bool) -> Result<Number, NumberError> {
    to_st_amount(amount.mul(frac, rm)?, rm, xrp)
}

/// `adjustLPTokens(lptAMMBalance, lpTokens, isDeposit)` (AMMHelpers.cpp:
/// 181-190), signed: `(lpt + t) - lpt` on a deposit, `(t - lpt) + lpt` on a
/// withdrawal, both under Downward.
fn adjust_lp_tokens_n(lpt: Number, tokens: Number, deposit: bool) -> Result<Number, NumberError> {
    // STAmount arithmetic: each sum and difference is an IOUAmount again, sixteen digits under the guard's mode.
    let d = Rounding::Downward;
    let iou = |n: Number| to_st_amount(n, d, false);
    if deposit {
        iou(iou(lpt.add(tokens, d)?)?.sub(lpt, d)?)
    } else {
        iou(iou(tokens.sub(lpt, d)?)?.add(lpt, d)?)
    }
}

/// `lpTokensOut` (AMMHelpers.cpp:58-81), equation 3: the tokens that so much of one asset buys. It may come to less than nothing.
fn lp_tokens_out_n(balance: Number, deposit: Number, lpt: Number, tfee: u16) -> Result<Number, NumberError> {
    let r = Rounding::ToNearest;
    let f1 = fee_mult(tfee)?;
    let f2 = fee_mult_half(tfee)?.div(f1, r)?;
    let part = deposit.div(balance, r)?;
    let c = f2.mul(f2, r)?.add(part.div(f1, r)?, r)?.root2(r)?.sub(f2, r)?;
    let frac = part.sub(c, r)?.div(num_i(1).add(c, r)?, r)?;
    multiply_n(lpt, frac, Rounding::Downward, false)
}

/// `ammAssetIn` (AMMHelpers.cpp:94-120), equation 4: what one has to deposit for so many tokens. It may come to less than nothing.
fn amm_asset_in_n(balance: Number, lpt: Number, tokens: Number, tfee: u16, xrp: bool) -> Result<Number, NumberError> {
    let r = Rounding::ToNearest;
    let f1 = fee_mult(tfee)?;
    let f2 = fee_mult_half(tfee)?.div(f1, r)?;
    let t1 = tokens.div(lpt, r)?;
    let t2 = num_i(1).add(t1, r)?;
    let d = f2.sub(t1.div(t2, r)?, r)?;
    let a = num_i(1).div(t2.mul(t2, r)?, r)?;
    let b = num_i(2).mul(d, r)?.div(t2, r)?.sub(num_i(1).div(f1, r)?, r)?;
    let c = d.mul(d, r)?.sub(f2.mul(f2, r)?, r)?;
    multiply_n(balance, solve_quadratic_eq(a, b, c)?, Rounding::Upward, xrp)
}

/// `adjustAssetInByTokens` (AMMHelpers.cpp:327-349): the tokens and the deposit that goes with them. Rounded up, a deposit can come out above what
/// was offered; then so much less is priced again (#105813899 2C8C37F9, #106724081 8DC704493796). Near nothing both can come out below nothing, and
/// the callers go on with that (finding 486).
fn adjust_asset_in_n(balance: Number, amount: Number, lpt: Number, tokens: Number, tfee: u16, xrp: bool) -> Result<(Number, Number), NumberError> {
    let r = Rounding::ToNearest;
    let less = |a: Number, b: Number| to_st_amount(a.sub(b, r)?, r, xrp);
    let mut asset = amm_asset_in_n(balance, lpt, tokens, tfee, xrp)?;
    let mut tokens = tokens;
    if ncmp(asset, amount).is_gt() {
        let offered = less(amount, less(asset, amount)?)?;
        tokens = adjust_lp_tokens_n(lpt, lp_tokens_out_n(balance, offered, lpt, tfee)?, true)?;
        asset = amm_asset_in_n(balance, lpt, tokens, tfee, xrp)?;
    }
    Ok((tokens, if ncmp(asset, amount).is_lt() { asset } else { amount }))
}

/// What a deposit of one asset is sized by.
enum OneAsset {
    /// tfSingleAsset: the Amount, for no fewer tokens than this.
    Amount(Option<ox::Me>),
    /// tfOneAssetLPToken: so many tokens, for no more than the Amount.
    Tokens(ox::Me),
    /// tfLimitLPToken: the Amount if a token then costs no more than this, and else what makes it cost this.
    Price(ox::Me),
}

/// `singleDeposit`, `singleDepositTokens` and `singleDepositEPrice` (AMMDeposit.cpp:864-1068) up to the first payment: (deposit, tokens).
fn one_asset_deposit(balance: ox::Me, amount: ox::Me, lpt: ox::Me, by: OneAsset, tfee: u16, xrp: bool) -> Result<(ox::Me, ox::Me), TxResult> {
    use std::cmp::Ordering::{Greater, Less};
    let n = |m: ox::Me| num(m).map_err(nerr);
    let (balance, amount, lpt) = (n(balance)?, n(amount)?, n(lpt)?);
    let positive = |v: Number| ncmp(v, Number::ZERO) == Greater;
    let some = |v: Number| if v.is_zero() { Err(TxResult::AmmInvalidTokens) } else { Ok(v) };
    // `deposit()`: the tokens, the fewest asked for, and then the amount (`checkBalance`; temBAD_AMOUNT, finding 489).
    let sized = |asset: Number, tokens: Number, fewest: Option<ox::Me>| {
        if !positive(tokens) {
            return Err(TxResult::AmmInvalidTokens);
        }
        if let Some(fewest) = fewest {
            if ncmp(tokens, n(fewest)?) == Less {
                return Err(TxResult::AmmFailed);
            }
        }
        if positive(asset) { Ok((me_amount(asset, xrp), me_of(tokens))) } else { Err(TxResult::BadAmount) }
    };
    let bought = || lp_tokens_out_n(balance, amount, lpt, tfee).and_then(|t| adjust_lp_tokens_n(lpt, t, true)).map_err(nerr);
    let adjusted = |asset: Number, tokens: Number| {
        let (tokens, asset) = adjust_asset_in_n(balance, asset, lpt, tokens, tfee, xrp).map_err(nerr)?;
        Ok((some(tokens)?, asset))
    };
    match by {
        OneAsset::Tokens(want) => {
            let tokens = some(adjust_lp_tokens_n(lpt, n(want)?, true).map_err(nerr)?)?;
            let asset = amm_asset_in_n(balance, lpt, tokens, tfee, xrp).map_err(nerr)?;
            if ncmp(asset, amount) == Greater { Err(TxResult::AmmFailed) } else { sized(asset, tokens, None) }
        }
        OneAsset::Amount(fewest) => {
            let (tokens, asset) = adjusted(amount, some(bought()?)?)?;
            sized(asset, tokens, fewest)
        }
        OneAsset::Price(wished) => {
            let wished = n(wished)?;
            // The Amount may be left at zero; then only the price counts.
            if !amount.is_zero() {
                let tokens = bought()?;
                if !positive(tokens) {
                    return Err(TxResult::AmmInvalidTokens);
                }
                let (tokens, asset) = adjusted(amount, tokens)?;
                if ncmp(asset.div(tokens, Rounding::ToNearest).map_err(nerr)?, wished) != Greater {
                    return sized(asset, tokens, None);
                }
            }
            let (asset, tokens) = single_deposit_eprice_solve(balance, lpt, wished, tfee, xrp)?;
            let (tokens, asset) = adjusted(asset, tokens)?;
            sized(asset, tokens, None)
        }
    }
}

/// Finding 383 — rippled `AMMDeposit::equalDepositTokens` (AMMDeposit.cpp:
/// 709-751), the tfLPToken sizing: the ADJUSTED tokens decide a fraction of
/// the pool and both assets are deposited in that proportion.
///
///   tokensAdj = adjustLPTokensOut(lpt, LPTokenOut)          (== 0 → tecAMM_INVALID_TOKENS)
///   frac      = divide(tokensAdj, lpt, lpt.asset())         (STAmount divide: `st_divide_legacy`)
///   amount_i  = getRoundedAsset(balance_i, frac, IsDeposit::Yes) = multiply(balance_i, frac, upward)
///
/// We moved the transaction's Amount/Amount2 verbatim (they are only
/// MINIMA here) or nothing at all while minting LPTokenOut. Testnet 2-5
/// (5C9A096BB7B3, LPTokenOut 333.333 alone): the network deposits 169996
/// drops and 0.6537074068943435 USD.
fn equal_deposit_tokens(
    amount_balance: ox::Me,
    amount2_balance: ox::Me,
    lpt: ox::Me,
    lp_tokens: ox::Me,
    xrp: bool,
    xrp2: bool,
) -> Result<(ox::Me, ox::Me, ox::Me), TxResult> {
    // `adjustLPTokens` adds the tokens to the pool's, which throws beyond all amounts (finding 501).
    if ox::as_stamount(crate::tx::amm_swap::n_add(lpt, lp_tokens, crate::tx::amm_swap::Rnd::Down), false).is_err() {
        return Err(TxResult::TecInternal);
    }
    let tokens_adj = crate::tx::amm_swap::adjust_lp_tokens_out(lpt, lp_tokens);
    if tokens_adj.0 == 0 {
        return Err(TxResult::AmmInvalidTokens);
    }
    let frac = ox::as_stamount(ox::st_divide_legacy(tokens_adj, lpt), false).map_err(|()| TxResult::TecInternal)?; // finding 503
    // Finding 470: `equalDepositTokens` catches what its own arithmetic throws: tecINTERNAL.
    let side = |balance: ox::Me, xrp: bool| ox::as_stamount(mul_directed(balance, frac, true, xrp), xrp).map_err(|()| TxResult::TecInternal);
    Ok((side(amount_balance, xrp)?, side(amount2_balance, xrp2)?, tokens_adj))
}

/// Finding 384 — the solving half of rippled `AMMDeposit::singleDepositEPrice`
/// (AMMDeposit.cpp:1016-1068), reached when the full Amount would buy LP
/// tokens above EPrice (or Amount is zero): the deposit whose effective price
/// is exactly EPrice.
///
///   f1 = feeMult(tfee), f2 = feeMultHalf(tfee) / f1
///   c  = f1 * B / (E * T),  d = f1 + c*f2 - c
///   a1 = c*c,  b1 = c*c*f2*f2 + 2*c - d*d,  c1 = 2*c*f2*f2 + 1 - 2*d*f2
///   amountDeposit = multiply(B, f1 * solveQuadraticEq(a1, b1, c1), upward)
///   tokens        = adjustLPTokens(T, amountDeposit / E under downward)
///   (tokensAdj, amountDepositAdj) = adjustAssetInByTokens(...)
///
/// `c1` is NEGATIVE whenever EPrice binds (−0.00596 on testnet 2-11
/// 39255C5387B6); the old unsigned `n_sub` clamped it — and the
/// discriminant with it — to zero, found no root and refused
/// tecAMM_INVALID_TOKENS where the network deposited 811628 drops.
/// Returns (amountDeposit, tokens) as they are before `adjustAssetInByTokens`, or the verdict.
fn single_deposit_eprice_solve(b: Number, t: Number, e: Number, tfee: u16, xrp: bool) -> Result<(Number, Number), TxResult> {
    let r = Rounding::ToNearest;
    let solved = (|| -> Result<Number, NumberError> {
        let f1 = fee_mult(tfee)?;
        let f2 = fee_mult_half(tfee)?.div(f1, r)?;
        let c = f1.mul(b, r)?.div(e.mul(t, r)?, r)?;
        let d = f1.add(c.mul(f2, r)?, r)?.sub(c, r)?;
        let a1 = c.mul(c, r)?;
        let b1 = c.mul(c, r)?.mul(f2, r)?.mul(f2, r)?.add(num_i(2).mul(c, r)?, r)?.sub(d.mul(d, r)?, r)?;
        let c1 = num_i(2)
            .mul(c, r)?
            .mul(f2, r)?
            .mul(f2, r)?
            .add(num_i(1), r)?
            .sub(num_i(2).mul(d, r)?.mul(f2, r)?, r)?;
        // amtProdCb, evaluated before `multiply` installs its guard.
        let frac = f1.mul(solve_quadratic_eq(a1, b1, c1)?, r)?;
        // getRoundedAsset(IsDeposit::Yes) = multiply(balance, frac, upward).
        multiply_n(b, frac, Rounding::Upward, xrp)
    })()
    .map_err(nerr)?;
    if ncmp(solved, Number::ZERO) != std::cmp::Ordering::Greater {
        return Err(TxResult::AmmFailed);
    }
    // getRoundedLPTokens(IsDeposit::Yes): tokProdCb = amountDeposit / ePrice
    // under the Downward guard, toSTAmount, then adjustLPTokens.
    let tokens = (solved.div(e, Rounding::Downward))
        .and_then(|n| to_st_amount(n, Rounding::Downward, false))
        .and_then(|n| adjust_lp_tokens_n(t, n, true))
        .map_err(nerr)?;
    Ok((solved, tokens))
}

/// Finding 388 — rippled `AMMWithdraw::singleWithdrawEPrice` (AMMWithdraw.cpp:
/// 1196-1255), the tfLimitLPToken withdrawal. With E the LP-token price of
/// one unit of the asset (t = a·E):
///
///   ae    = A * E,  f = getFee(tfee),  denom = T*f - ae   (fixCleanup3_3_0: 0 → tecAMM_FAILED)
///   tokensAdj = adjustLPTokens(T, multiply(T, (T + ae*(f - 2)) / denom, upward), No)
///   amount    = tokensAdj / E under downward (whole drops, rounded down, for XRP)
///   tokensAdj <= 0 → tecAMM_INVALID_TOKENS; 0 < amount < Amount → tecAMM_FAILED
///
/// The mode fell into our tfSingleAsset arm and paid out the Amount
/// verbatim — testnet 7-19 (8626B1D3935D) took 0.05 EUR where the network
/// pays 0.9107238298330052 EUR for 0.50386203133886 LP. Returns (amount,
/// tokensAdj) for `withdraw()`, which still judges the burn against the
/// LP's holding (7-8 24F48BDDD861: 563.9 LP of 556.7 held,
/// tecAMM_INVALID_TOKENS).
#[allow(clippy::too_many_arguments)]
fn single_withdraw_eprice(
    amount_balance: ox::Me,
    lpt: ox::Me,
    amount: ox::Me,
    eprice: ox::Me,
    tfee: u16,
    xrp: bool,
    fix330: bool,
) -> Result<(ox::Me, ox::Me), TxResult> {
    let r = Rounding::ToNearest;
    let (a, t, e) = (num(amount_balance).map_err(nerr)?, num(lpt).map_err(nerr)?, num(eprice).map_err(nerr)?);
    let ae = a.mul(e, r).map_err(nerr)?;
    let f = get_fee(tfee).map_err(nerr)?;
    let denom = t.mul(f, r).and_then(|tf| tf.sub(ae, r)).map_err(nerr)?;
    if fix330 && denom.is_zero() {
        return Err(TxResult::AmmFailed);
    }
    let tokens_adj = (|| -> Result<Number, NumberError> {
        // tokProdCb, evaluated before `multiply` installs its guard.
        let prod = t.add(ae.mul(f.sub(num_i(2), r)?, r)?, r)?.div(denom, r)?;
        // getRoundedLPTokens(IsDeposit::No) = adjustLPTokens(T, multiply(T, prod, upward), No).
        adjust_lp_tokens_n(t, multiply_n(t, prod, Rounding::Upward, false)?, false)
    })()
    .map_err(nerr)?;
    if ncmp(tokens_adj, Number::ZERO) != std::cmp::Ordering::Greater {
        return Err(TxResult::AmmInvalidTokens);
    }
    // getRoundedAsset(IsDeposit::No): amtProdCb under the Downward guard.
    let amount_withdraw = tokens_adj
        .div(e, Rounding::Downward)
        .and_then(|q| to_st_amount(q, Rounding::Downward, xrp))
        .map_err(nerr)?;
    let amount_withdraw = me_amount(amount_withdraw, xrp);
    if amount.0 == 0 || ox::me_cmp(amount_withdraw, amount).is_ge() {
        return Ok((amount_withdraw, me_of(tokens_adj)));
    }
    Err(TxResult::AmmFailed)
}

/// rippled `checkWithdrawFreeze(view, pseudoAcct, submitterAcct, dstAcct,
/// asset)` (TokenHelpers.cpp:160-216), the IOU arm (XRP freezes nothing):
/// funds can always go to the issuer; otherwise the issuer's global freeze,
/// the POOL's individual freeze, the submitter's individual freeze (only
/// when it is not the destination — a plain freeze does not block a
/// self-withdrawal) and finally the DESTINATION's deep freeze each refuse
/// tecFROZEN. Finding 386: we checked the pool's line alone, so a deep-frozen
/// withdrawer took its USD out (testnet 6-6 935F0BA9D554).
fn check_withdraw_freeze(
    sandbox: &Sandbox,
    pseudo: &[u8; 20],
    submitter: &[u8; 20],
    dst: &[u8; 20],
    leg: &ox::Leg,
) -> TxResult {
    const LSF_GLOBAL_FREEZE: u64 = 0x0040_0000;
    const LSF_LOW_FREEZE: u64 = 0x0040_0000;
    const LSF_HIGH_FREEZE: u64 = 0x0080_0000;
    const LSF_LOW_DEEP_FREEZE: u64 = 0x0200_0000;
    const LSF_HIGH_DEEP_FREEZE: u64 = 0x0400_0000;
    if leg.xrp || dst == &leg.issuer {
        return TxResult::Success;
    }
    let line_flags = |who: &[u8; 20]| {
        ox::json_at(sandbox, &keylet::ripple_state_key(who, &leg.issuer, &leg.cur))
            .map(|l| l["Flags"].as_u64().unwrap_or(0))
    };
    // isIndividualFrozen: the ISSUER's side of `who`'s line carries the bit.
    let individually_frozen = |who: &[u8; 20]| {
        who != &leg.issuer
            && line_flags(who).is_some_and(|f| {
                f & (if &leg.issuer > who { LSF_HIGH_FREEZE } else { LSF_LOW_FREEZE }) != 0
            })
    };
    // checkGlobalFrozen
    if ox::json_at(sandbox, &keylet::account_root_key(&leg.issuer))
        .is_some_and(|a| a["Flags"].as_u64().unwrap_or(0) & LSF_GLOBAL_FREEZE != 0)
    {
        return TxResult::Frozen;
    }
    if individually_frozen(pseudo) {
        return TxResult::Frozen;
    }
    if submitter != dst && individually_frozen(submitter) {
        return TxResult::Frozen;
    }
    // checkDeepFrozen: either side's deep-freeze bit on the destination's line.
    if dst != &leg.issuer
        && line_flags(dst).is_some_and(|f| f & (LSF_LOW_DEEP_FREEZE | LSF_HIGH_DEEP_FREEZE) != 0)
    {
        return TxResult::Frozen;
    }
    TxResult::Success
}

/// rippled `AMMDeposit::deposit` (AMMDeposit.cpp:564-692) under fixAMMv1_3,
/// where `adjustAmountsByLPTokens` hands the amounts back unchanged:
/// adjusted tokens of zero are tecAMM_INVALID_TOKENS; any actual amount
/// below its minimum (or the tokens below theirs) is tecAMM_FAILED before
/// anything moves; then each amount is funded (`checkBalance`, the same
/// test as preclaim's but on the ACTUAL amount and the post-fee balance)
/// and sent, in order. The LP-token leg is minted by the caller.
fn deposit_core(
    sandbox: &mut Sandbox,
    tx: &TxFields,
    amm_acct: &[u8; 20],
    lp_leg: &ox::Leg,
    deposits: &[(ox::Leg, ox::Me, Option<ox::Me>)],
    tokens: ox::Me,
    tokens_min: Option<ox::Me>,
) -> Result<(), TxResult> {
    if tokens.0 == 0 {
        return Err(TxResult::AmmInvalidTokens);
    }
    if deposits.iter().any(|(_, amt, min)| min.is_some_and(|m| ox::me_cmp(*amt, m).is_lt()))
        || tokens_min.is_some_and(|m| ox::me_cmp(tokens, m).is_lt())
    {
        return Err(TxResult::AmmFailed);
    }
    for (leg, amt, _) in deposits {
        if amt.0 == 0 {
            return Err(TxResult::BadAmount);
        }
        if !deposit_leg_funded(sandbox, &tx.account, leg, *amt, amm_acct, &lp_leg.cur) {
            return Err(TxResult::UnfundedAmm);
        }
        ox::move_leg(sandbox, &tx.account, amm_acct, leg, *amt);
    }
    Ok(())
}

// ─── AMMDeposit ───

/// One leg of rippled's AMMDeposit funds test — the `balance` lambda in
/// preclaim (AMMDeposit.cpp:230-252) and `checkBalance` in deposit()
/// (AMMDeposit.cpp:514-538) share this shape. XRP is judged as `xrpLiquid`
/// with the owner count bumped by one when the depositor has NO LPToken line
/// yet (the deposit is about to create it); an IOU as `accountFunds` under
/// IgnoreFreeze — the raw signed line balance, the leg's issuer never short,
/// a missing line holding nothing. Freeze is deliberately NOT consulted:
/// rippled refuses frozen assets elsewhere (the AMMClawback preclaim check),
/// not in this lambda — zeroing frozen holdings here would swap rippled's
/// freeze verdict for a wrong tecUNFUNDED_AMM.
fn deposit_leg_funded(
    sandbox: &Sandbox,
    who: &[u8; 20],
    leg: &crate::tx::offer::Leg,
    amt: crate::tx::offer::Me,
    amm_acct: &[u8; 20],
    lp_cur: &[u8; 20],
) -> bool {
    use crate::tx::offer as ox;
    let dbg = std::env::var("DX_AMMFUND").is_ok();
    if leg.xrp {
        let Some(acct) = ox::json_at(sandbox, &keylet::account_root_key(who)) else {
            return true; // unreadable depositor: never condemn on absence
        };
        let oc = acct["OwnerCount"].as_u64().unwrap_or(0);
        let bal = acct["Balance"].as_str().and_then(|s| s.parse::<u128>().ok()).unwrap_or(0);
        let lp_line = keylet::ripple_state_key(who, amm_acct, lp_cur);
        let adj = u64::from(!sandbox.exists(&lp_line));
        let liquid =
            bal.saturating_sub(crate::tx::sponsor::reserve(sandbox, &acct, adj as i64, 0) as u128);
        let want = ox::me_rescale(amt, 0, false);
        if dbg {
            eprintln!("DX_AMMFUND xrp bal={bal} oc={oc} adj={adj} liquid={liquid} want={want}");
        }
        liquid >= want
    } else if who == &leg.issuer {
        true // the issuer funds its own IOU without limit
    } else {
        let Some(line) =
            ox::json_at(sandbox, &keylet::ripple_state_key(who, &leg.issuer, &leg.cur))
        else {
            if dbg {
                eprintln!("DX_AMMFUND iou NO-LINE want={amt:?}");
            }
            return false; // no line, nothing held
        };
        let (neg, bal) = ox::signed_value(&line["Balance"]);
        // Balance is stored from the LOW account's perspective.
        let party_holds = if who < &leg.issuer { !neg } else { neg };
        let ok = party_holds && bal.0 > 0 && ox::me_cmp(bal, amt) != std::cmp::Ordering::Less;
        if dbg {
            eprintln!("DX_AMMFUND iou holds={party_holds} bal={bal:?} want={amt:?} ok={ok}");
        }
        ok
    }
}

pub struct AMMDepositTransactor;

/// A deposit's or withdrawal's own exception (finding 482): tecINTERNAL in the modes that are sized by the pool's tokens (`by_tokens`), and else
/// tecAMM_FAILED since fixCleanup3_4_0.
fn pool_thrown_as(tx: &TxFields, sandbox: &Sandbox, by_tokens: u64) -> TxResult {
    let flags = tx.fields.get("Flags").and_then(|v| v.as_u64()).unwrap_or(0);
    if flags & by_tokens != 0 {
        TxResult::TecInternal
    } else if crate::ledger::amendments::fix_cleanup_3_4_0(sandbox) {
        TxResult::AmmFailed
    } else {
        TxResult::TefException
    }
}

impl Transactor for AMMDepositTransactor {
    /// `applyGuts` and `equalDepositTokens` catch what the amounts throw.
    fn thrown_as(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        pool_thrown_as(tx, sandbox, 0x0001_0000)
    }

    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "AMMDeposit" { return TxResult::Malformed; }
        if tx.fee_missing() { return TxResult::BadFee; }
        if tx.fields.get("Asset").is_none() || tx.fields.get("Asset2").is_none() {
            return TxResult::Malformed;
        }
        // Finding 329 (fuzz mode:* on 107075103 695B7891621E): exactly one
        // deposit sub-type flag, and the field set it demands
        // (AMMDeposit.cpp:55-100).
        {
            let flags = tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);
            const LP: u64 = 0x0001_0000;
            const SINGLE: u64 = 0x0008_0000;
            const TWO: u64 = 0x0010_0000;
            const ONE_LP: u64 = 0x0020_0000;
            const LIMIT_LP: u64 = 0x0040_0000;
            const TWO_IF_EMPTY: u64 = 0x0080_0000;
            let sub = flags & (LP | SINGLE | TWO | ONE_LP | LIMIT_LP | TWO_IF_EMPTY);
            if sub.count_ones() != 1 {
                return TxResult::Malformed;
            }
            let amount = tx.fields.get("Amount").is_some();
            let amount2 = tx.fields.get("Amount2").is_some();
            let eprice = tx.fields.get("EPrice").is_some();
            let lp = tx.fields.get("LPTokenOut").is_some();
            let fee = tx.fields.get("TradingFee").is_some();
            let bad = match sub {
                LP => !lp || eprice || (amount && !amount2) || (!amount && amount2) || fee,
                SINGLE => !amount || amount2 || eprice || fee,
                TWO => !amount || !amount2 || eprice || fee,
                ONE_LP => !amount || !lp || amount2 || eprice || fee,
                LIMIT_LP => !amount || !eprice || lp || amount2 || fee,
                TWO_IF_EMPTY => !amount || !amount2 || eprice || lp,
                _ => true,
            };
            if bad {
                return TxResult::Malformed;
            }
        }
        TxResult::Success
    }

    /// With a token in the pool, only where tokens trade.
    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        if token_but_no_trade(tx, rules) { TxResult::Disabled } else { self.preflight(tx) }
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let curve = crate::tx::alphanet::pools::curve(tx, sandbox);
        // Of a range or of a bin; two assets of one worth go the way of every pool.
        if curve == 1 || curve == 3 {
            return crate::tx::alphanet::pools::deposit_preclaim(tx, sandbox, curve);
        }
        if crate::tx::alphanet::token_pools::ours(tx, curve) {
            return crate::tx::alphanet::token_pools::deposit_preclaim(tx, sandbox, curve);
        }
        use crate::tx::offer as ox;
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) { return TxResult::NoAccount; }
        // Check AMM exists
        let amm_key = match amm_key_from_asset_fields(tx) {
            Some(key) => {
                if !sandbox.exists(&key) { return missing_pool(sandbox, TxResult::NoEntry); }
                key
            }
            None => return TxResult::Malformed,
        };
        const TF_LP_TOKEN: u64 = 0x0001_0000;
        const TF_TWO_ASSET_IF_EMPTY: u64 = 0x0080_0000;
        let flags = tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);
        // Finding 385 — the pool's emptiness is judged FIRST, straight off
        // `ammHolds` (AMMDeposit.cpp:188-224): tfTwoAssetIfEmpty into a pool
        // with LP tokens outstanding is tecAMM_NOT_EMPTY, and every other
        // mode into an emptied pool is tecAMM_EMPTY — before any auth,
        // freeze or funds check. Testnet 2-13 7949F6C5FC6B / 2-14
        // 49F7207A646F: 1 XRP + 1 USD (and an unfunded 900 + 900) into the
        // live P1 — the network answers tecAMM_NOT_EMPTY, we deposited the
        // first and called the second tecUNFUNDED_AMM.
        // (An object without the soeREQUIRED LPTokenBalance is a synthetic
        // fixture, never a ledger; it is judged as before.)
        let lpt = ox::json_at(sandbox, &amm_key)
            .and_then(|o| o["LPTokenBalance"]["value"].as_str().map(str::to_string))
            .and_then(|s| keylet::amount_mant_exp(&serde_json::Value::String(s)));
        if let Some(lpt) = lpt {
            if flags & TF_TWO_ASSET_IF_EMPTY != 0 {
                if lpt.0 != 0 {
                    return TxResult::AmmNotEmpty;
                }
            } else if lpt.0 == 0 {
                return TxResult::AmmEmpty;
            }
        }
        // featureAMMClawback (AMMDeposit.cpp:255-283): BOTH pool assets pass
        // requireAuth(WeakAuth) then checkFrozen for the depositor, before
        // any funding arithmetic — a depositor with no line to a
        // RequireAuth issuer is tecNO_LINE, an unauthorized line tecNO_AUTH,
        // a frozen one tecFROZEN. Finding 104 (#106721484 3F14213E0C76).
        // Finding 259 — fixCleanup3_3_0 (AMMDeposit.cpp:258-283): the unified
        // `checkDepositFreeze` runs for BOTH pool assets — the issuer's global
        // freeze, the depositor's own frozen line (unless it is the issuer)
        // and the POOL ACCOUNT's frozen line — before any amount is looked
        // at; the per-amount freeze checks below are then skipped. Pre-
        // amendment the pool account's line was only examined for the
        // assets actually deposited (finding 221).
        let fix330 = crate::ledger::amendments::fix_cleanup_3_3_0(sandbox);
        let amm_acct_for_freeze = amm_ctx(tx, sandbox).map(|(_, a, _)| a);
        for f in ["Asset", "Asset2"] {
            let Some(leg) = tx.fields.get(f).and_then(asset_leg) else { continue };
            if let Some(t) = ox::require_auth_ter(sandbox, &leg, &tx.account, false) {
                if t != TxResult::Success { return t; }
            }
            if let Some(t) = ox::frozen_ter(sandbox, &leg, &tx.account) {
                if t != TxResult::Success { return t; }
            }
            if fix330 {
                if let Some(amm_acct) = amm_acct_for_freeze.as_ref() {
                    if let Some(t) = ox::frozen_ter(sandbox, &leg, amm_acct) {
                        if t != TxResult::Success { return t; }
                    }
                }
            }
        }
        // Then each deposited amount's asset passes `checkAmount`'s
        // requireAuth (AMMDeposit.cpp:321) — called with the DEFAULT
        // AuthType::Legacy (TokenHelpers.h:340), NOT StrongAuth: no line at
        // all is only tecNO_LINE when the issuer requires auth
        // (RippleStateHelpers.cpp requireAuth); otherwise the account simply
        // holds nothing and `balance` answers tecUNFUNDED_AMM. Finding 104
        // read this as the strong check, and finding 254 pays for it:
        // #106906914 587A372B07BA, r94eXEET's tfTwoAsset 10,000,000 XDX +
        // 490.5611178 RLUSD deposit with NO RLUSD line and a permissive
        // issuer — mainnet tecUNFUNDED_AMM, we claimed tecNO_LINE. Fee-only
        // either way; a ter-mismatch receipt.
        let lp_token_mode = flags & TF_LP_TOKEN != 0;
        let amm_parts = amm_ctx(tx, sandbox);
        // rippled's `checkAmount(amount, checkBalance)` lambda
        // (AMMDeposit.cpp:316-362), one amount at a time: requireAuth, the
        // pre-fixCleanup3_3_0 pool freeze, then the funds test — for Amount
        // wholly before Amount2, as rippled calls it.
        let check_amount = |leg: &ox::Leg, amt: Option<ox::Me>| -> TxResult {
            if let Some(t) = ox::require_auth_ter(sandbox, leg, &tx.account, false) {
                if t != TxResult::Success { return t; }
            }
            // AMMDeposit.cpp:330-346 `checkAmount`, while fixCleanup3_3_0 is
            // not live: the deposited asset must not be frozen for the AMM
            // ACCOUNT either — an issuer freezing the pool's own line (or a
            // global freeze) refuses the deposit tecFROZEN although the
            // depositor's line is clean; withdrawals stay allowed. Finding 221
            // (#106637600 24CCA52264A3: tfSingleAsset wAAPL into rMfkgc8Mx's
            // pool, whose wAAPL line carries the issuer's lsfLowFreeze —
            // mainnet tecFROZEN, ours deposited). The depositor's own
            // checkIndividualFrozen that follows it is subsumed by the Asset
            // loop above.
            if !fix330 {
                if let Some((_, amm_acct, _)) = amm_parts.as_ref() {
                    if let Some(t) = ox::frozen_ter(sandbox, leg, amm_acct) {
                        if t != TxResult::Success { return t; }
                    }
                }
            }
            // The depositor must be able to FUND an XRP side, and rippled measures
            // that against the reserve it will owe AFTER the deposit: `xrpLiquid`
            // is taken with the owner count bumped by one when the depositor has no
            // LPToken line yet, because the deposit is about to open one
            // (AMMDeposit.cpp:230-244 `balance`). Falling short is tecUNFUNDED_AMM
            // when that line already exists and tecINSUF_RESERVE_LINE when it does
            // not — the shortfall is a missing reserve, not missing funds.
            //
            // This is a different rule from the reserve guard in do_apply below,
            // which only asks whether the depositor clears the reserve at all.
            // #105893158 85C32164 deposits 446527 drops holding 5646527 at
            // OwnerCount 21: the reserve guard passes (liquid 246527 > 0) but the
            // deposit needs 446527, and with no LP line mainnet claims the fee and
            // returns tecINSUF_RESERVE_LINE.
            let (Some(amt), Some((_, amm_acct, lp_leg))) = (amt, amm_parts.as_ref()) else {
                return TxResult::Success;
            };
            if amt.0 == 0 {
                // Less than nothing does not cover nothing (`accountFunds(…) >= deposit`, finding 491).
                let line = (!leg.xrp && leg.issuer != tx.account).then(|| ox::json_at(sandbox, &keylet::ripple_state_key(&tx.account, &leg.issuer, &leg.cur))).flatten();
                let owes = line.is_some_and(|l| {
                    let (negative, held) = ox::signed_value(&l["Balance"]);
                    held.0 > 0 && negative == (tx.account < leg.issuer)
                });
                return if owes { TxResult::UnfundedAmm } else { TxResult::Success };
            }
            let lp_line_exists =
                sandbox.exists(&keylet::ripple_state_key(&tx.account, amm_acct, &lp_leg.cur));
            if !leg.xrp {
                // The IOU arm of the same `balance` lambda
                // (AMMDeposit.cpp:245-252): accountFunds under
                // IgnoreFreeze must cover the STATED amount, else
                // tecUNFUNDED_AMM — no INSUF_RESERVE_LINE split on this
                // side, that verdict is the XRP branch's alone.
                if !deposit_leg_funded(sandbox, &tx.account, leg, amt, amm_acct, &lp_leg.cur) {
                    return TxResult::UnfundedAmm;
                }
                return TxResult::Success;
            }
            let Some(acct) = ox::json_at(sandbox, &acct_key) else { return TxResult::Success };
            let bal = acct["Balance"].as_str().and_then(|s| s.parse::<u128>().ok()).unwrap_or(0);
            let liquid = bal.saturating_sub(
                crate::tx::sponsor::reserve(sandbox, &acct, i64::from(!lp_line_exists), 0) as u128,
            );
            if liquid < ox::me_rescale(amt, 0, false) {
                return if lp_line_exists { TxResult::UnfundedAmm } else { TxResult::InsufReserveLine };
            }
            TxResult::Success
        };
        // Finding 383 — under tfLPToken Amount/Amount2 are deposit MINIMA,
        // so `checkAmount` runs on the two POOL balances instead, with
        // `checkBalance = false` (AMMDeposit.cpp:364-378): the same auth and
        // (pre-fixCleanup3_3_0) freeze tests, never a funds test — the
        // actual deposit is funded in deposit(). Testnet 2-6 F5A5214E7BE6
        // names a 50 USD minimum against 48.11 USD held: the network sizes
        // 0.196 USD and answers tecAMM_FAILED, where funding the minimum here
        // said tecUNFUNDED_AMM.
        if lp_token_mode {
            // amountBalance / amount2Balance: `ammHolds(view, ammSle,
            // nullopt, nullopt, ...)`, i.e. the pool object's Asset/Asset2
            // order.
            let pool = ox::json_at(sandbox, &amm_key);
            for f in ["Asset", "Asset2"] {
                let Some(leg) = pool.as_ref().and_then(|o| o.get(f)).and_then(asset_leg) else { continue };
                let t = check_amount(&leg, None);
                if t != TxResult::Success { return t; }
            }
        } else {
            for f in ["Amount", "Amount2"] {
                let Some(v) = tx.fields.get(f) else { continue };
                let (Some(leg), Some(amt)) = (ox::leg_of(v), keylet::amount_mant_exp(v)) else {
                    continue;
                };
                let t = check_amount(&leg, Some(amt));
                if t != TxResult::Success { return t; }
            }
        }
        // Finding 412 — the non-LP reserve gate is PRECLAIM's
        // (AMMDeposit.cpp:389-399): a depositor holding ZERO LPTokens is about
        // to open (or fund) an LPToken trust line, so xrpLiquid(acct, +1) must
        // be positive, i.e. Balance > accountReserve(oc + 1). It keys off the
        // LP *balance*, not line existence — a zero-balance LP line left by a
        // full withdraw still counts as holding none (#105770848, #105783986:
        // bal 2529949 <= reserve(8) 2600000). Preclaim reads the PRE-FEE
        // balance; we ran it in do_apply after the fee, so a depositor in
        // (reserve, reserve + fee] was refused where the network deposits —
        // testnet campaign 26 2-3/2-4/2-6/2-7 (R(2)+1 .. R(2)+fee: tes on the
        // network, tecINSUF_RESERVE_LINE here; R(2) exact is tec on both).
        let Some((_, amm_acct, lp_leg)) = amm_parts.as_ref() else { return TxResult::Success };
        if tx.fields.get("LPTokenOut").is_some_and(|v| !same_asset(v, lp_leg)) {
            return TxResult::BadAmmTokens;
        }
        let lp_line = keylet::ripple_state_key(&tx.account, amm_acct, &lp_leg.cur);
        let lp_balance_zero = match sandbox.read(&lp_line) {
            None => true,
            Some(d) => serde_json::from_slice::<serde_json::Value>(&d)
                .ok()
                .and_then(|l| l["Balance"]["value"].as_str().map(|s| s == "0" || s == "-0"))
                .unwrap_or(true),
        };
        if lp_balance_zero {
            if let Some(acct) = ox::json_at(sandbox, &acct_key) {
                let bal = acct["Balance"].as_str().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
                if bal <= crate::tx::sponsor::reserve(sandbox, &acct, 1, 0) {
                    return TxResult::InsufReserveLine;
                }
            }
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let curve = crate::tx::alphanet::pools::curve(tx, sandbox);
        // Of a range or of a bin; two assets of one worth go the way of every pool.
        if curve == 1 || curve == 3 {
            return crate::tx::alphanet::pools::deposit(tx, sandbox, curve);
        }
        if crate::tx::alphanet::token_pools::ours(tx, curve) {
            return crate::tx::alphanet::token_pools::deposit(tx, sandbox, curve);
        }
        if curve == 0 {
            return Self::pay_in(tx, sandbox);
        }
        // `checkAMMPrecisionLoss`, which only a deposit on another curve than x * y = k can fail.
        let entry = sandbox.snapshot();
        let said = Self::pay_in(tx, sandbox);
        if said == TxResult::Success && lp_tokens_uncovered(tx, sandbox) {
            sandbox.restore_snapshot(entry);
            return TxResult::PrecisionLoss;
        }
        said
    }
}

impl AMMDepositTransactor {
    fn pay_in(tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        use crate::tx::offer as ox;
        let Some((amm_key, amm_acct, lp_leg)) = amm_ctx(tx, sandbox) else {
            return TxResult::NoEntry;
        };

        // Finding 383 — tfLPToken dispatches to `equalDepositTokens`
        // (AMMDeposit.cpp:473-484). `ammHolds` orders the balances by the
        // transaction's Amount/Amount2 when it names them (those are the
        // minima, compared side by side in deposit()), else by the pool
        // object's Asset/Asset2.
        const TF_LP_TOKEN: u64 = 0x0001_0000;
        if tx.fields.get("Flags").and_then(|v| v.as_u64()).unwrap_or(0) & TF_LP_TOKEN != 0 {
            let named = match (tx.fields.get("Amount"), tx.fields.get("Amount2")) {
                (Some(a), Some(b)) => (|| {
                    Some((
                        (ox::leg_of(a)?, keylet::amount_mant_exp(a)?),
                        (ox::leg_of(b)?, keylet::amount_mant_exp(b)?),
                    ))
                })(),
                _ => None,
            };
            let ((leg1, min1), (leg2, min2)) = match named {
                Some(((l1, m1), (l2, m2))) => ((l1, Some(m1)), (l2, Some(m2))),
                None => {
                    let pool = ox::json_at(sandbox, &amm_key);
                    let pool_leg = |f: &str| pool.as_ref().and_then(|o| o.get(f)).and_then(asset_leg);
                    let (Some(l1), Some(l2)) = (pool_leg("Asset"), pool_leg("Asset2")) else {
                        return TxResult::Malformed;
                    };
                    ((l1, None), (l2, None))
                }
            };
            let (Some(lpt), Some(lp_tokens)) = (
                ox::json_at(sandbox, &amm_key)
                    .and_then(|o| o["LPTokenBalance"]["value"].as_str().map(str::to_string))
                    .and_then(|s| keylet::amount_mant_exp(&serde_json::Value::String(s))),
                tx.fields.get("LPTokenOut").and_then(keylet::amount_mant_exp),
            ) else {
                return TxResult::Malformed;
            };
            let sized = equal_deposit_tokens(
                crate::tx::amm_swap::holds(sandbox, &amm_acct, &leg1),
                crate::tx::amm_swap::holds(sandbox, &amm_acct, &leg2),
                lpt,
                lp_tokens,
                leg1.xrp,
                leg2.xrp,
            );
            let (a1, a2, tokens) = match sized {
                Ok(t) => t,
                Err(verdict) => return verdict,
            };
            if let Err(verdict) = deposit_core(
                sandbox,
                tx,
                &amm_acct,
                &lp_leg,
                &[(leg1, a1, min1), (leg2, a2, min2)],
                tokens,
                None,
            ) {
                return verdict;
            }
            ox::move_leg(sandbox, &amm_acct, &tx.account, &lp_leg, tokens);
            bump_lp_balance(sandbox, &amm_key, tokens, true);
            return if pool_covers_tokens(sandbox, tx) { TxResult::Success } else { TxResult::PrecisionLoss };
        }

        // tfTwoAsset: Amount and Amount2 are MAXIMA, not the amounts deposited.
        // rippled derives one side from the other at the pool's ratio and fails
        // the whole transaction when NEITHER derivation fits inside what was
        // offered — see `equal_deposit_limit`. We moved both maxima verbatim and
        // never failed, so #105869720 878CD973C64F returned tesSUCCESS against
        // mainnet's tecAMM_FAILED.
        const TF_TWO_ASSET: u64 = 0x0010_0000;
        let mut sized: Option<(ox::Me, ox::Me, ox::Me)> = None;
        if tx.fields.get("Flags").and_then(|v| v.as_u64()).unwrap_or(0) & TF_TWO_ASSET != 0 {
            if let (Some(av), Some(bv)) = (tx.fields.get("Amount"), tx.fields.get("Amount2")) {
                if let (Some(aleg), Some(amt), Some(bleg), Some(amt2)) = (
                    ox::leg_of(av),
                    keylet::amount_mant_exp(av),
                    ox::leg_of(bv),
                    keylet::amount_mant_exp(bv),
                ) {
                    let lpt = ox::json_at(sandbox, &amm_key)
                        .and_then(|o| o["LPTokenBalance"]["value"].as_str().map(str::to_string))
                        .and_then(|t| keylet::amount_mant_exp(&serde_json::Value::String(t)));
                    if let Some(lpt) = lpt {
                        match equal_deposit_limit(
                            crate::tx::amm_swap::holds(sandbox, &amm_acct, &aleg),
                            crate::tx::amm_swap::holds(sandbox, &amm_acct, &bleg),
                            lpt,
                            amt,
                            amt2,
                            aleg.xrp,
                            bleg.xrp,
                        ) {
                            Ok(triple) => sized = Some(triple),
                            Err(verdict) => return verdict,
                        }
                        // Finding 155: on this path `LPTokenOut` is only a MINIMUM
                        // (`equalDepositLimit(…, lpTokensDepositMin, …)` and
                        // `deposit()`: `lpTokensDepositActual < lpTokensDepositMin`
                        // → tecAMM_FAILED, before anything moves); the tokens
                        // minted are the rounded proportional amount, never the
                        // field. #106748884 089332F8CBDA (rn5eEXkk: 27 XRP +
                        // 62,780,683.698714 SEAL, LPTokenOut 12,238,246.4983469):
                        // mainnet mints 12,299,745.22446 (LPTokenBalance
                        // 11664921677.5991 → 11677221422.82356); we minted the
                        // minimum and left the pool and the LP line 61,498
                        // tokens short.
                        if let (Some((_, _, t)), Some(min)) = (
                            sized,
                            tx.fields.get("LPTokenOut").and_then(keylet::amount_mant_exp).filter(|m| m.0 > 0),
                        ) {
                            if ox::me_cmp(t, min).is_lt() {
                                return TxResult::AmmFailed;
                            }
                        }
                    }
                }
            }
        }

        // `lpTokensOut` prices the deposit against the pool as it stood BEFORE
        // the assets landed, so capture that side here — below the move it is
        // already inflated by the deposit itself.
        const TF_SINGLE_ASSET: u64 = 0x0008_0000;
        // F82 — tfLimitLPToken (Amount + EPrice) is the single-asset deposit
        // with a price ceiling: `singleDepositEPrice` (AMMDeposit.cpp) first
        // tries the full Amount at Equation 3 and keeps it when the effective
        // price deposited/tokens is within EPrice; otherwise it solves the
        // quadratic for the amount that lands exactly on EPrice. This mode
        // fell through to the 1e7 placeholder. #106702459 F648B73A: 11.172545
        // XRP into Gta6/XRP at EPrice 4 drops — mainnet mints 3320034.6897731
        // (3.365 drops each), we minted 10000000.
        const TF_LIMIT_LP_TOKEN: u64 = 0x0040_0000;
        let flags_dep = tx.fields.get("Flags").and_then(|v| v.as_u64()).unwrap_or(0);
        let eprice = if flags_dep & TF_LIMIT_LP_TOKEN != 0 {
            tx.fields.get("EPrice").and_then(keylet::amount_mant_exp).filter(|m| m.0 > 0)
        } else {
            None
        };
        // F87 — tfOneAssetLPToken (Amount + LPTokenOut): `singleDepositTokens`
        // (AMMDeposit.cpp) adjusts the requested tokens, derives the asset
        // with ammAssetIn, and refuses tecAMM_FAILED when that exceeds Amount
        // (the stated Amount is a MAXIMUM). This mode also fell through to the
        // placeholder mover. #106704718 DC1B6BD3.
        const TF_ONE_ASSET_LP_TOKEN: u64 = 0x0020_0000;
        let lp_token_out = if flags_dep & TF_ONE_ASSET_LP_TOKEN != 0 {
            tx.fields.get("LPTokenOut").and_then(keylet::amount_mant_exp).filter(|m| m.0 > 0)
        } else {
            None
        };
        let single_pre = if flags_dep & TF_SINGLE_ASSET != 0 || eprice.is_some() || lp_token_out.is_some() {
            tx.fields.get("Amount").and_then(|v| {
                let leg = ox::leg_of(v)?;
                let amt = keylet::amount_mant_exp(v)?;
                Some((crate::tx::amm_swap::holds(sandbox, &amm_acct, &leg), amt))
            })
        } else {
            None
        };
        // A single-asset deposit pays what the ADJUSTED tokens are worth, not
        // what was asked for — so this must be derived BEFORE anything moves.
        // Tokens that adjust to zero are a refusal, not an absence (finding 39,
        // #106668165 3691EF47: one drop into XRP/SPY), and in tfSingleAsset mode
        // `LPTokenOut` is an optional MINIMUM (finding 408, #107314214
        // 5FC90948A0CD): the tokens minted are what the Amount buys.
        let single_adj: Option<Result<(ox::Me, ox::Me), TxResult>> =
            single_pre.and_then(|(pool_pre, amt)| {
                let obj = ox::json_at(sandbox, &amm_key)?;
                let lpt = keylet::amount_mant_exp(&serde_json::Value::String(
                    obj["LPTokenBalance"]["value"].as_str()?.to_string(),
                ))?;
                // F66: the slot holder deposits at the DISCOUNTED fee (getTradingFee).
                let tfee = crate::tx::amm_swap::effective_trading_fee(sandbox, &obj, &tx.account);
                let xrp = tx.fields.get("Amount").and_then(ox::leg_of).map(|l| l.xrp)?;
                let by = match (lp_token_out, eprice) {
                    (Some(tokens), _) => OneAsset::Tokens(tokens),
                    (None, Some(price)) => OneAsset::Price(price),
                    (None, None) => OneAsset::Amount(tx.fields.get("LPTokenOut").and_then(keylet::amount_mant_exp).filter(|m| m.0 > 0)),
                };
                Some(one_asset_deposit(pool_pre, amt, lpt, by, tfee, xrp))
            });
        if let Some(Err(verdict)) = single_adj {
            return verdict;
        }
        let single_adj: Option<(ox::Me, ox::Me)> = single_adj.and_then(|r| r.ok());
        // tfTwoAssetIfEmpty (reachable now that preclaim refuses a live pool,
        // finding 385) is `equalDepositInEmptyState` (AMMDeposit.cpp:
        // 1070-1088): both amounts verbatim, minting `ammLPTokens(amount,
        // amount2)` — never the placeholder below. deposit() refuses zero
        // tokens first. No specimen yet (campaign 16 only reached the
        // not-empty refusal).
        const TF_TWO_ASSET_IF_EMPTY: u64 = 0x0080_0000;
        let empty_state_tokens = if flags_dep & TF_TWO_ASSET_IF_EMPTY != 0 {
            let (Some(a), Some(b)) = (
                tx.fields.get("Amount").and_then(keylet::amount_mant_exp),
                tx.fields.get("Amount2").and_then(keylet::amount_mant_exp),
            ) else {
                return TxResult::Malformed;
            };
            let t = crate::tx::amm_swap::amm_lp_tokens(a, b);
            if t.0 == 0 {
                return TxResult::AmmInvalidTokens;
            }
            Some(t)
        } else {
            None
        };

        // Move the deposited side(s) depositor → AMM account (XRP or IOU
        // lines — move_leg handles both).
        for (i, f) in ["Amount", "Amount2"].iter().enumerate() {
            if let Some(v) = tx.fields.get(*f) {
                if let (Some(leg), Some(amt0)) = (ox::leg_of(v), keylet::amount_mant_exp(v)) {
                    let amt = match (sized, single_adj) {
                        (Some((a, _, _)), _) if i == 0 => a,
                        (Some((_, b, _)), _) => b,
                        (None, Some((a, _))) if i == 0 => a,
                        _ => amt0,
                    };
                    if amt.0 == 0 {
                        return TxResult::BadAmount; // `checkBalance` (finding 489)
                    } else {
                        // rippled re-checks each ACTUAL amount right before
                        // sending it (`checkBalance`, AMMDeposit.cpp:514-538
                        // — check, send, check, send; both branches verdict
                        // tecUNFUNDED_AMM). Preclaim passed the STATED
                        // amounts on the PRE-fee balance; by now the fee is
                        // gone and the amounts are the derived actuals.
                        //
                        // #106120152 8574794F calibrates it: stated XRP
                        // 14432011 equals the pre-fee liquid EXACTLY
                        // (15832011 − reserve(2) 1400000), so preclaim
                        // passes by zero margin; post-fee liquid 14431999
                        // is 12 drops short of the actual and mainnet
                        // refuses. Five specimens, all this shape.
                        if !deposit_leg_funded(
                            sandbox,
                            &tx.account,
                            &leg,
                            amt,
                            &amm_acct,
                            &lp_leg.cur,
                        ) {
                            return TxResult::UnfundedAmm;
                        }
                        ox::move_leg(sandbox, &tx.account, &amm_acct, &leg, amt);
                    }
                }
            }
        }
        // Mint LP tokens to the depositor: the tokens the mode's own sizing
        // computed, never the `LPTokenOut` field itself. Finding 155: a
        // two-asset deposit mints its SIZED tokens; the field is a floor there
        // (checked above). Finding 408: every single-asset mode likewise —
        // tfSingleAsset mints what the Amount buys (the field is a minimum,
        // checked above) and tfOneAssetLPToken mints `adjustLPTokensOut(
        // LPTokenOut)`, the request rounded against the pool's balance. The
        // raw field and the 1e7 placeholder are left only for a pool with no
        // LPTokenBalance to size against.
        let minted = sized
            .map(|(_, _, t)| t)
            .filter(|t| t.0 > 0)
            .or(empty_state_tokens)
            .or_else(|| single_adj.map(|(_, t)| t))
            .or_else(|| tx.fields.get("LPTokenOut").and_then(keylet::amount_mant_exp).filter(|m| m.0 > 0))
            .unwrap_or((1_000_000_000_000_000, -8));
        // Finding 36 (#106644320 749D3E45): a deposit into an EMPTY pool
        // (every LP previously withdrew) revives it — rippled runs
        // initializeFeeAuctionVote so the reviving depositor takes the
        // auction slot and the vote, with the fee from the deposit's own
        // TradingFee field (AMMDeposit.cpp:475-478).
        let was_empty = ox::json_at(sandbox, &amm_key)
            .and_then(|o| {
                o["LPTokenBalance"]["value"]
                    .as_str()
                    .map(|s| keylet::amount_mant_exp(&serde_json::Value::String(s.to_string())))
            })
            .flatten()
            .map(|m| m.0 == 0)
            .unwrap_or(false);
        if std::env::var("DX_AMMDEP").is_ok() {
            let cur = ox::json_at(sandbox, &amm_key)
                .and_then(|o| o["LPTokenBalance"]["value"].as_str().map(str::to_string));
            eprintln!("DX_AMMDEP minted={minted:?} lp_pre={cur:?} sized={sized:?} single_adj={single_adj:?}");
        }
        ox::move_leg(sandbox, &amm_acct, &tx.account, &lp_leg, minted);
        bump_lp_balance(sandbox, &amm_key, minted, true);
        // Finding 490: `checkAMMPrecisionLoss` (AMMDeposit.cpp:528-537).
        if !pool_covers_tokens(sandbox, tx) {
            return TxResult::PrecisionLoss;
        }
        if std::env::var("DX_AMMDEP").is_ok() {
            let post = ox::json_at(sandbox, &amm_key)
                .and_then(|o| o["LPTokenBalance"]["value"].as_str().map(str::to_string));
            eprintln!("DX_AMMDEP lp_post={post:?}");
        }
        if was_empty {
            let tfee = tx
                .fields
                .get("TradingFee")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u16;
            initialize_fee_auction_vote(sandbox, &amm_key, &tx.account, tfee, &lp_leg);
        }
        TxResult::Success
    }
}

/// Tear down an emptied LPToken trust line: delete it, drop it from BOTH owner
/// directories, and release the reserve on each side.
///
/// The AMM side is the ISSUER of the LPToken, so `move_leg` never touches it —
/// the teardown has to be explicit. rippled gets this for free because burning
/// the tokens runs the ordinary trust-line delete, which fires the moment the
/// balance reaches zero and both sides are default.
fn tear_down_lp_line(
    sandbox: &mut Sandbox,
    who: &[u8; 20],
    amm_acct: &[u8; 20],
    lp_key: xrpl_core::types::Hash256,
    lp_line: &serde_json::Value,
) {
    // …and ONLY when the LP's side is in default state. A plain withdraw
    // burns via redeemIOU — the ORDINARY line machinery — and trustDelete's
    // conditions apply: the LP-side limit must be zero and no quality
    // settings present, else the zeroed line SURVIVES as Modified.
    // (`deleteAMMTrustLine`, which deletes unconditionally, runs only when
    // the AMM itself is deleted.) #106024169 430F1F12: rKHB6QGL set a
    // 10000000 limit on its LPToken line; mainnet zeroes and keeps it —
    // we deleted it plus the whole directory cascade, 8v5.
    let (my_limit, my_q_in, my_q_out) = if who < amm_acct {
        ("LowLimit", "LowQualityIn", "LowQualityOut")
    } else {
        ("HighLimit", "HighQualityIn", "HighQualityOut")
    };
    let limit_zero = lp_line[my_limit]["value"].as_str().map(|v| v == "0").unwrap_or(true);
    let quality_zero = lp_line.get(my_q_in).is_none() && lp_line.get(my_q_out).is_none();
    // …and the REST of rippleCreditIOU's guard (TokenHelpers.cpp:702-716),
    // the rule `line_adjust` already applies to ordinary lines: the LP's
    // reserve bit is set, its NoRipple bit DIFFERS from its account's
    // DefaultRipple, and its side is not frozen. Finding 168 (#106766906
    // 29526F1B): rEWLR7's LP line carried lsfLowNoRipple while the account
    // has DefaultRipple — a non-default line — so mainnet zeroed and KEPT it
    // (OwnerCount 709 untouched); we deleted it and took 708.
    let flags = lp_line["Flags"].as_u64().unwrap_or(0);
    let (my_reserve, my_no_ripple, my_freeze, their_reserve): (u64, u64, u64, u64) = if who < amm_acct {
        (0x0001_0000, 0x0010_0000, 0x0040_0000, 0x0002_0000)
    } else {
        (0x0002_0000, 0x0020_0000, 0x0080_0000, 0x0001_0000)
    };
    let default_ripple = ox::json_at(sandbox, &keylet::account_root_key(who))
        .and_then(|a| a["Flags"].as_u64())
        .map(|f| f & 0x0080_0000 != 0)
        .unwrap_or(false);
    let default_state = flags & my_reserve != 0
        && (flags & my_no_ripple != 0) != default_ripple
        && flags & my_freeze == 0
        && limit_zero
        && quality_zero;
    if !default_state {
        // Zero the balance in place; the line stays.
        let mut line = lp_line.clone();
        if let Some(b) = line.get_mut("Balance") {
            b["value"] = serde_json::Value::String("0".to_string());
        }
        sandbox.write(lp_key, serde_json::to_vec(&line).unwrap_or_default());
        return;
    }
    if flags & their_reserve != 0 {
        // The LP's reserve is released but the pool's side holds one:
        // `bDelete = !saBalance && !receiverReserveFlag` fails — the line
        // stays at zero with the LP's reserve bit cleared.
        let mut line = lp_line.clone();
        if let Some(b) = line.get_mut("Balance") {
            b["value"] = serde_json::Value::String("0".to_string());
        }
        line["Flags"] = serde_json::Value::from(flags & !my_reserve);
        crate::tx::sponsor::line_side_gone(sandbox, &mut line, who > amm_acct, who);
        sandbox.write(lp_key, serde_json::to_vec(&line).unwrap_or_default());
        return;
    }
    let node = |field: &str| {
        lp_line.get(field).and_then(|v| v.as_str()).and_then(|s| u64::from_str_radix(s, 16).ok())
    };
    let (w_node, a_node) = if who < amm_acct { ("LowNode", "HighNode") } else { ("HighNode", "LowNode") };
    // rippleCreditIOU zeroes the balance and clears the LP's reserve bit on the SLE, then trustDelete erases that
    // SLE ("Want to reflect balance to zero even if we are deleting line", TokenHelpers.cpp:779), so the
    // DeletedNode's FinalFields carry Balance 0 (mainnet #107645345 B261F6DA5A21 and 5 more, soak #47).
    let mut line = lp_line.clone();
    if let Some(b) = line.get_mut("Balance") {
        b["value"] = serde_json::Value::String("0".to_string());
    }
    line["Flags"] = serde_json::Value::from(flags & !my_reserve);
    // ONLY the holder's count falls. The pool is the LP token's ISSUER and
    // never pays reserve on these lines — rippled's deleteAMMTrustLine
    // adjusts the NON-AMM side alone (AMMUtils), the trustCreate rule
    // ("charge the CREATOR only") seen from the teardown end. #106455156
    // 713DEF80 (full LP redemption): mainnet threads the pool root
    // untouched at OwnerCount 1 and takes the holder 80 → 79; decrementing
    // the pool here wrote its root to 0 — the replay's ledger-end diff was
    // the only instrument that saw it (OwnerCount has no valcheck field).
    crate::tx::sponsor::line_side_gone(sandbox, &mut line, who > amm_acct, who);
    sandbox.write(lp_key, serde_json::to_vec(&line).unwrap_or_default());
    sandbox.delete(lp_key);
    crate::ledger::directory::owner_dir_remove(sandbox, who, &lp_key, node(w_node), false);
    crate::ledger::directory::owner_dir_remove(sandbox, amm_acct, &lp_key, node(a_node), false);
}

/// `deleteAMMAccount` — the last LP's withdrawal leaves LPTokenBalance at
/// zero and the whole AMM is dismantled. `deleteAMMTrustLines`
/// (AMMUtils.cpp:237-280) walks the pool's WHOLE owner directory through
/// `cleanupOnAccountDelete` and deletes every trust line in it with
/// `deleteAMMTrustLine` (View.cpp:3485-3528): the pool's asset lines and any
/// other account's zero-balance LP-token line alike, each unlinked from both
/// owner directories, reserve-side OwnerCounts adjusted per the line's
/// lsfLow/HighReserve flags (rippled trustDelete's rule). Then the AMM object
/// leaves the pool's owner directory, which is now empty and goes with it,
/// and the pool AccountRoot itself is erased. An XRP pool side has no line to
/// remove; the pool's XRP disposition on deletion is unmodeled (no specimen —
/// 419A5D2C is IOU/IOU). Finding 409 (#107330165 01DF0E1D0AE0): walking only
/// the two asset lines left a holder's LP-token line, its OwnerCount and the
/// pool's root page standing.
///
/// Whether all of it went. Finding 476: at most 512 entries are looked at, the pool's own among them; beyond that the lines before stay deleted and
/// the pool stays, empty (tecINCOMPLETE). Finding 471: a line that still holds something is tecINTERNAL.
pub(crate) fn delete_amm(sandbox: &mut Sandbox, amm_key: &xrpl_core::types::Hash256, amm_acct: &[u8; 20]) -> Result<bool, TxResult> {
    use crate::tx::offer as ox;
    const MAX_ENTRIES: usize = 512;
    let dir_root = keylet::owner_dir_key(amm_acct);
    let mut lines = Vec::new();
    let mut page_key = dir_root;
    let mut seen = 0;
    'pages: loop {
        let Some(page) = ox::json_at(sandbox, &page_key) else { break };
        for idx in page.get("Indexes").and_then(|v| v.as_array()).into_iter().flatten() {
            let Some(k) = idx
                .as_str()
                .and_then(|s| hex::decode(s).ok())
                .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
            else {
                continue;
            };
            let k = xrpl_core::types::Hash256(k);
            seen += 1;
            if seen > MAX_ENTRIES {
                break 'pages;
            }
            if ox::json_at(sandbox, &k).is_some_and(|o| matches!(o["LedgerEntryType"].as_str(), Some("RippleState" | "MPToken"))) {
                lines.push(k);
            }
        }
        let next = page.get("IndexNext").map(ox::dirnum).unwrap_or(0);
        if next == 0 {
            break;
        }
        page_key = keylet::dir_page_key(&dir_root, next);
    }
    for lkey in lines {
        let Some(mut line) = ox::json_at(sandbox, &lkey) else { continue };
        if line["LedgerEntryType"] == "MPToken" {
            // A pool's own holding: gone with it, and never counted for its owner count.
            let page = line.get("OwnerNode").map(ox::dirnum);
            sandbox.delete(lkey);
            crate::ledger::directory::owner_dir_remove(sandbox, amm_acct, &lkey, page, false);
            continue;
        }
        if ox::signed_value(&line["Balance"]).1 .0 != 0 {
            return Err(TxResult::TecInternal);
        }
        let flags = line["Flags"].as_u64().unwrap_or(0);
        let node = |field: &str| {
            line.get(field).and_then(|v| v.as_str()).and_then(|s| u64::from_str_radix(s, 16).ok())
        };
        let party = |side: &str| line[side]["issuer"].as_str().and_then(ox::decode20);
        let (Some(low), Some(high)) = (party("LowLimit"), party("HighLimit")) else { continue };
        sandbox.delete(lkey);
        crate::ledger::directory::owner_dir_remove(sandbox, &low, &lkey, node("LowNode"), false);
        crate::ledger::directory::owner_dir_remove(sandbox, &high, &lkey, node("HighNode"), false);
        if flags & 0x0001_0000 != 0 {
            crate::tx::sponsor::line_side_gone(sandbox, &mut line, false, &low); // lsfLowReserve
        }
        if flags & 0x0002_0000 != 0 {
            crate::tx::sponsor::line_side_gone(sandbox, &mut line, true, &high); // lsfHighReserve
        }
    }
    if seen > MAX_ENTRIES {
        return Ok(false);
    }
    let amm_hint = ox::json_at(sandbox, amm_key)
        .and_then(|o| o.get("OwnerNode").and_then(|v| v.as_str()).map(str::to_string))
        .and_then(|s| u64::from_str_radix(&s, 16).ok());
    sandbox.delete(*amm_key);
    crate::ledger::directory::owner_dir_remove(sandbox, amm_acct, amm_key, amm_hint, false);
    // deleteAMMAccount (AMMHelpers.cpp:787): `if (sb.exists(ownerDirKeylet) && !sb.emptyDirDelete(ownerDirKeylet))`.
    crate::ledger::directory::empty_dir_delete(sandbox, &dir_root);
    sandbox.delete(keylet::account_root_key(amm_acct));
    Ok(true)
}

/// `deleteAMMAccountIfEmpty`, once the last token is burnt: the pool goes, with the LPTokenBalance it had before (it is written only where the pool
/// stays; mainnet #107662483 88C9F7289CD1: FinalFields.LPTokenBalance 135137.78…, no PreviousFields).
fn delete_emptied_amm(sandbox: &mut Sandbox, amm_key: &xrpl_core::types::Hash256, amm_acct: &[u8; 20], before: Option<&serde_json::Value>) -> Result<(), TxResult> {
    use crate::tx::offer as ox;
    let emptied = ox::json_at(sandbox, amm_key);
    if let Some(b) = before {
        ox::put_json(sandbox, *amm_key, b);
    }
    if !delete_amm(sandbox, amm_key, amm_acct)? {
        if let Some(e) = emptied {
            ox::put_json(sandbox, *amm_key, &e);
        }
    }
    Ok(())
}

/// `checkAMMPrecisionLoss` after a deposit or a withdrawal under fixCleanup3_3_0: whether what the pool still has covers the tokens that are out.
fn pool_covers_tokens(sandbox: &Sandbox, tx: &TxFields) -> bool {
    !crate::ledger::amendments::fix_cleanup_3_3_0(sandbox) || !lp_tokens_uncovered(tx, sandbox)
}

/// rippled `initializeFeeAuctionVote` (AMMHelpers.cpp:791-845), run when a
/// deposit REVIVES an empty pool (AMMDeposit.cpp:475-478) and on AMMCreate:
/// the depositor takes the auction slot for free — Expiration = parent close
/// + 24h, Price = zero LP tokens, stale AuthAccounts dropped
/// (fixCleanup3_2_0) — the vote slots reset to the depositor alone at full
/// weight, and the pool TradingFee becomes the caller-supplied fee (omitted
/// when zero, like every SoeDefault).
/// AMMWithdraw.cpp:568-593 `withdraw()` — once the burn and the ACTUAL
/// amounts are known, rippled refuses tecAMM_BALANCE, in this order, when:
///
/// - one side of the pool is drained but not the other,
/// - every LP token is burned without draining both sides,
/// - more than the pool holds of either asset would leave.
///
/// `out2` is the second asset's actual amount, `None` for a one-asset
/// withdrawal — and rippled's `std::optional` compares unequal to any
/// balance, so a one-asset burn of the whole supply always fails the second
/// rule. Finding 225 (#106833279 26335D58F700: rBs98SrAo2 holds all
/// 13839233.81652656 LP tokens of the Sketch/YAGA pool and asks for the whole
/// Sketch side with tfOneAssetWithdrawAll — mainnet tecAMM_BALANCE, we paid
/// the side out and tore the pool down: twelve objects mainnet never wrote).
#[allow(clippy::too_many_arguments)]
fn withdraw_pool_guards(
    out1: crate::tx::offer::Me,
    cur1: crate::tx::offer::Me,
    out2: Option<crate::tx::offer::Me>,
    cur2: crate::tx::offer::Me,
    burn: crate::tx::offer::Me,
    lpt_total: crate::tx::offer::Me,
    tokens_v2: bool,
) -> Option<TxResult> {
    use crate::tx::offer as ox;
    let eq = |a: ox::Me, b: ox::Me| ox::me_cmp(a, b).is_eq();
    let out2_eq_cur2 = out2.is_some_and(|o| eq(o, cur2));
    if (eq(out1, cur1) && !out2_eq_cur2) || (out2_eq_cur2 && !eq(out1, cur1)) {
        return Some(TxResult::AmmBalance);
    }
    if eq(burn, lpt_total) && (!eq(out1, cur1) || !out2_eq_cur2) {
        return Some(TxResult::AmmBalance);
    }
    if ox::me_cmp(out1, cur1).is_gt() || out2.is_some_and(|o| ox::me_cmp(o, cur2).is_gt()) {
        return Some(TxResult::AmmBalance);
    }
    // MPTokensV2: nor may both sides go while some of the pool's token stays.
    if tokens_v2 && eq(out1, cur1) && !eq(burn, lpt_total) {
        return Some(TxResult::AmmBalance);
    }
    None
}

/// Whether what the pool holds no longer stands for its LP tokens (`checkAMMPrecisionLoss(view, ammSle, newLPTokenBalance)`).
///
/// Finding 259 — fixCleanup3_3_0 with fixAMMv1_3 (AMMWithdraw.cpp:440, AMMHelpers.cpp): once the payout and the burn are settled,
/// sqrt(pool1·pool2) must still cover the LPToken balance of record; a shortfall past the invariant's 1e-11 relative tolerance is
/// tecPRECISION_LOSS and nothing moves. A pool that is gone needs to cover nothing.
fn lp_tokens_uncovered(tx: &TxFields, sandbox: &Sandbox) -> bool {
    use crate::tx::amm_swap::{holds, n_mul, n_sqrt, Rnd};
    let legs = |f: &str| tx.fields.get(f).and_then(asset_leg);
    let (Some((amm_key, amm_acct, _)), Some(l1), Some(l2)) = (amm_ctx(tx, sandbox), legs("Asset"), legs("Asset2")) else { return false };
    let Some(pool) = crate::tx::offer::json_at(sandbox, &amm_key) else { return false };
    let Some(lpt) = pool.get("LPTokenBalance").and_then(keylet::amount_mant_exp) else { return false };
    let (p1, p2) = (holds(sandbox, &amm_acct, &l1), holds(sandbox, &amm_acct, &l2));
    let mean = match crate::tx::alphanet::pools::amplification(&pool) {
        Some(_) => crate::tx::alphanet::curves::stable_mean(&pool, p1, p2),
        None => n_sqrt(n_mul(p1, p2, Rnd::Near)),
    };
    amm_precision_lost(mean, lpt)
}

/// MPTokensV2, on no network but AlphaNet: it also changes a little of what pools of XRP and issued currencies do.
fn tokens_v2(sandbox: &Sandbox) -> bool {
    crate::ledger::amendments::enabled(sandbox, crate::ledger::amendments::MPTOKENS_V2)
}

pub(crate) fn initialize_fee_auction_vote(
    sandbox: &mut Sandbox,
    amm_key: &xrpl_core::types::Hash256,
    account: &[u8; 20],
    tfee: u16,
    lp_leg: &crate::tx::offer::Leg,
) {
    use crate::tx::offer as ox;
    let Some(mut amm) = ox::json_at(sandbox, amm_key) else { return };
    let acct_hex = hex::encode(account);
    let mut ve = serde_json::json!({
        "Account": acct_hex,
        "VoteWeight": 100_000u64,
    });
    if tfee != 0 {
        ve["TradingFee"] = serde_json::json!(tfee);
    }
    amm["VoteSlots"] = serde_json::json!([{ "VoteEntry": ve }]);
    if tfee == 0 {
        if let Some(o) = amm.as_object_mut() {
            o.remove("TradingFee");
        }
    } else {
        amm["TradingFee"] = serde_json::json!(tfee);
    }
    let exp = sandbox.base().header.close_time as u64 + 86_400;
    let mut slot = serde_json::json!({
        "Account": hex::encode(account),
        "Expiration": exp,
        "Price": {
            "currency": hex::encode_upper(lp_leg.cur),
            "issuer": hex::encode(lp_leg.issuer),
            "value": "0",
        },
    });
    let dfee = tfee / 10;
    if dfee != 0 {
        slot["DiscountedFee"] = serde_json::json!(dfee);
    }
    // Whole-object replacement drops any stale AuthAccounts, matching the
    // fixCleanup3_2_0 makeFieldAbsent.
    amm["AuctionSlot"] = slot;
    ox::put_json(sandbox, *amm_key, &amm);
}

/// Pay out BOTH pool assets in proportion to `tokens / total_lp`.
///
/// rippled's `equalWithdrawTokens` (AMMWithdraw.cpp:790-850):
///     frac            = tokensAdj / lptAMMBalance
///     amountWithdraw  = getRoundedAsset(amountBalance,  frac, IsDeposit::No)
///     amount2Withdraw = getRoundedAsset(amount2Balance, frac, IsDeposit::No)
/// IsDeposit::No rounds DOWN, which is what `me_muldiv(.., false)` does.
///
/// Shared by the tfWithdrawAll path (tokens = the LP's whole balance) and the
/// fixAMMv1_3 `adjustLPTokens` for a withdrawal (AMMHelpers.cpp:181-189,
/// via AMMWithdraw.cpp:752-761 `adjustLPTokensIn`, which exempts the
/// WithdrawAll flags): the requested tokens snap to the precision of the
/// pool's LPTokenBalance — `(lpTokens − lptAMMBalance) + lptAMMBalance`
/// under Downward rounding, i.e. the negative intermediate rounds its
/// magnitude UP and the sum rounds DOWN. Finding 175 (#106782285 A4B18D75):
/// rPLvYSKR asks 38534539.5663724 of a 1143652631.196906 pool; rippled
/// burns 38534539.566372, the LP keeps 0.0000004 and the line SURVIVES
/// (OwnerCount 73), and the BEAR out is 1547978.251529562 from that
/// fraction rounded down. We burned the request verbatim, deleted the line
/// and paid 1547978.251529578.
fn adjust_lp_tokens_in(tokens: (u128, i32), total_lp: (u128, i32)) -> (u128, i32) {
    use crate::tx::amm_swap::{n_sub, Rnd};
    use crate::tx::offer as ox;
    if ox::me_cmp(tokens, total_lp).is_ge() {
        return tokens;
    }
    // Two STAmount operations: each result is an LP token amount (`st_iou`).
    let d = crate::tx::amm_swap::st_iou(n_sub(total_lp, tokens, Rnd::Up), Rnd::Up);
    crate::tx::amm_swap::st_iou(n_sub(total_lp, d, Rnd::Down), Rnd::Down)
}
/// tfLPToken path (tokens = the requested LPTokenIn).
fn payout_proportional(
    sandbox: &mut Sandbox,
    tx: &TxFields,
    amm_acct: &[u8; 20],
    tokens: (u128, i32),
    total_lp: (u128, i32),
    withdraw_all: bool,
    pre_fee_xrp: u128,
) -> Result<(), TxResult> {
    payout_proportional_to(sandbox, tx, amm_acct, &tx.account, tokens, total_lp, withdraw_all, pre_fee_xrp).map(|_| ())
}

/// Same proportional two-asset payout, but to an arbitrary beneficiary
/// (AMMClawback withdraws FOR THE HOLDER), returning the paid shares so the
/// clawback can move them on to the issuer.
/// Each pool asset paid out by a proportional withdrawal, with its share.
type LegShares = Vec<(crate::tx::offer::Leg, (u128, i32))>;

#[allow(clippy::too_many_arguments)]
fn payout_proportional_to(
    sandbox: &mut Sandbox,
    tx: &TxFields,
    amm_acct: &[u8; 20],
    who: &[u8; 20],
    tokens: (u128, i32),
    total_lp: (u128, i32),
    withdraw_all: bool,
    pre_fee_xrp: u128,
) -> Result<LegShares, TxResult> {
    use crate::tx::offer as ox;
    let asset_leg = |v: &serde_json::Value| -> Option<ox::Leg> {
        if v.get("currency").and_then(|c| c.as_str()) == Some("XRP") {
            return Some(ox::Leg { xrp: true, cur: [0u8; 20], issuer: [0u8; 20] });
        }
        let mut amt = v.clone();
        amt["value"] = serde_json::json!("0");
        ox::leg_of(&amt)
    };
    // BOTH SIDES ARE COMPUTED BEFORE EITHER MOVES. rippled refuses an equal
    // withdrawal outright when a side rounds away:
    //     // ... the requested amount of LP tokens is likely too small and
    //     // results in one-sided pool withdrawal due to round off. Fail so
    //     // the user withdraws more tokens.
    //     if (amountWithdraw == beast::kZero || amount2Withdraw == beast::kZero)
    //         return {tecAMM_FAILED, ...};                (AMMWithdraw.cpp:840-845)
    // Skipping the zero side and paying the other is exactly the one-sided
    // withdrawal that check exists to prevent, so the sides must be known
    // before anything is written.
    //
    // #106014913 5788637E (tfWithdrawAll): 0.000001 LP against a supply of
    // 1471789206.03 is a fraction of 6.794e-16, so the XRP side of a
    // 34347264193-drop pool comes to 0.000023 drops — ZERO — while the XRG side
    // is 4.781e-08. Mainnet claims the fee with tecAMM_FAILED; we paid out the
    // XRG side alone in 8 mutations.
    //
    // Finding 406: the sides in the pool object's Asset/Asset2 order, which is the order they are paid
    // and each one's reserve checked. Only tfWithdrawAll and tfLPToken come here, and neither carries
    // Amount or Amount2, so `AMMWithdraw::applyGuts` calls `ammHolds(view, ammSle, nullopt, nullopt,
    // ...)`, which answers in the object's order, not the transaction's (AMMDeposit's LP-token mode
    // reads it the same way). #107299319 1E5C6C1A9257: the transaction named BCFT/XRP, the object
    // stores XRP/BCFT; rippled paid the XRP side first and the BCFT side's reserve check saw it.
    let pool_obj = amm_key_from_asset_fields(tx).and_then(|k| ox::json_at(sandbox, &k));
    let mut shares: Vec<(ox::Leg, (u128, i32))> = Vec::new();
    for f in ["Asset", "Asset2"] {
        let side = match &pool_obj { Some(o) => o.get(f), None => tx.fields.get(f) };
        let Some(v) = side else { continue };
        let Some(leg) = asset_leg(v) else { continue };
        let pool = crate::tx::amm_swap::holds(sandbox, amm_acct, &leg);
        // TWO separate 16-digit steps, not a fused muldiv. rippled's
        // `equalWithdrawTokens` computes `frac = tokens / lptAMMBalance` and
        // then `getRoundedAsset(balance, frac, IsDeposit::No)` =
        // `multiply(balance, frac, Downward)`, so `frac` is rounded to 16
        // digits BEFORE it multiplies. A fused muldiv keeps the intermediate
        // exact — more accurate than rippled, and therefore wrong.
        //
        // #105796380 2437575D (tfWithdrawAll) is the specimen: the withdrawer's
        // Jocker line lands …890599 against mainnet's …890600, one ulp.
        // Findings 31+32 (#106629211 7ED17A0F, ONE tfWithdrawAll paying an
        // ARMY/DROP two-IOU pool): under fixAMMv1_3 the FRACTION rounds UP
        // and both asset products round DOWN — the unique pair satisfying
        // BOTH sides of the same withdrawal (DROP wanted …2140 where
        // frac-nearest×down lands …2139; ARMY wanted …065 where up lands
        // …066). The dust calibrator #106014913 5788637E stays correct: a
        // ceiled dust fraction times the pool still FLOORS to zero and the
        // one-sided check fails with tecAMM_FAILED. PRE-amendment the legacy
        // nearest fraction stands — the census's #105880685 (one ULP HIGH
        // under an unconditional ceil) is the pre-era calibrator. rippled
        // splits on rules().enabled(fixAMMv1_3) (AMMHelpers getRoundedAsset).
        // F54 (#106692584 B27127D6, tfWithdrawAll Jocker/XRP): the mode
        // fork was a PHANTOM. #106629211's "ceil uniquely required" was
        // under-determined — with the withdrawer-line add and the pool-line
        // subtract both quantizing at their own exponents, frac-…2139 and
        // frac-…2140 land BYTE-IDENTICAL lines on BOTH sides, so that
        // specimen never distinguished ceil from nearest. The fresh
        // specimen does: ceil hands the withdrawer …615 where mainnet's
        // …613 demands the nearest fraction, and the nearest fraction also
        // satisfies #105880685 (partial), #106629211 (indifferent) and the
        // dust calibrator #106014913 (a ceiled OR nearest dust fraction
        // still floors the XRP side to zero → tecAMM_FAILED). One rule,
        // all modes: frac = divide(tokensAdj, lptAMMBalance) under Number
        // nearest, products DOWNWARD (getRoundedAsset, IsDeposit::No).
        // F61: this `frac` is rippled's STAmount `divide(tokensAdj,
        // lptAMMBalance, noIssue())` (AMMWithdraw.cpp:797), which carries the
        // legacy +5 into Number's nearest canonicalisation — not the `Number`
        // division of the two-asset paths. See `st_divide_legacy`.
        let _ = withdraw_all;
        let frac = ox::st_divide_legacy(tokens, total_lp);
        let share = mul_directed(pool, frac, false, leg.xrp);
        if std::env::var("DX_AMMWD").is_ok() {
            eprintln!(
                "DX_AMMWD {f} pool={pool:?} tokens={tokens:?} total_lp={total_lp:?} frac={frac:?} share={share:?}"
            );
        }
        shares.push((leg, share));
    }
    // A side that rounded to zero fails the whole withdrawal — nothing written.
    if shares.iter().any(|(_, sh)| sh.0 == 0) {
        return Err(TxResult::AmmFailed);
    }
    // Finding 471: withdraw()'s own guards (AMMWithdraw.cpp:591-640), more tokens than the pool has given out first.
    if ox::me_cmp(tokens, total_lp).is_gt() {
        return Err(TxResult::TecInternal);
    }
    if let [(l1, s1), (l2, s2)] = shares.as_slice() {
        let has = |l: &ox::Leg| crate::tx::amm_swap::holds(sandbox, amm_acct, l);
        if let Some(refused) = withdraw_pool_guards(*s1, has(l1), Some(*s2), has(l2), tokens, total_lp, tokens_v2(sandbox)) {
            return Err(refused);
        }
    }
    // Finding 399: rippled's `withdraw()` runs `sufficientReserve` for EACH asset right before its
    // send, in every mode (AMMWithdraw.cpp:765/785) — these two-asset equal withdrawals included.
    // #107210679 D214A6C8C464: a tfWithdrawAll at OwnerCount 9 with 2.799986 XRP and no line for
    // either asset; mainnet tecINSUFFICIENT_RESERVE, we paid both sides. The caller restores the
    // snapshot, so a failure on the second asset also undoes the first.
    for (leg, share) in &shares {
        if !withdraw_reserve_ok(sandbox, who, leg, pre_fee_xrp) {
            return Err(TxResult::InsufficientReserve);
        }
        ox::move_leg(sandbox, amm_acct, who, leg, *share);
    }
    Ok(shares)
}

// ─── AMMWithdraw ───

pub struct AMMWithdrawTransactor;

/// Finding 156 — `AMMWithdraw::withdraw`'s `sufficientReserve` (fixAMMv1_2):
/// an IOU the account holds NO trust line for costs a new object, and the
/// check is TrustSet's — nothing owed while the account owns fewer than two
/// objects, else base + increment × (OwnerCount + 1) — against
/// `max(priorBalance, balance)` (AMMWithdraw.cpp:705): the balance before the
/// fee, or the live balance if that is higher. Run for every asset delivered,
/// right before its send, so a line created for the first asset raises the
/// second asset's bar. #106752895 BFEB6847B8E9 (rJd4HMcu, a single-asset
/// withdraw of 22,222,222 FUZZY with no FUZZY line): mainnet returns
/// tecINSUFFICIENT_RESERVE; we created the line and paid out.
/// Finding 401 — #107219029 A64B897016E6: the live balance matters when the
/// XRP side is sent first (Asset = XRP): the IOU side's check then sees the
/// XRP already withdrawn. Comparing the pre-fee balance alone refused a
/// withdrawal mainnet accepted.
/// Finding 405 — #107278773 784FE06097CB: no exemption for the issuer. The
/// check asks only whether `keylet::trustLine(account, issue)` exists, and an
/// issuer never has a line to itself, so its own currency is checked too
/// (rJENNivB, 1.41 XRP at OwnerCount 2, withdrawing its 001: mainnet
/// tecINSUFFICIENT_RESERVE; we exempted it and paid out).
fn withdraw_reserve_ok(sandbox: &Sandbox, account: &[u8; 20], leg: &crate::tx::offer::Leg, pre_fee_xrp: u128) -> bool {
    use crate::tx::offer as ox;
    if leg.xrp {
        return true;
    }
    if ox::json_at(sandbox, &keylet::ripple_state_key(account, &leg.issuer, &leg.cur)).is_some() {
        return true;
    }
    let Some(root) = ox::json_at(sandbox, &keylet::account_root_key(account)) else { return true };
    let reserve = if crate::tx::sponsor::owns(&root) < 2 { 0 } else { crate::tx::sponsor::reserve(sandbox, &root, 1, 0) as u128 };
    let balance: u128 = root["Balance"].as_str().and_then(|s| s.parse().ok()).unwrap_or(0);
    pre_fee_xrp.max(balance) >= reserve
}

impl Transactor for AMMWithdrawTransactor {
    /// `applyGuts` and `equalWithdrawTokens` catch what the amounts throw.
    fn thrown_as(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        pool_thrown_as(tx, sandbox, 0x0003_0000)
    }

    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "AMMWithdraw" { return TxResult::Malformed; }
        if tx.fee_missing() { return TxResult::BadFee; }
        if tx.fields.get("Asset").is_none() || tx.fields.get("Asset2").is_none() {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    /// With a token in the pool, only where tokens trade.
    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        if token_but_no_trade(tx, rules) { TxResult::Disabled } else { self.preflight(tx) }
    }

    /// rippled `AMMWithdraw::preclaim` (AMMWithdraw.cpp:184-317), line for
    /// line. The balances come from `ammHolds` under IgnoreFreeze — a frozen
    /// asset is refused by the freeze test, not read as an empty pool.
    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let curve = crate::tx::alphanet::pools::curve(tx, sandbox);
        // Of a range or of a bin; two assets of one worth go the way of every pool.
        if curve == 1 || curve == 3 {
            return crate::tx::alphanet::pools::withdraw_preclaim(tx, sandbox, curve);
        }
        if crate::tx::alphanet::token_pools::ours(tx, curve) {
            return crate::tx::alphanet::token_pools::withdraw_preclaim(tx, sandbox, curve);
        }
        use crate::tx::offer as ox;
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) { return TxResult::NoAccount; }
        let amm_key = match amm_key_from_asset_fields(tx) {
            Some(key) => {
                if !sandbox.exists(&key) { return missing_pool(sandbox, TxResult::NoEntry); }
                key
            }
            None => return TxResult::Malformed,
        };
        let Some((_, amm_acct, lp_leg)) = amm_ctx(tx, sandbox) else { return TxResult::NoEntry };
        let Some(amm) = ox::json_at(sandbox, &amm_key) else { return TxResult::NoEntry };
        let lpt = amm["LPTokenBalance"]["value"]
            .as_str()
            .and_then(|s| keylet::amount_mant_exp(&serde_json::Value::String(s.to_string())));
        if lpt.is_some_and(|m| m.0 == 0) {
            return TxResult::AmmEmpty;
        }
        let fix330 = crate::ledger::amendments::fix_cleanup_3_3_0(sandbox);
        // `checkAmount(amount, balance)`: more than the pool holds is
        // tecAMM_BALANCE, then requireAuth (WeakAuth), then the era's freeze
        // test — fixCleanup3_3_0's `checkWithdrawFreeze` with the withdrawer as
        // both submitter and destination (finding 386: its deep-freeze test
        // was missing), else checkFrozen on the pool account and
        // checkIndividualFrozen on the withdrawer.
        let check_amount = |leg: &ox::Leg, amt: ox::Me, balance: ox::Me| -> TxResult {
            if ox::me_cmp(amt, balance).is_gt() {
                return TxResult::AmmBalance;
            }
            if let Some(t) = ox::require_auth_ter(sandbox, leg, &tx.account, false) {
                if t != TxResult::Success { return t; }
            }
            if fix330 {
                return check_withdraw_freeze(sandbox, &amm_acct, &tx.account, &tx.account, leg);
            }
            for who in [&amm_acct, &tx.account] {
                if let Some(t) = ox::frozen_ter(sandbox, leg, who) {
                    if t != TxResult::Success { return t; }
                }
            }
            TxResult::Success
        };
        // A pool cannot pay out more of an asset than it holds (#105763689
        // 740D41D6 asks for 50950 drops from a pool holding 43921).
        for f in ["Amount", "Amount2"] {
            let Some(v) = tx.fields.get(f) else { continue };
            let (Some(leg), Some(amt)) = (ox::leg_of(v), keylet::amount_mant_exp(v)) else { continue };
            let t = check_amount(&leg, amt, crate::tx::amm_swap::holds(sandbox, &amm_acct, &leg));
            if t != TxResult::Success { return t; }
        }
        // Then the LP position, in rippled's order and with rippled's split
        // (AMMWithdraw.cpp:283-299):
        //     if (lpTokens <= beast::kZero)              return tecAMM_BALANCE;
        //     if (*lpTokensWithdraw > lpTokens)          return tecAMM_INVALID_TOKENS;
        // Holding NONE is a balance failure; holding SOME BUT TOO FEW is an
        // invalid-tokens one, and the two are different result codes.
        //
        // #106308202 4D96E855: tfOneAssetLPToken burning 100000 LP against a
        // position of 40000, so mainnet answers tecAMM_INVALID_TOKENS. We had
        // no LP check at all and answered tecAMM_BALANCE — from the POOL check
        // above, because the pool's HONEY line was unhydrated and read as zero,
        // so `Amount 1 > 0` tripped first. Right code by luck, wrong reason.
        let lp_tokens = crate::tx::amm_swap::holds(sandbox, &tx.account, &lp_leg);
        if ox::me_is_zero(lp_tokens) {
            return TxResult::AmmBalance;
        }
        const TF_LP_TOKEN: u64 = 0x0001_0000;
        const TF_WITHDRAW_ALL: u64 = 0x0002_0000;
        const TF_ONE_ASSET_WITHDRAW_ALL: u64 = 0x0004_0000;
        let flags = tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);
        // Finding 456: tokens that are not this pool's, asked of LPTokenIn before how many they are and of EPrice after.
        if tx.fields.get("LPTokenIn").is_some_and(|v| !same_asset(v, &lp_leg)) {
            return TxResult::BadAmmTokens;
        }
        // tokensWithdraw(): the whole position under either WithdrawAll flag.
        if flags & (TF_WITHDRAW_ALL | TF_ONE_ASSET_WITHDRAW_ALL) == 0 {
            if let Some(want) = tx.fields.get("LPTokenIn").and_then(keylet::amount_mant_exp) {
                if ox::me_cmp(want, lp_tokens).is_gt() {
                    return TxResult::AmmInvalidTokens;
                }
            }
        }
        if tx.fields.get("EPrice").is_some_and(|v| !same_asset(v, &lp_leg)) {
            return TxResult::BadAmmTokens;
        }
        // Finding 387 — tfLPToken and tfWithdrawAll pay out BOTH pool assets
        // without naming either, so `checkAmount` runs on the two pool
        // balances themselves (AMMWithdraw.cpp:307-313, in the pool's
        // Asset/Asset2 order): the freeze and auth tests the named-amount loop
        // above never reached. Testnet 6-13 F5FEFEF3A863 (P1's USD line
        // frozen) and 6-8 7440618478C3 (the withdrawer deep frozen for USD)
        // are tecFROZEN on the network; we paid both sides out.
        if flags & (TF_LP_TOKEN | TF_WITHDRAW_ALL) != 0 {
            for f in ["Asset", "Asset2"] {
                let Some(leg) = amm.get(f).and_then(asset_leg) else { continue };
                let balance = crate::tx::amm_swap::holds(sandbox, &amm_acct, &leg);
                let t = check_amount(&leg, balance, balance);
                if t != TxResult::Success { return t; }
            }
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        let curve = crate::tx::alphanet::pools::curve(tx, sandbox);
        // Of a range or of a bin; two assets of one worth go the way of every pool.
        if curve == 1 || curve == 3 {
            return crate::tx::alphanet::pools::withdraw(tx, sandbox, curve);
        }
        if crate::tx::alphanet::token_pools::ours(tx, curve) {
            return crate::tx::alphanet::token_pools::withdraw(tx, sandbox, curve);
        }
        // `checkAMMPrecisionLoss`, whichever way it is taken out: what is left must stand for the LP tokens that are left.
        let entry = sandbox.snapshot();
        let said = Self::pay_out(tx, sandbox);
        if said == TxResult::Success && crate::ledger::amendments::fix_cleanup_3_3_0(sandbox) && lp_tokens_uncovered(tx, sandbox) {
            sandbox.restore_snapshot(entry);
            return TxResult::PrecisionLoss;
        }
        said
    }
}

impl AMMWithdrawTransactor {
    fn pay_out(tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        use crate::tx::offer as ox;
        // Taken up front so a refusal discovered mid-payout leaves nothing
        // behind: tecAMM_FAILED on a rounded-away side is decided after the
        // one-asset branch may already have moved value.
        let snap = sandbox.snapshot();
        let Some((amm_key, amm_acct, lp_leg)) = amm_ctx(tx, sandbox) else {
            return TxResult::NoEntry;
        };
        // Finding 156: the reserve test compares against the balance before
        // the fee (`priorBalance`).
        let pre_fee_xrp: u128 = ox::json_at(sandbox, &keylet::account_root_key(&tx.account))
            .and_then(|a| a["Balance"].as_str().and_then(|b| b.parse::<u128>().ok()))
            .unwrap_or(0)
            + tx.account_fee() as u128;
        // The pool-balance, auth and freeze checks of every named amount, and
        // the LP position's zero / over-ask verdicts, are preclaim's now
        // (rippled's order: all before verifyAndAdjustLPTokenBalance).
        let lp_held = crate::tx::amm_swap::holds(sandbox, &tx.account, &lp_leg);
        // fixAMMv1_1: the sole LP's line is the LPTokenBalance of record.
        if let Err(e) =
            verify_and_adjust_lp_token_balance(sandbox, &amm_key, &amm_acct, &tx.account, &lp_leg, lp_held)
        {
            sandbox.restore_snapshot(snap);
            return e;
        }
        // tfWithdrawAll: redeem the LP's ENTIRE position — both pool assets out
        // in proportion to their LPToken share, ALL their LPTokens burned, and
        // the LPToken trust line torn down (deleted, dropped from BOTH owner
        // directories, a reserve released on each side). rippled AMMWithdraw
        // apply-side under tfWithdrawAll. #105787513 EDD6BA97 / #105796380
        // 2437575D: mainnet emits eight nodes; we emitted three (a fixed default
        // burn, no asset payout, the LP line only Modified to zero not deleted).
        // rippled's isWithdrawAll covers BOTH tfWithdrawAll (0x00020000) and
        // tfOneAssetWithdrawAll (0x00040000) — AMMWithdraw.cpp:1133-1138. We
        // only checked the first. #105929166 39E145693A80 carries Flags 262144
        // = tfOneAssetWithdrawAll, which I first misread as tfSingleAsset
        // (0x00080000). Under it the `Amount` is a MINIMUM, not the size of the
        // withdrawal: the LP burns their ENTIRE token balance and takes it out
        // in that one asset, which is why mainnet Deletes the LP line.
        const TF_WITHDRAW_ALL: u64 = 0x0002_0000;
        const TF_ONE_ASSET_WITHDRAW_ALL: u64 = 0x0004_0000;
        let wd_flags = tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);
        if wd_flags & (TF_WITHDRAW_ALL | TF_ONE_ASSET_WITHDRAW_ALL) != 0 {
            let lp_key = keylet::ripple_state_key(&tx.account, &amm_acct, &lp_leg.cur);
            let Some(lp_line) = ox::json_at(sandbox, &lp_key) else { return TxResult::Success };
            let (_neg, lp_bal) = ox::signed_value(&lp_line["Balance"]);
            if lp_bal.0 == 0 {
                return TxResult::Success;
            }
            let total_lp = ox::json_at(sandbox, &amm_key)
                .and_then(|o| o["LPTokenBalance"]["value"].as_str().map(str::to_string))
                .and_then(|s| keylet::amount_mant_exp(&serde_json::Value::String(s)))
                .unwrap_or(lp_bal);
            if wd_flags & TF_ONE_ASSET_WITHDRAW_ALL != 0 {
                // ONE asset out, sized by rippled's ammAssetOut against the
                // LP's whole token balance. `Amount` names the side (its value
                // is only a floor).
                if let Some(v) = tx.fields.get("Amount") {
                    if let Some(leg) = ox::leg_of(v) {
                        let bal = crate::tx::amm_swap::holds(sandbox, &amm_acct, &leg);
                        // F66: the slot holder withdraws at the DISCOUNTED fee (getTradingFee).
                        let tfee = ox::json_at(sandbox, &amm_key)
                            .map(|o| crate::tx::amm_swap::effective_trading_fee(sandbox, &o, &tx.account))
                            .unwrap_or(0);
                        if let Some(out) =
                            crate::tx::amm_swap::amm_asset_out(bal, total_lp, lp_bal, tfee, leg.xrp)
                        {
                            // singleWithdrawTokens (AMMWithdraw.cpp:1004-1016): the
                            // LP's whole position must buy at least `Amount`
                            // (`amount == 0 || amountWithdraw >= amount`), else
                            // tecAMM_FAILED. #106699133 6B6670FD (finding 68):
                            // 40.5M of 140.5M LP tokens as XRP alone against a
                            // 345.906940 XRP floor — mainnet failed it five ledgers
                            // running; we paid out.
                            let floor = keylet::amount_mant_exp(v).unwrap_or((0, 0));
                            if floor.0 > 0 && ox::me_cmp(out, floor).is_lt() {
                                sandbox.restore_snapshot(snap);
                                return TxResult::AmmFailed;
                            }
                            // Finding 225: the whole supply burned for ONE
                            // asset never drains both sides — tecAMM_BALANCE.
                            let other_bal = ["Asset", "Asset2"]
                                .iter()
                                .filter_map(|f| tx.fields.get(*f).and_then(asset_leg))
                                .find(|l| l.cur != leg.cur || l.issuer != leg.issuer)
                                .map(|l| crate::tx::amm_swap::holds(sandbox, &amm_acct, &l))
                                .unwrap_or((0, 0));
                            if ox::me_cmp(lp_bal, total_lp).is_gt() {
                                sandbox.restore_snapshot(snap);
                                return TxResult::TecInternal; // finding 471
                            }
                            if let Some(t) = withdraw_pool_guards(out, bal, None, other_bal, lp_bal, total_lp, tokens_v2(sandbox)) {
                                sandbox.restore_snapshot(snap);
                                return t;
                            }
                            // Whatever the amount is, also nothing (findings 156, 506).
                            if !withdraw_reserve_ok(sandbox, &tx.account, &leg, pre_fee_xrp) {
                                sandbox.restore_snapshot(snap);
                                return TxResult::InsufficientReserve;
                            }
                            ox::move_leg(sandbox, &amm_acct, &tx.account, &leg, out);
                        }
                    }
                }
            } else {
                // Both assets out, proportional to the redeemed LPToken share.
                if let Err(t) = payout_proportional(sandbox, tx, &amm_acct, lp_bal, total_lp, true, pre_fee_xrp) {
                    sandbox.restore_snapshot(snap);
                    return t;
                }
            }
            tear_down_lp_line(sandbox, &tx.account, &amm_acct, lp_key, &lp_line);
            let amm_before = ox::json_at(sandbox, &amm_key);
            bump_lp_balance(sandbox, &amm_key, lp_bal, false);
            // LAST LP OUT — the AMM dies with the withdrawal. rippled runs
            // deleteAMMAccountIfEmpty once LPTokenBalance hits zero:
            // `deleteAMMTrustLine` removes every pool line UNCONDITIONALLY
            // (the survive-at-zero rule above is for ORDINARY withdrawals),
            // then the AMM object and the pool ACCOUNT itself go. #106430239
            // 419A5D2C (tfWithdrawAll by the only LP): mainnet deletes the two
            // pool asset lines and the AMM object where we left them
            // zeroed-Modified — 12v12 with three ops flipped 1→2.
            // Finding 472: the precision test is asked of these two modes as of every other.
            if !pool_covers_tokens(sandbox, tx) {
                sandbox.restore_snapshot(snap);
                return TxResult::PrecisionLoss;
            }
            let lpt_zero = ox::json_at(sandbox, &amm_key)
                .and_then(|o| o["LPTokenBalance"]["value"].as_str().map(|v| v == "0"))
                .unwrap_or(false);
            if lpt_zero {
                if let Err(refused) = delete_emptied_amm(sandbox, &amm_key, &amm_acct, amm_before.as_ref()) {
                    sandbox.restore_snapshot(snap);
                    return refused;
                }
            }
            return TxResult::Success;
        }
        // tfLPToken (0x00010000): the LP names only how many LPTokens to redeem
        // and receives BOTH pool assets in proportion — there is no Amount /
        // Amount2 on the transaction at all. rippled's equalWithdrawTokens
        // (AMMWithdraw.cpp:790-850) pays out amountBalance*frac and
        // amount2Balance*frac where frac = LPTokenIn / lptAMMBalance.
        //
        // We only ever moved Amount/Amount2, found neither, and so paid out
        // nothing while still burning the tokens. #105880685 F2CCA2BD6FA4,
        // #105840045 41110275D9B7 (same XRP/FARM pool) and #105877543
        // 331E54E698CA: all our_muts=5 vs net_muts=8, the three missing nodes
        // being the two RippleStates and the AccountRoot the payout touches.
        //
        // Not modelled: rippled returns tecAMM_FAILED when either side rounds
        // to zero. LPTokenIn == lptAMMBalance is the full withdrawal — the
        // proportional payout at frac 1 pays both balances whole, and the
        // tail below then tears the AMM down (finding 256).
        let lp_token_in = tx.fields.get("LPTokenIn").and_then(keylet::amount_mant_exp);
        let has_explicit_amount =
            tx.fields.get("Amount").is_some() || tx.fields.get("Amount2").is_some();
        if let Some(tokens) = lp_token_in.filter(|t| t.0 > 0) {
            if !has_explicit_amount {
                if let Some(total_lp) = ox::json_at(sandbox, &amm_key)
                    .and_then(|o| o["LPTokenBalance"]["value"].as_str().map(str::to_string))
                    .and_then(|s| keylet::amount_mant_exp(&serde_json::Value::String(s)))
                {
                    let tokens_adj = adjust_lp_tokens_in(tokens, total_lp); // finding 175
                    if tokens_adj.0 == 0 {
                        sandbox.restore_snapshot(snap);
                        return TxResult::AmmInvalidTokens;
                    }
                    if let Err(t) = payout_proportional(sandbox, tx, &amm_acct, tokens_adj, total_lp, false, pre_fee_xrp) {
                        sandbox.restore_snapshot(snap);
                        return t;
                    }
                }
            }
        }

        // tfSingleAsset withdrawals name an Amount and NO LPTokenIn: the LP
        // tokens burned are DERIVED from what is taken out, and the pool
        // balance that derivation needs is the one BEFORE the payout below.
        const TF_LIMIT_LP_TOKEN_W: u64 = 0x0040_0000;
        let v13 = crate::ledger::amendments::enabled(sandbox, FIX_AMM_V1_3);
        let mut single_zero_tokens: Option<TxResult> = None;
        const TF_TWO_ASSET_W: u64 = 0x0010_0000;
        let single_asset_burn = if tx.fields.get("LPTokenIn").is_none() && wd_flags & (TF_LIMIT_LP_TOKEN_W | TF_TWO_ASSET_W) == 0 {
            (|| {
                let v = tx.fields.get("Amount")?;
                let leg = ox::leg_of(v)?;
                let withdraw = keylet::amount_mant_exp(v)?;
                let balance = crate::tx::amm_swap::holds(sandbox, &amm_acct, &leg);
                let total_lp = ox::json_at(sandbox, &amm_key)
                    .and_then(|o| o["LPTokenBalance"]["value"].as_str().map(str::to_string))
                    .and_then(|t| keylet::amount_mant_exp(&serde_json::Value::String(t)))?;
                // F66: the slot holder withdraws at the DISCOUNTED fee (getTradingFee).
                let tfee = ox::json_at(sandbox, &amm_key)
                    .map(|o| crate::tx::amm_swap::effective_trading_fee(sandbox, &o, &tx.account))
                    .unwrap_or(0);
                // `singleWithdraw` (AMMWithdraw.cpp:969) does NOT burn what
                // `lpTokensIn` returns, nor pay out the requested `Amount`:
                //   tokens = adjustLPTokensIn(lpt, lpTokensIn(...), withdrawAll)
                //   (tokensAdj, amountAdj) = adjustAssetOutByTokens(...)
                // and it withdraws `amountAdj`, burning `tokensAdj`. The
                // adjustment quantises the burn to the POOL BALANCE's ulp,
                // which is why mainnet's LP line lands on a coarse grid where
                // ours carried full 16-digit precision — #105816437 AC7713F9
                // stores 97379042.34212 against our 97379042.34211386.
                //
                // tfWithdrawAll skips the adjustment (`isWithdrawAll`), and it
                // returns earlier, so this path never sees it.
                let t0 = crate::tx::amm_swap::lp_tokens_in_or_zero(balance, withdraw, total_lp, tfee)?;
                let t0 = crate::tx::amm_swap::adjust_lp_tokens(total_lp, t0, false);
                // Finding 414 — tokens that adjust to zero are singleWithdraw's
                // refusal (AMMWithdraw.cpp:1104-1111, and :1115-1116 for the
                // adjusted tokens), not a fall-through to the raw Amount and a
                // placeholder burn. Only the TOKENS are judged: an asset that
                // adjusts to zero with tokens left is withdrawn as zero while
                // the tokens are redeemed. Testnet campaign 26: 6-9 takes 1
                // drop and the network burns 0.00099547009 LP for 0 drops
                // (tes); 6-10 asks 1e-15 USD, tokens 0 → tecAMM_INVALID_TOKENS.
                // We answered tecPRECISION_LOSS to both.
                if t0.0 == 0 {
                    single_zero_tokens = Some(if v13 { TxResult::AmmInvalidTokens } else { TxResult::AmmFailed });
                    return None;
                }
                let (tokens, out) = crate::tx::amm_swap::adjust_asset_out_by_tokens(
                    balance, withdraw, total_lp, t0, tfee, leg.xrp,
                );
                if tokens.0 == 0 {
                    single_zero_tokens = Some(TxResult::AmmInvalidTokens);
                    return None;
                }
                Some((out, tokens))
            })()
        } else {
            None
        };
        if let Some(t) = single_zero_tokens {
            sandbox.restore_snapshot(snap);
            return t;
        }

        let pool_lpt = |sandbox: &Sandbox| -> Option<ox::Me> {
            let o = ox::json_at(sandbox, &amm_key)?;
            keylet::amount_mant_exp(&serde_json::Value::String(
                o["LPTokenBalance"]["value"].as_str()?.to_string(),
            ))
        };
        // Finding 388 — tfLimitLPToken (Amount + EPrice) is
        // `singleWithdrawEPrice` (AMMWithdraw.cpp:1196-1255), priced against
        // the pool BEFORE the payout; it used to fall into the tfSingleAsset
        // arm above and pay the Amount out verbatim. Its own verdicts
        // (tecAMM_INVALID_TOKENS for non-positive tokens, tecAMM_FAILED below
        // the Amount floor) precede withdraw()'s holdings and pool guards,
        // which the derived burn meets below with every other mode's.
        let limit_lp: Option<(ox::Me, ox::Me)> = if wd_flags & TF_LIMIT_LP_TOKEN_W != 0 {
            let sized = (|| {
                let v = tx.fields.get("Amount")?;
                let leg = ox::leg_of(v)?;
                let amount = keylet::amount_mant_exp(v)?;
                let eprice = tx.fields.get("EPrice").and_then(keylet::amount_mant_exp)?;
                let obj = ox::json_at(sandbox, &amm_key)?;
                // F66: the slot holder (and its AuthAccounts) withdraw at the
                // DISCOUNTED fee (getTradingFee) — 7-8's withdrawer is one.
                let tfee = crate::tx::amm_swap::effective_trading_fee(sandbox, &obj, &tx.account);
                Some(single_withdraw_eprice(
                    crate::tx::amm_swap::holds(sandbox, &amm_acct, &leg),
                    pool_lpt(sandbox)?,
                    amount,
                    eprice,
                    tfee,
                    leg.xrp,
                    crate::ledger::amendments::fix_cleanup_3_3_0(sandbox),
                ))
            })();
            match sized {
                Some(Ok(t)) => Some(t),
                Some(Err(verdict)) => {
                    sandbox.restore_snapshot(snap);
                    return verdict;
                }
                None => {
                    sandbox.restore_snapshot(snap);
                    return TxResult::Malformed;
                }
            }
        } else {
            None
        };
        // tfTwoAsset: Amount/Amount2 are MAXIMA and the pool ratio picks the
        // pair — moving them verbatim withdraws whatever was asked for.
        let wd_sized: Option<Result<(ox::Me, ox::Me, ox::Me), TxResult>> = if wd_flags & TF_TWO_ASSET_W != 0 {
            (|| {
                let (av, bv) = (tx.fields.get("Amount")?, tx.fields.get("Amount2")?);
                let (aleg, amt) = (ox::leg_of(av)?, keylet::amount_mant_exp(av)?);
                let (bleg, amt2) = (ox::leg_of(bv)?, keylet::amount_mant_exp(bv)?);
                Some(equal_withdraw_limit(
                    crate::tx::amm_swap::holds(sandbox, &amm_acct, &aleg),
                    crate::tx::amm_swap::holds(sandbox, &amm_acct, &bleg),
                    pool_lpt(sandbox)?,
                    amt,
                    amt2,
                    aleg.xrp,
                    bleg.xrp,
                ))
            })()
        } else {
            None
        };
        // Finding 102 (#106720743 E0D5A4947D22): when NEITHER ordering fits
        // both maxima, rippled's equalWithdrawLimit returns tecAMM_FAILED
        // (AMMWithdraw.cpp:949, fixAMMv1_3) — the withdrawer asked for
        // exactly 98 % of both sides and each derived side overshot its cap
        // by a rounding hair. We fell through to the verbatim move and paid
        // the full amounts.
        let wd_sized = match wd_sized {
            Some(Ok(sized)) => Some(sized),
            Some(Err(refused)) => {
                sandbox.restore_snapshot(snap);
                return refused;
            }
            None if wd_flags & TF_TWO_ASSET_W != 0 => {
                sandbox.restore_snapshot(snap);
                return TxResult::AmmFailed;
            }
            None => None,
        };
        // tfOneAssetLPToken: LPTokenIn is what is burned and the AMOUNT is
        // DERIVED from it via `ammAssetOut` (`Amount` is only a minimum) —
        // rippled `singleWithdrawTokens` (AMMWithdraw.cpp:1020).
        // F68: `Amount` is a FLOOR in this mode too (singleWithdrawTokens).
        let mut one_asset_floor_unmet = false;
        let mut one_asset_zero_tokens = false;
        let one_asset: Option<(ox::Me, ox::Me)> = if wd_sized.is_none() {
            (|| {
                let lp_in = tx
                    .fields
                    .get("LPTokenIn")
                    .and_then(keylet::amount_mant_exp)
                    .filter(|m| m.0 > 0)?;
                let v = tx.fields.get("Amount")?;
                let leg = ox::leg_of(v)?;
                let lpt = pool_lpt(sandbox)?;
                // F66: the slot holder withdraws at the DISCOUNTED fee (getTradingFee).
                let tfee = ox::json_at(sandbox, &amm_key)
                    .map(|o| crate::tx::amm_swap::effective_trading_fee(sandbox, &o, &tx.account))
                    .unwrap_or(0);
                let tokens = crate::tx::amm_swap::adjust_lp_tokens(lpt, lp_in, false);
                // Finding 414 — singleWithdrawTokens refuses tokens that adjust
                // to zero (AMMWithdraw.cpp:1152-1155, fixAMMv1_3) before the
                // Amount floor. Testnet campaign 26 6-12: 1e-13 LP as XRP is
                // tecAMM_INVALID_TOKENS; we took the fee and moved nothing.
                if tokens.0 == 0 && v13 {
                    one_asset_zero_tokens = true;
                    return None;
                }
                let out = crate::tx::amm_swap::amm_asset_out(
                    crate::tx::amm_swap::holds(sandbox, &amm_acct, &leg),
                    lpt,
                    tokens,
                    tfee,
                    leg.xrp,
                )?;
                let floor = keylet::amount_mant_exp(v).unwrap_or((0, 0));
                if floor.0 > 0 && ox::me_cmp(out, floor).is_lt() {
                    one_asset_floor_unmet = true;
                    return None;
                }
                Some((out, tokens))
            })()
        } else {
            None
        };
        if one_asset_zero_tokens {
            sandbox.restore_snapshot(snap);
            return TxResult::AmmInvalidTokens;
        }
        if one_asset_floor_unmet {
            sandbox.restore_snapshot(snap);
            return TxResult::AmmFailed;
        }

        // rippled's withdraw() core judges the ACTUAL burn against the LP's
        // position for EVERY mode (AMMWithdraw.cpp:515-520): tokens that
        // exceed the holding — or adjust away to nothing — are
        // tecAMM_INVALID_TOKENS. The explicit-LPTokenIn form was already
        // judged above; the amount-driven modes DERIVE their burn and must
        // face the same judge. #106363879 55335BB9: tfSingleAsset taking
        // 538.5 XRP derives a burn of 396924.53 LP against 369936.01 held —
        // rippled's trace prints exactly that triple ("failed to withdraw,
        // invalid LP tokens"). #106290427 CCD6E831 is the tfTwoAsset twin.
        let derived_burn = wd_sized
            .map(|(_, _, t)| t)
            .or(single_asset_burn.map(|(_, t)| t))
            .or(limit_lp.map(|(_, t)| t));
        if let Some(t) = derived_burn {
            if t.0 == 0 || ox::me_cmp(t, lp_held).is_gt() {
                sandbox.restore_snapshot(snap);
                return TxResult::AmmInvalidTokens;
            }
        }
        // tfOneAssetLPToken: the Amount is a MINIMUM — a burn whose worth
        // comes up short of it is tecAMM_FAILED (singleWithdrawTokens,
        // AMMWithdraw.cpp:1020ff, judged BEFORE the withdraw() core).
        // #106049416 3E802DB7: 3M LP buys less XDP than the 2452869.94
        // floor, so mainnet takes the fee and stops.
        if let Some((out, _)) = one_asset {
            if let Some(minimum) = tx.fields.get("Amount").and_then(keylet::amount_mant_exp) {
                if ox::me_cmp(out, minimum).is_lt() {
                    sandbox.restore_snapshot(snap);
                    return TxResult::AmmFailed;
                }
            }
        }

        let actual = |i: usize, amt0: ox::Me| match (wd_sized, one_asset, single_asset_burn.or(limit_lp)) {
            (Some((a, _, _)), _, _) if i == 0 => a,
            (Some((_, b, _)), _, _) => b,
            (None, Some((a, _)), _) if i == 0 => a,
            // tfSingleAsset pays what the ADJUSTED tokens are worth;
            // tfLimitLPToken what singleWithdrawEPrice sized (finding 388).
            (None, None, Some((a, _))) if i == 0 => a,
            _ => amt0,
        };
        // Finding 225: rippled's `withdraw()` pool-balance guards run on the
        // ACTUAL amounts of every mode before anything moves (AMMWithdraw.cpp
        // :568-593) — see `withdraw_pool_guards`.
        {
            let field = |i: usize, f: &str| {
                tx.fields
                    .get(f)
                    .and_then(|v| Some((ox::leg_of(v)?, keylet::amount_mant_exp(v)?)))
                    .map(|(leg, amt0)| (leg, actual(i, amt0)))
            };
            if let Some((leg1, amt1)) = field(0, "Amount") {
                let cur1 = crate::tx::amm_swap::holds(sandbox, &amm_acct, &leg1);
                let second = field(1, "Amount2");
                let leg2 = second.as_ref().map(|(l, _)| l.clone()).or_else(|| {
                    ["Asset", "Asset2"]
                        .iter()
                        .filter_map(|f| tx.fields.get(*f).and_then(asset_leg))
                        .find(|l| l.cur != leg1.cur || l.issuer != leg1.issuer)
                });
                let cur2 = leg2.map(|l| crate::tx::amm_swap::holds(sandbox, &amm_acct, &l)).unwrap_or((0, 0));
                let burn = derived_burn.or(lp_token_in);
                let lpt_total = ox::json_at(sandbox, &amm_key)
                    .and_then(|o| o["LPTokenBalance"]["value"].as_str().map(str::to_string))
                    .and_then(|s| keylet::amount_mant_exp(&serde_json::Value::String(s)));
                if let (Some(burn), Some(lpt_total)) = (burn, lpt_total) {
                    if ox::me_cmp(burn, lpt_total).is_gt() {
                        sandbox.restore_snapshot(snap);
                        return TxResult::TecInternal; // finding 471
                    }
                    if let Some(t) = withdraw_pool_guards(amt1, cur1, second.map(|(_, a)| a), cur2, burn, lpt_total, tokens_v2(sandbox)) {
                        sandbox.restore_snapshot(snap);
                        return t;
                    }
                }
            }
        }
        // Move the withdrawn side(s) AMM account → withdrawer.
        for (i, f) in ["Amount", "Amount2"].iter().enumerate() {
            if let Some(v) = tx.fields.get(*f) {
                if let (Some(leg), Some(amt0)) = (ox::leg_of(v), keylet::amount_mant_exp(v)) {
                    let amt = actual(i, amt0);
                    // withdraw() tests the reserve before each send whatever
                    // the amount (finding 414: a zero payout still faces it);
                    // a zero accountSend moves nothing.
                    if !withdraw_reserve_ok(sandbox, &tx.account, &leg, pre_fee_xrp) {
                        sandbox.restore_snapshot(snap);
                        return TxResult::InsufficientReserve; // finding 156
                    }
                    if amt.0 > 0 {
                        ox::move_leg(sandbox, &amm_acct, &tx.account, &leg, amt);
                    }
                }
            }
        }
        // Burn the withdrawer's LP tokens. LPTokenIn when named; otherwise the
        // single-asset derivation above. The old fallback here was a FIXED
        // placeholder (1e7 tokens) that bore no relation to the withdrawal —
        // #105929166 39E145693A80 is tfSingleAsset taking 353,745,926 drops,
        // which consumed the LP's ENTIRE position on mainnet (the LP line is
        // Deleted); we burned the placeholder and left the line at a nonzero
        // balance.
        let burned = wd_sized
            .map(|(_, _, t)| t)
            .or(one_asset.map(|(_, t)| t))
            .or_else(|| {
                tx.fields
                    .get("LPTokenIn")
                    .and_then(keylet::amount_mant_exp)
                    .filter(|m| m.0 > 0)
                    // finding 175: the burn is the snapped request, not the raw one
                    .map(|m| {
                        ox::json_at(sandbox, &amm_key)
                            .and_then(|o| o["LPTokenBalance"]["value"].as_str().map(str::to_string))
                            .and_then(|s| keylet::amount_mant_exp(&serde_json::Value::String(s)))
                            .map_or(m, |total| adjust_lp_tokens_in(m, total))
                    })
            })
            .or(single_asset_burn.map(|(_, t)| t))
            .or(limit_lp.map(|(_, t)| t))
            .unwrap_or((1_000_000_000_000_000, -8));
        ox::move_leg(sandbox, &tx.account, &amm_acct, &lp_leg, burned);
        let amm_before = ox::json_at(sandbox, &amm_key);
        bump_lp_balance(sandbox, &amm_key, burned, false);

        // A burn that empties the LP's position TEARS THE LINE DOWN — it is not
        // left sitting at zero. rippled gets this from the ordinary trust-line
        // delete that runs when the tokens are burned; we have to do it
        // explicitly because the AMM is the LPToken's issuer and `move_leg`
        // never touches the issuer side.
        //
        // #105929166 39E145693A80 and #105922945 15FAEA4CC56D: mainnet DELETES
        // the LP line (`:2`) and Modifies both owner directories; we emitted it
        // Modified (`:1`) and left the directories alone — the same key showing
        // up as missing-Deleted and extra-Modified is the whole signature.
        let lp_key = keylet::ripple_state_key(&tx.account, &amm_acct, &lp_leg.cur);
        if let Some(line) = ox::json_at(sandbox, &lp_key) {
            let (_neg, mag) = ox::signed_value(&line["Balance"]);
            if mag.0 == 0 {
                tear_down_lp_line(sandbox, &tx.account, &amm_acct, lp_key, &line);
            }
        }
        // Finding 259 — fixCleanup3_3_0 with fixAMMv1_3 (AMMWithdraw.cpp:440,
        // AMMHelpers.cpp checkAMMPrecisionLoss): once the payout and the burn
        // are settled, sqrt(pool1·pool2) must still cover the LPToken balance
        // of record; a shortfall past the invariant's 1e-11 relative tolerance
        // is tecPRECISION_LOSS and nothing moves.
        if !pool_covers_tokens(sandbox, tx) {
            sandbox.restore_snapshot(snap);
            return TxResult::PrecisionLoss;
        }
        // Finding 256: LAST LP OUT by tfLPToken. `LPTokenIn == lptAMMBalance`
        // is rippled's full withdrawal (AMMWithdraw.cpp:852, both balances
        // paid out whole) and `deleteAMMAccountIfEmpty` (:800-820) then tears
        // the AMM down once the new LPTokenBalance is zero — pool lines,
        // AMM object, owner directory and the pool ACCOUNT — exactly as the
        // tfWithdrawAll arm above already does. This tail only tore the LP
        // line down. #106909010 9D68FB6F8D41: rBLGrfTgk redeems all
        // 43377070.68046511 LP of the BCHAMPGF/YOLO pool; mainnet deletes
        // six objects, we left the pool account, AMM and its directory
        // standing (three present-vs-deleted receipts).
        let lpt_zero = ox::json_at(sandbox, &amm_key)
            .and_then(|o| o["LPTokenBalance"]["value"].as_str().map(|v| v == "0"))
            .unwrap_or(false);
        if lpt_zero {
            if let Err(refused) = delete_emptied_amm(sandbox, &amm_key, &amm_acct, amm_before.as_ref()) {
                sandbox.restore_snapshot(snap);
                return refused;
            }
        }
        TxResult::Success
    }
}

// ─── AMMVote ───

pub struct AMMVoteTransactor;

impl Transactor for AMMVoteTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "AMMVote" { return TxResult::Malformed; }
        if tx.fee_missing() { return TxResult::BadFee; }
        if tx.fields.get("Asset").is_none() || tx.fields.get("Asset2").is_none() {
            return TxResult::Malformed;
        }
        if tx.fields.get("TradingFee").is_none() { return TxResult::Malformed; }
        TxResult::Success
    }

    /// With a token in the pool, only where tokens trade.
    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        if token_but_no_trade(tx, rules) { TxResult::Disabled } else { self.preflight(tx) }
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) { return TxResult::NoAccount; }
        // AMMVote::preclaim (AMMVote.cpp:59-77), in rippled's order: an
        // EMPTY pool (LPTokenBalance zero) refuses with tecAMM_EMPTY, then a
        // voter holding NO LP tokens with tecAMM_INVALID_TOKENS — "AMM Vote:
        // account is not LP." Judged by `ammLPHolds`, where a missing line
        // holds nothing; all four specimens are `ammLPHolds: no SLE`
        // (#106072851 2B47FAF6 and siblings — bots voting on pools they
        // never joined). A frozen LP line also reads as zero there, but an
        // AMM account never sets freeze flags, so only the missing/zero
        // cases are modeled.
        //
        // The AMM OBJECT gates the whole check: an unhydrated pool skips it,
        // never condemns — rippled's missing-AMM verdict is terNO_AMM, a
        // retry code no validated ledger carries. The probe hydrates the
        // pool and the voter's LP line for AMMVote (load_amm_prestate), the
        // AMMDeposit lesson: the check and its hydration land together.
        // On a complete state a missing pool is terNO_AMM, first (AMMVote.cpp:62-66); on a partial
        // one, the skip below ([`missing_pool`]).
        if sandbox.base().complete && amm_key_from_asset_fields(tx).is_some_and(|k| !sandbox.exists(&k)) {
            return TxResult::NoAmm;
        }
        if let Some((amm_key, _amm_acct, lp_leg)) = amm_ctx(tx, sandbox) {
            if let Some(obj) = crate::tx::offer::json_at(sandbox, &amm_key) {
                if crate::tx::alphanet::pools::no_votes(&obj) {
                    return TxResult::AmmFailed;
                }
                if matches!(obj["LPTokenBalance"]["value"].as_str(), Some("0") | Some("-0")) {
                    return TxResult::AmmEmpty;
                }
            }
            let lkey = keylet::ripple_state_key(&tx.account, &lp_leg.issuer, &lp_leg.cur);
            let holds = crate::tx::offer::json_at(sandbox, &lkey)
                .map(|l| {
                    let (neg, bal) = crate::tx::offer::signed_value(&l["Balance"]);
                    // Balance from the LOW account's perspective.
                    let party_holds = if tx.account < lp_leg.issuer { !neg } else { neg };
                    party_holds && bal.0 > 0
                })
                .unwrap_or(false);
            if !holds {
                return TxResult::AmmInvalidTokens;
            }
        }
        // AlphaNet: only two assets of one worth have an amplification to vote on.
        if tx.fields.get("Amplification").is_some() {
            let pool = amm_key_from_asset_fields(tx).and_then(|k| crate::tx::offer::json_at(sandbox, &k));
            if pool.is_some_and(|p| crate::tx::alphanet::pools::amplification(&p).is_none()) {
                return TxResult::AmmFailed;
            }
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        // rippled AMMVote::applyVote. Entries are WRAPPED ({"VoteEntry": {…}})
        // and carry VoteWeight = lpTokens × 100000 / lptAMMBalance; EVERY
        // retained entry's weight is recomputed from its holder's CURRENT LP
        // balance (zero-weight entries drop); with 8 slots the lowest-weight
        // entry is evicted only when the new vote outweighs it (else
        // tecAMM_FAILED); the pool's TradingFee becomes the weight-averaged
        // fee of the surviving entries, Number-nearest. The old stub wrote
        // FLAT weightless entries — the codec rightly refused to encode them
        // and fresh-window replays cascaded from the dropped write. First
        // specimen: #106589344 D7B6AED8 (XRP/NCR).
        let Some((amm_key, amm_acct, lp_leg)) = amm_ctx(tx, sandbox) else {
            return TxResult::Success;
        };
        let Some(mut amm) = crate::tx::offer::json_at(sandbox, &amm_key) else {
            return TxResult::Success;
        };
        let Some(lpt_amm) = amm
            .get("LPTokenBalance")
            .and_then(keylet::amount_mant_exp)
        else {
            return TxResult::Success;
        };
        if lpt_amm.0 == 0 {
            return TxResult::AmmEmpty;
        }
        // AlphaNet: the lenders of a pool of two assets of one worth vote on its amplification too.
        let amp_now = crate::tx::alphanet::pools::amplification(&amm);
        let amp_new = tx.fields.get("Amplification").and_then(|a| a.as_u64()).filter(|_| amp_now.is_some());
        let mut amp_num: crate::tx::offer::Me = (0, 0);
        // Holder-side LP balance as (mant, exp).
        let lp_of = |sandbox: &Sandbox, acct: &[u8; 20]| -> crate::tx::offer::Me {
            let lkey = keylet::ripple_state_key(acct, &lp_leg.issuer, &lp_leg.cur);
            match crate::tx::offer::json_at(sandbox, &lkey) {
                Some(l) => {
                    let (neg, bal) = crate::tx::offer::signed_value(&l["Balance"]);
                    let holds = if *acct < lp_leg.issuer { !neg } else { neg };
                    if holds { bal } else { (0, 0) }
                }
                None => (0, 0),
            }
        };
        let weight_of = |lp: crate::tx::offer::Me| -> u64 { vote_weight(lp, lpt_amm) };
        // Finding 49 (#106678645, XPM/XRP AMMVote): the loop below is
        // applyVote ported line-for-line. The old form dropped every entry
        // whose ROUNDED weight was zero (rippled drops only holders whose LP
        // BALANCE is zero — a dust holder is retained at VoteWeight 0),
        // replaced-and-appended the voter (rippled updates IN PLACE, keeping
        // slot order), averaged the fee over rounded weights (rippled sums
        // fee×lpTokens over Σ lpTokens in Number arithmetic), evicted by
        // weight (rippled compares TOKENS, ties by lower fee then lower
        // AccountID), and refused with tecAMM_FAILED when a full slate could
        // not be outweighed (rippled falls through and simply refreshes the
        // slots). Live: ours collapsed an 8-slot slate to the voter alone
        // and wrote TradingFee 1000 where mainnet holds 761.
        use crate::tx::amm_swap::{n_add, n_div, n_sub, Rnd};
        type Me = crate::tx::offer::Me;
        let voter_hex = hex::encode(tx.account);
        let new_fee = tx.fields.get("TradingFee").and_then(|f| f.as_u64()).unwrap_or(0);
        let voter_lp = lp_of(sandbox, &tx.account);

        let existing: Vec<serde_json::Value> = amm
            .get("VoteSlots")
            .and_then(|s| s.as_array())
            .cloned()
            .unwrap_or_default();
        let mut updated: Vec<(String, u64, u64, Option<u64>)> = Vec::new(); // (acct_hex, fee, weight, amplification)
        let amp_of = |amp: Option<u64>, lp: Me| (lp.0 * u128::from(amp.or(amp_now).unwrap_or(0)), lp.1);
        let mut num: Me = (0, 0);
        let mut den: Me = (0, 0);
        let mut found = false;
        // Least entry: (position, lpTokens, fee, account bytes) — rippled's
        // comparator is lp <, then fee <, then AccountID <.
        let mut min: Option<(usize, Me, u64, [u8; 20], Option<u64>)> = None;
        for e in &existing {
            let Some(ve) = e.get("VoteEntry") else { continue };
            let Some(acct) = ve.get("Account").and_then(|a| a.as_str()) else { continue };
            let Some(aid) = crate::tx::offer::decode20(acct) else { continue };
            let is_voter = acct.eq_ignore_ascii_case(&voter_hex);
            let lp = if is_voter { voter_lp } else { lp_of(sandbox, &aid) };
            if lp.0 == 0 {
                continue; // "account is not LP" — the only drop
            }
            let fee = if is_voter {
                found = true;
                new_fee
            } else {
                ve.get("TradingFee").and_then(|f| f.as_u64()).unwrap_or(0)
            };
            let amp = ve.get("Amplification").and_then(|a| a.as_u64());
            let amp = amp_new.filter(|_| is_voter).or(amp);
            num = n_add(num, (lp.0 * fee as u128, lp.1), Rnd::Near);
            den = n_add(den, lp, Rnd::Near);
            if amp_now.is_some() {
                amp_num = n_add(amp_num, amp_of(amp, lp), Rnd::Near);
            }
            let better = match &min {
                None => true,
                Some((_, mlp, mfee, maid, _)) => match crate::tx::offer::me_cmp(lp, *mlp) {
                    std::cmp::Ordering::Less => true,
                    std::cmp::Ordering::Equal => fee < *mfee || (fee == *mfee && aid < *maid),
                    std::cmp::Ordering::Greater => false,
                },
            };
            if better {
                min = Some((updated.len(), lp, fee, aid, amp));
            }
            updated.push((acct.to_string(), fee, weight_of(lp), amp));
        }
        if !found {
            let new_weight = weight_of(voter_lp);
            if updated.len() < 8 {
                num = n_add(num, (voter_lp.0 * new_fee as u128, voter_lp.1), Rnd::Near);
                den = n_add(den, voter_lp, Rnd::Near);
                if amp_now.is_some() {
                    amp_num = n_add(amp_num, amp_of(amp_new, voter_lp), Rnd::Near);
                }
                updated.push((voter_hex, new_fee, new_weight, amp_new));
            } else if let Some((mi, mlp, mfee, _, mamp)) = min {
                let outweighs = match crate::tx::offer::me_cmp(voter_lp, mlp) {
                    std::cmp::Ordering::Greater => true,
                    std::cmp::Ordering::Equal => new_fee > mfee,
                    std::cmp::Ordering::Less => false,
                };
                if outweighs {
                    num = n_sub(num, (mlp.0 * mfee as u128, mlp.1), Rnd::Near);
                    den = n_sub(den, mlp, Rnd::Near);
                    num = n_add(num, (voter_lp.0 * new_fee as u128, voter_lp.1), Rnd::Near);
                    den = n_add(den, voter_lp, Rnd::Near);
                    if amp_now.is_some() {
                        amp_num = n_add(n_sub(amp_num, amp_of(mamp, mlp), Rnd::Near), amp_of(amp_new, voter_lp), Rnd::Near);
                    }
                    updated[mi] = (voter_hex, new_fee, new_weight, amp_new);
                }
                // else: full slate, not outweighed — the vote still succeeds
                // and merely refreshes the surviving slots ("Update anyway").
            }
        }
        // TradingFee = Σ(fee·lp) / Σlp, Number arithmetic, nearest to integer.
        let average = |num: Me| -> u64 { if den.0 == 0 {
            0
        } else {
            // F71 — `Number::operator rep()` (Number.cpp:845-875) rounds on the
            // EXACT discarded fraction: above half rounds up, exactly half rounds
            // to even. We floored q×10 and read its last digit as the tie test, so
            // every fraction in [0.5, 0.6) looked like an exact tie and rounded to
            // even. #106698734 C1FE51B5 tallies 740.58… — mainnet 741, ours 740.
            let (m, e) = n_div(num, den, Rnd::Near);
            if e >= 0 {
                m.saturating_mul(10u128.saturating_pow(e as u32)) as u64
            } else if -e > 38 {
                0
            } else {
                let div = 10u128.pow((-e) as u32);
                let (ip, rem) = (m / div, m % div);
                let half = div / 2;
                (if rem > half || (rem == half && ip % 2 == 1) { ip + 1 } else { ip }) as u64
            }
        } };
        let fee_avg = average(num);

        amm["VoteSlots"] = serde_json::Value::Array(
            updated
                .iter()
                .map(|(a, f, w, amp)| {
                    // Finding 33 (#106629215 AC9BA657): sfTradingFee is
                    // SoeDefault in VoteEntry — a ZERO fee is OMITTED from the
                    // serialization (r4eqGMgL votes fee 0; truth's object is
                    // 3 bytes shorter than ours per omitted entry). Same rule
                    // for the AMM root's own TradingFee below.
                    let mut slot = if *f == 0 {
                        serde_json::json!({"VoteEntry": {"Account": a, "VoteWeight": w}})
                    } else {
                        serde_json::json!({"VoteEntry": {"Account": a, "TradingFee": f, "VoteWeight": w}})
                    };
                    if let Some(amp) = amp {
                        slot["VoteEntry"]["Amplification"] = serde_json::json!(amp);
                    }
                    slot
                })
                .collect(),
        );
        if fee_avg == 0 {
            if let Some(o) = amm.as_object_mut() {
                o.remove("TradingFee");
            }
        } else {
            amm["TradingFee"] = serde_json::json!(fee_avg);
        }
        // Finding 33b (#106629215 AC9BA657): the AuctionSlot's DiscountedFee
        // follows the vote — fee/10, set when nonzero, REMOVED when zero
        // (AMMVote.cpp:208-218; truth 185/10=18 where we left the stale 10).
        if amm.get("AuctionSlot").is_some() {
            let df = fee_avg / 10;
            if df == 0 {
                if let Some(slot) = amm["AuctionSlot"].as_object_mut() {
                    slot.remove("DiscountedFee");
                }
            } else {
                amm["AuctionSlot"]["DiscountedFee"] = serde_json::json!(df);
            }
        }
        let _ = amm_acct;
        if let Some(was) = amp_now {
            crate::tx::alphanet::pools::amplify(sandbox, &mut amm, was, average(amp_num));
        }
        crate::tx::offer::put_json(sandbox, amm_key, &amm);
        TxResult::Success
    }
}

/// rippled `checkAMMPrecisionLoss(poolProductMean, newLPTokenBalance)` (AMMHelpers.cpp:437-450): whether the pool's
/// geometric mean falls short of the LP token balance by more than the invariant's relative tolerance.
///
/// The strong check passes a mean at or above the balance. The weak one is `withinRelativeDistance(mean,
/// Number{lpt}, kAMMInvariantRelativeTolerance)` = `((max - min) / max) < dist` (AMMHelpers.h:160-166), max being
/// the LP balance here: a Number subtraction, a Number DIVISION and a strict less-than, so a shortfall of exactly
/// 1e-11 of the balance is a loss.
fn amm_precision_lost(mean: crate::tx::offer::Me, new_lpt: crate::tx::offer::Me) -> bool {
    use crate::tx::amm_swap::{n_cmp, n_div, n_sub, Rnd};
    if new_lpt.0 == 0 || n_cmp(mean, new_lpt) != std::cmp::Ordering::Less {
        return false;
    }
    let relative = n_div(n_sub(new_lpt, mean, Rnd::Near), new_lpt, Rnd::Near);
    n_cmp(relative, (1, -11)) != std::cmp::Ordering::Less
}

/// `lptAMMBalance - saBurn` as AMMBid stores it (AMMBid.cpp:295): the same subtraction [`bump_lp_balance`] writes,
/// so the floor is judged on the balance of record.
fn lp_balance_after_burn(lpt_amm: crate::tx::offer::Me, sa_burn: crate::tx::offer::Me) -> crate::tx::offer::Me {
    let (neg, mag) = crate::tx::offer::stamount_signed_add(false, lpt_amm, true, sa_burn);
    if neg { (0, 0) } else { mag }
}

/// `STAmount == beast::kZero` for an LPToken amount made from a Number (AMMBid.cpp:238): zero, or below the IOU
/// range — STAmount's canonical form zeroes a value whose normalized exponent falls under -96 (1e-81).
fn lp_token_amount_is_zero(x: crate::tx::offer::Me) -> bool {
    let n = crate::tx::amm_swap::n_norm_pub(x);
    n.0 == 0 || n.1 < -96
}

#[cfg(test)]
mod lp_token_floor_tests {
    use super::*;
    use crate::tx::amm_swap::lp_token_floor_breached;

    /// `(LPT·10000)² ≥ amount·amount2` passes at equality and fails one unit past it: a 1000/1000 pool (product
    /// 1e6) holds at an LPToken balance of 0.1 (scaled 1000, squared 1e6) and fails at 0.09999999999999999.
    #[test]
    fn the_floor_is_sqrt_of_the_product_over_ten_thousand() {
        let thousand: crate::tx::offer::Me = (1_000_000_000_000_000, -12);
        assert!(!lp_token_floor_breached(thousand, thousand, (1_000_000_000_000_000, -16)), "exactly the floor");
        assert!(lp_token_floor_breached(thousand, thousand, (9_999_999_999_999_999, -17)), "one unit under");
        assert!(!lp_token_floor_breached(thousand, thousand, (1_000, 0)), "the creation balance");
        // An XRP side is drops: 1000 XRP against 1000 USD, product 1e12, floor 1e6 / 1e4 = 100.
        let drops: crate::tx::offer::Me = (1_000_000_000, 0);
        assert!(!lp_token_floor_breached(drops, thousand, (100, 0)));
        assert!(lp_token_floor_breached(drops, thousand, (9_999_999_999_999_999, -14)));
    }

    #[test]
    fn the_balance_after_the_burn_rounds_like_the_stored_one() {
        let norm = crate::tx::amm_swap::n_norm_pub;
        assert_eq!(norm(lp_balance_after_burn((1_000_000_000_000_000, -12), (1, 0))), (9_990_000_000_000_000, -13));
        // 29320.99190061032 − 993.427226328693 = 28327.564674281627 → 28327.56467428163 (F84's nearest).
        assert_eq!(
            norm(lp_balance_after_burn((2_932_099_190_061_032, -11), (9_934_272_263_286_930, -13))),
            (2_832_756_467_428_163, -11)
        );
    }

    #[test]
    fn an_lptoken_amount_under_the_iou_range_is_zero() {
        assert!(lp_token_amount_is_zero((0, 0)));
        assert!(lp_token_amount_is_zero((9_999_999_999_999_999, -98)), "9.99e-82");
        assert!(!lp_token_amount_is_zero((1_000_000_000_000_000, -96)), "1e-81 is the minimum");
        assert!(!lp_token_amount_is_zero((4, -2)));
    }
}

#[cfg(test)]
mod precision_loss_tests {
    use super::*;

    /// The weak check is `withinRelativeDistance(mean, lpt, 1e-11)` = `(max - min) / max < dist` (AMMHelpers.h:
    /// 160-166): a shortfall of EXACTLY one part in 1e11 is not within the distance, so it is tecPRECISION_LOSS.
    /// A mean of 0.99999999999 under an LP balance of 1 is that case; one digit closer passes, as does a mean at
    /// or above the balance.
    #[test]
    fn a_shortfall_of_exactly_the_tolerance_is_a_precision_loss() {
        let lpt: crate::tx::offer::Me = (1_000_000_000_000_000, -15);
        assert!(amm_precision_lost((9_999_999_999_900_000, -16), lpt), "(1 - 0.99999999999) / 1 = 1e-11, not < 1e-11");
        assert!(amm_precision_lost((9_999_999_999_800_000, -16), lpt));
        assert!(!amm_precision_lost((9_999_999_999_900_001, -16), lpt));
        assert!(!amm_precision_lost(lpt, lpt));
        assert!(!amm_precision_lost((1_000_000_000_000_001, -15), lpt));
        assert!(!amm_precision_lost((5, -1), (0, 0)), "an emptied pool is not checked");
    }
}

/// A vote slot's `VoteWeight` for a holder of `lp` of the pool's `lpt_amm` LP tokens:
/// `static_cast<std::int64_t>(Number(lpTokens) * kVoteWeightScaleFactor / lptAMMBalance)` (AMMVote.cpp:124-126,
/// :151-154). Three Number steps, each as rippled rounds it: the product (exact, a power of ten), the division
/// (to the scale's digits; at Small the remainder is discarded), and `operator rep()` on that quotient (nearest,
/// an exact half to even). Rounding the exact quotient once instead differs when it lies within the division's
/// last digit of a half.
fn vote_weight(lp: crate::tx::offer::Me, lpt_amm: crate::tx::offer::Me) -> u64 {
    use crate::tx::amm_swap::{n_div, n_mul, to_amount, Rnd};
    if lp.0 == 0 || lpt_amm.0 == 0 {
        return 0;
    }
    let quotient = n_div(n_mul(lp, (100_000, 0), Rnd::Near), lpt_amm, Rnd::Near);
    // `to_amount(…, xrp = true, …)` is `Number::operator rep()`.
    to_amount(quotient, true, Rnd::Near).0 as u64
}

#[cfg(test)]
mod vote_weight_tests {
    use super::*;
    use crate::tx::number::{MantissaScale, ScaleGuard};

    /// `static_cast<std::int64_t>(Number(lpTokens) * kVoteWeightScaleFactor / lptAMMBalance)` rounds TWICE: the
    /// division to a Number (sixteen digits and the remainder discarded at the Small scale, Number.cpp:1185-1363),
    /// then `operator rep()` to an integer, an exact half going to even (Number.cpp:1366-1392). 0.2469300000000001
    /// LP tokens of 2 is a weight of 12346.500000000005: the Small quotient is 12346.50000000000 and the integer
    /// 12346 (the tie goes to even); the exact quotient rounded once is 12347. At Large330 the quotient keeps the
    /// 5 and the weight is 12347.
    ///
    /// (The first form of this test, in the RED commit, used 0.00001 of 1.999999999999999 and expected 0 at Small.
    /// That was a miscalculation: 0.50000000000000025 keeps its sixteenth digit, 0.5000000000000002, and is 1 by
    /// either rule. The pair below does separate the two rules: the engine before the fix answers 12347 at Small.)
    #[test]
    fn a_vote_weight_is_the_integer_of_the_rounded_number_quotient() {
        let (lp, lpt): (crate::tx::offer::Me, crate::tx::offer::Me) = ((2_469_300_000_000_001, -16), (2, 0));
        assert_eq!(vote_weight((25, 0), (100, 0)), 25_000);
        assert_eq!(vote_weight((1, 0), (3, 0)), 33_333);
        assert_eq!(vote_weight((1, -5), (1_999_999_999_999_999, -15)), 1);
        assert_eq!(vote_weight(lp, lpt), 12_346, "Small: the quotient is exactly 12346.5 as a Number, to even");
        let _scale = ScaleGuard::new(MantissaScale::Large330);
        assert_eq!(vote_weight(lp, lpt), 12_347, "Large330: the quotient keeps its nineteenth digit");
    }
}

// ─── AMMBid ───

pub struct AMMBidTransactor;

impl Transactor for AMMBidTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "AMMBid" { return TxResult::Malformed; }
        if tx.fee_missing() { return TxResult::BadFee; }
        if tx.fields.get("Asset").is_none() || tx.fields.get("Asset2").is_none() {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    /// With a token in the pool, only where tokens trade.
    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        if token_but_no_trade(tx, rules) { TxResult::Disabled } else { self.preflight(tx) }
    }

    // rippled AMMBid::preclaim, tec paths only (tem/ter shapes never reach a
    // validated ledger): empty pool → tecAMM_EMPTY; bidder holding no LP →
    // tecAMM_INVALID_TOKENS; BidMin/BidMax above the bidder's LP or at/past
    // the pool's whole balance, or min > max → tecAMM_INVALID_TOKENS.
    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        use crate::tx::offer as ox;
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) { return TxResult::NoAccount; }
        let Some((amm_key, _amm_acct, lp_leg)) = amm_ctx(tx, sandbox) else {
            // Complete state: terNO_AMM (AMMBid.cpp:108-112). Partial: an unhydrated pool, never
            // condemn (F49 rule).
            return missing_pool(sandbox, TxResult::Success);
        };
        let Some(amm) = ox::json_at(sandbox, &amm_key) else {
            return TxResult::Success;
        };
        if crate::tx::alphanet::pools::no_votes(&amm) {
            return TxResult::AmmFailed;
        }
        let Some(lpt_amm) = amm.get("LPTokenBalance").and_then(keylet::amount_mant_exp) else {
            return TxResult::Success;
        };
        if lpt_amm.0 == 0 {
            return TxResult::AmmEmpty;
        }
        // AMMBid.cpp:118-127, next: every AuthAccounts[].Account must have an AccountRoot,
        // else terNO_ACCOUNT. We had no such check; the 3.3 NoAccount audit found it (10-13).
        // An account that doesn't decode is rippled's preflight temMALFORMED.
        for e in tx.fields.get("AuthAccounts").and_then(|v| v.as_array()).into_iter().flatten() {
            let Some(a) = e.get("AuthAccount").and_then(|o| o.get("Account")).and_then(|v| v.as_str()).and_then(ox::decode20)
            else {
                return TxResult::Malformed;
            };
            if !sandbox.exists(&keylet::account_root_key(&a)) {
                return TxResult::NoAccount;
            }
        }
        let lkey = keylet::ripple_state_key(&tx.account, &lp_leg.issuer, &lp_leg.cur);
        let lp_tokens = match ox::json_at(sandbox, &lkey) {
            Some(l) => {
                let (neg, bal) = ox::signed_value(&l["Balance"]);
                let holds = if tx.account < lp_leg.issuer { !neg } else { neg };
                if holds { bal } else { (0, 0) }
            }
            None => (0, 0),
        };
        if lp_tokens.0 == 0 {
            return TxResult::AmmInvalidTokens;
        }
        // ── fixCleanup3_5_0, P8 (AMMBid.cpp:139-150; 9660c6069) ── "An account not authorized for both pool assets
        // may not spend its LPTokens": `checkLPTokenAuthorization(view, account, lpTokensBalance.issue())` — the
        // pool's LPToken, `lp_leg` (its currency and the AMM account).
        if crate::ledger::amendments::fix_cleanup_3_5_0_released(sandbox) {
            let ter = crate::tx::lptoken_auth::check_lp_token_authorization(sandbox, &tx.account, &lp_leg.cur, &lp_leg.issuer);
            if ter != TxResult::Success {
                return ter;
            }
        }
        let bid_of = |f: &str| -> Option<crate::tx::offer::Me> {
            tx.fields.get(f).map(|v| ox::signed_value(v).1)
        };
        let (bid_min, bid_max) = (bid_of("BidMin"), bid_of("BidMax"));
        for (f, b) in [("BidMin", bid_min), ("BidMax", bid_max)] {
            let Some(b) = b else { continue };
            if !same_asset(&tx.fields[f], &lp_leg) {
                return TxResult::BadAmmTokens; // finding 456
            }
            if ox::me_cmp(b, lp_tokens).is_gt() || !ox::me_cmp(b, lpt_amm).is_lt() {
                return TxResult::AmmInvalidTokens;
            }
        }
        if let (Some(mn), Some(mx)) = (bid_min, bid_max) {
            if ox::me_cmp(mn, mx).is_gt() {
                return TxResult::AmmInvalidTokens;
            }
        }
        TxResult::Success
    }

    // rippled AMMBid.cpp applyBid, line for line. The old stub stamped a
    // fake slot ({Account, Expiration: 0, Price: BidMin}) and always
    // succeeded — first live conviction #106692271 DD579576F908 (XDC/XRP,
    // XPmarket bid): computedPrice above BidMax must be tecAMM_FAILED.
    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        use crate::tx::amm_swap::{n_add, n_div, n_mul, n_pow, n_sub, Rnd};
        use crate::tx::offer as ox;
        let Some((amm_key, amm_acct, lp_leg)) = amm_ctx(tx, sandbox) else {
            return TxResult::Success;
        };
        let fix350 = crate::ledger::amendments::fix_cleanup_3_5_0_released(sandbox);
        let Some(mut amm) = ox::json_at(sandbox, &amm_key) else {
            return TxResult::Success;
        };
        let Some(lpt_amm) = amm.get("LPTokenBalance").and_then(keylet::amount_mant_exp) else {
            return TxResult::Success;
        };
        // Bidder's LP holding, read ONCE before any movement (the payPrice
        // ceiling judges against it).
        let lp_tokens = {
            let lkey = keylet::ripple_state_key(&tx.account, &lp_leg.issuer, &lp_leg.cur);
            match ox::json_at(sandbox, &lkey) {
                Some(l) => {
                    let (neg, bal) = ox::signed_value(&l["Balance"]);
                    let holds = if tx.account < lp_leg.issuer { !neg } else { neg };
                    if holds { bal } else { (0, 0) }
                }
                None => (0, 0),
            }
        };
        // `current` = the building ledger's parentCloseTime (the F46
        // Expiration convention: base header close_time).
        let current = sandbox.base().header.close_time as u64;
        let tfee = amm.get("TradingFee").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
        let discounted_fee = tfee / 10;
        // tradingFee = Number{tfee}/100000; minSlotPrice = lptAMM × fee / 25.
        let trading_fee = n_div((tfee as u128, 0), (100_000, 0), Rnd::Near);
        let min_slot_price = n_div(n_mul(lpt_amm, trading_fee, Rnd::Near), (25, 0), Rnd::Near);
        let slot = amm.get("AuctionSlot").cloned().unwrap_or(serde_json::json!({}));
        // ammAuctionTimeSlot: 0-19 while inside the 24h window, else None.
        let time_slot: Option<u64> = slot
            .get("Expiration")
            .and_then(|v| v.as_u64())
            .filter(|e| *e >= 86_400)
            .and_then(|e| {
                let start = e - 86_400;
                current.checked_sub(start).filter(|d| *d < 86_400).map(|d| d / 4_320)
            });
        let owner: Option<[u8; 20]> = slot
            .get("Account")
            .and_then(|v| v.as_str())
            .and_then(|h| hex::decode(h).ok())
            .and_then(|b| <[u8; 20]>::try_from(b).ok());
        // Valid range is 0-19 but the tailing slot (19) pays MinSlotPrice
        // and doesn't refund, so the check is < 19.
        let valid_owner = owner.is_some_and(|o| {
            time_slot.is_some_and(|t| t < 19)
                && sandbox.exists(&keylet::account_root_key(&o))
        });
        let bid_of = |f: &str| -> Option<crate::tx::offer::Me> {
            tx.fields.get(f).map(|v| ox::signed_value(v).1)
        };
        let (bid_min, bid_max) = (bid_of("BidMin"), bid_of("BidMax"));
        // getPayPrice: range-check against BidMin/BidMax, then the bidder
        // must actually hold the price.
        // fixCleanup3_4_0 (AMMBid.cpp:264-269): a zero-fee pool must not hand
        // out its slot at zero or dust — the computed price is floored at
        // `ammAuctionMinSlotPrice(lptAMMBalance, 1)` = lpt × (1/100000) / 25.
        let zero_fee_floor: Option<crate::tx::offer::Me> =
            (crate::ledger::amendments::fix_cleanup_3_4_0(sandbox) && tfee == 0)
                .then(|| n_div(n_mul(lpt_amm, (1, -5), Rnd::Near), (25, 0), Rnd::Near));
        let get_pay_price = |computed: crate::tx::offer::Me| -> Result<crate::tx::offer::Me, TxResult> {
            let computed = match zero_fee_floor {
                Some(floor) if ox::me_cmp(computed, floor).is_lt() => floor,
                _ => computed,
            };
            let pay = match (bid_min, bid_max) {
                (Some(mn), Some(mx)) => {
                    if !ox::me_cmp(computed, mx).is_gt() {
                        if ox::me_cmp(computed, mn).is_lt() { mn } else { computed }
                    } else {
                        return Err(TxResult::AmmFailed);
                    }
                }
                (Some(mn), None) => {
                    if ox::me_cmp(computed, mn).is_lt() { mn } else { computed }
                }
                (None, Some(mx)) => {
                    if !ox::me_cmp(computed, mx).is_gt() { computed } else {
                        return Err(TxResult::AmmFailed);
                    }
                }
                (None, None) => computed,
            };
            if ox::me_cmp(pay, lp_tokens).is_gt() {
                return Err(TxResult::AmmInvalidTokens);
            }
            Ok(pay)
        };
        let (pay_price, burn) = if !valid_owner {
            // No one owns the slot, or it expired: pay off minSlotPrice and
            // burn the whole price.
            match get_pay_price(min_slot_price) {
                Ok(p) => (p, p),
                Err(e) => return e,
            }
        } else {
            // Occupied: 1.05× the purchase price, decayed by the used
            // fraction of the 20-interval day, plus the floor.
            let t = time_slot.unwrap_or(0);
            let price_purchased = ox::signed_value(&slot["Price"]).1;
            let fraction_used = n_div(n_add((t as u128, 0), (1, 0), Rnd::Near), (20, 0), Rnd::Near);
            let fraction_remaining = n_sub((1, 0), fraction_used, Rnd::Near);
            let p105 = (105u128, -2i32);
            let computed = if t == 0 {
                n_add(n_mul(price_purchased, p105, Rnd::Near), min_slot_price, Rnd::Near)
            } else {
                let decay = n_sub((1, 0), n_pow(fraction_used, 60), Rnd::Near);
                n_add(
                    n_mul(n_mul(price_purchased, p105, Rnd::Near), decay, Rnd::Near),
                    min_slot_price,
                    Rnd::Near,
                )
            };
            let pay = match get_pay_price(computed) {
                Ok(p) => p,
                Err(e) => return e,
            };
            // Refund the previous owner the unused fraction of what they
            // paid, in LP tokens, then burn the rest.
            let refund = n_mul(fraction_remaining, price_purchased, Rnd::Near);
            if ox::me_cmp(refund, pay).is_gt() {
                return TxResult::AmmFailed; // "should never occur" (tecINTERNAL)
            }
            if refund.0 > 0 {
                if let Some(o) = owner {
                    // `toSTAmount(lpTokens.asset(), refund)` (AMMBid.cpp), ambient ToNearest.
                    ox::move_leg(sandbox, &tx.account, &o, &lp_leg, crate::tx::amm_swap::st_iou(refund, Rnd::Near));
                }
            }
            (pay, n_sub(pay, refund, Rnd::Near))
        };
        // updateSlot (AMMBid.cpp:229-297): rewrite the slot whole (stale
        // AuthAccounts drop), burn the bid from the bidder's line and the
        // pool's LPTokenBalance. The price and the burn are sized first.
        // `toSTAmount(lpTokens.asset(), minPrice)`, ambient ToNearest.
        let price = crate::tx::amm_swap::st_iou(pay_price, Rnd::Near);
        // `adjustLPTokens(lptAMMBalance, toSTAmount(lptAMMBalance.asset(), burn), IsDeposit::No)`.
        let sa_burn = crate::tx::amm_swap::adjust_lp_tokens(lpt_amm, crate::tx::amm_swap::st_iou(burn, Rnd::Near), false);
        // ── fixCleanup3_5_0, P9 (AMMBid.cpp:230-243; f342fbfbf) ── "Neither
        // the price nor the burn may round to zero LPTokens. Pre-fixCleanup3_5_0:
        // the bidder gets the slot for free and nothing is burned.
        // Post-fixCleanup3_5_0: refused." The refund already sent is undone
        // with the rest of the transaction (rippled's `sb` is not applied).
        if fix350 && (lp_token_amount_is_zero(price) || sa_burn.0 == 0) {
            return TxResult::PrecisionLoss;
        }
        let mut new_slot = serde_json::json!({
            "Account": hex::encode(tx.account),
            "Expiration": current + 86_400,
            "Price": {
                "currency": hex::encode_upper(lp_leg.cur),
                "issuer": hex::encode(lp_leg.issuer),
                "value": ox::me_to_value_string(price),
            },
        });
        if discounted_fee != 0 {
            new_slot["DiscountedFee"] = serde_json::json!(discounted_fee);
        }
        if let Some(aa) = tx.fields.get("AuthAccounts") {
            // Dialect: the mirror stores hex account ids.
            let mut arr = Vec::new();
            if let Some(list) = aa.as_array() {
                for e in list {
                    if let Some(a) = e
                        .get("AuthAccount")
                        .and_then(|o| o.get("Account"))
                        .and_then(|v| v.as_str())
                        .and_then(ox::decode20)
                    {
                        arr.push(serde_json::json!({
                            "AuthAccount": { "Account": hex::encode(a) }
                        }));
                    }
                }
            }
            new_slot["AuthAccounts"] = serde_json::Value::Array(arr);
        }
        amm["AuctionSlot"] = new_slot;
        ox::put_json(sandbox, amm_key, &amm);
        if !ox::me_cmp(sa_burn, lpt_amm).is_lt() {
            return TxResult::AmmFailed; // burn >= pool balance: tecINTERNAL shape
        }
        // ── fixCleanup3_5_0, P10 (AMMBid.cpp:272-288; 291be0270) ── "The burn
        // can't take the LPToken balance below the floor relative to the pool":
        // `checkLPTokenFloor(sb, ammAccount, asset, asset2, lptAMMBalance - saBurn)`,
        // tecAMM_FAILED.
        if fix350 {
            let pools: Vec<ox::Me> = ["Asset", "Asset2"]
                .iter()
                .filter_map(|f| amm.get(*f).and_then(asset_leg))
                .map(|l| crate::tx::amm_swap::holds(sandbox, &amm_acct, &l))
                .collect();
            if let [p1, p2] = pools.as_slice() {
                if crate::tx::amm_swap::lp_token_floor_breached(*p1, *p2, lp_balance_after_burn(lpt_amm, sa_burn)) {
                    return TxResult::AmmFailed;
                }
            }
        }
        if sa_burn.0 > 0 {
            ox::line_adjust(sandbox, &tx.account, &lp_leg, sa_burn, false);
            bump_lp_balance(sandbox, &amm_key, sa_burn, false);
        }
        TxResult::Success
    }
}

// ─── AMMDelete ───

pub struct AMMDeleteTransactor;

impl Transactor for AMMDeleteTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "AMMDelete" { return TxResult::Malformed; }
        if tx.fee_missing() { return TxResult::BadFee; }
        if tx.fields.get("Asset").is_none() || tx.fields.get("Asset2").is_none() {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    /// With a token in the pool, only where tokens trade.
    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        if token_but_no_trade(tx, rules) { TxResult::Disabled } else { self.preflight(tx) }
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        let acct_key = keylet::account_root_key(&tx.account);
        if !sandbox.exists(&acct_key) { return TxResult::NoAccount; }
        // Finding 347 (testnet campaign 6, #20910502 E11CE295): AMMDelete
        // only finishes what the last withdrawal could not — a pool whose
        // LPTokenBalance is still non-zero is tecAMM_NOT_EMPTY, a pool that
        // does not exist is terNO_AMM (AMMDelete::preclaim). We deleted the
        // AMM object outright and took an owner count off its creator.
        let Some(key) = amm_key_from_asset_fields(tx) else { return TxResult::Malformed };
        let Some(amm) = crate::tx::offer::json_at(sandbox, &key) else { return TxResult::NoAmm };
        let lpt_zero = amm["LPTokenBalance"]["value"].as_str().map(|v| v == "0").unwrap_or(false);
        if !lpt_zero {
            return TxResult::AmmNotEmpty;
        }
        if crate::tx::alphanet::pools::still_used(sandbox, &amm) {
            return TxResult::HasObligations;
        }
        TxResult::Success
    }
    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        // `deleteAMMAccount`, the same tear-down the last LP's withdrawal runs
        // (delete_amm): every pool line, the AMM object, the pool account.
        // Beyond 512 entries it is tecINCOMPLETE, which keeps the deletions of
        // lines (`processPersistentChanges`), all that this has done by then.
        let Some(key) = amm_key_from_asset_fields(tx) else { return TxResult::Malformed };
        let Some(amm) = crate::tx::offer::json_at(sandbox, &key) else { return TxResult::NoAmm };
        let Some(amm_acct) = amm
            .get("Account")
            .and_then(|a| a.as_str())
            .and_then(|h| hex::decode(h).ok())
            .and_then(|b| <[u8; 20]>::try_from(b.as_slice()).ok())
        else {
            return TxResult::Malformed;
        };
        if crate::tx::alphanet::pools::dust_left(sandbox, &amm) {
            return TxResult::TecInternal;
        }
        let before = sandbox.snapshot();
        match delete_amm(sandbox, &key, &amm_acct) {
            Ok(true) => TxResult::Success,
            Ok(false) => TxResult::Incomplete,
            Err(refused) => {
                sandbox.restore_snapshot(before);
                refused
            }
        }
    }
}

// ─── Helpers ───

fn deduct_xrp(sandbox: &mut Sandbox, account: &[u8; 20], drops: u64) -> bool {
    let key = keylet::account_root_key(account);
    if let Some(data) = sandbox.read(&key) {
        if let Ok(mut acct) = serde_json::from_slice::<serde_json::Value>(&data) {
            let balance = acct["Balance"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            if balance < drops {
                return false;
            }
            let new_balance = balance - drops;
            acct["Balance"] = serde_json::Value::String(new_balance.to_string());
            sandbox.write(key, serde_json::to_vec(&acct).unwrap());
            return true;
        }
    }
    false
}

fn credit_xrp(sandbox: &mut Sandbox, account: &[u8; 20], drops: u64) {
    let key = keylet::account_root_key(account);
    if let Some(data) = sandbox.read(&key) {
        if let Ok(mut acct) = serde_json::from_slice::<serde_json::Value>(&data) {
            let balance = acct["Balance"]
                .as_str()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            let new_balance = balance.saturating_add(drops);
            acct["Balance"] = serde_json::Value::String(new_balance.to_string());
            sandbox.write(key, serde_json::to_vec(&acct).unwrap());
        }
    }
}

/// Update the AMM pool's XRP balance.
/// If `is_deposit` is true, adds `drops` to the pool.
/// If `is_deposit` is false (withdraw), checks the pool has sufficient funds and subtracts.
/// Returns true on success, false if the pool has insufficient funds (withdraw only).
fn update_amm_pool_balance(
    sandbox: &mut Sandbox,
    amm_key: &xrpl_core::types::Hash256,
    drops: u64,
    is_deposit: bool,
) -> bool {
    if let Some(data) = sandbox.read(amm_key) {
        if let Ok(mut amm) = serde_json::from_slice::<serde_json::Value>(&data) {
            let pool_balance = amm
                .get("PoolBalance")
                .and_then(|b| b.as_str())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);

            let new_balance = if is_deposit {
                pool_balance.saturating_add(drops)
            } else {
                if pool_balance < drops {
                    return false;
                }
                pool_balance - drops
            };

            amm["PoolBalance"] = serde_json::Value::String(new_balance.to_string());
            sandbox.write(*amm_key, serde_json::to_vec(&amm).unwrap());
            return true;
        }
    }
    // AMM not found — shouldn't happen if preclaim passed, but treat as failure for withdrawals
    is_deposit
}

fn increment_owner_count(sandbox: &mut Sandbox, account: &[u8; 20]) {
    let key = keylet::account_root_key(account);
    if let Some(data) = sandbox.read(&key) {
        if let Ok(mut acct) = serde_json::from_slice::<serde_json::Value>(&data) {
            let count = acct["OwnerCount"].as_u64().unwrap_or(0);
            acct["OwnerCount"] = serde_json::Value::Number((count + 1).into());
            sandbox.write(key, serde_json::to_vec(&acct).unwrap());
        }
    }
}

fn decrement_owner_count(sandbox: &mut Sandbox, account: &[u8; 20]) {
    let key = keylet::account_root_key(account);
    if let Some(data) = sandbox.read(&key) {
        if let Ok(mut acct) = serde_json::from_slice::<serde_json::Value>(&data) {
            let count = acct["OwnerCount"].as_u64().unwrap_or(0);
            if count > 0 {
                acct["OwnerCount"] = serde_json::Value::Number((count - 1).into());
            }
            sandbox.write(key, serde_json::to_vec(&acct).unwrap());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::sandbox::Sandbox;
    use crate::ledger::state::LedgerState;
    use xrpl_core::types::Hash256;

    fn make_state(id: &[u8; 20], balance: u64) -> LedgerState {
        let header = LedgerHeader {
            sequence: 100,
            total_coins: 100_000_000_000_000_000,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 0,
            close_time: 10,
            close_time_resolution: 10,
            close_flags: 0,
        };
        let mut state = LedgerState::new_unverified(header);
        let acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot",
            "Account": hex::encode(id),
            "Balance": balance.to_string(),
            "Sequence": 1,
            "OwnerCount": 0,
        });
        let key = keylet::account_root_key(id);
        state.state_map.insert(key, serde_json::to_vec(&acct).unwrap()).unwrap();
        state
    }

    /// An XRP side of an AMM deposit has to be FUNDABLE, and rippled measures
    /// that against the reserve the depositor will owe afterwards: `xrpLiquid`
    /// with the owner count bumped by one when there is no LPToken line yet,
    /// because the deposit is about to open one (AMMDeposit.cpp:230-244). Short
    /// of it is tecUNFUNDED_AMM when that line exists and tecINSUF_RESERVE_LINE
    /// when it does not. #105893158 85C32164 deposits 446527 drops holding
    /// 5646527 at OwnerCount 21 — the separate reserve guard passes (liquid
    /// 246527 > 0) but the deposit needs 446527, and mainnet claims the fee.
    /// A tfTwoAsset deposit whose BOTH directions overshoot is tecAMM_FAILED —
    /// rippled `equalDepositLimit` (AMMDeposit.cpp:721-787). #105869720
    /// 878CD973C64F against the XRP/QQ1 pool: 7326949 drops / 2.37063675152562
    /// QQ1 / 4167.465608078962 LP, offering 10 XRP and 3.235503279094231 QQ1.
    ///
    /// The margin is ONE ulp, which is what makes this a real test of the
    /// rounding rather than of the algorithm: assets round UP on deposit and LP
    /// tokens DOWN, and `frac` is itself quantised to 16 digits because Number
    /// IS a 16-digit type. Compute frac exactly instead and the XRP-led
    /// direction lands precisely ON 3.235503279094231 and is admitted — which
    /// is exactly the tesSUCCESS we used to return.
    #[test]
    fn a_two_asset_deposit_that_overshoots_both_ways_fails() {
        let amount_balance = (7_326_949u128, 0i32); // drops
        let amount2_balance = (237_063_675_152_562u128, -14);
        let lpt_balance = (4_167_465_608_078_962u128, -12);

        assert_eq!(
            equal_deposit_limit(
                amount_balance, amount2_balance, lpt_balance,
                (10_000_000, 0), (3_235_503_279_094_231, -15), true, false,
            ),
            Err(TxResult::AmmFailed),
            "XRP-led needs 3.235503279094233 QQ1 and QQ1-led needs 10000001 drops",
        );

        // One more drop of headroom on the XRP side and the QQ1-led direction
        // fits, so the deposit goes through at the pool's ratio.
        let ok = equal_deposit_limit(
            amount_balance, amount2_balance, lpt_balance,
            (10_000_001, 0), (3_235_503_279_094_231, -15), true, false,
        );
        let (a1, a2, tokens) = ok.expect("QQ1-led direction fits");
        assert_eq!((a1, a2), ((10_000_001, 0), (3_235_503_279_094_231, -15)));
        // The tokens the sizing already derived are what gets MINTED — they used
        // to be computed, discarded, and replaced by a 1e7 placeholder.
        // The minted tokens carry the deposit's own fraction of the pool. (This
        // deposit is 136% of the XRP side, so the mint exceeding the outstanding
        // supply is correct, not a bug.)
        let f = |m: ox::Me| ox::me_to_value_string(m).parse::<f64>().unwrap();
        let share = f(tokens) / f(lpt_balance);
        let want = f(a2) / f(amount2_balance);
        // This is the QQ1-LED direction, so the fraction is set by the QQ1 side
        // and the XRP side is derived from it — rounded UP, which is why it does
        // not reproduce the fraction to the last digit.
        assert!(
            (share - want).abs() / want < 1e-9,
            "minted share {share} should track the deposit fraction {want}"
        );
        assert!(f(a1) / f(amount_balance) >= share);
    }

    #[test]
    fn an_amm_deposit_must_fund_its_xrp_side_after_reserve() {
        let depositor = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let amm_acct = [0x05u8; 20];
        let mut cur = [0u8; 20];
        cur[12..15].copy_from_slice(b"PLX");

        // 5.646527 XRP at OwnerCount 21 ⇒ reserve(22) = 5.4 XRP ⇒ 0.246527 liquid.
        let mut state = make_state(&depositor, 5_646_527);
        {
            let k = keylet::account_root_key(&depositor);
            let mut a: serde_json::Value =
                serde_json::from_slice(&Sandbox::new(&state).read(&k).unwrap()).unwrap();
            a["OwnerCount"] = serde_json::json!(21);
            state.state_map.insert(k, serde_json::to_vec(&a).unwrap()).unwrap();
        }
        for id in [&issuer, &amm_acct] {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": "500000000", "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(id), serde_json::to_vec(&a).unwrap()).unwrap();
        }
        let xrp_leg = crate::tx::offer::leg_of(&serde_json::json!("1")).unwrap();
        let plx = serde_json::json!({"currency": "PLX", "issuer": hex::encode(issuer), "value": "1"});
        let plx_leg = crate::tx::offer::leg_of(&plx).unwrap();
        let amm = serde_json::json!({
            "LedgerEntryType": "AMM", "Account": hex::encode(amm_acct), "TradingFee": 0,
        });
        let akey = keylet::amm_key(&plx_leg.cur, &plx_leg.issuer, &xrp_leg.cur, &xrp_leg.issuer);
        state.state_map.insert(akey, serde_json::to_vec(&amm).unwrap()).unwrap();

        // The depositor must actually HOLD the PLX side: the preclaim now
        // judges the IOU leg too (the balance lambda's other arm), and with
        // no line at all rippled answers tecUNFUNDED_AMM on Amount before
        // ever reaching the XRP branch this test is about. The mainnet
        // specimen's depositor held its PLX; model that. Depositor [0x01] is
        // the LOW side against issuer [0x02], so a positive Balance is held
        // by the depositor.
        {
            let plx_line = serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
                "Balance": {"currency": hex::encode_upper(plx_leg.cur),
                            "issuer": "0000000000000000000000000000000000000000", "value": "5000"},
                "LowLimit": {"currency": hex::encode_upper(plx_leg.cur), "issuer": hex::encode(depositor), "value": "1000000"},
                "HighLimit": {"currency": hex::encode_upper(plx_leg.cur), "issuer": hex::encode(issuer), "value": "0"},
            });
            state
                .state_map
                .insert(
                    keylet::ripple_state_key(&depositor, &issuer, &plx_leg.cur),
                    serde_json::to_vec(&plx_line).unwrap(),
                )
                .unwrap();
        }

        let tx = TxFields {
            account: depositor,
            tx_type: "AMMDeposit".to_string(),
            fee: 12,
            sequence: 5,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Asset": {"currency": "PLX", "issuer": hex::encode(issuer)},
                "Asset2": {"currency": "XRP"},
                "Amount": {"currency": "PLX", "issuer": hex::encode(issuer), "value": "3651.65"},
                "Amount2": "446527",
                "Flags": 1_048_576u64,
            }),
            inner_batch: false,
        };
        // 446527 drops wanted, only 246527 liquid once the new LP line's
        // reserve is counted, and no LP line exists yet.
        assert_eq!(
            AMMDepositTransactor.preclaim(&tx, &Sandbox::new(&state)),
            TxResult::InsufReserveLine,
        );

        // Same shortfall, but with the LPToken line already present the
        // shortfall is funds rather than reserve.
        let lp_cur = amm_ctx(&tx, &Sandbox::new(&state)).expect("amm ctx").2.cur;
        let (lo, hi) = if depositor < amm_acct { (depositor, amm_acct) } else { (amm_acct, depositor) };
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
            "Balance": {"currency": hex::encode_upper(lp_cur),
                        "issuer": "0000000000000000000000000000000000000000", "value": "0"},
            "LowLimit": {"currency": hex::encode_upper(lp_cur), "issuer": hex::encode(lo), "value": "1000000"},
            "HighLimit": {"currency": hex::encode_upper(lp_cur), "issuer": hex::encode(hi), "value": "1000000"},
        });
        state
            .state_map
            .insert(keylet::ripple_state_key(&depositor, &amm_acct, &lp_cur), serde_json::to_vec(&line).unwrap())
            .unwrap();
        // With the line present the reserve drops to 5.2 XRP, leaving exactly
        // 446527 liquid — and rippled's test is `>=`, so THIS deposit now just
        // fits. Ask for more than that to reach the other branch.
        assert_eq!(
            AMMDepositTransactor.preclaim(&tx, &Sandbox::new(&state)),
            TxResult::Success,
            "the freed reserve increment makes exactly this deposit fundable",
        );
        let mut bigger = tx.clone();
        bigger.fields["Amount2"] = serde_json::json!("600000");
        assert_eq!(
            AMMDepositTransactor.preclaim(&bigger, &Sandbox::new(&state)),
            TxResult::UnfundedAmm,
            "short with the line already there is funds, not reserve",
        );
    }

    /// #108008726 34C1C80B45F6: AMMCreate refuses a frozen asset before it looks at funds — the issuer's freeze on the
    /// creator's line (the issuer's side of it) or the issuer's global freeze is tecFROZEN; the holder's own freeze
    /// bit is not. An issuer without lsfDefaultRipple is terNO_RIPPLE, also before funds (AMMCreate.cpp:119-146).
    #[test]
    fn amm_create_refuses_a_frozen_asset_before_funds() {
        let issuer = [0x01u8; 20];
        let holder = [0x05u8; 20];
        let mut state = make_state(&holder, 100_000_000);
        let put_root = |state: &mut LedgerState, flags: u64| {
            let a = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(issuer), "Flags": flags,
                "Balance": "500000000", "Sequence": 1, "OwnerCount": 0,
            });
            state.state_map.insert(keylet::account_root_key(&issuer), serde_json::to_vec(&a).unwrap()).unwrap();
        };
        let leg = crate::tx::offer::leg_of(
            &serde_json::json!({"currency": "BEP", "issuer": hex::encode(issuer), "value": "1"}),
        )
        .unwrap();
        // The issuer is the LOW side: the holder's 50 BEP is a negative Balance, and the issuer's freeze is lsfLowFreeze.
        let put_line = |state: &mut LedgerState, flags: u64| {
            let c = hex::encode_upper(leg.cur);
            let line = serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": flags,
                "Balance": {"currency": c, "issuer": "0000000000000000000000000000000000000000", "value": "-50"},
                "LowLimit": {"currency": c, "issuer": hex::encode(issuer), "value": "0"},
                "HighLimit": {"currency": c, "issuer": hex::encode(holder), "value": "1000"},
            });
            state
                .state_map
                .insert(keylet::ripple_state_key(&holder, &issuer, &leg.cur), serde_json::to_vec(&line).unwrap())
                .unwrap();
        };
        const DEFAULT_RIPPLE: u64 = 0x0080_0000;
        const GLOBAL_FREEZE: u64 = 0x0040_0000;
        const HIGH_RESERVE: u64 = 0x0002_0000;
        const LOW_FREEZE: u64 = 0x0040_0000;
        const HIGH_FREEZE: u64 = 0x0080_0000;
        let tx = TxFields {
            account: holder,
            tx_type: "AMMCreate".to_string(),
            fee: 12,
            sequence: 5,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Amount": "1000000",
                "Amount2": {"currency": "BEP", "issuer": hex::encode(issuer), "value": "10"},
                "TradingFee": 250,
            }),
            inner_batch: false,
        };
        let verdict = |state: &LedgerState| AMMCreateTransactor.preclaim(&tx, &Sandbox::new(state));

        put_root(&mut state, DEFAULT_RIPPLE);
        put_line(&mut state, HIGH_RESERVE);
        assert_eq!(verdict(&state), TxResult::Success, "funded, nothing frozen");

        put_line(&mut state, HIGH_RESERVE | LOW_FREEZE);
        assert_eq!(verdict(&state), TxResult::Frozen, "the issuer froze the holder's line: tecFROZEN, not tecUNFUNDED_AMM");

        put_line(&mut state, HIGH_RESERVE | HIGH_FREEZE);
        assert_eq!(verdict(&state), TxResult::Success, "the holder's own freeze bit does not bind the holder");

        put_line(&mut state, HIGH_RESERVE);
        put_root(&mut state, DEFAULT_RIPPLE | GLOBAL_FREEZE);
        assert_eq!(verdict(&state), TxResult::Frozen, "the issuer's global freeze");

        put_root(&mut state, 0);
        assert_eq!(verdict(&state), TxResult::NoRipple, "an issuer without DefaultRipple");

        // Frozen and short of funds at once: the freeze is judged first.
        put_root(&mut state, DEFAULT_RIPPLE);
        put_line(&mut state, HIGH_RESERVE | LOW_FREEZE);
        let mut short = tx.clone();
        short.fields["Amount2"]["value"] = serde_json::json!("79901");
        assert_eq!(AMMCreateTransactor.preclaim(&short, &Sandbox::new(&state)), TxResult::Frozen);
    }

    /// Finding 419 (mainnet #107572028 AC9F1F115224): an issuer pooling two of its own tokens files all three new
    /// lines in its own owner directory, so their order decides the pages. rippled sends the LP tokens first, then
    /// Amount, then Amount2 (AMMCreate.cpp applyCreate). With one slot left on the last page, the LP line takes it
    /// and both asset lines open the next page; ours funded the pool first and minted last, so the LP line landed on
    /// the new page and two lines carried the wrong page number.
    #[test]
    fn amm_create_files_the_lp_line_before_the_asset_lines() {
        let issuer = [0x01u8; 20];
        let mut state = make_state(&issuer, 100_000_000);
        let root_key = keylet::owner_dir_key(&issuer);
        let filler: Vec<String> = (1..=31u8).map(|i| hex::encode_upper([i; 32])).collect();
        let root = serde_json::json!({"LedgerEntryType": "DirectoryNode", "Flags": 0, "Owner": hex::encode(issuer),
                                      "RootIndex": hex::encode_upper(root_key.0), "Indexes": filler});
        state.state_map.insert(root_key, serde_json::to_vec(&root).unwrap()).unwrap();
        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: issuer, tx_type: "AMMCreate".to_string(), fee: 12, sequence: 1,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "Amount": {"currency": "AAA", "issuer": hex::encode(issuer), "value": "5000"},
                "Amount2": {"currency": "BBB", "issuer": hex::encode(issuer), "value": "500"},
                "TradingFee": 0,
            }),
            inner_batch: false,
        };
        assert_eq!(AMMCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);
        let page = |k: &Hash256| -> Vec<String> {
            let v: serde_json::Value = serde_json::from_slice(&sandbox.read(k).unwrap()).unwrap();
            v["Indexes"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_uppercase()).collect()
        };
        let line_currency = |key: &str| -> String {
            let k = Hash256(<[u8; 32]>::try_from(hex::decode(key).unwrap().as_slice()).unwrap());
            let v: serde_json::Value = serde_json::from_slice(&sandbox.read(&k).unwrap()).unwrap();
            v["Balance"]["currency"].as_str().unwrap().to_uppercase()
        };
        let new_on_root: Vec<String> = page(&root_key).into_iter().filter(|k| !filler.contains(k)).collect();
        assert_eq!(new_on_root.len(), 1, "one slot was left on the root page");
        assert!(line_currency(&new_on_root[0]).starts_with("03"), "the LP-token line takes the last slot");
        let page1 = page(&keylet::dir_page_key(&root_key, 1));
        assert_eq!(page1.len(), 2, "both asset lines open page 1");
        assert!(page1.iter().all(|k| !line_currency(k).starts_with("03")), "page 1 holds the asset lines");
    }

    #[test]
    fn amm_create_and_delete() {
        let alice = [0x01u8; 20];
        let state = make_state(&alice, 100_000_000);

        let mut sandbox = Sandbox::new(&state);
        let tx = TxFields {
            account: alice,
            tx_type: "AMMCreate".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Amount": "50000000",
                "Amount2": {"currency": "USD", "issuer": hex::encode([0x02u8; 20]), "value": "100"},
                "TradingFee": 500,
            }),
            inner_batch: false,
        };

        assert_eq!(AMMCreateTransactor.preflight(&tx), TxResult::Success);
        assert_eq!(AMMCreateTransactor.do_apply(&tx, &mut sandbox), TxResult::Success);

        // Check balance reduced
        let key = keylet::account_root_key(&alice);
        let data = sandbox.read(&key).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(v["Balance"].as_str().unwrap(), "50000000"); // 100M - 50M
        assert_eq!(v["OwnerCount"].as_u64().unwrap(), 1);
    }

    #[test]
    fn amm_vote() {
        let alice = [0x01u8; 20];
        let state = make_state(&alice, 100_000_000);

        // First create an AMM
        let mut sandbox = Sandbox::new(&state);
        let create_tx = TxFields {
            account: alice,
            tx_type: "AMMCreate".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Amount": "50000000",
                "Amount2": {"currency": "USD", "issuer": hex::encode([0x02u8; 20]), "value": "100"},
                "TradingFee": 500,
            }),
            inner_batch: false,
        };
        AMMCreateTransactor.do_apply(&create_tx, &mut sandbox);

        // Vote on it
        let vote_tx = TxFields {
            account: alice,
            tx_type: "AMMVote".to_string(),
            fee: 12,
            sequence: 2,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Asset": {"currency": "XRP"},
                "Asset2": {"currency": "USD", "issuer": hex::encode([0x02u8; 20])},
                "TradingFee": 300,
            }),
            inner_batch: false,
        };
        assert_eq!(AMMVoteTransactor.preflight(&vote_tx), TxResult::Success);
        assert_eq!(AMMVoteTransactor.do_apply(&vote_tx, &mut sandbox), TxResult::Success);
    }

    /// #106072851 2B47FAF6 and three siblings: a bot votes on a pool it never
    /// joined. rippled's preclaim (AMMVote.cpp:59-77) answers tecAMM_EMPTY
    /// for an emptied pool and tecAMM_INVALID_TOKENS for a voter with no LP
    /// tokens — "AMM Vote: account is not LP."
    #[test]
    fn amm_vote_requires_lp_tokens() {
        let voter = [0x01u8; 20];
        let issuer = [0x02u8; 20];
        let amm_acct = [0x05u8; 20];
        let mut state = make_state(&voter, 100_000_000);
        let tx = TxFields {
            account: voter,
            tx_type: "AMMVote".to_string(),
            fee: 12,
            sequence: 2,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Asset": {"currency": "XRP"},
                "Asset2": {"currency": "USD", "issuer": hex::encode(issuer)},
                "TradingFee": 300,
            }),
            inner_batch: false,
        };
        let akey = amm_key_from_asset_fields(&tx).unwrap();
        let amm = |lpt: &str| {
            serde_json::json!({
                "LedgerEntryType": "AMM", "Account": hex::encode(amm_acct),
                "LPTokenBalance": {"value": lpt}, "TradingFee": 0,
            })
        };
        state.state_map.insert(akey, serde_json::to_vec(&amm("1000")).unwrap()).unwrap();

        // No LP line at all: not an LP.
        assert_eq!(
            AMMVoteTransactor.preclaim(&tx, &Sandbox::new(&state)),
            TxResult::AmmInvalidTokens,
        );

        // Holding LP tokens: allowed. Voter [0x01] is LOW against the AMM
        // account [0x05], so a positive Balance is held by the voter.
        let (_, aacct, lp_leg) = amm_ctx(&tx, &Sandbox::new(&state)).expect("amm ctx");
        let line = serde_json::json!({
            "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
            "Balance": {"currency": hex::encode_upper(lp_leg.cur),
                        "issuer": "0000000000000000000000000000000000000000", "value": "5"},
        });
        state
            .state_map
            .insert(
                keylet::ripple_state_key(&voter, &aacct, &lp_leg.cur),
                serde_json::to_vec(&line).unwrap(),
            )
            .unwrap();
        assert_eq!(AMMVoteTransactor.preclaim(&tx, &Sandbox::new(&state)), TxResult::Success);

        // An emptied pool refuses BEFORE the holds check, even for an LP.
        state.state_map.insert(akey, serde_json::to_vec(&amm("0")).unwrap()).unwrap();
        assert_eq!(AMMVoteTransactor.preclaim(&tx, &Sandbox::new(&state)), TxResult::AmmEmpty);
    }

    #[test]
    fn amm_deposit_withdraw() {
        let alice = [0x01u8; 20];
        let state = make_state(&alice, 100_000_000);

        let mut sandbox = Sandbox::new(&state);

        // Create AMM first
        let create_tx = TxFields {
            account: alice,
            tx_type: "AMMCreate".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Amount": "30000000",
                "Amount2": {"currency": "USD", "issuer": hex::encode([0x02u8; 20]), "value": "100"},
                "TradingFee": 500,
            }),
            inner_batch: false,
        };
        AMMCreateTransactor.do_apply(&create_tx, &mut sandbox);

        // Deposit more XRP
        let dep_tx = TxFields {
            account: alice,
            tx_type: "AMMDeposit".to_string(),
            fee: 12,
            sequence: 2,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Asset": {"currency": "XRP"},
                "Asset2": {"currency": "USD", "issuer": hex::encode([0x02u8; 20])},
                "Amount": "10000000",
            }),
            inner_batch: false,
        };
        assert_eq!(AMMDepositTransactor.do_apply(&dep_tx, &mut sandbox), TxResult::Success);

        // Balance: 100M - 30M - 10M = 60M
        let key = keylet::account_root_key(&alice);
        let data = sandbox.read(&key).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(v["Balance"].as_str().unwrap(), "60000000");

        // Withdraw
        let wd_tx = TxFields {
            account: alice,
            tx_type: "AMMWithdraw".to_string(),
            fee: 12,
            sequence: 3,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Asset": {"currency": "XRP"},
                "Asset2": {"currency": "USD", "issuer": hex::encode([0x02u8; 20])},
                "Amount": "5000000",
            }),
            inner_batch: false,
        };
        assert_eq!(AMMWithdrawTransactor.do_apply(&wd_tx, &mut sandbox), TxResult::Success);

        // Balance: 60M + the single-asset payout. alice created the pool, so
        // she holds its auction slot and (F66, getTradingFee) deposits and
        // withdraws at the DISCOUNTED fee 50, not 500 — the payout the burned
        // tokens buy back rounds to 4,999,999 drops at that fee.
        let data = sandbox.read(&key).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&data).unwrap();
        assert_eq!(v["Balance"].as_str().unwrap(), "64999999");
    }

    /// tfWithdrawAll redeems the LP's whole position and TEARS DOWN the LPToken
    /// trust line — deleted, not left Modified at zero. rippled AMMWithdraw
    /// apply-side under tfWithdrawAll; mainnet #105787513 / #105796380 emit the
    /// LP line as Deleted (:2), we used to Modify it (:1) and skip the payout.
    #[test]
    fn amm_withdraw_all_tears_down_lp_line() {
        let alice = [0x01u8; 20];
        let usd_issuer = [0x02u8; 20];
        let state = make_state(&alice, 100_000_000);
        let mut sandbox = Sandbox::new(&state);

        let create_tx = TxFields {
            account: alice, tx_type: "AMMCreate".to_string(), fee: 12, sequence: 1,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "Amount": "30000000",
                "Amount2": {"currency": "USD", "issuer": hex::encode(usd_issuer), "value": "100"},
                "TradingFee": 500,
            }),
            inner_batch: false,
        };
        assert_eq!(AMMCreateTransactor.do_apply(&create_tx, &mut sandbox), TxResult::Success);

        // A second deposit lifts her LPToken balance above the fixed default the
        // old partial path burns, so only a real full-balance burn empties the
        // line — otherwise the test would pass even without the branch.
        let dep = TxFields {
            account: alice, tx_type: "AMMDeposit".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "Asset": {"currency": "XRP"},
                "Asset2": {"currency": "USD", "issuer": hex::encode(usd_issuer)},
                "Amount": "10000000",
            }),
            inner_batch: false,
        };
        assert_eq!(AMMDepositTransactor.do_apply(&dep, &mut sandbox), TxResult::Success);

        let wd_all = TxFields {
            account: alice, tx_type: "AMMWithdraw".to_string(), fee: 12, sequence: 3,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "Asset": {"currency": "XRP"},
                "Asset2": {"currency": "USD", "issuer": hex::encode(usd_issuer)},
                "Flags": 0x0002_0000u64, // tfWithdrawAll
            }),
            inner_batch: false,
        };
        // Alice's LPToken trust line (she holds all the pool's LPTokens).
        let amm_key = amm_key_from_asset_fields(&wd_all).unwrap();
        let amm_obj: serde_json::Value = serde_json::from_slice(&sandbox.read(&amm_key).unwrap()).unwrap();
        let amm_acct = <[u8; 20]>::try_from(
            hex::decode(amm_obj["Account"].as_str().unwrap()).unwrap().as_slice(),
        ).unwrap();
        let lp_cur = keylet::amm_lpt_currency(
            &asset_currency20(&wd_all.fields["Asset"]),
            &asset_currency20(&wd_all.fields["Asset2"]),
        );
        let lp_line = keylet::ripple_state_key(&alice, &amm_acct, &lp_cur);
        assert!(sandbox.exists(&lp_line), "alice holds the LPToken line after create");

        assert_eq!(AMMWithdrawTransactor.do_apply(&wd_all, &mut sandbox), TxResult::Success);
        assert!(!sandbox.exists(&lp_line), "tfWithdrawAll deletes the LPToken trust line");
    }

    /// XRP drops on an account root, 0 when absent.
    fn xrp_drops(sb: &Sandbox, who: &[u8; 20]) -> u128 {
        sb.read(&keylet::account_root_key(who))
            .and_then(|d| serde_json::from_slice::<serde_json::Value>(&d).ok())
            .and_then(|a| a["Balance"].as_str().and_then(|v| v.parse::<u128>().ok()))
            .unwrap_or(0)
    }

    /// rippled's isWithdrawAll covers BOTH tfWithdrawAll (0x00020000) and
    /// tfOneAssetWithdrawAll (0x00040000) — AMMWithdraw.cpp:1133-1138. Under
    /// the latter the `Amount` is a MINIMUM, not the size of the withdrawal:
    /// the LP burns their ENTIRE token balance and takes it out in that ONE
    /// asset, sized by ammAssetOut.
    ///
    /// #105929166 39E145693A80 and #105922945 15FAEA4CC56D: mainnet DELETES the
    /// LP trust line (`:2`) and Modifies both owner directories; we emitted it
    /// Modified (`:1`) with a residual balance and left the directories alone.
    /// The same key appearing as missing-Deleted AND extra-Modified is the
    /// whole signature. Flags 262144 is easy to misread as tfSingleAsset —
    /// that is 0x00080000, a different transaction entirely.
    ///
    /// Finding 225: alice is the SOLE LP here, and rippled's `withdraw()`
    /// refuses to burn the whole supply for ONE asset (AMMWithdraw.cpp
    /// :576-583 — every token gone without draining both sides is
    /// tecAMM_BALANCE; #106833279 26335D58F700 is the mainnet specimen). The
    /// mainnet cases above had other LPs, so their burn was partial and the
    /// position emptied; the vector suite carries that shape.
    #[test]
    fn one_asset_withdraw_all_by_the_sole_lp_is_refused() {
        let alice = [0x01u8; 20];
        let usd_issuer = [0x02u8; 20];
        let state = make_state(&alice, 200_000_000);
        let mut sandbox = Sandbox::new(&state);

        let create_tx = TxFields {
            account: alice, tx_type: "AMMCreate".to_string(), fee: 12, sequence: 1,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "Amount": "40000000",
                "Amount2": {"currency": "USD", "issuer": hex::encode(usd_issuer), "value": "100"},
                "TradingFee": 236,
            }),
            inner_batch: false,
        };
        assert_eq!(AMMCreateTransactor.do_apply(&create_tx, &mut sandbox), TxResult::Success);

        let wd = TxFields {
            account: alice, tx_type: "AMMWithdraw".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "Asset": {"currency": "XRP"},
                "Asset2": {"currency": "USD", "issuer": hex::encode(usd_issuer)},
                // Amount names the side and acts as a FLOOR, not the size.
                "Amount": "1",
                "Flags": 0x0004_0000u64, // tfOneAssetWithdrawAll
            }),
            inner_batch: false,
        };
        let amm_key = amm_key_from_asset_fields(&wd).unwrap();
        let amm_obj: serde_json::Value = serde_json::from_slice(&sandbox.read(&amm_key).unwrap()).unwrap();
        let amm_acct = <[u8; 20]>::try_from(
            hex::decode(amm_obj["Account"].as_str().unwrap()).unwrap().as_slice(),
        ).unwrap();
        let lp_cur = keylet::amm_lpt_currency(
            &asset_currency20(&wd.fields["Asset"]),
            &asset_currency20(&wd.fields["Asset2"]),
        );
        let lp_line = keylet::ripple_state_key(&alice, &amm_acct, &lp_cur);
        assert!(sandbox.exists(&lp_line), "alice holds the LPToken line after create");

        let xrp_before = xrp_drops(&sandbox, &alice);
        assert_eq!(AMMWithdrawTransactor.do_apply(&wd, &mut sandbox), TxResult::AmmBalance);

        assert!(
            sandbox.exists(&lp_line),
            "the sole LP keeps the LPToken line: rippled moves nothing",
        );
        assert_eq!(xrp_drops(&sandbox, &alice), xrp_before, "and nothing is paid out");
    }

    /// tfLPToken: the LP names only how many LPTokens to redeem and receives
    /// BOTH pool assets in proportion — the transaction carries no Amount or
    /// Amount2 at all. rippled's `equalWithdrawTokens` (AMMWithdraw.cpp:790-850)
    /// pays out amountBalance*frac and amount2Balance*frac where
    /// frac = LPTokenIn / lptAMMBalance.
    ///
    /// We only ever moved Amount/Amount2, found neither, and paid out nothing
    /// while still burning the tokens. #105880685 F2CCA2BD6FA4, #105840045
    /// 41110275D9B7 (same XRP/FARM pool) and #105877543 331E54E698CA — all
    /// our_muts=5 vs net_muts=8, the three missing nodes being exactly the two
    /// RippleStates and the AccountRoot a payout touches.
    #[test]
    fn amm_withdraw_by_lp_tokens_pays_out_both_assets() {
        let alice = [0x01u8; 20];
        let usd_issuer = [0x02u8; 20];
        let state = make_state(&alice, 200_000_000);
        let mut sandbox = Sandbox::new(&state);

        let create_tx = TxFields {
            account: alice, tx_type: "AMMCreate".to_string(), fee: 12, sequence: 1,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "Amount": "40000000",
                "Amount2": {"currency": "USD", "issuer": hex::encode(usd_issuer), "value": "100"},
                "TradingFee": 500,
            }),
            inner_batch: false,
        };
        assert_eq!(AMMCreateTransactor.do_apply(&create_tx, &mut sandbox), TxResult::Success);

        let wd = TxFields {
            account: alice, tx_type: "AMMWithdraw".to_string(), fee: 12, sequence: 2,
            ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "Asset": {"currency": "XRP"},
                "Asset2": {"currency": "USD", "issuer": hex::encode(usd_issuer)},
                "Flags": 0x0001_0000u64, // tfLPToken — note: no Amount/Amount2
            }),
            inner_batch: false,
        };
        let amm_key = amm_key_from_asset_fields(&wd).unwrap();
        let amm_obj: serde_json::Value = serde_json::from_slice(&sandbox.read(&amm_key).unwrap()).unwrap();
        let amm_acct = <[u8; 20]>::try_from(
            hex::decode(amm_obj["Account"].as_str().unwrap()).unwrap().as_slice(),
        ).unwrap();
        let total_lp = amm_obj["LPTokenBalance"]["value"].as_str().unwrap().to_string();

        // Redeem a quarter of the outstanding LPTokens.
        let quarter = total_lp.parse::<f64>().unwrap() / 4.0;
        let mut wd = wd;
        wd.fields["LPTokenIn"] = serde_json::json!({
            "currency": hex::encode_upper(keylet::amm_lpt_currency(
                &asset_currency20(&wd.fields["Asset"]),
                &asset_currency20(&wd.fields["Asset2"]),
            )),
            "issuer": hex::encode(amm_acct),
            "value": format!("{quarter}"),
        });

        let xrp_before = xrp_drops(&sandbox, &alice);
        let pool_xrp_before = xrp_drops(&sandbox, &amm_acct);
        assert_eq!(AMMWithdrawTransactor.do_apply(&wd, &mut sandbox), TxResult::Success);
        let xrp_after = xrp_drops(&sandbox, &alice);
        let pool_xrp_after = xrp_drops(&sandbox, &amm_acct);

        assert!(
            xrp_after > xrp_before,
            "redeeming LPTokens must pay XRP out to the LP (before={xrp_before} after={xrp_after})",
        );
        assert!(
            pool_xrp_after < pool_xrp_before,
            "and the pool's XRP must fall by the same withdrawal",
        );
        assert_eq!(
            xrp_after - xrp_before,
            pool_xrp_before - pool_xrp_after,
            "XRP is conserved between pool and LP",
        );
    }

    #[test]
    fn amm_deposit_reserve_guard() {
        // rippled AMMDeposit apply-side reserve check (#105770848/#105783986):
        // a depositor holding ZERO LPTokens must keep XRP above
        // accountReserve(ownerCount + 1) or the deposit fails
        // tecINSUF_RESERVE_LINE — the LPToken line it would open costs reserve.
        let alice = [0x01u8; 20];
        let usd_issuer = [0x02u8; 20];
        let state = make_state(&alice, 100_000_000);
        let mut sandbox = Sandbox::new(&state);

        // Alice funds an XRP/USD pool; she ends up holding the LPTokens.
        let create_tx = TxFields {
            account: alice,
            tx_type: "AMMCreate".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Amount": "30000000",
                "Amount2": {"currency": "USD", "issuer": hex::encode(usd_issuer), "value": "100"},
                "TradingFee": 500,
            }),
            inner_batch: false,
        };
        assert_eq!(AMMCreateTransactor.do_apply(&create_tx, &mut sandbox), TxResult::Success);

        let deposit = |acct: [u8; 20]| TxFields {
            account: acct,
            tx_type: "AMMDeposit".to_string(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields: serde_json::json!({
                "Asset": {"currency": "XRP"},
                "Asset2": {"currency": "USD", "issuer": hex::encode(usd_issuer)},
                "Amount": "500000",
            }),
            inner_batch: false,
        };
        let put_acct = |sb: &mut Sandbox, id: &[u8; 20], bal: &str| {
            sb.write(
                keylet::account_root_key(id),
                serde_json::to_vec(&serde_json::json!({
                    "LedgerEntryType": "AccountRoot",
                    "Account": hex::encode(id),
                    "Balance": bal,
                    "Sequence": 1,
                    "OwnerCount": 0,
                }))
                .unwrap(),
            );
        };

        // Broke depositor, no LPTokens: 1 XRP <= accountReserve(1) = 1.2 XRP → fail.
        // The gate is preclaim's (finding 412), judged on the pre-fee balance.
        let broke = [0x03u8; 20];
        put_acct(&mut sandbox, &broke, "1000000");
        assert_eq!(
            AMMDepositTransactor.preclaim(&deposit(broke), &sandbox),
            TxResult::InsufReserveLine
        );

        // Funded depositor, no LPTokens: well above reserve → deposit proceeds.
        let rich = [0x04u8; 20];
        put_acct(&mut sandbox, &rich, "100000000");
        assert_eq!(AMMDepositTransactor.preclaim(&deposit(rich), &sandbox), TxResult::Success);
        assert_eq!(
            AMMDepositTransactor.do_apply(&deposit(rich), &mut sandbox),
            TxResult::Success
        );
    }
}

// ---------------------------------------------------------------------------
// AMMClawback — the issuer of a pool asset claws back a holder's share by
// force-withdrawing their LP position (AMMClawback.cpp; ⚠ no mainnet
// specimen in any window — blind source port, verified by the scout when
// one lands).
// ---------------------------------------------------------------------------

pub struct AMMClawbackTransactor;

const TF_CLAW_TWO_ASSETS: u64 = 0x0000_0001;

impl Transactor for AMMClawbackTransactor {
    fn preflight(&self, tx: &TxFields) -> TxResult {
        if tx.tx_type != "AMMClawback" {
            return TxResult::Malformed;
        }
        if tx.fee_missing() {
            return TxResult::BadFee;
        }
        if tx.fields.get("Holder").is_none()
            || tx.fields.get("Asset").is_none()
            || tx.fields.get("Asset2").is_none()
        {
            return TxResult::Malformed;
        }
        // Asset must be issued by the clawing account; with tfClawTwoAssets
        // both must be (preflight in rippled; Amount, when present, must
        // match Asset — ported as the same issuer test).
        let issued_by_us = |f: &str| {
            let of = tx.fields.get(f).and_then(crate::tx::mpt::parse_asset);
            of.is_some_and(|a| a != crate::tx::mpt::HeldAsset::Xrp && crate::tx::holding::asset_issuer(&a) == tx.account)
        };
        if !issued_by_us("Asset") {
            return TxResult::Malformed;
        }
        let flags = tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);
        if flags & TF_CLAW_TWO_ASSETS != 0 && !issued_by_us("Asset2") {
            return TxResult::Malformed;
        }
        TxResult::Success
    }

    /// With a token in the pool, only where tokens trade.
    fn preflight_in(&self, tx: &TxFields, rules: &Sandbox) -> TxResult {
        if token_but_no_trade(tx, rules) { TxResult::Disabled } else { self.preflight(tx) }
    }

    fn preclaim(&self, tx: &TxFields, sandbox: &Sandbox) -> TxResult {
        if !sandbox.exists(&keylet::account_root_key(&tx.account)) {
            return TxResult::NoAccount;
        }
        TxResult::Success
    }

    fn do_apply(&self, tx: &TxFields, sandbox: &mut Sandbox) -> TxResult {
        use crate::tx::offer as ox;
        let Some(holder) = tx
            .fields
            .get("Holder")
            .and_then(|h| h.as_str())
            .and_then(ox::decode20)
        else {
            return TxResult::Malformed;
        };
        if !sandbox.exists(&keylet::account_root_key(&holder)) {
            return TxResult::NoAccount;
        }
        // rippled's preFeeBalance_ of the clawing issuer (do_apply runs after
        // the fee): finding 413's reserve test measures the holder by it.
        let issuer_pre_fee: u128 = ox::json_at(sandbox, &keylet::account_root_key(&tx.account))
            .and_then(|a| a["Balance"].as_str().and_then(|s| s.parse::<u128>().ok()))
            .unwrap_or(0)
            + u128::from(tx.account_fee());
        let snap = sandbox.snapshot();
        if has_token(tx) {
            let curve = crate::tx::alphanet::pools::curve(tx, sandbox);
            if curve != 3 {
                return crate::tx::alphanet::token_pools::claw_back(tx, sandbox, curve);
            }
            let may = crate::tx::alphanet::token_pools::claw_preclaim(tx, sandbox);
            return if may == TxResult::Success { crate::tx::alphanet::pools::claw_bins(tx, sandbox) } else { may };
        }
        let Some((amm_key, amm_acct, _lp_leg)) = amm_ctx(tx, sandbox) else {
            // Complete state: terNO_AMM (AMMClawback.cpp:116). Partial: NoEntry, the stand-in we used
            // before the state could say it was whole.
            return missing_pool(sandbox, TxResult::NoEntry);
        };
        // lsfAllowTrustLineClawback (0x80000000) required, lsfNoFreeze
        // (0x00200000) forbidden, on the clawing issuer.
        let iflags = ox::json_at(sandbox, &keylet::account_root_key(&tx.account))
            .and_then(|a| a["Flags"].as_u64())
            .unwrap_or(0);
        if iflags & 0x8000_0000 == 0 || iflags & 0x0020_0000 != 0 {
            return TxResult::NoPermission;
        }
        if crate::tx::alphanet::pools::curve(tx, sandbox) == 3 {
            let said = crate::tx::alphanet::pools::claw_bins(tx, sandbox);
            if said != TxResult::Success {
                sandbox.restore_snapshot(snap);
            }
            return said;
        }

        // The holder's LP token line against this pool.
        let lp_cur = ox::json_at(sandbox, &amm_key)
            .and_then(|o| {
                o["LPTokenBalance"]["currency"].as_str().and_then(|c| {
                    hex::decode(c).ok().and_then(|b| <[u8; 20]>::try_from(b.as_slice()).ok())
                })
            })
            .unwrap_or([0u8; 20]);
        let lp_leg = ox::Leg { xrp: false, cur: lp_cur, issuer: amm_acct };
        let lp_key = keylet::ripple_state_key(&holder, &amm_acct, &lp_leg.cur);
        let Some(lp_line) = ox::json_at(sandbox, &lp_key) else {
            return TxResult::AmmBalance;
        };
        let (_neg, lp_bal) = ox::signed_value(&lp_line["Balance"]);
        if lp_bal.0 == 0 {
            return TxResult::AmmBalance;
        }
        // Finding 352 (testnet campaign 9, six specimens): rippled
        // AMMClawback::applyGuts (AMMClawback.cpp:168-263) and
        // equalWithdrawMatchingOneAmount (:266-370), on top of AMMWithdraw's
        // withdraw core (AMMWithdraw.cpp:503-700, WithdrawAll::No under
        // fixAMMv1_3 = identity) and equalWithdrawTokens (:903-990):
        //   no Amount  -> withdraw-all of the holder's LP tokens
        //   Amount     -> frac = Amount / assetBalance (Number division);
        //                 lptWithdraw = lpt * frac (to nearest); at or past the
        //                 holding (>= under fixCleanup3_4_0, > before) it is a
        //                 withdraw-all; else (fixAMMClawbackRounding, mainnet
        //                 since 2026-01-27) tokensAdj = adjustLPTokens(lpt,
        //                 multiply(lpt, frac, UPWARD)), frac = tokensAdj / lpt,
        //                 both assets rounded DOWN by that fraction.
        //   withdraw-all with other LPs left -> frac = divide(hold, lpt)
        //                 (STAmount division), both assets rounded DOWN, a zero
        //                 side is tecAMM_FAILED; the last LP takes the balances.
        //   then: pay both assets pool -> holder, burn the LP tokens, delete
        //   the pool at zero LPT, the fixCleanup3_3_0 precision test, and the
        //   claw itself: Asset (and Asset2 under tfClawTwoAssets) holder ->
        //   issuer with no transfer fee (directSendNoFee).
        // The old model burned `lpt × frac` and paid the proportional payout,
        // which misrounded every partial specimen and mis-sized withdraw-all.
        use crate::tx::amm_swap::{n_mul, n_sqrt, Rnd};
        let fix340 = crate::ledger::amendments::fix_cleanup_3_4_0(sandbox);
        let claw_rounding = crate::ledger::amendments::enabled(sandbox, FIX_AMM_CLAWBACK_ROUNDING);
        let v13 = crate::ledger::amendments::enabled(sandbox, FIX_AMM_V1_3);
        if claw_rounding {
            // fixAMMv1_1 verifyAndAdjustLPTokenBalance: the only LP's holding
            // becomes the pool's LPTokenBalance of record.
            if let Err(e) = verify_and_adjust_lp_token_balance(sandbox, &amm_key, &amm_acct, &holder, &lp_leg, lp_bal) {
                sandbox.restore_snapshot(snap);
                return e;
            }
        }
        let read_lpt = |sandbox: &Sandbox| -> Option<ox::Me> {
            ox::json_at(sandbox, &amm_key)
                .and_then(|o| o["LPTokenBalance"]["value"].as_str().map(str::to_string))
                .and_then(|s| keylet::amount_mant_exp(&serde_json::Value::String(s)))
        };
        let Some(total_lp) = read_lpt(sandbox) else {
            sandbox.restore_snapshot(snap);
            return TxResult::AmmBalance;
        };
        let asset_of = |f: &str| -> Option<ox::Leg> {
            let v = tx.fields.get(f)?;
            if v.get("currency").and_then(|c| c.as_str()) == Some("XRP") {
                return Some(ox::Leg { xrp: true, cur: [0u8; 20], issuer: [0u8; 20] });
            }
            let mut amt = v.clone();
            amt["value"] = serde_json::json!("0");
            ox::leg_of(&amt)
        };
        let (Some(a1), Some(a2)) = (asset_of("Asset"), asset_of("Asset2")) else {
            sandbox.restore_snapshot(snap);
            return TxResult::Malformed;
        };
        let bal1 = crate::tx::amm_swap::holds(sandbox, &amm_acct, &a1);
        let bal2 = crate::tx::amm_swap::holds(sandbox, &amm_acct, &a2);
        let hold = lp_bal;
        let eq = |x: ox::Me, y: ox::Me| ox::me_cmp(x, y).is_eq();
        enum Plan {
            All,
            Partial(ox::Me, ox::Me, ox::Me),
        }
        let plan = match tx.fields.get("Amount").and_then(keylet::amount_mant_exp) {
            None => Plan::All,
            Some(amount) => {
                if bal1.0 == 0 {
                    sandbox.restore_snapshot(snap);
                    return TxResult::AmmBalance;
                }
                let frac = ox::st_divide(amount, bal1, false);
                // `toSTAmount(lptAMMBalance.asset(), lptAMMBalance * frac)` (AMMClawback.cpp:327), ambient ToNearest.
                // Beyond what an amount can be it throws, and nobody catches it: tefEXCEPTION (finding 477).
                let lp_w = crate::tx::amm_swap::st_iou(n_mul(total_lp, frac, Rnd::Near), Rnd::Near);
                if ox::as_stamount(lp_w, false).is_err() {
                    sandbox.restore_snapshot(snap);
                    return TxResult::TefException;
                }
                let all = if fix340 { ox::me_cmp(lp_w, hold).is_ge() } else { ox::me_cmp(lp_w, hold).is_gt() };
                if all {
                    Plan::All
                } else if claw_rounding {
                    let tokens_adj =
                        crate::tx::amm_swap::adjust_lp_tokens(total_lp, mul_directed(total_lp, frac, true, false), false);
                    if tokens_adj.0 == 0 {
                        sandbox.restore_snapshot(snap);
                        return TxResult::AmmInvalidTokens;
                    }
                    let frac2 = if v13 { ox::st_divide(tokens_adj, total_lp, false) } else { frac };
                    let w2 = mul_directed(bal2, frac2, false, a2.xrp);
                    let w1 = mul_directed(bal1, frac2, false, a1.xrp);
                    if fix340 && (w1.0 == 0 || w2.0 == 0) {
                        sandbox.restore_snapshot(snap);
                        return TxResult::AmmFailed;
                    }
                    Plan::Partial(w1, w2, tokens_adj)
                } else {
                    Plan::Partial(amount, n_mul(bal2, frac, Rnd::Near), n_mul(total_lp, frac, Rnd::Near))
                }
            }
        };
        let all = matches!(plan, Plan::All);
        let (w1, w2, tokens) = match plan {
            Plan::All => {
                if eq(hold, total_lp) {
                    (bal1, bal2, hold)
                } else {
                    let frac = ox::st_divide_legacy(hold, total_lp);
                    let w1 = mul_directed(bal1, frac, false, a1.xrp);
                    let w2 = mul_directed(bal2, frac, false, a2.xrp);
                    if w1.0 == 0 || w2.0 == 0 {
                        sandbox.restore_snapshot(snap);
                        return TxResult::AmmFailed;
                    }
                    (w1, w2, hold)
                }
            }
            Plan::Partial(w1, w2, t) => (w1, w2, t),
        };
        // AMMWithdraw::withdraw's guards (:576-640).
        if tokens.0 == 0 || ox::me_cmp(tokens, hold).is_gt() {
            sandbox.restore_snapshot(snap);
            return TxResult::AmmInvalidTokens;
        }
        if ox::me_cmp(tokens, total_lp).is_gt() {
            sandbox.restore_snapshot(snap);
            return TxResult::TecInternal; // finding 471
        }
        if (eq(w1, bal1) && !eq(w2, bal2))
            || (eq(w2, bal2) && !eq(w1, bal1))
            || (eq(tokens, total_lp) && (!eq(w1, bal1) || !eq(w2, bal2)))
            || ox::me_cmp(w1, bal1).is_gt()
            || ox::me_cmp(w2, bal2).is_gt()
        {
            sandbox.restore_snapshot(snap);
            return TxResult::AmmBalance;
        }
        // Pay the holder both sides (accountSend, no transfer fee).
        // Finding 413 — withdraw()'s sufficientReserve runs before EACH send
        // (AMMWithdraw.cpp:765, :785). AMMClawback passes IgnoreReserve, but
        // that is honoured only under fixCleanup3_4_0 (:690); until then a
        // holder with no line for the asset owes accountReserve(oc + 1) when
        // it holds 2+ objects, measured against max(priorBalance, its own
        // balance) — and priorBalance is the CLAWING ISSUER's pre-fee balance
        // (AMMClawback.cpp:240-242 pass preFeeBalance_). Testnet campaign 26
        // 5-3/5-5: holder h1 at OC 9 with 2,900,000 drops and no CLW line,
        // issuer prior 2,999,987 / 2,999,999 → tecINSUFFICIENT_RESERVE on the
        // network, where we clawed; at 3,000,000 = R(10) (5-7) both succeed.
        let reserve_applies = !crate::ledger::amendments::fix_cleanup_3_4_0(sandbox);
        for (leg, amt) in [(&a1, w1), (&a2, w2)] {
            if reserve_applies && !withdraw_reserve_ok(sandbox, &holder, leg, issuer_pre_fee) {
                sandbox.restore_snapshot(snap);
                return TxResult::InsufficientReserve;
            }
            let ((), thrown) = crate::flow::exception::catching(|| ox::move_leg(sandbox, &amm_acct, &holder, leg, amt));
            if let Some(kind) = thrown {
                if all {
                    sandbox.restore_snapshot(snap);
                    return TxResult::TecInternal; // `equalWithdrawTokens` catches it (finding 482)
                }
                crate::flow::exception::rethrow(kind);
            }
        }
        // Burn the LP tokens.
        if eq(tokens, hold) {
            tear_down_lp_line(sandbox, &holder, &amm_acct, lp_key, &lp_line);
        } else {
            let mut line = lp_line.clone();
            let rest = ox::stamount_signed_add(false, hold, true, tokens).1; // `redeemIOU`: the line's own operator
            let neg = holder >= amm_acct;
            line["Balance"]["value"] = serde_json::Value::String(if neg {
                format!("-{}", ox::me_to_value_string(rest))
            } else {
                ox::me_to_value_string(rest)
            });
            sandbox.write(lp_key, serde_json::to_vec(&line).unwrap_or_default());
        }
        let amm_before = ox::json_at(sandbox, &amm_key);
        bump_lp_balance(sandbox, &amm_key, tokens, false);
        let new_lpt = read_lpt(sandbox).unwrap_or((0, 0));
        if new_lpt.0 == 0 {
            if let Err(refused) = delete_emptied_amm(sandbox, &amm_key, &amm_acct, amm_before.as_ref()) {
                sandbox.restore_snapshot(snap);
                return refused;
            }
        } else if crate::ledger::amendments::fix_cleanup_3_3_0(sandbox) && v13 {
            // Finding 259's precision test, as AMMWithdraw runs it.
            let p1 = crate::tx::amm_swap::holds(sandbox, &amm_acct, &a1);
            let p2 = crate::tx::amm_swap::holds(sandbox, &amm_acct, &a2);
            let mean = match amm_before.as_ref().filter(|p| crate::tx::alphanet::pools::amplification(p).is_some()) {
                Some(pool) => crate::tx::alphanet::curves::stable_mean(pool, p1, p2),
                None => n_sqrt(n_mul(p1, p2, Rnd::Near)),
            };
            if amm_precision_lost(mean, new_lpt) {
                sandbox.restore_snapshot(snap);
                return TxResult::PrecisionLoss;
            }
        }
        // The claw: Asset (and Asset2 under tfClawTwoAssets) holder -> issuer.
        let flags = tx.fields.get("Flags").and_then(|f| f.as_u64()).unwrap_or(0);
        ox::move_leg(sandbox, &holder, &tx.account, &a1, w1);
        if flags & TF_CLAW_TWO_ASSETS != 0 {
            ox::move_leg(sandbox, &holder, &tx.account, &a2, w2);
        }
        TxResult::Success
    }
}

// ---------------------------------------------------------------------------
// Campaign 16 (testnet, rippled 3.4.0): findings 383-388, rule by rule, on
// synthetic pools seeded with the specimens' own numbers. The byte-exact pins
// are the bundles in xrpl-node's `campaign16_vector.rs`.
// ---------------------------------------------------------------------------
#[cfg(test)]
mod campaign16_tests {
    use super::*;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::state::LedgerState;
    use xrpl_core::types::Hash256;

    const ISS: [u8; 20] = [0x02; 20];
    const AMM: [u8; 20] = [0x05; 20];
    const LP: [u8; 20] = [0x0A; 20];
    const LP2: [u8; 20] = [0x0B; 20];
    const LSF_LOW_FREEZE: u64 = 0x0040_0000;
    const LSF_LOW_DEEP_FREEZE: u64 = 0x0200_0000;

    fn cur(code: &str) -> [u8; 20] {
        let mut c = [0u8; 20];
        c[12..15].copy_from_slice(code.as_bytes());
        c
    }

    fn blank(fix330: bool) -> LedgerState {
        let header = LedgerHeader {
            sequence: 100,
            total_coins: 100_000_000_000_000_000,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 10,
            close_time: 10,
            close_time_resolution: 10,
            close_flags: 0,
        };
        let mut st = LedgerState::new_unverified(header);
        if fix330 {
            put(
                &mut st,
                keylet::amendments_key(),
                serde_json::json!({
                    "LedgerEntryType": "Amendments",
                    "Amendments": [crate::ledger::amendments::FIX_CLEANUP_3_3_0],
                }),
            );
        }
        for id in [ISS, AMM, LP, LP2] {
            root(&mut st, &id, 100_000_000, 0);
        }
        st
    }

    fn put(st: &mut LedgerState, k: Hash256, v: serde_json::Value) {
        st.state_map.insert(k, serde_json::to_vec(&v).unwrap()).unwrap();
    }

    fn root(st: &mut LedgerState, id: &[u8; 20], drops: u64, flags: u64) {
        put(
            st,
            keylet::account_root_key(id),
            serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(id),
                "Balance": drops.to_string(), "Sequence": 1, "OwnerCount": 2, "Flags": flags,
            }),
        );
    }

    /// `holder` holds `value` of `c` issued by `issuer` (Balance stored from
    /// the LOW account's side).
    fn line(st: &mut LedgerState, holder: &[u8; 20], issuer: &[u8; 20], c: [u8; 20], value: &str, flags: u64) {
        let (lo, hi) = if holder < issuer { (holder, issuer) } else { (issuer, holder) };
        let v = if holder < issuer || value == "0" { value.to_string() } else { format!("-{value}") };
        let code = hex::encode_upper(c);
        put(
            st,
            keylet::ripple_state_key(holder, issuer, &c),
            serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": flags,
                "Balance": {"currency": code, "issuer": "0000000000000000000000000000000000000000", "value": v},
                "LowLimit": {"currency": code, "issuer": hex::encode(lo), "value": "0"},
                "HighLimit": {"currency": code, "issuer": hex::encode(hi), "value": "0"},
            }),
        );
    }

    fn asset_json(code: Option<&str>) -> serde_json::Value {
        match code {
            None => serde_json::json!({"currency": "XRP"}),
            Some(c) => serde_json::json!({"currency": c, "issuer": hex::encode(ISS)}),
        }
    }

    fn leg(code: Option<&str>) -> ox::Leg {
        match code {
            None => ox::Leg { xrp: true, cur: [0; 20], issuer: [0; 20] },
            Some(c) => ox::Leg { xrp: false, cur: cur(c), issuer: ISS },
        }
    }

    /// A pool of `a1`/`a2` (None = XRP) holding `b1`/`b2`, `lpt` outstanding,
    /// `tfee`; LP holds `lp` of the LP token and LP2 the rest (so LP is never
    /// the sole provider). Returns the LP-token leg.
    #[allow(clippy::too_many_arguments)]
    fn pool(
        st: &mut LedgerState,
        a1: Option<&str>,
        b1: &str,
        a2: Option<&str>,
        b2: &str,
        lpt: &str,
        lp: &str,
        tfee: u16,
        slot: Option<([u8; 20], u16)>,
    ) -> ox::Leg {
        for (a, b) in [(a1, b1), (a2, b2)] {
            match a {
                None => root(st, &AMM, b.parse().unwrap(), 0),
                Some(c) => line(st, &AMM, &ISS, cur(c), b, 0),
            }
        }
        let (l1, l2) = (leg(a1), leg(a2));
        let lp_cur = keylet::amm_lpt_currency(&l1.cur, &l2.cur);
        let mut amm = serde_json::json!({
            "LedgerEntryType": "AMM", "Account": hex::encode(AMM),
            "Asset": asset_json(a1), "Asset2": asset_json(a2),
            "LPTokenBalance": {"currency": hex::encode_upper(lp_cur), "issuer": hex::encode(AMM), "value": lpt},
            "TradingFee": tfee,
        });
        if let Some((who, dfee)) = slot {
            amm["AuctionSlot"] = serde_json::json!({
                "Account": hex::encode(who), "Expiration": 1_000_000u64, "DiscountedFee": dfee,
                "Price": {"currency": hex::encode_upper(lp_cur), "issuer": hex::encode(AMM), "value": "0"},
            });
        }
        put(st, keylet::amm_key(&l1.cur, &l1.issuer, &l2.cur, &l2.issuer), amm);
        line(st, &LP, &AMM, lp_cur, lp, 0);
        line(st, &LP2, &AMM, lp_cur, "1000", 0);
        let lp2_line = keylet::ripple_state_key(&LP2, &AMM, &lp_cur);
        put(
            st,
            keylet::owner_dir_key(&AMM),
            serde_json::json!({
                "LedgerEntryType": "DirectoryNode", "Owner": hex::encode(AMM),
                "RootIndex": hex::encode_upper(keylet::owner_dir_key(&AMM).0),
                "Indexes": [hex::encode_upper(lp2_line.0)],
            }),
        );
        ox::Leg { xrp: false, cur: lp_cur, issuer: AMM }
    }

    fn tx(kind: &str, who: [u8; 20], a1: Option<&str>, a2: Option<&str>, flags: u64, extra: serde_json::Value) -> TxFields {
        let mut fields = serde_json::json!({"Asset": asset_json(a1), "Asset2": asset_json(a2), "Flags": flags});
        for (k, v) in extra.as_object().unwrap() {
            fields[k] = v.clone();
        }
        TxFields {
            account: who,
            tx_type: kind.to_string(),
            fee: 10,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields,
            inner_batch: false,
        }
    }

    fn usd(v: &str) -> serde_json::Value {
        serde_json::json!({"currency": "USD", "issuer": hex::encode(ISS), "value": v})
    }
    fn eur(v: &str) -> serde_json::Value {
        serde_json::json!({"currency": "EUR", "issuer": hex::encode(ISS), "value": v})
    }
    fn lpt_amt(lp: &ox::Leg, v: &str) -> serde_json::Value {
        serde_json::json!({"currency": hex::encode_upper(lp.cur), "issuer": hex::encode(AMM), "value": v})
    }

    /// preclaim, then do_apply on the same sandbox — the engine's order.
    fn run<'a>(t: &dyn Transactor, tx: &TxFields, st: &'a LedgerState) -> (TxResult, Sandbox<'a>) {
        let mut sb = Sandbox::new(st);
        let pc = t.preclaim(tx, &sb);
        if pc != TxResult::Success {
            return (pc, sb);
        }
        let r = t.do_apply(tx, &mut sb);
        (r, sb)
    }

    fn val(m: ox::Me) -> String {
        ox::me_to_value_string(m)
    }
    fn holds(sb: &Sandbox, who: &[u8; 20], l: &ox::Leg) -> String {
        val(crate::tx::amm_swap::holds(sb, who, l))
    }
    fn lpt_of(sb: &Sandbox, a1: Option<&str>, a2: Option<&str>) -> String {
        let (l1, l2) = (leg(a1), leg(a2));
        let o = ox::json_at(sb, &keylet::amm_key(&l1.cur, &l1.issuer, &l2.cur, &l2.issuer)).unwrap();
        o["LPTokenBalance"]["value"].as_str().unwrap().to_string()
    }

    /// Finding 385 (specimens 2-13, 2-14): tfTwoAssetIfEmpty into a pool that
    /// still has LP tokens outstanding is tecAMM_NOT_EMPTY — AMMDeposit's
    /// preclaim decides it from ammHolds before any auth, freeze or funds
    /// check (AMMDeposit.cpp:200-203); 2-14 is unfunded as well and still
    /// answers NOT_EMPTY. The mirror arm (:213-215): any other mode into an
    /// EMPTY pool is tecAMM_EMPTY.
    #[test]
    fn f385_two_asset_if_empty_into_a_live_pool_is_not_empty() {
        let mut st = blank(true);
        pool(&mut st, None, "30000000", Some("USD"), "100", "50000", "10", 500, None);
        let dep = tx("AMMDeposit", LP, None, Some("USD"), 0x0080_0000,
            serde_json::json!({"Amount": "900000000", "Amount2": usd("900")}));
        assert_eq!(AMMDepositTransactor.preclaim(&dep, &Sandbox::new(&st)), TxResult::AmmNotEmpty);

        let mut empty = blank(true);
        pool(&mut empty, None, "0", Some("USD"), "0", "0", "0", 500, None);
        let single = tx("AMMDeposit", LP, None, Some("USD"), 0x0008_0000, serde_json::json!({"Amount": "1000000"}));
        assert_eq!(AMMDepositTransactor.preclaim(&single, &Sandbox::new(&empty)), TxResult::AmmEmpty);
    }

    /// Finding 386 (specimen 6-6): under fixCleanup3_3_0 `checkWithdrawFreeze`
    /// refuses a withdrawal whose DESTINATION (the withdrawer) is deep frozen
    /// for the asset — a deep freeze blocks receiving, where a plain freeze
    /// does not (6-4 withdrew through a plain freeze). An XRP withdrawal by
    /// the same account is untouched (6-7).
    #[test]
    fn f386_a_withdrawal_into_a_deep_frozen_line_is_frozen() {
        let mut st = blank(true);
        pool(&mut st, None, "36388184", Some("USD"), "123.9456143526877", "67059.05325239524", "602.77422608129", 496, None);
        line(&mut st, &LP, &ISS, cur("USD"), "27.7", LSF_LOW_FREEZE | LSF_LOW_DEEP_FREEZE);
        let wd = tx("AMMWithdraw", LP, None, Some("USD"), 0x0008_0000, serde_json::json!({"Amount": usd("0.2")}));
        assert_eq!(run(&AMMWithdrawTransactor, &wd, &st).0, TxResult::Frozen);

        let xrp = tx("AMMWithdraw", LP, None, Some("USD"), 0x0008_0000, serde_json::json!({"Amount": "50000"}));
        assert_eq!(run(&AMMWithdrawTransactor, &xrp, &st).0, TxResult::Success);
    }

    /// Finding 387 (specimens 6-8, 6-13): tfLPToken / tfWithdrawAll run
    /// `checkAmount` on BOTH pool assets (AMMWithdraw.cpp:307-313), so a
    /// frozen pool line or a deep-frozen withdrawer refuses a proportional
    /// withdrawal the tx names no Amount for. The issuer is exempt from the
    /// freeze of its own token (6-14: dst == issuer).
    #[test]
    fn f387_an_lp_token_withdrawal_checks_both_pool_assets() {
        // 6-13: the issuer froze the POOL's USD line (issuer low: LowFreeze).
        let mut st = blank(true);
        let lp = pool(&mut st, None, "36288185", Some("USD"), "123.9456143526877", "66966.82329173582", "746.3683589518462", 496, None);
        line(&mut st, &AMM, &ISS, cur("USD"), "123.9456143526877", LSF_LOW_FREEZE);
        line(&mut st, &LP, &ISS, cur("USD"), "48", 0);
        let wd = tx("AMMWithdraw", LP, None, Some("USD"), 0x0001_0000, serde_json::json!({"LPTokenIn": lpt_amt(&lp, "5")}));
        assert_eq!(run(&AMMWithdrawTransactor, &wd, &st).0, TxResult::Frozen);
        let all = tx("AMMWithdraw", LP, None, Some("USD"), 0x0002_0000, serde_json::json!({}));
        assert_eq!(run(&AMMWithdrawTransactor, &all, &st).0, TxResult::Frozen);

        // 6-14: the issuer's own tfLPToken withdrawal from the frozen pool.
        line(&mut st, &ISS, &AMM, lp.cur, "1468.91921001776", 0);
        let by_issuer = tx("AMMWithdraw", ISS, None, Some("USD"), 0x0001_0000, serde_json::json!({"LPTokenIn": lpt_amt(&lp, "3")}));
        assert_eq!(run(&AMMWithdrawTransactor, &by_issuer, &st).0, TxResult::Success);

        // 6-8: pool unfrozen, the withdrawer's own USD line deep frozen.
        let mut st = blank(true);
        let lp = pool(&mut st, None, "36338185", Some("USD"), "123.9456143526877", "67012.9541306754", "556.67510436145", 496, None);
        line(&mut st, &LP, &ISS, cur("USD"), "27.7", LSF_LOW_FREEZE | LSF_LOW_DEEP_FREEZE);
        let wd = tx("AMMWithdraw", LP, None, Some("USD"), 0x0001_0000, serde_json::json!({"LPTokenIn": lpt_amt(&lp, "1")}));
        assert_eq!(run(&AMMWithdrawTransactor, &wd, &st).0, TxResult::Frozen);
    }

    /// Finding 383 (specimens 2-5, 2-6, 2-7): tfLPToken is
    /// `equalDepositTokens` — both pool assets in proportion to the ADJUSTED
    /// tokens, `frac = divide(tokensAdj, lptAMMBalance)` (STAmount divide),
    /// each side `multiply(balance, frac, upward)`. Amount/Amount2 are
    /// MINIMA (tecAMM_FAILED when a side comes up short) and preclaim does
    /// not funding-check them (2-6's 50 USD minimum exceeds the 48.11 USD the
    /// depositor holds, and the network answers tecAMM_FAILED, not
    /// tecUNFUNDED_AMM).
    #[test]
    fn f383_an_lp_token_deposit_pays_both_sides_in_proportion() {
        let (xl, ul) = (leg(None), leg(Some("USD")));
        // 2-5: LPTokenOut 333.333 alone.
        let mut st = blank(true);
        let lp = pool(&mut st, None, "30484776", Some("USD"), "117.2271729591372", "59775.49715954764", "314.93791209084", 500, None);
        line(&mut st, &LP, &ISS, cur("USD"), "48.76543300000004", 0);
        let dep = tx("AMMDeposit", LP, None, Some("USD"), 0x0001_0000, serde_json::json!({"LPTokenOut": lpt_amt(&lp, "333.333")}));
        let (r, sb) = run(&AMMDepositTransactor, &dep, &st);
        assert_eq!(r, TxResult::Success);
        assert_eq!(holds(&sb, &AMM, &xl), "30654772", "169996 drops in (30484776 x frac, rounded up)");
        assert_eq!(holds(&sb, &AMM, &ul), "117.8808803660315");
        assert_eq!(holds(&sb, &LP, &ul), "48.1117255931057");
        assert_eq!(holds(&sb, &LP, &lp), "648.27091209084");
        assert_eq!(lpt_of(&sb, None, Some("USD")), "60108.83015954764");

        // 2-6 / 2-7: the pool after 2-5, LPTokenOut 100 with minima.
        let mut st = blank(true);
        let lp = pool(&mut st, None, "30654772", Some("USD"), "117.8808803660315", "60108.83015954764", "648.27091209084", 500, None);
        line(&mut st, &LP, &ISS, cur("USD"), "48.1117255931057", 0);
        let binds = tx("AMMDeposit", LP, None, Some("USD"), 0x0001_0000,
            serde_json::json!({"LPTokenOut": lpt_amt(&lp, "100"), "Amount": usd("50"), "Amount2": "1"}));
        assert_eq!(AMMDepositTransactor.preclaim(&binds, &Sandbox::new(&st)), TxResult::Success, "minima are not funding-checked");
        assert_eq!(run(&AMMDepositTransactor, &binds, &st).0, TxResult::AmmFailed, "0.196 USD < the 50 USD minimum");
        let fits = tx("AMMDeposit", LP, None, Some("USD"), 0x0001_0000,
            serde_json::json!({"LPTokenOut": lpt_amt(&lp, "100"), "Amount": usd("0.001"), "Amount2": "1000"}));
        let (r, sb) = run(&AMMDepositTransactor, &fits, &st);
        assert_eq!(r, TxResult::Success);
        assert_eq!(holds(&sb, &AMM, &xl), "30705771");
        assert_eq!(holds(&sb, &AMM, &ul), "118.0769927842122");
        assert_eq!(holds(&sb, &LP, &ul), "47.91561317492498");
        assert_eq!(lpt_of(&sb, None, Some("USD")), "60208.83015954764");
    }

    /// Finding 408: in tfSingleAsset mode LPTokenOut is only a MINIMUM (AMMDeposit.cpp: "tfSingleAsset: Amount,
    /// [LPTokenOut]"; `deposit()`: `lpTokensDepositActual < lpTokensDepositMin` → tecAMM_FAILED). The tokens minted
    /// are what the Amount buys, so a met minimum changes nothing and an unmet one refuses the deposit.
    #[test]
    fn f408_a_single_asset_deposit_mints_what_the_amount_buys_and_lptokenout_is_a_minimum() {
        let mut st = blank(true);
        let lp = pool(&mut st, None, "30484776", Some("USD"), "117.2271729591372", "59775.49715954764", "314.93791209084", 500, None);
        let plain = tx("AMMDeposit", LP, None, Some("USD"), 0x0008_0000, serde_json::json!({"Amount": "100000"}));
        let (r, sb_plain) = run(&AMMDepositTransactor, &plain, &st);
        assert_eq!(r, TxResult::Success);
        let met = tx("AMMDeposit", LP, None, Some("USD"), 0x0008_0000,
            serde_json::json!({"Amount": "100000", "LPTokenOut": lpt_amt(&lp, "50")}));
        let (r, sb_met) = run(&AMMDepositTransactor, &met, &st);
        assert_eq!(r, TxResult::Success);
        assert_eq!(lpt_of(&sb_met, None, Some("USD")), lpt_of(&sb_plain, None, Some("USD")),
            "a met minimum mints what the Amount buys, the same as no LPTokenOut at all");
        assert_eq!(holds(&sb_met, &LP, &lp), holds(&sb_plain, &LP, &lp));
        let unmet = tx("AMMDeposit", LP, None, Some("USD"), 0x0008_0000,
            serde_json::json!({"Amount": "100000", "LPTokenOut": lpt_amt(&lp, "200")}));
        assert_eq!(run(&AMMDepositTransactor, &unmet, &st).0, TxResult::AmmFailed,
            "0.1 XRP buys about 98 tokens, under the 200 minimum");
    }

    /// Finding 408, the same line's other mode: tfOneAssetLPToken mints `adjustLPTokensOut(LPTokenOut)`
    /// (`singleDepositTokens` → `deposit(…, tokensAdj, …)`), never the raw request. Against a 16-digit
    /// LPTokenBalance of 59775.49715954764, a request of 1.23456789012345 adjusts (downward) to
    /// (59775.49715954764 + 1.23456789012345 → 59776.73172743776) − 59775.49715954764 = 1.23456789012.
    #[test]
    fn f408_a_one_asset_lp_token_deposit_mints_the_adjusted_tokens_not_the_raw_request() {
        let mut st = blank(true);
        let lp = pool(&mut st, None, "30484776", Some("USD"), "117.2271729591372", "59775.49715954764", "314.93791209084", 500, None);
        let dep = tx("AMMDeposit", LP, None, Some("USD"), 0x0020_0000,
            serde_json::json!({"Amount": "100000", "LPTokenOut": lpt_amt(&lp, "1.23456789012345")}));
        let (r, sb) = run(&AMMDepositTransactor, &dep, &st);
        assert_eq!(r, TxResult::Success);
        assert_eq!(holds(&sb, &LP, &lp), "316.17247998096", "314.93791209084 + the ADJUSTED 1.23456789012");
        assert_eq!(lpt_of(&sb, None, Some("USD")), "59776.73172743776");
    }

    /// Finding 384 (specimens 2-11, 2-12, 2-27): a tfLimitLPToken deposit
    /// whose EPrice binds solves `singleDepositEPrice`'s quadratic, and its
    /// `c1 = 2c·f2² + 1 − 2d·f2` is NEGATIVE (−0.00596 in 2-11) — signed
    /// Number arithmetic, where the unsigned helpers saturated it to zero,
    /// found no root and refused tecAMM_INVALID_TOKENS.
    #[test]
    fn f384_a_binding_eprice_deposit_solves_the_signed_quadratic() {
        let (xl, ul) = (leg(None), leg(Some("USD")));
        // 2-11: 2.5 XRP offered, EPrice 1074 drops/LP.
        let mut st = blank(true);
        let lp = pool(&mut st, None, "33462452", Some("USD"), "118.0769927842122", "62846.78848504801", "2387.45832550037", 500, None);
        let dep = tx("AMMDeposit", LP, None, Some("USD"), 0x0040_0000, serde_json::json!({"Amount": "2500000", "EPrice": "1074"}));
        let (r, sb) = run(&AMMDepositTransactor, &dep, &st);
        assert_eq!(r, TxResult::Success);
        assert_eq!(holds(&sb, &AMM, &xl), "34274080", "811628 drops in");
        assert_eq!(holds(&sb, &LP, &lp), "3143.16410003777");
        assert_eq!(lpt_of(&sb, None, Some("USD")), "63602.49425958541");

        // 2-12: the IOU side, 1.111111 USD offered at EPrice 0.003725446176.
        let mut st = blank(true);
        let lp = pool(&mut st, None, "34274080", Some("USD"), "118.0769927842122", "63602.49425958541", "250.5", 500, None);
        line(&mut st, &LP, &ISS, cur("USD"), "20", 0);
        let dep = tx("AMMDeposit", LP, None, Some("USD"), 0x0040_0000,
            serde_json::json!({"Amount": usd("1.111111"), "EPrice": usd("0.003725446176")}));
        let (r, sb) = run(&AMMDepositTransactor, &dep, &st);
        assert_eq!(r, TxResult::Success);
        assert_eq!(holds(&sb, &AMM, &ul), "118.4769927777998");
        assert_eq!(holds(&sb, &LP, &ul), "19.60000000641243");
        assert_eq!(holds(&sb, &LP, &lp), "357.86968800258");
        assert_eq!(lpt_of(&sb, None, Some("USD")), "63709.86394758799");
    }

    /// Finding 388 (specimens 7-8, 7-9, 7-19): tfLimitLPToken withdraws by
    /// `singleWithdrawEPrice` — t = T·(T + A·E·(f−2))/(T·f − A·E) rounded up,
    /// the amount t/E rounded down — not by the tfSingleAsset formula it fell
    /// into. The Amount is a MINIMUM (7-9: tecAMM_FAILED) and the derived burn
    /// still faces withdraw()'s holdings test (7-8: 563.9 LP wanted of 556.7
    /// held, tecAMM_INVALID_TOKENS — the withdrawer is an AuthAccount, so the
    /// discounted fee 49 applies).
    #[test]
    fn f388_an_eprice_withdrawal_follows_single_withdraw_eprice() {
        // 7-19: EUR/USD pool, the withdrawer holds the slot (fee 97).
        let el = leg(Some("EUR"));
        let mut st = blank(true);
        let lp = pool(&mut st, Some("EUR"), "43.53838135189398", Some("USD"), "52.78099708891564", "47.89934789025996", "2.81470527217991", 977, Some((LP, 97)));
        line(&mut st, &LP, &ISS, cur("EUR"), "56.71161864810602", 0);
        let wd = tx("AMMWithdraw", LP, Some("EUR"), Some("USD"), 0x0040_0000,
            serde_json::json!({"Amount": eur("0.05"), "EPrice": lpt_amt(&lp, "0.5532544717")}));
        let (r, sb) = run(&AMMWithdrawTransactor, &wd, &st);
        assert_eq!(r, TxResult::Success);
        assert_eq!(holds(&sb, &AMM, &el), "42.62765752206097");
        assert_eq!(holds(&sb, &LP, &el), "57.62234247793903");
        assert_eq!(holds(&sb, &LP, &lp), "2.31084324084105");
        assert_eq!(lpt_of(&sb, Some("EUR"), Some("USD")), "47.3954858589211");

        // 7-8 / 7-9: XRP/USD pool, the withdrawer an AuthAccount at fee 49.
        let mut st = blank(true);
        let lp = pool(&mut st, None, "31855840", Some("USD"), "119.2219494315543", "61535.44746418609", "556.67510436145", 496, Some((LP, 49)));
        let e = lpt_amt(&lp, "0.0009705227455");
        let min_01 = tx("AMMWithdraw", LP, None, Some("USD"), 0x0040_0000, serde_json::json!({"Amount": "100000", "EPrice": e}));
        assert_eq!(run(&AMMWithdrawTransactor, &min_01, &st).0, TxResult::AmmInvalidTokens);
        let min_2 = tx("AMMWithdraw", LP, None, Some("USD"), 0x0040_0000, serde_json::json!({"Amount": "2000000", "EPrice": e}));
        assert_eq!(run(&AMMWithdrawTransactor, &min_2, &st).0, TxResult::AmmFailed);
    }
}

/// A pseudo-account's address (rippled `pseudoAccountAddress`,
/// AccountRootHelpers.cpp:499-513) as AMMCreate uses it: the first of 256
/// candidates with no AccountRoot, and what happens when none is free —
/// inventory G18.
#[cfg(test)]
mod vault_pseudo_address_tests {
    use super::*;
    use crate::ledger::amendments as am;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::state::LedgerState;
    use crate::tx::misc::pseudo_account_candidate;
    use xrpl_core::types::Hash256;

    const ALICE: [u8; 20] = [0x01; 20];
    const ISSUER: [u8; 20] = [0x02; 20];
    const PARENT: Hash256 = Hash256([0x5A; 32]);

    fn state(amendments: &[&str]) -> LedgerState {
        let mut state = LedgerState::new_unverified(LedgerHeader {
            sequence: 100, total_coins: 100_000_000_000_000_000,
            parent_hash: PARENT, transaction_hash: Hash256([0; 32]), account_hash: Hash256([0; 32]),
            parent_close_time: 0, close_time: 10, close_time_resolution: 10, close_flags: 0,
        });
        let acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(ALICE), "Balance": "100000000",
            "Sequence": 1, "OwnerCount": 0,
        });
        state.state_map.insert(keylet::account_root_key(&ALICE), serde_json::to_vec(&acct).unwrap()).unwrap();
        let amend = serde_json::json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": amendments});
        state.state_map.insert(keylet::amendments_key(), serde_json::to_vec(&amend).unwrap()).unwrap();
        state
    }

    /// `amm_create_and_delete`'s transaction: 50 XRP against 100 USD.
    fn create() -> TxFields {
        TxFields {
            account: ALICE, tx_type: "AMMCreate".to_string(), fee: 12, sequence: 1, ticket_seq: None, last_ledger_seq: None,
            fields: serde_json::json!({
                "Amount": "50000000",
                "Amount2": {"currency": "USD", "issuer": hex::encode(ISSUER), "value": "100"},
                "TradingFee": 500,
            }),
            inner_batch: false,
        }
    }

    fn pool_key() -> Hash256 {
        let tx = create();
        let l1 = crate::tx::offer::leg_of(&tx.fields["Amount"]).unwrap();
        let l2 = crate::tx::offer::leg_of(&tx.fields["Amount2"]).unwrap();
        keylet::amm_key(&l1.cur, &l1.issuer, &l2.cur, &l2.issuer)
    }

    /// Someone funded the candidate address before the create applied.
    fn occupy(state: &mut LedgerState, attempt: u16) -> [u8; 20] {
        let id = pseudo_account_candidate(&PARENT, &pool_key(), attempt);
        let acct = serde_json::json!({
            "LedgerEntryType": "AccountRoot", "Account": hex::encode(id), "Balance": "1000000",
            "Sequence": 77, "OwnerCount": 0, "Flags": 0,
        });
        state.state_map.insert(keylet::account_root_key(&id), serde_json::to_vec(&acct).unwrap()).unwrap();
        id
    }

    const MAINNET: [&str; 3] = [am::FIX_CLEANUP_3_2_0, am::FIX_CLEANUP_3_3_0, am::FIX_CLEANUP_3_4_0];
    const WITH_SAV: [&str; 4] = [am::FIX_CLEANUP_3_2_0, am::FIX_CLEANUP_3_3_0, am::FIX_CLEANUP_3_4_0, am::SINGLE_ASSET_VAULT];

    /// The 256 candidates are distinct addresses, and attempt 0 is the
    /// derivation the engine has always used (prefix bytes 00 00).
    #[test]
    fn the_candidates_are_the_hashes_of_attempt_parent_and_owner_key() {
        let key = pool_key();
        let mut pre = [0u8; 66];
        pre[2..34].copy_from_slice(&PARENT.0);
        pre[34..66].copy_from_slice(&key.0);
        let seed = crate::shamap::hash::sha512_half(&pre);
        assert_eq!(pseudo_account_candidate(&PARENT, &key, 0), xrpl_core::crypto::signing::public_key_to_account_id(&seed.0));
        pre[..2].copy_from_slice(&[0x01, 0x02]);
        let seed = crate::shamap::hash::sha512_half(&pre);
        assert_eq!(pseudo_account_candidate(&PARENT, &key, 0x0102), xrpl_core::crypto::signing::public_key_to_account_id(&seed.0));
        let all: std::collections::HashSet<[u8; 20]> = (0..256).map(|i| pseudo_account_candidate(&PARENT, &key, i)).collect();
        assert_eq!(all.len(), 256);
    }

    /// G18 — AMMCreate.cpp:188-193: under SingleAssetVault, preclaim answers
    /// terADDRESS_COLLISION when none of the 256 candidate addresses is free.
    /// Without the amendment preclaim does not look.
    #[test]
    fn g18_amm_create_preclaim_is_address_collision_when_no_candidate_is_free() {
        for (amendments, sav) in [(&MAINNET[..], false), (&WITH_SAV[..], true)] {
            let mut st = state(amendments);
            let issuer = serde_json::json!({
                "LedgerEntryType": "AccountRoot", "Account": hex::encode(ISSUER), "Balance": "100000000",
                "Sequence": 1, "OwnerCount": 0, "Flags": 0x0080_0000u64,
            });
            st.state_map.insert(keylet::account_root_key(&ISSUER), serde_json::to_vec(&issuer).unwrap()).unwrap();
            let cur = crate::tx::offer::leg_of(&create().fields["Amount2"]).unwrap().cur;
            let line = serde_json::json!({
                "LedgerEntryType": "RippleState", "Flags": 0x0001_0000u64,
                "Balance": {"currency": hex::encode_upper(cur), "issuer": "0000000000000000000000000000000000000001", "value": "500"},
                "LowLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(ALICE), "value": "1000"},
                "HighLimit": {"currency": hex::encode_upper(cur), "issuer": hex::encode(ISSUER), "value": "0"},
            });
            st.state_map.insert(keylet::ripple_state_key(&ALICE, &ISSUER, &cur), serde_json::to_vec(&line).unwrap()).unwrap();
            let verdict = |st: &LedgerState| AMMCreateTransactor.preclaim(&create(), &Sandbox::new(st));
            assert_eq!(verdict(&st), TxResult::Success, "a fundable create (sav {sav})");
            for i in 0..255 {
                occupy(&mut st, i);
            }
            assert_eq!(verdict(&st), TxResult::Success, "the last candidate is free (sav {sav})");
            occupy(&mut st, 255);
            let want = if sav { TxResult::AddressCollision } else { TxResult::Success };
            assert_eq!(verdict(&st), want, "no candidate is free (sav {sav})");
            assert_eq!(TxResult::AddressCollision.code_str(), "terADDRESS_COLLISION");
            assert!(!TxResult::AddressCollision.is_claimed(), "a ter is not claimed");
        }
    }

    /// `createPseudoAccount` (AccountRootHelpers.cpp:563-567, not gated): the
    /// pool's account is the first candidate with no AccountRoot, and with
    /// none free the create is tecDUPLICATE (AMMCreate.cpp applyCreate returns
    /// the error). An address someone funded first is left alone.
    #[test]
    fn amm_create_takes_the_first_free_candidate_address() {
        for amendments in [&MAINNET[..], &WITH_SAV[..]] {
            let key = pool_key();
            let account_of = |sb: &Sandbox| {
                let amm = crate::tx::offer::json_at(sb, &key).expect("the AMM object");
                crate::tx::offer::decode20(amm["Account"].as_str().unwrap()).unwrap()
            };
            // Nothing in the way: attempt 0.
            let st = state(amendments);
            let mut sb = Sandbox::new(&st);
            assert_eq!(AMMCreateTransactor.do_apply(&create(), &mut sb), TxResult::Success);
            assert_eq!(account_of(&sb), pseudo_account_candidate(&PARENT, &key, 0));

            // Attempts 0 and 1 taken: attempt 2, and the squatters keep their roots.
            let mut st = state(amendments);
            let squatter = occupy(&mut st, 0);
            occupy(&mut st, 1);
            let mut sb = Sandbox::new(&st);
            assert_eq!(AMMCreateTransactor.do_apply(&create(), &mut sb), TxResult::Success);
            assert_eq!(account_of(&sb), pseudo_account_candidate(&PARENT, &key, 2));
            let kept = crate::tx::offer::json_at(&sb, &keylet::account_root_key(&squatter)).unwrap();
            assert!(kept.get("AMMID").is_none() && kept["Sequence"] == 77 && kept["Balance"] == "1000000", "{kept}");
            let pool = crate::tx::offer::json_at(&sb, &keylet::account_root_key(&account_of(&sb))).unwrap();
            assert_eq!(pool["AMMID"], serde_json::json!(hex::encode_upper(key.0)));

            // All 256 taken: tecDUPLICATE.
            let mut st = state(amendments);
            for i in 0..256 {
                occupy(&mut st, i);
            }
            let mut sb = Sandbox::new(&st);
            assert_eq!(AMMCreateTransactor.do_apply(&create(), &mut sb), TxResult::Duplicate);
        }
    }
}

#[cfg(test)]
mod one_asset_tests {
    use super::*;

    fn n(s: &str) -> Number {
        num(keylet::amount_mant_exp(&serde_json::json!(s)).unwrap()).unwrap()
    }

    /// Equation 3 against #105719563 `98A6B1C4`'s pool: 4435 PLX into 1793413.846406219 at fee 250, against 152935.7034799657 LPT. With a
    /// tolerance: `c` takes one number near 1.0012 from another, so three digits go, and what the last ones are depends on `Number`'s scale; the
    /// ledger's own digits are the replays' to judge.
    #[test]
    fn a_deposit_buys_the_main_networks_tokens() {
        let bought = |balance: &str, deposit: &str, lpt: &str, fee: u16| {
            let tokens = me_of(lp_tokens_out_n(n(balance), n(deposit), n(lpt), fee).unwrap());
            ox::me_to_value_string(tokens).parse::<f64>().unwrap()
        };
        let (got, exact) = (bought("1793413.846406219", "4435", "152935.7034799657", 250), 188.746_914_348_168_72_f64);
        assert!(((got - exact) / exact).abs() < 1e-11, "{got}");
        assert!(bought("1000", "100", "500", 1000) < bought("1000", "100", "500", 0), "a fee leaves fewer");
    }

    /// Equation 4 is equation 3 the other way round.
    #[test]
    fn the_tokens_cost_what_they_were_bought_for() {
        for fee in [0, 250, 1000] {
            let tokens = lp_tokens_out_n(n("1000"), n("100"), n("500"), fee).unwrap();
            let cost = ox::me_to_value_string(me_of(amm_asset_in_n(n("1000"), n("500"), tokens, fee, false).unwrap())).parse::<f64>().unwrap();
            assert!((cost - 100.0).abs() < 1e-9, "{fee}: {cost}");
        }
    }
}
