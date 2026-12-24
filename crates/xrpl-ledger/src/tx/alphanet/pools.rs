//! Pools with another curve than `x · y = k` (amendment `AMMCurves`): what `AMMCreate.cpp`, `AMMDeposit.cpp` and `AMMWithdraw.cpp` do for
//! them, and the types only they have: `AMMBinCreate.cpp`, `AMMBinDestroy.cpp`, `AMMCollectFees.cpp`, `AMMPositionTransfer.cpp`,
//! `AMMHelpers.cpp`. The mathematics is `curves.rs`.

use super::curves::*;
use super::*;
use crate::tx::misc::{create_pseudo_account, PseudoOwner};
use crate::tx::st_number::number_field;

const FAILED: TxResult = TxResult::AmmFailed;
/// `sha512Half("AMMCurves")`: asked for every book of every payment.
const CURVES: &str = "5492F525BDE17EDBCC1037E0DEAD89E76A44898002A0E055F633786722269076";
const POSITION: &str = "AMMPosition";
const BIN: &str = "AMMBin";
const HOLDING: &str = "AMMBinHolding";
/// `lsfAMMNode`, on a pool's lines; `lsfMPTAMM | lsfMPTAuthorized`, on its holdings.
const POOLS_LINE: u32 = 0x0100_0000;
const POOLS_TOKEN: u32 = 0x4 | 0x2;

type Id = [u8; 20];

/// The curve a transaction names, where there can be one; 0: the one all pools have.
pub(crate) fn curve(tx: &TxFields, rules: &Sandbox) -> u32 {
    u32_of(&tx.fields, "CurveType").filter(|c| *c != 0 && may_be_curved(rules)).unwrap_or(0)
}

/// How flat the curve of a pool of two assets of one worth is.
pub(crate) fn amplification(pool: &Value) -> Option<u64> {
    if u32_of(pool, "CurveType") == Some(STABLE) { pool.get("Amplification").and_then(|a| a.as_u64()) } else { None }
}

/// `applyVote`, of the amplification: a tenth nearer to what the lenders want, once a day.
pub(crate) fn amplify(sb: &Sandbox, pool: &mut Value, was: u64, wanted: u64) {
    const DAY: u32 = 86_400;
    if wanted == was || now(sb) < u32_of(pool, "AmplificationTime").unwrap_or(0) {
        return;
    }
    let most = (was / 10).max(1);
    let then = if wanted > was { wanted.min(was + most) } else { wanted.max(if was > most { was - most } else { 1 }) };
    pool["Amplification"] = json!(then);
    pool["AmplificationTime"] = json!(now(sb) + DAY);
}

/// Why nobody votes or bids on this pool: one of bins has no token of its own (`AMMVote.cpp`, `AMMBid.cpp`).
pub(crate) fn no_votes(pool: &Value) -> bool {
    u32_of(pool, "CurveType") == Some(BINS)
}

/// `AMMDelete::preclaim`: what is still in a pool that has no token out.
pub(crate) fn still_used(sb: &Sandbox, pool: &Value) -> bool {
    match u32_of(pool, "CurveType") {
        Some(RANGES) => u32_of(pool, "PositionCount").unwrap_or(0) > 0,
        Some(BINS) => account(pool, "Account").is_some_and(|id| {
            crate::ledger::directory::dir_items(sb, &keylet::owner_dir_key(&id)).iter().any(|k| read(sb, k, BIN).is_some())
        }),
        _ => false,
    }
}

/// `deleteAMMTrustLines`, `deleteAMMMPTokens`: whether the pool's account still owns more than emptied lines and holdings. A pool of ranges
/// that everybody left keeps the dust of its rounding, and cannot be deleted for it (`tecINTERNAL`, as xrpld says).
pub(crate) fn dust_left(sb: &Sandbox, pool: &Value) -> bool {
    let Some(id) = account(pool, "Account").filter(|_| has(pool, "CurveType")) else { return false };
    crate::ledger::directory::dir_items(sb, &keylet::owner_dir_key(&id)).iter().filter_map(|k| json_at(sb, k)).any(|e| match e["LedgerEntryType"].as_str() {
        Some("AMM") => false,
        Some("RippleState") => amount(&e, "Balance").is_none_or(|a| !a.is_zero()),
        Some("MPToken") => dec_field(&e, "MPTAmount") != 0 || dec_field(&e, "LockedAmount") != 0,
        _ => true,
    })
}

/// Whether pools with other curves can be here at all.
pub(crate) fn may_be_curved(sb: &Sandbox) -> bool {
    amendments::enabled(sb, CURVES)
}

fn order(a: &HeldAsset) -> (u8, Vec<u8>, Vec<u8>) {
    match a {
        HeldAsset::Mpt(id) => (0, id.to_vec(), Vec::new()),
        HeldAsset::Xrp => (1, vec![0; 20], vec![0; 20]),
        HeldAsset::Iou { currency, issuer } => (1, currency.to_vec(), issuer.to_vec()),
    }
}

pub(crate) fn before(a: &HeldAsset, b: &HeldAsset) -> bool {
    order(a) < order(b)
}

/// `keylet::amm(asset, asset2, curveType)`.
pub(crate) fn pool_key(a: &HeldAsset, b: &HeldAsset, curve: u32) -> Hash256 {
    let (low, high) = if before(a, b) { (order(a), order(b)) } else { (order(b), order(a)) };
    let mut bytes = [low.2, low.1, high.2, high.1].concat();
    if curve != 0 {
        bytes.push(curve as u8);
    }
    index(b'A', &[&bytes])
}

/// `ammLPTCurrency`.
fn share_code(a: &HeldAsset, b: &HeldAsset, curve: u32) -> Id {
    let (low, high) = if before(a, b) { (order(a), order(b)) } else { (order(b), order(a)) };
    let mut bytes = [low.1, high.1].concat();
    if curve != 0 {
        bytes.push(curve as u8);
    }
    let mut code = [0; 20];
    code[0] = 0x03;
    code[1..].copy_from_slice(&sha512_half(&bytes)[..19]);
    code
}

pub(super) fn asset_of(v: &Value, f: &str) -> Said<HeldAsset> {
    crate::tx::mpt::parse_asset(&v[f]).ok_or(TxResult::Malformed)
}

/// The pool a transaction names by its two assets.
pub(super) fn named(tx: &TxFields, sb: &Sandbox, curve: u32) -> Said<(Hash256, Value)> {
    let k = pool_key(&asset_of(&tx.fields, "Asset")?, &asset_of(&tx.fields, "Asset2")?, curve);
    Ok((k, read(sb, &k, "AMM").ok_or(TxResult::NoAmm)?))
}

/// The key of the pool that a transaction names by its assets and its curve.
pub(crate) fn key_of(tx: &TxFields, curve: u32) -> Option<Hash256> {
    Some(pool_key(&asset_of(&tx.fields, "Asset").ok()?, &asset_of(&tx.fields, "Asset2").ok()?, curve))
}

fn holder(pool: &Value) -> Said<Id> {
    account(pool, "Account").ok_or(TxResult::TefBadLedger)
}

