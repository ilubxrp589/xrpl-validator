//! Feature `pq`, AlphaNet's profile: the own rules of the types in [`super::alphanet_types`], a family at a time. Each
//! family's `preflight` (final, from the transaction alone) and `preclaim` (against the ledger), as AlphaNet's build
//! `c755b98` has them, and what `doApply` answers where the entries it reads can be named beforehand.
//!
//! A `tem` or `tef` of theirs refuses the transaction, a `ter` or `tel` holds it; a `tec` (or `tesSUCCESS`) is what the
//! engine predicts of a transaction it calls `Valid`. Where a result turns on what the mempool's reader cannot walk (an
//! order book, an owner directory), the prediction says so.
//!
//! Here so far: Options (`options.rs`), BeneficiarySet and PaymentChannelClawback (`accounts.rs`), Subscription
//! (`subscription.rs`), TokenIssuance (`tokens.rs`), Repo (`repo.rs`),
//! AMMCurves (`pools.rs`), CouponPayments (`coupons.rs`), LoanTransfer (`loans.rs`),
//! ManagedVault (`managers.rs`), PerpetualFutures (`perps.rs`), SmartContract
//! (`contracts.rs`). `docs/post-quantum/alphanet-own-rules-2026-12-23.md`.

mod accounts;
mod contracts;
mod coupons;
mod ledger;
mod loans;
mod managers;
mod options;
mod perps;
mod pools;
mod repo;
mod subscription;
mod tokens;

use super::alphanet_types::applies;
use super::amount::{amount, asset};
use super::preflight::{tx_type, Refusal};
use super::sign::State;
use super::stobject::{account20, be_u32, get, xrp_drops, Field};
use super::{ter, Prediction};
pub(crate) use ledger::{empty_ledger, filled, is_locked};
pub(crate) use pools::pool_key;
use ledger::Ledger;
use xrpl_ledger::tx::mpt::HeldAsset;

type F = (u8, u8);

const ACCOUNT: F = (8, 1);
const OWNER: F = (8, 2);
const DESTINATION: F = (8, 3);
const DELEGATE: F = (8, 12);
const AMOUNT: F = (6, 1);
const BALANCE: F = (6, 2);
const FEE: F = (6, 8);
const FLAGS: F = (2, 2);
const SEQUENCE: F = (2, 4);
const EXPIRATION: F = (2, 10);
const DESTINATION_TAG: F = (2, 14);
const TICKET_SEQUENCE: F = (2, 41);
const SPONSOR_FLAGS: F = (2, 74);
const ASSET: F = (24, 3);
const ASSET2: F = (24, 4);
/// `spfSponsorFee`.
const SPF_SPONSOR_FEE: u32 = 1;
/// `spfSponsorReserve`.
const SPF_SPONSOR_RESERVE: u32 = 2;

/// What the type's `preclaim` or `doApply` answers.
enum Outcome {
    Code(&'static str, &'static str),
    Unknown(&'static str),
}
use Outcome::{Code, Unknown};

fn value<'a>(top: &[Field<'a>], f: F) -> Option<&'a [u8]> {
    get(top, f.0, f.1).map(|x| x.value)
}

