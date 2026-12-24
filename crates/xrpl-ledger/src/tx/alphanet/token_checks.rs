//! Checks for a token (MPT): `CheckCreate.cpp`, `CheckCash.cpp` with `MPTokensV2`. The check itself, its place in both owners'
//! directories and its end are `tx::check`'s, as for any other.

use super::*;
use crate::flow::payment_flow::{amount_from_json, delivered_json, flow};
use crate::flow::payment_sandbox::PaymentSandbox;
use crate::flow::steps::OfferCrossing;
use crate::flow::tokens as mpt;
use crate::flow::view::{AuthHandling, FreezeHandling, QUALITY_ONE};
use crate::tx::mpt::parse_mpt_amount;

type Id = [u8; 20];

/// Whether one of these amounts is of a token.
pub(crate) fn names_one(tx: &TxFields) -> bool {
    ["SendMax", "Amount", "DeliverMin"].iter().any(|f| tx.fields[*f].get("mpt_issuance_id").is_some())
}

fn ok(r: TxResult) -> Step {
    if r == TxResult::Success { Ok(()) } else { Err(r) }
}

/// Whether so much could go from one to the other: what `CheckCreate` asks of a token.
pub(crate) fn may_be_written(sb: &Sandbox, from: &Id, to: &Id, most: &Value) -> TxResult {
    let Some((id, _)) = parse_mpt_amount(most) else { return TxResult::Malformed };
    let all = holding::check_global_frozen(sb, &HeldAsset::Mpt(id));
    if all != TxResult::Success {
        return all;
    }
    if [from, to].iter().any(|who| id[4..] != who[..] && mpt::locked(sb, who, &id)) {
        return TxResult::Locked;
    }
    mpt::can_transfer(sb, &id, from, to)
}

/// The money of a check that is cashed.
pub(crate) fn cash(tx: &TxFields, sb: &mut Sandbox, from: &Id, check: &Value) -> TxResult {
    paid(tx, sb, from, check).err().unwrap_or(TxResult::Success)
}

fn paid(tx: &TxFields, sb: &mut Sandbox, from: &Id, check: &Value) -> Step {
    let to = tx.account;
    let least = tx.fields.get("DeliverMin");
    let asked = least.or(tx.fields.get("Amount")).ok_or(TxResult::Malformed)?;
    let (id, most) = parse_mpt_amount(&check["SendMax"]).ok_or(TxResult::Malformed)?;
    let (of, value) = parse_mpt_amount(asked).ok_or(TxResult::Malformed)?;
    no(of != id, TxResult::Malformed)?;
    no(value > most, TxResult::PathPartial)?;
    let has = mpt::funds(&PaymentSandbox::new(sb), from, &id, FreezeHandling::ZeroIfFrozen, AuthHandling::ZeroIfUnauthorized, false);
    no(i128::from(value) > has, TxResult::PathPartial)?;
    let mut issuer = [0; 20];
    issuer.copy_from_slice(&id[4..]);
    if issuer != to {
        no(!sb.exists(&keylet::account_root_key(&issuer)), TxResult::NoIssuer)?;
        ok(mpt::may_hold(sb, &id, &to, AuthType::WeakAuth))?;
        no(mpt::locked(sb, &to, &id), TxResult::Locked)?;
        ok(mpt::can_transfer(sb, &id, from, &to))?;
    }
    if *from == to {
        return Ok(());
    }
    // As much as goes: what the check allows, less the fee between two holders.
    let mut goes = value;
    if least.is_some() {
        goes = most;
        if *from != issuer && to != issuer {
            goes = mpt::try_ratio(i128::from(most), QUALITY_ONE, mpt::fee_rate(sb, &id), false).unwrap_or(0) as u64;
        }
    }
    if to != issuer && !sb.exists(&keylet::mptoken_key(&keylet::mpt_issuance_key(&id), &to)) {
        let had = json_at(sb, &keylet::account_root_key(&to)).and_then(|a| a["Balance"].as_str()?.parse::<u64>().ok()).unwrap_or(0) + tx.account_fee();
        let count = crate::flow::view::owner_counts(sb, &to).count();
        no(had < fees::account_reserve(sb, u64::from(count) + 1), TxResult::InsufficientReserve)?;
        ok(mpt::make_place_in(sb, &id, &to))?;
    }
    let mut amount = asked.clone();
    amount["value"] = json!(goes.to_string());
    let (amount, most) = amount_from_json(&amount).zip(amount_from_json(&check["SendMax"])).ok_or(TxResult::Malformed)?;
    let r = flow(&mut PaymentSandbox::new(sb), &amount, *from, to, &[], true, least.is_some(), true, OfferCrossing::No, None, Some(&most), None);
    ok(r.ter)?;
    no(least.is_some() && r.out.mpt() < i128::from(value), TxResult::PathPartial)?;
    crate::tx::deliver(delivered_json(asked, &r.out));
    Ok(())
}