/// `xrpLiquid(view, id, more)`.
pub(super) fn spare(sb: &Sandbox, id: &Id, more: u64) -> u64 {
    balance(sb, id).saturating_sub(reserve(sb, id, more))
}

/// `canMPTTradeAndTransfer`, of a token.
pub(super) fn may_trade(sb: &Sandbox, asset: &HeldAsset, id: &Id) -> Step {
    let HeldAsset::Mpt(_) = asset else { return Ok(()) };
    step(crate::flow::tokens::can_trade(sb, asset))?;
    step(holding::can_transfer(sb, asset, id, id))
}

/// Enough of it, whatever is frozen (`accountFunds`): of the currency it issues anybody has enough, of a token what may still be issued.
pub(super) fn has_enough(sb: &Sandbox, id: &Id, a: &Amount, if_frozen: bool) -> bool {
    if issuer(&a.asset) == *id {
        return match &a.asset {
            HeldAsset::Mpt(token) => crate::flow::tokens::can_issue(sb, token) >= i128::from(a.mantissa),
            _ => true,
        };
    }
    let held = holding::account_holds(sb, id, &a.asset, !if_frozen, !if_frozen);
    !held.negative && held.number() >= a.number()
}

// ---- money in and out -----------------------------------------------------------------------------------------------

fn flag_line(sb: &mut Sandbox, pool: &Id, asset: &HeldAsset) {
    let HeldAsset::Iou { currency, issuer } = asset else { return };
    let k = keylet::ripple_state_key(pool, issuer, currency);
    if let Some(mut line) = json_at(sb, &k).filter(|l| flags(l) & POOLS_LINE == 0) {
        line["Flags"] = json!(flags(&line) | POOLS_LINE);
        put_json(sb, k, &line);
    }
}

/// `depositToCurvePool`.
fn pay_in(sb: &mut Sandbox, from: &Id, pool: &Id, a: &Amount) -> Step {
    if a.is_zero() || a.negative {
        return Ok(());
    }
    if let HeldAsset::Mpt(token) = &a.asset {
        let k = keylet::mptoken_key(&keylet::mpt_issuance_key(token), pool);
        if !sb.exists(&k) {
            step(holding::require_auth(sb, &a.asset, pool, AuthType::WeakAuth))?;
            crate::tx::mpt::create_mptoken(sb, &keylet::mpt_issuance_key(token), token, pool);
            if let Some(mut held) = json_at(sb, &k) {
                held["Flags"] = json!(POOLS_TOKEN);
                put_json(sb, k, &held);
            }
        }
    }
    step(holding::account_send(sb, from, pool, a, true))?;
    flag_line(sb, pool, &a.asset);
    Ok(())
}

/// `payFromCurvePool`.
fn pay_out(sb: &mut Sandbox, pool: &Id, to: &Id, a: &Amount, prior: u64) -> Step {
    if a.is_zero() || a.negative {
        return Ok(());
    }
    if let HeldAsset::Mpt(token) = &a.asset {
        if issuer(&a.asset) != *to && !sb.exists(&keylet::mptoken_key(&keylet::mpt_issuance_key(token), to)) {
            let few = root(sb, to).and_then(|r| u32_of(&r, "OwnerCount")).unwrap_or(0) < 2;
            no(!few && prior.max(balance(sb, to)) < reserve(sb, to, 1), TxResult::InsufficientReserve)?;
            new_holding(sb, to, token);
        }
    }
    step(holding::account_send(sb, pool, to, a, true))
}

// ---- a new pool -----------------------------------------------------------------------------------------------------

/// `lsfAllowTrustLineLocking` on every pool's account from `fixTokenEscrowV1_1` on: its shares may be locked.
pub(crate) fn shares_may_lock(sb: &mut Sandbox, pool: &Id) {
    if enabled_v11(sb) {
        if let Some(mut r) = root(sb, pool) {
            r["Flags"] = json!(flags(&r) | 0x4000_0000);
            put_json(sb, keylet::account_root_key(pool), &r);
        }
    }
}

fn pair(tx: &TxFields) -> Said<(Amount, Amount)> {
    amount(&tx.fields, "Amount").zip(amount(&tx.fields, "Amount2")).ok_or(TxResult::Malformed)
}

pub(crate) fn create_preclaim(tx: &TxFields, sb: &Sandbox, curve: u32) -> TxResult {
    told(may_create(tx, sb, curve))
}

fn may_create(tx: &TxFields, sb: &Sandbox, curve: u32) -> Step {
    const RIPPLES: u32 = 0x0080_0000;
    let me = tx.account;
    let (a, b) = pair(tx)?;
    no(sb.exists(&pool_key(&a.asset, &b.asset, curve)), TxResult::Duplicate)?;
    let both = [&a, &b];
    for x in both {
        step(holding::require_auth(sb, &x.asset, &me, AuthType::Legacy))?;
    }
    for x in both {
        step(holding::check_frozen(sb, &me, &x.asset))?;
    }
    let roots = |x: &Amount| root(sb, &issuer(&x.asset));
    let still = |x: &Amount| matches!(x.asset, HeldAsset::Iou { .. }) && roots(x).is_some_and(|r| flags(&r) & RIPPLES == 0);
    no(both.into_iter().any(still), TxResult::NoRipple)?;
    let xrp = spare(sb, &me, 1);
    no(xrp == 0, TxResult::InsufReserveLine)?;
    let short = |x: &Amount| if x.asset == HeldAsset::Xrp { xrp < x.mantissa } else { !has_enough(sb, &me, x, false) };
    no(both.into_iter().any(short), TxResult::UnfundedAmm)?;
    no(both.into_iter().any(|x| roots(x).is_some_and(|r| has(&r, "AMMID"))), TxResult::AmmInvalidTokens)?;
    let of_nobody = |x: &Amount| matches!(x.asset, HeldAsset::Mpt(_)) && crate::tx::misc::is_pseudo_account(sb, &issuer(&x.asset));
    no(both.into_iter().any(of_nobody), TxResult::WrongAsset)?;
    may_trade(sb, &a.asset, &me)?;
    may_trade(sb, &b.asset, &me)
}

pub(crate) fn create(tx: &TxFields, sb: &mut Sandbox, curve: u32) -> TxResult {
    told(created(tx, sb, curve))
}

