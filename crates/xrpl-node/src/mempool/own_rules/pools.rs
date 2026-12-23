//! `AMMCollectFees`, `AMMPositionTransfer`, `AMMBinCreate` and `AMMBinDestroy` (amendment `AMMCurves`), as AlphaNet's build
//! `c755b98` has them: pools whose liquidity sits in ranges of prices (positions) or in bins. `AMMCollectFees.cpp`,
//! `AMMPositionTransfer.cpp`, `AMMBinCreate.cpp`, `AMMBinDestroy.cpp`; the keys, `Indexes.cpp`.
//!
//! Not predicted: how much a position or a bin has earned, so nothing of an AMMCollectFees that pays.

use xrpl_ledger::ledger::keylet;
use xrpl_ledger::tx::mpt::{AuthType, HeldAsset};

use super::super::amount::{amount, asset};
use super::super::preclaim::read_fees;
use super::super::stobject::{xrp_drops, Field};
use super::ledger::{positive, Entry, Ledger};
use super::{hash, index, value, who, Code, Outcome, Unknown, ACCOUNT, ASSET, ASSET2, BALANCE, DESTINATION, F, NOT_KNOWN};

const TT_COLLECT: u16 = 227;
const TT_TRANSFER: u16 = 228;
const TT_BIN_CREATE: u16 = 229;
const LT_AMM: u16 = 0x0079;
const LT_POSITION: u16 = 0x020A;
const LT_BIN: u16 = 0x020D;

const CURVE_TYPE: F = (16, 251);
const POSITION_ID: F = (5, 248);
const BIN_ID: F = (10, 250);
const ACTIVE_BIN_ID: F = (10, 249);
const AMM_ID: F = (5, 14);
const RESERVES: [F; 2] = [(6, 244), (6, 243)];
const OUTSTANDING_AMOUNT: F = (3, 25);
const MPT_AMOUNT: F = (3, 26);
const ISSUANCE_ID: F = (21, 1);
const OWNER_COUNT: F = (2, 13);

/// `kCtConcentratedLiquidity`, `kCtBinned`, `minBinID`.
const RANGED: u8 = 1;
const BINNED: u8 = 3;
const LAST_BIN: i32 = 221_818;

fn signed(v: Option<&[u8]>) -> Option<i32> {
    v?.try_into().ok().map(i32::from_be_bytes)
}

fn long(v: Option<&[u8]>) -> u64 {
    v.and_then(|v| v.try_into().ok()).map_or(0, u64::from_be_bytes)
}

/// `keylet::amm(asset, asset2, curveType)`: the lesser asset first; an issued one is more than a token.
pub(crate) fn pool_key(a: &HeldAsset, b: &HeldAsset, curve: u8) -> [u8; 32] {
    let of = |a: &HeldAsset| match a {
        HeldAsset::Mpt(id) => (0, id.to_vec(), Vec::new()),
        HeldAsset::Xrp => (1, vec![0; 20], vec![0; 20]),
        HeldAsset::Iou { currency, issuer } => (1, currency.to_vec(), issuer.to_vec()),
    };
    let (a, b) = (of(a), of(b));
    let (low, high) = if a <= b { (a, b) } else { (b, a) };
    // Of an issued one, the issuer and then the currency.
    let mut bytes = [low.2, low.1, high.2, high.1].concat();
    if curve != 0 {
        bytes.push(curve);
    }
    index(b'A', &[&bytes])
}

/// `keylet::ammBin`: the pool's, its last eight bytes the bin's place, from 1.
fn bin_key(pool: &[u8; 32], bin: i32) -> [u8; 32] {
    let mut key = index(b'0', &[pool]);
    let place = (i64::from(bin) + i64::from(LAST_BIN) + 1).unsigned_abs();
    key[24..].copy_from_slice(&place.to_be_bytes());
    key
}