fn number(top: &[Field<'_>], f: F) -> Option<u32> {
    value(top, f).and_then(be_u32)
}

fn who(top: &[Field<'_>], f: F) -> Option<[u8; 20]> {
    value(top, f).and_then(account20)
}

fn hash(top: &[Field<'_>], f: F) -> Option<[u8; 32]> {
    value(top, f)?.try_into().ok()
}

/// The transaction's Sequence, or its ticket's (`getSeqProxy().value()`).
fn sequence(top: &[Field<'_>]) -> u32 {
    number(top, SEQUENCE).filter(|s| *s != 0).or_else(|| number(top, TICKET_SEQUENCE)).unwrap_or(0)
}

/// `keylet::…`: the entry's space and what names it.
fn index(space: u8, parts: &[&[u8]]) -> [u8; 32] {
    xrpl_core::crypto::signing::sha512_half(&[&[&[0x00, space][..]], parts].concat().concat())
}

/// `badCurrency()`: the letters XRP as an issued currency's code.
pub(crate) fn is_bad_currency(asset: &HeldAsset) -> bool {
    let mut bad = [0u8; 20];
    bad[12..15].copy_from_slice(b"XRP");
    matches!(asset, HeldAsset::Iou { currency, .. } if *currency == bad)
}

/// The drops the transaction's account has left once the fee is paid, unless a delegate or a sponsor pays it.
fn after_fee(top: &[Field<'_>], balance: u64) -> u64 {
    let sponsor_pays = number(top, SPONSOR_FLAGS).unwrap_or(0) & SPF_SPONSOR_FEE != 0;
    if sponsor_pays || value(top, DELEGATE).is_some() {
        return balance;
    }
    balance.saturating_sub(value(top, FEE).and_then(xrp_drops).unwrap_or(0))
}

/// Whether the engine has the type's own rules.
pub(crate) fn has(tt: u16) -> bool {
    applies() && matches!(tt, 103..=108 | 200 | 202..=210 | 218..=240 | 243..=252)
}

/// `checkExtraFeatures`: what the type needs beside its own amendment.
pub(crate) fn needs(top: &[Field<'_>], tt: u16) -> &'static [&'static str] {
    match tt {
        _ if !has(tt) => &[],
        // A currency bound to a token, and the one turned into the other.
        202 | 203 if value(top, tokens::ISSUANCE_ID).is_some() => &["MPTokensV1"],
        205 => &["MPTokensV1"],
        231 if value(top, perps::DOMAIN_ID).is_some() => &["PermissionedDomains"],
        223 => &["fixCleanup3_2_0", "fixTokenEscrowV1"],
        _ => &[],
    }
}

/// What a rule answers when a helper needs rules or a time that are not known here.
const NOT_KNOWN: Outcome = Unknown("the amendments are not known here");
const NO_TIME: Outcome = Unknown("the parent close time is not known here");

/// `invalidMPTAmountInTx`: an MPT in a field whose template does not say that it may hold one. Of these types' fields,
/// five do not.
pub(crate) fn mpt_where_none_may_be(top: &[Field<'_>]) -> bool {
    let none: &[F] = match tx_type(top) {
        Some(250) => &[ASSET, ASSET2],
        Some(251) => &[options::STRIKE_PRICE, ASSET, options::PREMIUM],
        _ => return false,
    };
    let mpt = |f: &F| {
        let v = value(top, *f)?;
        if f.0 == 6 { amount(v).map(|a| a.asset) } else { asset(v) }
    };
    applies() && none.iter().any(|f| matches!(mpt(f), Some(HeldAsset::Mpt(_))))
}

/// The type's `preflight`: the code that refuses it.
pub(crate) fn preflight(top: &[Field<'_>], tt: u16) -> Result<(), &'static str> {
    match tt {
        _ if !has(tt) => Ok(()),
        103..=108 => contracts::preflight(top, tt),
        200 => accounts::beneficiary_preflight(top),
        202..=205 => tokens::preflight(top, tt),
        206 => repo::preflight(top),
        218..=222 => coupons::preflight(top, tt),
        223 => accounts::clawback_preflight(top),
        224..=226 => subscription::preflight(top, tt),
        227..=230 => pools::preflight(top, tt),
        231..=240 => perps::preflight(top, tt),
        243 => loans::preflight(top),
        244..=249 => managers::preflight(top, tt),
        250..=252 => options::preflight(top, tt),
        _ => Ok(()),
    }
}

fn judge(top: &[Field<'_>], tt: u16, state: State<'_>) -> Option<Outcome> {
    if !has(tt) {
        return None;
    }
    let account = who(top, ACCOUNT)?;
    let l = Ledger::new(state);
    match tt {
        103..=108 => Some(contracts::apply(top, tt, &account, &l)),
        200 => Some(accounts::beneficiary(top, &account, &l)),
        202..=205 => Some(tokens::apply(top, tt, &account, &l)),
        206..=210 => Some(repo::apply(top, tt, &account, &l)),
        218..=222 => Some(coupons::apply(top, tt, &account, &l)),
        223 => Some(accounts::clawback(top, &account, &l)),
        224..=226 => Some(subscription::apply(top, tt, &account, &l)),
        227..=230 => Some(pools::apply(top, tt, &account, &l)),
        231..=240 => Some(perps::apply(top, tt, &account, &l)),
        243 => Some(loans::apply(top, &account, &l)),
        244..=249 => Some(managers::apply(top, tt, &account, &l)),
        250..=252 => Some(options::apply(top, tt, &account, &l)),
        _ => None,
    }
}

/// The type's `preclaim` where it refuses the transaction, for good or for now.
pub(crate) fn refusal(top: &[Field<'_>], tt: u16, state: State<'_>) -> Result<(), Refusal> {
    match judge(top, tt, state) {
        Some(Code(code, why)) => match &code[..3] {
            "tem" | "tef" => Err(Refusal::Invalid(ter::reason_with(code, why))),
            "ter" | "tel" => Err(Refusal::Held(ter::reason_with(code, why))),
            _ => Ok(()),
        },
        _ => Ok(()),
    }
}

/// What xrpld will answer to a transaction of these types that nothing refuses.
pub(crate) fn predict(top: &[Field<'_>], tt: u16, state: State<'_>) -> Prediction {
    if has(tt) && super::preclaim::read_fees(state).is_none() {
        return Prediction::Unknown("no ledger state".into());
    }
    match judge(top, tt, state) {
        Some(Code(code, why)) => Prediction::Code(ter::reason_with(code, why)),
        Some(Unknown(why)) => Prediction::Unknown(why.into()),
        None => Prediction::None,
    }
}

/// The entries of its type a transaction writes, as far as its fields name them (for the in-flight record).
pub(crate) fn writes(top: &[Field<'_>], tt: u16, account: &[u8; 20]) -> Vec<[u8; 32]> {
    match tt {
        _ if !has(tt) => Vec::new(),
        103..=108 => contracts::writes(top).into_iter().collect(),
        200 => vec![accounts::beneficiary_key(account)],
        202..=205 => tokens::writes(top, account).into_iter().collect(),
        206..=210 => repo::writes(top, tt, account).into_iter().collect(),
        218..=222 => coupons::writes(top).into_iter().collect(),
        223 => hash(top, accounts::CHANNEL).into_iter().collect(),
        224..=226 => subscription::writes(top, tt, account).into_iter().collect(),
        227..=230 => pools::writes(top, tt),
        231..=240 => perps::writes(top, tt, account),
        244..=249 => managers::writes(top),
        250..=252 => options::writes(top, tt, account),
        _ => Vec::new(),
    }
}