fn created(tx: &TxFields, sb: &mut Sandbox, curve: u32) -> Step {
    let f = &tx.fields;
    let (a, b) = pair(tx)?;
    let k = pool_key(&a.asset, &b.asset, curve);
    let pool = create_pseudo_account(sb, &k, PseudoOwner::Amm)?;
    shares_may_lock(sb, &pool);
    let code = share_code(&a.asset, &b.asset, curve);
    let shares = HeldAsset::Iou { currency: code, issuer: pool };
    no(sb.exists(&keylet::ripple_state_key(&pool, &pool, &code)), TxResult::Duplicate)?;
    let (low, high) = if before(&a.asset, &b.asset) { (a, b) } else { (b, a) };
    let mut e = json!({"LedgerEntryType": "AMM", "Flags": 0, "Account": hex::encode(pool), "Asset": crate::tx::st_number::asset_to_json(&low.asset),
                       "Asset2": crate::tx::st_number::asset_to_json(&high.asset), "CurveType": curve, "TradingFee": 0, "AuctionSlot": {}, "VoteSlots": []});
    let (mut minted, mut fee) = (Amount::zero(shares), u32_of(f, "TradingFee").unwrap_or(0));
    match curve {
        PRODUCT => {
            gone(&mut e, "CurveType");
            let n = DOWN.mul(a.number(), b.number())?.root2(Rounding::Downward).map_err(|_| TxResult::TefException)?;
            minted = sum(shares, n, DOWN)?;
        }
        RANGES => {
            let tier = u32_of(f, "FeeTier").filter(|t| *t < 4).ok_or(TxResult::Malformed)?;
            fee = [10, 50, 300, 1_000][tier as usize];
            e["FeeTier"] = json!(tier);
            e["TickSpacing"] = json!([1, 10, 60, 200][tier as usize]);
            e["CurrentTick"] = json!(0);
            put_long(&mut e, "ActiveLiquidity", 0);
            put_number(&mut e, "SqrtPrice", price_root(0)?);
            put_number(&mut e, "FeeGrowthGlobal0", ZERO);
            put_number(&mut e, "FeeGrowthGlobal1", ZERO);
        }
        STABLE => {
            let much = u32_of(f, "Amplification").ok_or(TxResult::Malformed)?;
            minted = sum(shares, stable_sum(low.number(), high.number(), int(i64::from(much)))?, NEAR)?;
            e["Amplification"] = json!(much);
        }
        BINS => {
            e["BinStep"] = f["BinStep"].clone();
            e["ActiveBinID"] = json!(0);
        }
        _ => return Err(TxResult::TecInternal),
    }
    e["LPTokenBalance"] = minted.to_json();
    e["OwnerNode"] = listed(sb, &pool, &k);
    put_json(sb, k, &e);
    let leg = crate::tx::offer::Leg { xrp: false, cur: code, issuer: pool };
    crate::tx::amm::initialize_fee_auction_vote(sb, &k, &tx.account, fee as u16, &leg);
    if matches!(curve, PRODUCT | STABLE) {
        step(holding::account_send(sb, &pool, &tx.account, &minted, false))?;
        pay_in(sb, &tx.account, &pool, &a)?;
        pay_in(sb, &tx.account, &pool, &b)?;
    }
    Ok(())
}

// ---- into a range, or a bin -----------------------------------------------------------------------------------------

pub(crate) fn deposit_preclaim(tx: &TxFields, sb: &Sandbox, curve: u32) -> TxResult {
    told(may_deposit(tx, sb, curve))
}

fn may_deposit(tx: &TxFields, sb: &Sandbox, curve: u32) -> Step {
    let me = tx.account;
    let f = &tx.fields;
    let (_, e) = named(tx, sb, curve)?;
    let pool = holder(&e)?;
    let assets = [asset_of(f, "Asset")?, asset_of(f, "Asset2")?];
    for asset in &assets {
        step(holding::require_auth(sb, asset, &me, AuthType::WeakAuth))?;
        step(holding::check_deposit_freeze(sb, &me, &pool, asset))?;
    }
    let shares = amount(&e, "LPTokenBalance").ok_or(TxResult::TefBadLedger)?;
    let line = match &shares.asset {
        HeldAsset::Iou { currency, issuer } => sb.exists(&keylet::ripple_state_key(&me, issuer, currency)),
        _ => false,
    };
    for a in ["Amount", "Amount2"].iter().filter_map(|n| amount(f, n)) {
        step(holding::require_auth(sb, &a.asset, &me, AuthType::Legacy))?;
        if a.asset == HeldAsset::Xrp {
            let short = spare(sb, &me, u64::from(!line)) < a.mantissa;
            no(short, if line { TxResult::UnfundedAmm } else { TxResult::InsufReserveLine })?;
        } else {
            no(!has_enough(sb, &me, &a, true), TxResult::UnfundedAmm)?;
        }
    }
    let owned = holding::account_holds(sb, &me, &shares.asset, false, false);
    no(owned.is_zero() && spare(sb, &me, 1) == 0, TxResult::InsufReserveLine)?;
    assets.iter().try_for_each(|a| may_trade(sb, a, &me))
}

pub(crate) fn deposit(tx: &TxFields, sb: &mut Sandbox, curve: u32) -> TxResult {
    told(match curve {
        RANGES => into_range(tx, sb),
        BINS => into_bin(tx, sb),
        _ => Err(TxResult::TecInternal),
    })
}