fn assets(top: &[Field<'_>]) -> Option<(HeldAsset, HeldAsset)> {
    value(top, ASSET).and_then(asset).zip(value(top, ASSET2).and_then(asset))
}

fn curve_of(v: Option<&[u8]>) -> u8 {
    v.and_then(|c| c.first().copied()).unwrap_or(0)
}

pub(super) fn preflight(top: &[Field<'_>], tt: u16) -> Result<(), &'static str> {
    match tt {
        TT_COLLECT if value(top, POSITION_ID).is_some() == value(top, BIN_ID).is_some() => Err("temMALFORMED"),
        TT_COLLECT => Ok(()),
        TT_TRANSFER if who(top, ACCOUNT) == who(top, DESTINATION) => Err("temREDUNDANT"),
        TT_TRANSFER => Ok(()),
        _ if signed(value(top, BIN_ID)).is_some_and(|b| b.unsigned_abs() > LAST_BIN.unsigned_abs()) => Err("temMALFORMED"),
        _ => Ok(()),
    }
}

pub(super) fn apply(top: &[Field<'_>], tt: u16, account: &[u8; 20], l: &Ledger<'_>) -> Outcome {
    if tt == TT_TRANSFER {
        return transfer(top, account, l).unwrap_or(NOT_KNOWN);
    }
    let Some((a, b)) = assets(top) else { return Unknown("the pool is not read") };
    let curve = if tt == TT_COLLECT { curve_of(value(top, CURVE_TYPE)) } else { BINNED };
    let key = pool_key(&a, &b, curve);
    let Some(pool) = l.read(&key, LT_AMM) else { return Code("terNO_AMM", "no such pool") };
    if tt == TT_COLLECT {
        return collect(top, account, &key, &pool, l).unwrap_or(NOT_KNOWN);
    }
    let Some(id) = signed(value(top, BIN_ID)) else { return Unknown("the bin is not read") };
    match (tt, l.read(&bin_key(&key, id), LT_BIN)) {
        (TT_BIN_CREATE, Some(_)) => Code("tecAMM_FAILED", "there is such a bin"),
        (TT_BIN_CREATE, None) => Code("tesSUCCESS", "a new bin"),
        (_, None) => Code("tecNO_ENTRY", "no such bin"),
        (_, Some(bin)) => destroy(id, &bin, &key, &pool, l),
    }
}

/// The pool's two assets as its entry has them.
fn pool_assets(pool: &Entry) -> Option<[HeldAsset; 2]> {
    Some([pool.value(ASSET).and_then(asset)?, pool.value(ASSET2).and_then(asset)?])
}

/// None: the rules are not known here.
fn collect(top: &[Field<'_>], account: &[u8; 20], key: &[u8; 32], pool: &Entry, l: &Ledger<'_>) -> Option<Outcome> {
    let no = |code, why| Some(Code(code, why));
    let curve = curve_of(pool.value(CURVE_TYPE));
    if curve != RANGED && curve != BINNED {
        return no("tecAMM_FAILED", "the pool has neither positions nor bins");
    }
    let position = hash(top, POSITION_ID);
    if (curve == RANGED) != position.is_some() {
        return no("temMALFORMED", "a position of a pool of bins, or a bin of a pool of ranges");
    }
    let read = pool_assets(pool).zip(pool.account(ACCOUNT));
    let Some((assets, by)) = read else { return Some(Unknown("the pool is not read")) };
    for a in &assets {
        let refused = l.not_authorized(account, a, AuthType::WeakAuth)?;
        if let Some(code) = refused.or(l.not_withdrawn(&by, account, a)?) {
            return no(code, "not authorized for an asset of the pool, or it is frozen");
        }
    }
    if let Some(id) = position {
        // `keylet::ammPosition(id)` is typed; the pool must be this one.
        let p = l.read(&id, LT_POSITION).filter(|p| p.value(AMM_ID) == Some(&key[..]));
        return match p {
            None => no("tecNO_ENTRY", "the pool has no such position"),
            Some(p) if p.account(ACCOUNT) != Some(*account) => no("tecNO_PERMISSION", "another account's position"),
            Some(_) => Some(Unknown("what the position has earned is not worked out")),
        };
    }
    let id = signed(value(top, BIN_ID))?;
    let Some(bin) = l.read(&bin_key(key, id), LT_BIN) else { return no("tecNO_ENTRY", "no such bin") };
    let Some(token) = bin.value(ISSUANCE_ID).and_then(|t| <[u8; 24]>::try_from(t).ok()) else {
        return Some(Unknown("the bin is not read"));
    };
    let Some(held) = l.any(&keylet::mptoken_key(&keylet::mpt_issuance_key(&token), account).0) else {
        return no("tecNO_ENTRY", "the account has no part of the bin");
    };
    if long(held.value(MPT_AMOUNT)) == 0 {
        return no("tecAMM_FAILED", "the account has no shares of the bin left");
    }
    if l.any(&index(b'1', &[key, account, &id.to_be_bytes()])).is_none() {
        return no("tesSUCCESS", "the first time: where its earnings start is noted");
    }
    Some(Unknown("what the bin has earned is not worked out"))
}

/// None: the rules are not known here.
fn transfer(top: &[Field<'_>], account: &[u8; 20], l: &Ledger<'_>) -> Option<Outcome> {
    let no = |code, why| Some(Code(code, why));
    let (Some(id), Some(to)) = (hash(top, POSITION_ID), who(top, DESTINATION)) else {
        return Some(Unknown("the position is not read"));
    };
    let Some(p) = l.read(&id, LT_POSITION) else { return no("tecNO_ENTRY", "no such position") };
    if p.account(ACCOUNT) != Some(*account) {
        return no("tecNO_PERMISSION", "another account's position");
    }
    let Some(taker) = l.root(&to) else { return no("tecNO_DST", "no such account") };
    if l.any(&keylet::deposit_preauth_key(&to, account).0).is_none() {
        return no("tecNO_PERMISSION", "the taker has not preauthorized the giver");
    }
    let pool = p.value(AMM_ID).and_then(|k| <[u8; 32]>::try_from(k).ok()).and_then(|k| l.read(&k, LT_AMM));
    let Some(pool) = pool else { return no("tecINTERNAL", "the position's pool is not there") };
    let read = pool_assets(&pool).zip(pool.account(ACCOUNT));
    let Some((assets, by)) = read else { return Some(Unknown("the pool is not read")) };
    for a in &assets {
        if l.is_frozen(account, a)? {
            return no(if matches!(a, HeldAsset::Mpt(_)) { "tecLOCKED" } else { "tecFROZEN" }, "an asset of the pool is frozen for the giver");
        }
        let refused = l.not_authorized(&to, a, AuthType::WeakAuth)?;
        if let Some(code) = refused.or(l.not_withdrawn(&by, &to, a)?) {
            return no(code, "the taker is not authorized for an asset of the pool, or it is frozen");
        }
    }
    // Its reserve by the count of its entries alone (`Fees::accountReserve`).
    let (Some(fees), Some(has)) = (read_fees(l.state()), taker.value(BALANCE).and_then(xrp_drops)) else {
        return Some(Unknown("the taker's reserve is not known here"));
    };
    let entries = u64::from(taker.number(OWNER_COUNT).unwrap_or(0)) + 1;
    if has < fees.reserve.saturating_add(fees.increment.saturating_mul(entries)) {
        return no("tecINSUFFICIENT_RESERVE", "less than the taker's reserve for one more entry");
    }
    no("tesSUCCESS", "given")
}

fn destroy(id: i32, bin: &Entry, key: &[u8; 32], pool: &Entry, l: &Ledger<'_>) -> Outcome {
    let used = |why| Code("tecAMM_FAILED", why);
    if signed(pool.value(ACTIVE_BIN_ID)) == Some(id) {
        // Only when no other bin has shares: the pool's directory names its bins.
        let Some(owned) = pool.account(ACCOUNT).and_then(|by| l.owned(&by)) else {
            return Unknown("the pool's directory is not read");
        };
        let others = owned.iter().filter_map(|k| l.read(k, LT_BIN)).filter(|b| b.value(AMM_ID) == Some(&key[..]));
        if others.filter(|b| signed(b.value(BIN_ID)) != Some(id)).any(|b| long(b.value(OUTSTANDING_AMOUNT)) != 0) {
            return used("the active bin, and another has shares");
        }
    }
    let left = RESERVES.iter().filter_map(|f| bin.value(*f).and_then(amount)).any(|a| positive(&a));
    if long(bin.value(OUTSTANDING_AMOUNT)) != 0 || left {
        return used("the bin is not empty");
    }
    let token = bin.value(ISSUANCE_ID).and_then(|t| <[u8; 24]>::try_from(t).ok());
    let issuance = token.and_then(|t| l.any(&keylet::mpt_issuance_key(&t).0));
    if issuance.is_some_and(|i| long(i.value(OUTSTANDING_AMOUNT)) != 0) {
        return used("some of the bin's token is out");
    }
    Code("tesSUCCESS", "removed")
}

/// The position it names, or the bin.
pub(super) fn writes(top: &[Field<'_>], tt: u16) -> Vec<[u8; 32]> {
    let bin = assets(top).zip(signed(value(top, BIN_ID)));
    let bin = bin.filter(|_| tt != TT_TRANSFER).map(|((a, b), id)| bin_key(&pool_key(&a, &b, BINNED), id));
    hash(top, POSITION_ID).into_iter().chain(bin).collect()
}