fn into_range(tx: &TxFields, sb: &mut Sandbox) -> Step {
    const ONE_ASSET: u32 = 0x0008_0000;
    let f = &tx.fields;
    let me = tx.account;
    let (k, mut e) = named(tx, sb, RANGES)?;
    let pool = holder(&e)?;
    let (low, high) = signed(f, "TickLower").zip(signed(f, "TickUpper")).filter(|(l, h)| l < h).ok_or(TxResult::Malformed)?;
    let one = flags(f) & ONE_ASSET != 0;
    let a = amount(f, "Amount").ok_or(TxResult::Malformed)?;
    let b = amount(f, "Amount2");
    no(!one && b.is_none(), TxResult::Malformed)?;
    let spacing = signed(&e, "TickSpacing").filter(|s| *s > 0).ok_or(TxResult::TecInternal)?;
    let fits = |t: i32| t.abs() <= LAST_TICK && t % spacing == 0;
    no(!fits(low) || !fits(high), TxResult::Malformed)?;
    let now = signed(&e, "CurrentTick").unwrap_or(0);
    let (at, from, to) = (price_now(&e)?, price_root(low)?, price_root(high)?);
    let assets = (asset_of(&e, "Asset")?, asset_of(&e, "Asset2")?);
    let (first, second) = if a.asset != assets.0 { (b, Some(a)) } else { (Some(a), b) };
    let nothing = (Amount::zero(assets.0), Amount::zero(assets.1));
    let (liquidity, paid) = if at <= from {
        let a = first.ok_or(FAILED)?;
        (NEAR.div(NEAR.mul(NEAR.mul(a.number(), from)?, to)?, NEAR.sub(to, from)?)?, (a, nothing.1))
    } else if at >= to {
        let b = second.ok_or(FAILED)?;
        (NEAR.div(b.number(), NEAR.sub(to, from)?)?, (nothing.0, b))
    } else {
        let (a, b) = first.zip(second).filter(|_| !one).ok_or(FAILED)?;
        let l0 = NEAR.div(NEAR.mul(NEAR.mul(a.number(), at)?, to)?, NEAR.sub(to, at)?)?;
        let l1 = NEAR.div(b.number(), NEAR.sub(at, from)?)?;
        if l0 <= l1 {
            (l0, (a, part_of(&b, NEAR.div(l0, l1)?, UP)?))
        } else {
            (l1, (part_of(&a, NEAR.div(l1, l0)?, UP)?, b))
        }
    };
    let units = floor(liquidity).filter(|n| *n != 0).ok_or(FAILED)?;
    pay_in(sb, &me, &pool, &paid.0)?;
    pay_in(sb, &me, &pool, &paid.1)?;
    let key = index(b'v', &[&k.0, &me, &sequence(tx).to_be_bytes()]);
    let node = listed(sb, &me, &key);
    let mut p = json!({"LedgerEntryType": POSITION, "Flags": 0, "Account": hex::encode(me), "AMMID": hex::encode_upper(k.0), "TickLower": low,
                       "TickUpper": high, "OwnerNode": node});
    put_long(&mut p, "PositionLiquidity", units);
    for tick in [low, high] {
        let tk = tick_key(&k, tick);
        let mut t = match read(sb, &tk, "AMMTick") {
            Some(t) => t,
            None => {
                let mut t = json!({"LedgerEntryType": "AMMTick", "Flags": 0, "AMMID": hex::encode_upper(k.0), "TickIndex": tick, "LiquidityNet": "0",
                                   "LiquidityGross": "0", "OwnerNode": "0"});
                for (f, all) in [("FeeGrowthOutside0", "FeeGrowthGlobal0"), ("FeeGrowthOutside1", "FeeGrowthGlobal1")] {
                    put_number(&mut t, f, if tick <= now { number_field(&e, all) } else { ZERO });
                }
                mark(sb, &k, tick, true);
                t
            }
        };
        let (gross, net) = (long(&t, "LiquidityGross"), long(&t, "LiquidityNet") as i64);
        let mine = i64::try_from(units).map_err(|_| FAILED)?;
        let next = if tick == low { net.checked_add(mine) } else { net.checked_sub(mine).filter(|n| *n != i64::MIN) };
        let (gross, net) = gross.checked_add(units).zip(next).ok_or(FAILED)?;
        put_long(&mut t, "LiquidityGross", gross);
        put_long(&mut t, "LiquidityNet", net as u64);
        put_json(sb, tk, &t);
    }
    let earned = earned_inside(sb, &k, &e, low, high).ok_or(TxResult::TecInternal)??;
    put_number(&mut p, "FeeGrowthInsideLast0", earned.0);
    put_number(&mut p, "FeeGrowthInsideLast1", earned.1);
    put_json(sb, key, &p);
    if now >= low && now < high {
        let active = long(&e, "ActiveLiquidity").checked_add(units).filter(|n| *n <= i64::MAX as u64).ok_or(FAILED)?;
        put_long(&mut e, "ActiveLiquidity", active);
    }
    e["PositionCount"] = json!(u32_of(&e, "PositionCount").unwrap_or(0) + 1);
    owner_count_add(sb, &me, 1);
    put_json(sb, k, &e);
    Ok(())
}

/// The token a bin's shares are.
fn shares_of(bin: &Value) -> Said<[u8; 24]> {
    let id = bin["MPTokenIssuanceID"].as_str().and_then(|s| hex::decode(s).ok());
    id.and_then(|b| b.try_into().ok()).ok_or(TxResult::TefBadLedger)
}

fn into_bin(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let me = tx.account;
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    let (k, mut e) = named(tx, sb, BINS)?;
    let pool = holder(&e)?;
    let bin = signed(f, "BinID").filter(|b| b.abs() <= LAST_BIN).ok_or(TxResult::Malformed)?;
    let (a, b) = pair(tx)?;
    let paid = if a.asset == asset_of(&e, "Asset")? { [a, b] } else { [b, a] };
    let bk = bin_key(&k, bin);
    let mut entry = read(sb, &bk, BIN).ok_or(TxResult::NoEntry)?;
    let there = |f: &str, of: &Amount| amount(&entry, f).unwrap_or(Amount::zero(of.asset));
    let held = [there("Reserve0", &paid[0]), there("Reserve1", &paid[1])];
    let out = dec_field(&entry, "OutstandingAmount");
    let mut taken = paid;
    let new = if out == 0 {
        let product = NEAR.mul(paid[0].number(), paid[1].number())?;
        no(product <= ZERO, FAILED)?;
        floor(square_root(product)?).filter(|n| *n > 0).ok_or(FAILED)?
    } else {
        let mut part: Option<Number> = None;
        for (paid, held) in paid.iter().zip(&held).filter(|(_, h)| h.number() > ZERO) {
            let p = NEAR.div(paid.number(), held.number())?;
            part = Some(part.map_or(p, |was| least(was, p)));
        }
        let new = floor(NEAR.mul(part.ok_or(TxResult::TecInternal)?, whole(out))?).filter(|n| *n != 0).ok_or(FAILED)?;
        let share = UP.div(whole(new), whole(out))?;
        for i in 0..2 {
            let a = sum(paid[i].asset, UP.mul(held[i].number(), share)?, UP)?;
            if a.number() < paid[i].number() {
                taken[i] = a;
            }
        }
        new
    };
    for a in &taken {
        pay_in(sb, &me, &pool, a)?;
    }
    let token = shares_of(&entry)?;
    let token_key = keylet::mpt_issuance_key(&token);
    let held_key = keylet::mptoken_key(&token_key, &me);
    if !sb.exists(&held_key) {
        step(holding::authorize_mptoken(sb, prior, &token, &me, 0, None))?;
    }
    let (mut mine, mut issuance) = json_at(sb, &held_key).zip(json_at(sb, &token_key)).ok_or(TxResult::TecInternal)?;
    let owned = dec_field(&mine, "MPTAmount") + new;
    set_dec_field(&mut mine, "MPTAmount", owned, false);
    put_json(sb, held_key, &mine);
    let all = dec_field(&issuance, "OutstandingAmount") + new;
    set_dec_field(&mut issuance, "OutstandingAmount", all, true);
    put_json(sb, token_key, &issuance);
    for (i, f) in ["Reserve0", "Reserve1"].iter().enumerate() {
        entry[*f] = plus(&held[i], &taken[i])?.to_json();
    }
    set_dec_field(&mut entry, "OutstandingAmount", out + new, true);
    let hk = holding_key(&k, &me, bin);
    match read(sb, &hk, HOLDING) {
        None => {
            let h = new_place(sb, &hk, &k, &me, bin, &entry, owned);
            // One thing to own, with the shares: this second entry is not counted.
            put_json(sb, hk, &h);
        }
        Some(mut h) => {
            settle(sb, &pool, &me, &mut entry, &mut h, owned - new, prior)?;
            put_long(&mut h, "Shares", owned);
            put_json(sb, hk, &h);
        }
    }
    put_json(sb, bk, &entry);
    if out == 0 {
        let active = bin_key(&k, signed(&e, "ActiveBinID").unwrap_or(0));
        // As the bins stand now: this one has shares.
        if read(sb, &active, BIN).is_none_or(|b| dec_field(&b, "OutstandingAmount") == 0) {
            e["ActiveBinID"] = json!(bin);
        }
    }
    put_json(sb, k, &e);
    Ok(())
}

fn plus(a: &Amount, b: &Amount) -> Said<Amount> {
    match a.asset {
        HeldAsset::Iou { .. } => a.iou_add(*b, Rounding::ToNearest).map_err(|_| TxResult::TefException),
        _ => sum(a.asset, NEAR.add(a.number(), b.number())?, NEAR),
    }
}

fn holding_key(pool: &Hash256, who: &Id, bin: i32) -> Hash256 {
    index(b'1', &[&pool.0, who, &bin.to_be_bytes()])
}

/// A holder's place in a bin: from when its fees are theirs.
fn new_place(sb: &mut Sandbox, key: &Hash256, pool: &Hash256, who: &Id, bin: i32, entry: &Value, shares: u64) -> Value {
    let node = listed(sb, who, key);
    let mut h = json!({"LedgerEntryType": HOLDING, "Flags": 0, "Account": hex::encode(who), "AMMID": hex::encode_upper(pool.0), "BinID": bin,
                       "OwnerNode": node});
    put_number(&mut h, "FeeGrowthInsideLast0", number_field(entry, "FeeGrowthBin0"));
    put_number(&mut h, "FeeGrowthInsideLast1", number_field(entry, "FeeGrowthBin1"));
    put_long(&mut h, "Shares", shares);
    h
}

/// `settleBinFees`.
fn settle(sb: &mut Sandbox, pool: &Id, who: &Id, bin: &mut Value, place: &mut Value, held: u64, prior: u64) -> Step {
    let shares = whole(long(place, "Shares").min(held));
    for i in 0..2 {
        let name = |s: &str| format!("{s}{i}");
        let (now, last) = (number_field(bin, &name("FeeGrowthBin")), number_field(place, &name("FeeGrowthInsideLast")));
        put_number(place, &name("FeeGrowthInsideLast"), now);
        let asset = amount(bin, &name("Reserve")).ok_or(TxResult::TefBadLedger)?.asset;
        let unclaimed = amount(bin, &name("TokensOwed")).unwrap_or(Amount::zero(asset));
        let owed = sum(asset, DOWN.mul(shares, DOWN.sub(now, last)?)?, DOWN)?;
        if owed.number() <= ZERO {
            continue;
        }
        let fee = if unclaimed.number() < owed.number() { unclaimed } else { owed };
        if fee.number() > ZERO {
            pay_out(sb, pool, who, &fee, prior)?;
            bin[name("TokensOwed")] = less(&unclaimed, &fee)?.to_json();
        }
    }
    Ok(())
}

// ---- out of it ------------------------------------------------------------------------------------------------------

pub(crate) fn withdraw_preclaim(tx: &TxFields, sb: &Sandbox, curve: u32) -> TxResult {
    told(may_withdraw(tx, sb, curve))
}

fn may_withdraw(tx: &TxFields, sb: &Sandbox, curve: u32) -> Step {
    let me = tx.account;
    let f = &tx.fields;
    let (k, e) = named(tx, sb, curve)?;
    let pool = holder(&e)?;
    let assets = [asset_of(&e, "Asset")?, asset_of(&e, "Asset2")?];
    let of_pool = |a: &HeldAsset| holding::account_holds(sb, &pool, a, false, false);
    let asked = ["Amount", "Amount2"].iter().filter_map(|n| amount(f, n));
    for a in asked.chain(assets.iter().map(of_pool)) {
        no(a.number() > of_pool(&a.asset).number(), TxResult::AmmBalance)?;
        step(holding::require_auth(sb, &a.asset, &me, AuthType::WeakAuth))?;
        step(holding::check_withdraw_freeze(sb, &pool, &me, &me, &a.asset))?;
    }
    if curve == RANGES {
        let p = hash(f, "PositionID").and_then(|k| read(sb, &k, POSITION)).ok_or(TxResult::NoEntry)?;
        no(account(&p, "Account") != Some(me), TxResult::NoPermission)?;
        no(hash(&p, "AMMID") != Some(k), TxResult::NoEntry)?;
        let part = has(f, "PositionLiquidity").then(|| long(f, "PositionLiquidity"));
        return no(part.is_some_and(|n| n == 0 || n > long(&p, "PositionLiquidity")), TxResult::Malformed);
    }
    let bin = signed(f, "BinID").and_then(|b| read(sb, &bin_key(&k, b), BIN)).ok_or(TxResult::NoEntry)?;
    let held = json_at(sb, &keylet::mptoken_key(&keylet::mpt_issuance_key(&shares_of(&bin)?), &me)).ok_or(TxResult::NoEntry)?;
    no(dec_field(&held, "MPTAmount") == 0, FAILED)
}

pub(crate) fn withdraw(tx: &TxFields, sb: &mut Sandbox, curve: u32) -> TxResult {
    told(match curve {
        RANGES => out_of_range(tx, sb),
        BINS => out_of_bin(tx, sb),
        _ => Err(TxResult::TecInternal),
    })
}

/// `issuerFreezeHandling`: an issuer takes its money out whatever is frozen.
fn pool_has(sb: &Sandbox, pool: &Id, me: &Id, assets: &[HeldAsset; 2], a: &HeldAsset) -> Amount {
    let mine = assets.iter().any(|a| *a != HeldAsset::Xrp && issuer(a) == *me);
    holding::account_holds(sb, pool, a, !mine, true)
}

fn out_of_range(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let me = tx.account;
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    let (k, mut e) = named(tx, sb, RANGES)?;
    let pool = holder(&e)?;
    let key = hash(f, "PositionID").ok_or(TxResult::NoEntry)?;
    let mut p = read(sb, &key, POSITION).ok_or(TxResult::NoEntry)?;
    let now = signed(&e, "CurrentTick").unwrap_or(0);
    let (low, high) = signed(&p, "TickLower").zip(signed(&p, "TickUpper")).ok_or(TxResult::TefBadLedger)?;
    let all = long(&p, "PositionLiquidity");
    let units = if has(f, "PositionLiquidity") { long(f, "PositionLiquidity") } else { all };
    let (at, from, to) = (price_now(&e)?, price_root(low)?, price_root(high)?);
    let l = whole(units);
    let mut assets = [asset_of(&e, "Asset")?, asset_of(&e, "Asset2")?];
    // `ammHolds`: the asset of an amount that is named comes first, whichever the pool's first is.
    if amount(f, "Amount").is_some_and(|a| a.asset == assets[1]) {
        assets.reverse();
    }
    let held = assets.map(|a| pool_has(sb, &pool, &me, &assets, &a));
    let part = |i: usize, n: Number| part_of(&held[i], NEAR.div(n, held[i].number())?, DOWN);
    let out = if at <= from {
        let n = NEAR.div(NEAR.mul(l, NEAR.sub(to, from)?)?, NEAR.mul(from, to)?)?;
        [part(0, n)?, Amount::zero(assets[1])]
    } else if at >= to {
        [Amount::zero(assets[0]), part(1, NEAR.mul(l, NEAR.sub(to, from)?)?)?]
    } else {
        let n = NEAR.div(NEAR.mul(l, NEAR.sub(to, at)?)?, NEAR.mul(at, to)?)?;
        [part(0, n)?, part(1, NEAR.mul(l, NEAR.sub(at, from)?)?)?]
    };
    for a in &out {
        pay_out(sb, &pool, &me, a, prior)?;
    }
    for tick in [low, high] {
        let tk = tick_key(&k, tick);
        let Some(mut t) = read(sb, &tk, "AMMTick") else { continue };
        let gross = long(&t, "LiquidityGross").saturating_sub(units);
        let net = long(&t, "LiquidityNet") as i64;
        let net = if tick == low { net.wrapping_sub(units as i64) } else { net.wrapping_add(units as i64) };
        put_long(&mut t, "LiquidityGross", gross);
        put_long(&mut t, "LiquidityNet", net as u64);
        put_json(sb, tk, &t);
        if gross == 0 {
            sb.delete(tk);
            mark(sb, &k, tick, false);
        }
    }
    if now >= low && now < high {
        let active = long(&e, "ActiveLiquidity").saturating_sub(units);
        put_long(&mut e, "ActiveLiquidity", active);
    }
    if units < all {
        put_long(&mut p, "PositionLiquidity", all - units);
        put_json(sb, key, &p);
    } else {
        unlisted(sb, &me, &key, page(&p, "OwnerNode"));
        sb.delete(key);
        owner_count_add(sb, &me, -1);
        match u32_of(&e, "PositionCount").unwrap_or(0) {
            n if n > 1 => e["PositionCount"] = json!(n - 1),
            _ => gone(&mut e, "PositionCount"),
        }
    }
    put_json(sb, k, &e);
    Ok(())
}

fn gone(e: &mut Value, f: &str) {
    if let Some(all) = e.as_object_mut() {
        all.remove(f);
    }
}

/// `binnedPoolEmptyBesides`.
fn empty_besides(sb: &Sandbox, pool: &Hash256, bin: i32) -> bool {
    let all = bins(sb, pool);
    let left = |b: &Value| ["Reserve0", "Reserve1", "TokensOwed0", "TokensOwed1"].iter().any(|f| amount(b, f).is_some_and(|a| a.number() > ZERO));
    all.len() < 1_000 && !all.iter().filter(|b| **b != bin).any(|b| read(sb, &bin_key(pool, *b), BIN).is_some_and(|b| left(&b)))
}

fn out_of_bin(tx: &TxFields, sb: &mut Sandbox) -> Step {
    const ALL: u32 = 0x0002_0000;
    let f = &tx.fields;
    let me = tx.account;
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    let (k, mut e) = named(tx, sb, BINS)?;
    let pool = holder(&e)?;
    let bin = signed(f, "BinID").ok_or(TxResult::Malformed)?;
    let bk = bin_key(&k, bin);
    let mut entry = read(sb, &bk, BIN).ok_or(TxResult::NoEntry)?;
    let token_key = keylet::mpt_issuance_key(&shares_of(&entry)?);
    let held_key = keylet::mptoken_key(&token_key, &me);
    let owned = dec_field(&json_at(sb, &held_key).ok_or(TxResult::NoEntry)?, "MPTAmount");
    no(owned == 0, FAILED)?;
    let burnt = if flags(f) & ALL != 0 { owned } else { long(f, "Shares") };
    no(burnt == 0 || burnt > owned, TxResult::AmmBalance)?;
    let out = dec_field(&entry, "OutstandingAmount");
    no(out == 0, TxResult::TecInternal)?;
    let kept = |e: &Value, f: &str| amount(e, f).ok_or(TxResult::TefBadLedger);
    let held = [kept(&entry, "Reserve0")?, kept(&entry, "Reserve1")?];
    let hk = holding_key(&k, &me, bin);
    let mut place = read(sb, &hk, HOLDING);
    if let Some(h) = &mut place {
        settle(sb, &pool, &me, &mut entry, h, owned, prior)?;
    }
    let last = out == burnt;
    // The last one out gets what the pool really has.
    let real = |sb: &Sandbox, a: Amount| -> Amount {
        let has = holding::account_holds(sb, &pool, &a.asset, false, false);
        if last && !a.integral() && has.number() < a.number() { has } else { a }
    };
    let part = DOWN.div(whole(burnt), whole(out))?;
    let mut paid = held;
    for i in 0..2 {
        paid[i] = real(sb, part_of(&held[i], part, DOWN)?);
    }
    for a in &paid {
        pay_out(sb, &pool, &me, a, prior)?;
    }
    for (i, f) in ["Reserve0", "Reserve1"].iter().enumerate() {
        entry[*f] = if last { Amount::zero(held[i].asset) } else { less(&held[i], &paid[i])? }.to_json();
    }
    set_dec_field(&mut entry, "OutstandingAmount", out - burnt, true);
    if last {
        for f in ["TokensOwed0", "TokensOwed1"] {
            if let Some(a) = amount(&entry, f) {
                let a = real(sb, a);
                pay_out(sb, &pool, &me, &a, prior)?;
                entry[f] = Amount::zero(a.asset).to_json();
            }
        }
        if empty_besides(sb, &k, bin) {
            for a in held.iter().filter(|a| !a.integral()) {
                let rest = holding::account_holds(sb, &pool, &a.asset, false, false);
                pay_out(sb, &pool, &me, &rest, prior)?;
            }
        }
    }
    let (mut mine, mut issuance) = json_at(sb, &held_key).zip(json_at(sb, &token_key)).ok_or(TxResult::TecInternal)?;
    set_dec_field(&mut mine, "MPTAmount", owned - burnt, false);
    put_json(sb, held_key, &mine);
    let all = dec_field(&issuance, "OutstandingAmount").saturating_sub(burnt);
    set_dec_field(&mut issuance, "OutstandingAmount", all, true);
    put_json(sb, token_key, &issuance);
    if let Some(mut h) = place {
        put_long(&mut h, "Shares", owned - burnt);
        put_json(sb, hk, &h);
        if owned == burnt {
            unlisted(sb, &me, &hk, page(&h, "OwnerNode"));
            sb.delete(hk);
        }
    }
    put_json(sb, bk, &entry);
    if last && signed(&e, "ActiveBinID") == Some(bin) {
        let live = |b: &i32| read(sb, &bin_key(&k, *b), BIN).is_some_and(|b| dec_field(&b, "OutstandingAmount") != 0);
        // The nearest, the dearer of two as near.
        let near = bins(sb, &k).into_iter().filter(live).min_by_key(|b| ((b - bin).abs(), std::cmp::Reverse(*b)));
        if let Some(b) = near {
            e["ActiveBinID"] = json!(b);
        }
    }
    put_json(sb, k, &e);
    Ok(())
}

/// `AMMClawback::applyGuts`, of a pool of bins: an issuer takes a lender's part of every bin the lender has shares of, up to an amount in all.
/// The lender's `AMMBinHolding` stays as it was, and so does the bin the pool's price is in, though it may be empty then; xrpld's own check
/// refuses the latter while other bins hold shares (`pool_checks.rs`).
pub(crate) fn claw_bins(tx: &TxFields, sb: &mut Sandbox) -> TxResult {
    told(bins_clawed(tx, sb))
}

fn bins_clawed(tx: &TxFields, sb: &mut Sandbox) -> Step {
    const BOTH: u32 = 1;
    let f = &tx.fields;
    let me = tx.account;
    let lender = account(f, "Holder").ok_or(TxResult::Malformed)?;
    let (k, e) = named(tx, sb, BINS)?;
    let pool = holder(&e)?;
    let first = asset_of(f, "Asset")? == asset_of(&e, "Asset")?;
    let (reserves, owed) = if first { (["Reserve0", "Reserve1"], ["TokensOwed0", "TokensOwed1"]) } else { (["Reserve1", "Reserve0"], ["TokensOwed1", "TokensOwed0"]) };
    let kept = |e: &Value, f: &str| amount(e, f).ok_or(TxResult::TefBadLedger);
    let share = |part: u64, all: u64| NEAR.div(whole(part), whole(all));

    let mut parts = Vec::new();
    let mut claim = ZERO;
    for bk in crate::ledger::directory::dir_items(sb, &keylet::owner_dir_key(&pool)) {
        let Some(bin) = read(sb, &bk, BIN).filter(|b| hash(b, "AMMID") == Some(k)) else { continue };
        let token = keylet::mpt_issuance_key(&shares_of(&bin)?);
        let held = keylet::mptoken_key(&token, &lender);
        let (has, all) = (json_at(sb, &held).map_or(0, |h| dec_field(&h, "MPTAmount")), dec_field(&bin, "OutstandingAmount"));
        if has == 0 || all == 0 {
            continue;
        }
        claim = NEAR.add(claim, NEAR.mul(kept(&bin, reserves[0])?.number(), share(has, all)?)?)?;
        parts.push((bk, bin, token, held, has, all));
    }
    no(parts.is_empty() || claim <= ZERO, TxResult::AmmBalance)?;
    let wanted = amount(f, "Amount").map_or(claim, |a| least(a.number(), claim));
    let other = if flags(f) & BOTH != 0 { me } else { lender };
    let give = |sb: &mut Sandbox, to: &Id, a: &Amount| -> Step {
        if *to == lender {
            return pay_out(sb, &pool, to, a, u64::MAX);
        }
        if a.is_zero() || a.negative { Ok(()) } else { step(holding::account_send(sb, &pool, to, a, true)) }
    };
    let real = |sb: &Sandbox, last: bool, a: Amount| -> Amount {
        let has = holding::account_holds(sb, &pool, &a.asset, false, false);
        if last && !a.integral() && has.number() < a.number() { has } else { a }
    };
    for (bk, mut bin, token, held, has, all) in parts {
        let sides = [kept(&bin, reserves[0])?, kept(&bin, reserves[1])?];
        let here = NEAR.mul(sides[0].number(), share(has, all)?)?;
        let part = if here > ZERO { NEAR.div(NEAR.mul(wanted, NEAR.div(here, claim)?)?, here)? } else { ZERO };
        if part <= ZERO {
            continue;
        }
        let burnt = NEAR.mul(whole(has), part)?.to_drops(Rounding::ToNearest).map_err(|_| TxResult::TefException)? as u64;
        if burnt == 0 {
            continue;
        }
        let last = burnt == all;
        let of_bin = DOWN.div(whole(burnt), whole(all))?;
        let out = [part_of(&sides[0], of_bin, DOWN)?, part_of(&sides[1], of_bin, DOWN)?];
        for (a, to) in out.iter().zip([me, other]) {
            let a = real(sb, last, *a);
            give(sb, &to, &a)?;
        }
        for i in 0..2 {
            bin[reserves[i]] = if last { Amount::zero(sides[i].asset) } else { less(&sides[i], &out[i])? }.to_json();
        }
        set_dec_field(&mut bin, "OutstandingAmount", all - burnt, true);
        for (f, to) in owed.iter().zip([me, other]).filter(|_| last) {
            if let Some(a) = amount(&bin, f) {
                let a = real(sb, last, a);
                give(sb, &to, &a)?;
                bin[*f] = Amount::zero(a.asset).to_json();
            }
        }
        put_json(sb, bk, &bin);
        let (mut mine, mut issuance) = json_at(sb, &held).zip(json_at(sb, &token)).ok_or(TxResult::TecInternal)?;
        set_dec_field(&mut mine, "MPTAmount", has - burnt, false);
        put_json(sb, held, &mine);
        let left = dec_field(&issuance, "OutstandingAmount").saturating_sub(burnt);
        set_dec_field(&mut issuance, "OutstandingAmount", left, true);
        put_json(sb, token, &issuance);
    }
    if empty_besides(sb, &k, i32::MAX) {
        let assets = [asset_of(f, "Asset")?, asset_of(&e, if first { "Asset2" } else { "Asset" })?];
        for (a, to) in assets.iter().zip([me, other]).filter(|(a, _)| matches!(a, HeldAsset::Iou { .. })) {
            let rest = holding::account_holds(sb, &pool, a, false, false);
            give(sb, &to, &rest)?;
        }
    }
    Ok(())
}

// ---- the types of their own -----------------------------------------------------------------------------------------

pub(super) fn bin_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (k, _) = named(tx, sb, BINS)?;
    no(signed(&tx.fields, "BinID").is_none_or(|b| sb.exists(&bin_key(&k, b))), FAILED)
}

pub(super) fn bin(tx: &TxFields, sb: &mut Sandbox) -> Step {
    const CAN_TRANSFER: u64 = 0x20;
    let (k, e) = named(tx, sb, BINS)?;
    let pool = holder(&e)?;
    let id = signed(&tx.fields, "BinID").ok_or(TxResult::Malformed)?;
    let args = holding::MptCreateArgs {
        account: pool,
        sequence: (i64::from(id) + i64::from(LAST_BIN) + 1) as u32,
        flags: CAN_TRANSFER,
        ..Default::default()
    };
    let token = holding::create_mpt_issuance(sb, &args)?;
    owner_count_add(sb, &pool, -1);
    let bk = bin_key(&k, id);
    let nothing = |f: &str| asset_of(&e, f).map(|a| Amount::zero(a).to_json());
    let node = listed(sb, &pool, &bk);
    let mut b = json!({"LedgerEntryType": BIN, "Flags": 0, "AMMID": hex::encode_upper(k.0), "BinID": id, "Reserve0": nothing("Asset")?,
                       "Reserve1": nothing("Asset2")?, "OutstandingAmount": "0", "MPTokenIssuanceID": hex::encode_upper(token), "OwnerNode": node});
    put_number(&mut b, "FeeGrowthBin0", ZERO);
    put_number(&mut b, "FeeGrowthBin1", ZERO);
    put_json(sb, bk, &b);
    Ok(())
}

pub(super) fn unbin_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (k, e) = named(tx, sb, BINS)?;
    let id = signed(&tx.fields, "BinID").ok_or(TxResult::Malformed)?;
    let b = read(sb, &bin_key(&k, id), BIN).ok_or(TxResult::NoEntry)?;
    if signed(&e, "ActiveBinID") == Some(id) {
        let live = |b: i32| read(sb, &bin_key(&k, b), BIN).is_some_and(|b| dec_field(&b, "OutstandingAmount") > 0);
        no(bins(sb, &k).into_iter().any(|b| b != id && live(b)), FAILED)?;
    }
    no(dec_field(&b, "OutstandingAmount") != 0, FAILED)?;
    no(["Reserve0", "Reserve1"].iter().any(|f| amount(&b, f).is_some_and(|a| a.number() > ZERO)), FAILED)?;
    let token = has(&b, "MPTokenIssuanceID").then(|| shares_of(&b)).transpose()?;
    let token = token.and_then(|t| json_at(sb, &keylet::mpt_issuance_key(&t)));
    no(token.is_some_and(|t| dec_field(&t, "OutstandingAmount") != 0), FAILED)
}

pub(super) fn unbin(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (k, e) = named(tx, sb, BINS)?;
    let pool = holder(&e)?;
    let bk = bin_key(&k, signed(&tx.fields, "BinID").ok_or(TxResult::Malformed)?);
    let b = read(sb, &bk, BIN).ok_or(TxResult::NoEntry)?;
    if has(&b, "MPTokenIssuanceID") {
        let tk = keylet::mpt_issuance_key(&shares_of(&b)?);
        if let Some(t) = json_at(sb, &tk) {
            no(dec_field(&t, "OutstandingAmount") != 0, FAILED)?;
            unlisted(sb, &pool, &tk, page(&t, "OwnerNode"));
            sb.delete(tk);
        }
    }
    unlisted(sb, &pool, &bk, page(&b, "OwnerNode"));
    sb.delete(bk);
    Ok(())
}

pub(super) fn collect_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let curve = u32_of(&tx.fields, "CurveType").unwrap_or(0);
    let (_, e) = named(tx, sb, curve)?;
    no(curve != RANGES && curve != BINS, FAILED)?;
    no((curve == RANGES) != has(&tx.fields, "PositionID"), TxResult::Malformed)?;
    let pool = holder(&e)?;
    for f in ["Asset", "Asset2"] {
        let a = asset_of(&e, f)?;
        step(holding::require_auth(sb, &a, &tx.account, AuthType::WeakAuth))?;
        step(holding::check_withdraw_freeze(sb, &pool, &tx.account, &tx.account, &a))?;
    }
    Ok(())
}

pub(super) fn collect(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let me = tx.account;
    let prior = balance(sb, &me).saturating_add(tx.account_fee());
    let curve = u32_of(f, "CurveType").unwrap_or(0);
    let (k, e) = named(tx, sb, curve)?;
    let pool = holder(&e)?;
    if curve == BINS {
        let id = signed(f, "BinID").ok_or(TxResult::Malformed)?;
        let bk = bin_key(&k, id);
        let mut b = read(sb, &bk, BIN).ok_or(TxResult::NoEntry)?;
        let held = json_at(sb, &keylet::mptoken_key(&keylet::mpt_issuance_key(&shares_of(&b)?), &me)).ok_or(TxResult::NoEntry)?;
        let owned = dec_field(&held, "MPTAmount");
        no(owned == 0, FAILED)?;
        let hk = holding_key(&k, &me, id);
        let Some(mut h) = read(sb, &hk, HOLDING) else {
            // Shares somebody sent them: their fees count from here.
            let h = new_place(sb, &hk, &k, &me, id, &b, owned);
            put_json(sb, hk, &h);
            return Ok(());
        };
        settle(sb, &pool, &me, &mut b, &mut h, owned, prior)?;
        put_long(&mut h, "Shares", owned);
        put_json(sb, hk, &h);
        put_json(sb, bk, &b);
        return Ok(());
    }
    let key = hash(f, "PositionID").ok_or(TxResult::NoEntry)?;
    let mut p = read(sb, &key, POSITION).filter(|p| hash(p, "AMMID") == Some(k)).ok_or(TxResult::NoEntry)?;
    no(account(&p, "Account") != Some(me), TxResult::NoPermission)?;
    let (low, high) = signed(&p, "TickLower").zip(signed(&p, "TickUpper")).ok_or(TxResult::TefBadLedger)?;
    let now = earned_inside(sb, &k, &e, low, high).ok_or(TxResult::TecInternal)??;
    let l = whole(long(&p, "PositionLiquidity"));
    let mut fees = Vec::new();
    for (i, (now, asset)) in [(now.0, "Asset"), (now.1, "Asset2")].into_iter().enumerate() {
        let last = number_field(&p, &format!("FeeGrowthInsideLast{i}"));
        let new = most(DOWN.mul(DOWN.sub(now, last)?, l)?, ZERO);
        let was = amount(&p, &format!("TokensOwed{i}")).map_or(ZERO, |a| a.number());
        fees.push(sum(asset_of(&e, asset)?, most(DOWN.add(was, new)?, ZERO), DOWN)?);
    }
    for a in &fees {
        pay_out(sb, &pool, &me, a, prior)?;
    }
    put_number(&mut p, "FeeGrowthInsideLast0", now.0);
    put_number(&mut p, "FeeGrowthInsideLast1", now.1);
    gone(&mut p, "TokensOwed0");
    gone(&mut p, "TokensOwed1");
    put_json(sb, key, &p);
    Ok(())
}

fn handed(tx: &TxFields, sb: &Sandbox) -> Said<(Hash256, Value, Id)> {
    let k = hash(&tx.fields, "PositionID").ok_or(TxResult::NoEntry)?;
    let p = read(sb, &k, POSITION).ok_or(TxResult::NoEntry)?;
    no(account(&p, "Account") != Some(tx.account), TxResult::NoPermission)?;
    Ok((k, p, account(&tx.fields, "Destination").ok_or(TxResult::NoDst)?))
}

pub(super) fn transfer_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (_, p, to) = handed(tx, sb)?;
    no(root(sb, &to).is_none(), TxResult::NoDst)?;
    // Only to who has said that they take things from this account.
    no(!sb.exists(&keylet::deposit_preauth_key(&to, &tx.account)), TxResult::NoPermission)?;
    let e = hash(&p, "AMMID").and_then(|k| read(sb, &k, "AMM")).ok_or(TxResult::TecInternal)?;
    let pool = holder(&e)?;
    for f in ["Asset", "Asset2"] {
        let a = asset_of(&e, f)?;
        step(holding::check_frozen(sb, &tx.account, &a))?;
        step(holding::require_auth(sb, &a, &to, AuthType::WeakAuth))?;
        step(holding::check_withdraw_freeze(sb, &pool, &to, &to, &a))?;
    }
    Ok(())
}

pub(super) fn transfer(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (k, mut p, to) = handed(tx, sb)?;
    no(root(sb, &to).is_none(), TxResult::NoDst)?;
    no(balance(sb, &to) < reserve(sb, &to, 1), TxResult::InsufficientReserve)?;
    unlisted(sb, &tx.account, &k, page(&p, "OwnerNode"));
    p["OwnerNode"] = listed(sb, &to, &k);
    p["Account"] = json!(hex::encode(to));
    put_json(sb, k, &p);
    owner_count_add(sb, &tx.account, -1);
    owner_count_add(sb, &to, 1);
    Ok(())
}

