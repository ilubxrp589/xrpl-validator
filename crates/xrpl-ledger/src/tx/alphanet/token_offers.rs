//! Offers with a token (MPT) on one side or on both: `OfferCreate.cpp` with `MPTokensV2`. Offers between XRP and issued currencies
//! are `tx::offer`'s; the crossing itself, `flow::offer_cross`, is the same for both.

use super::*;
use crate::flow::amounts::{EitherAmount, Unit};
use crate::flow::offer_cross::{flow_cross, CrossResult};
use crate::flow::payment_flow::{amount_from_json, delivered_json, StAmountJson};
use crate::flow::tokens as mpt;
use crate::flow::view::{asset_rate, book_base, QUALITY_ONE};
use crate::tx::offer::{self, Leg};

const PASSIVE: u64 = 0x0001_0000;
const IMMEDIATE: u64 = 0x0002_0000;
const FILL_OR_KILL: u64 = 0x0004_0000;
const SELL: u64 = 0x0008_0000;
const HYBRID: u64 = 0x0010_0000;
const ALL_OR_NONE: u64 = 0x0020_0000;
const POST_ONLY: u64 = 0x0040_0000;

/// Whether an offer names a token.
pub(crate) fn names_one(tx: &TxFields) -> bool {
    ["TakerPays", "TakerGets"].iter().any(|f| tx.fields[*f].get("mpt_issuance_id").is_some())
}

fn read(tx: &TxFields, f: &str) -> Said<StAmountJson> {
    amount_from_json(&tx.fields[f]).ok_or(TxResult::BadAmount)
}

pub(crate) fn preflight(tx: &TxFields) -> TxResult {
    let flags = tx.fields["Flags"].as_u64().unwrap_or(0);
    let both = |a: u64, b: u64| flags & a != 0 && flags & b != 0;
    if tx.fee_missing() {
        return TxResult::BadFee;
    }
    if (flags & HYBRID != 0 && tx.fields.get("DomainID").is_none())
        || both(IMMEDIATE, FILL_OR_KILL)
        || both(ALL_OR_NONE, IMMEDIATE | FILL_OR_KILL)
        || both(POST_ONLY, IMMEDIATE | FILL_OR_KILL | SELL)
    {
        return TxResult::InvalidFlag;
    }
    let (Ok(pays), Ok(gets)) = (read(tx, "TakerPays"), read(tx, "TakerGets")) else { return TxResult::BadAmount };
    if pays.amount.signum() <= 0 || gets.amount.signum() <= 0 {
        return TxResult::Malformed;
    }
    if tx.fields.get("MinQuantity").is_some() {
        let fits = |m: StAmountJson| m.asset == gets.asset && m.amount.signum() > 0 && !m.amount.gt(&gets.amount);
        if flags & ALL_OR_NONE != 0 || !read(tx, "MinQuantity").is_ok_and(fits) {
            return TxResult::Malformed;
        }
    }
    if pays.asset == gets.asset { TxResult::Redundant } else { TxResult::Success }
}

pub(crate) fn preclaim(tx: &TxFields, sb: &Sandbox) -> TxResult {
    may_be_placed(tx, sb).err().unwrap_or(TxResult::Success)
}

fn ok(r: TxResult) -> Step {
    if r == TxResult::Success { Ok(()) } else { Err(r) }
}

fn may_be_placed(tx: &TxFields, sb: &Sandbox) -> Step {
    let (pays, gets) = (read(tx, "TakerPays")?, read(tx, "TakerGets")?);
    if !sb.exists(&keylet::account_root_key(&tx.account)) {
        return Err(TxResult::NoAccount);
    }
    for a in [&pays, &gets] {
        ok(holding::check_global_frozen(sb, &a.asset.held()))?;
    }
    let has = match gets.asset.token_id() {
        // An issuer's own tokens need not be there yet.
        Some(_) if gets.asset.issuer == Some(tx.account) => true,
        Some(id) => crate::tx::mpt::account_holds(sb, &id, &tx.account, true, true) > 0,
        None => offer::available(sb, &tx.account, &leg(&gets)).0 != 0,
    };
    if !has {
        return Err(TxResult::UnfundedOffer);
    }
    if let Some(e) = tx.fields["Expiration"].as_u64() {
        if u64::from(sb.base().header.close_time) >= e {
            return Err(TxResult::Expired);
        }
    }
    if let Some(id) = pays.asset.token_id() {
        let issuer = pays.asset.issuer.unwrap_or([0; 20]);
        if !sb.exists(&keylet::account_root_key(&issuer)) {
            return Err(TxResult::NoIssuer);
        }
        if issuer != tx.account {
            ok(mpt::may_hold(sb, &id, &tx.account, AuthType::WeakAuth))?;
            if mpt::locked(sb, &tx.account, &id) {
                return Err(TxResult::Locked);
            }
        }
    } else {
        ok(offer::accepts(sb, &tx.account, &leg(&pays)))?;
    }
    ok(offer::in_domain(tx, sb))?;
    for a in [&pays, &gets] {
        ok(mpt::can_trade(sb, &a.asset.held()))?;
    }
    Ok(())
}

fn leg(a: &StAmountJson) -> Leg {
    Leg { xrp: a.asset.unit() != Unit::Iou, cur: a.asset.currency, issuer: a.asset.issuer.unwrap_or([0; 20]) }
}

/// `doApply`, `applyGuts`.
pub(crate) fn do_apply(tx: &TxFields, sb: &mut Sandbox) -> TxResult {
    place(tx, sb).err().unwrap_or(TxResult::Success)
}

fn place(tx: &TxFields, sb: &mut Sandbox) -> Step {
    const DONE: Step = Ok(());
    ok(offer::verified_domain(tx, sb))?;
    let flags = tx.fields["Flags"].as_u64().unwrap_or(0);
    let had = json_at(sb, &keylet::account_root_key(&tx.account)).and_then(|a| a["Balance"].as_str()?.parse::<u64>().ok()).unwrap_or(0);
    let had = had + tx.account_fee();
    let (mut pays, mut gets) = (read(tx, "TakerPays")?, read(tx, "TakerGets")?);
    let mut price = EitherAmount::rate(pays.amount, gets.amount).unwrap_or(0);
    let before = sb.snapshot();
    if let Some(n) = tx.fields["OfferSequence"].as_u64() {
        let key = keylet::offer_key(&tx.account, n as u32);
        if let Some(old) = json_at(sb, &key) {
            offer::delete_maker_offer(sb, &key, &old, &tx.account);
        }
    }
    // The issuers' tick size: the price rounded, and the side that is not held worked out again; a token's never is.
    let tick = offer::tick_size_for(sb, &leg(&pays), &leg(&gets));
    if tick < 16 && price != 0 {
        let rate = crate::flow::quality_function::Quality(offer::quality_round_up(price, tick)).rate();
        let again = |to: &StAmountJson, n: Said<Number>| mpt::into_unit(to.asset.unit(), n?, Rounding::ToNearest).map_err(|_| TxResult::TefException);
        if flags & SELL != 0 {
            if pays.asset.mpt.is_none() {
                pays.amount = again(&pays, NEAR.mul(gets.amount.number(), rate))?;
            }
        } else if gets.asset.mpt.is_none() {
            gets.amount = again(&gets, NEAR.div(pays.amount.number(), rate))?;
        }
        if pays.amount.is_zero() || gets.amount.is_zero() {
            return DONE;
        }
        price = EitherAmount::rate(pays.amount, gets.amount).unwrap_or(0);
    }
    let domain = offer::tx_domain(tx);
    let uncrossed = sb.snapshot();
    let mut r = flow_cross(sb, &tx.account, gets.asset, gets.amount, pays.asset, pays.amount, flags, domain);
    // What the crossing found dead is gone whatever becomes of the offer.
    let killed = |sb: &mut Sandbox, r: &CrossResult| {
        sb.restore_snapshot(before.clone());
        for key in &r.removed {
            let Some(old) = json_at(sb, key) else { continue };
            let Some(owner) = old["Account"].as_str().and_then(decode20) else { continue };
            offer::delete_maker_offer(sb, key, &old, &owner);
        }
        Err(TxResult::Killed)
    };
    if matches!(r.ter, TxResult::TecInternal | TxResult::UnfundedOffer) {
        return Err(r.ter);
    }
    let partly = (r.after_in != gets.amount || r.after_out != pays.amount) && r.after_in.signum() > 0 && r.after_out.signum() > 0;
    if partly && tx.fields.get("MinQuantity").is_some() && r.ter == TxResult::Success {
        // Less than its own least would have changed hands: it rests whole.
        if gets.amount.sub(r.after_in).lt(&read(tx, "MinQuantity")?.amount) {
            sb.restore_snapshot(uncrossed);
            (r.after_in, r.after_out) = (gets.amount, pays.amount);
        }
    }
    let crossed = r.after_in != gets.amount || r.after_out != pays.amount;
    if flags & POST_ONLY != 0 && crossed {
        return Err(TxResult::Own("tecWOULD_CROSS"));
    }
    if r.after_in.is_zero() || r.after_out.is_zero() {
        return DONE;
    }
    (pays.amount, gets.amount) = (r.after_out, r.after_in);
    if flags & FILL_OR_KILL != 0 {
        return killed(sb, &r);
    }
    // One whose price is no price, or that would ask for more of a token than there can be, does not rest.
    let fee = pays.asset.token_id().map_or(QUALITY_ONE, |_| asset_rate(sb, &pays.asset));
    let too_much = fee != QUALITY_ONE && mpt::try_ratio(pays.amount.mpt(), fee, QUALITY_ONE, true).is_none();
    if flags & IMMEDIATE != 0 || price == 0 || too_much {
        return if crossed { DONE } else { killed(sb, &r) };
    }
    if had < reserve(sb, &tx.account, 1) {
        return if crossed { DONE } else { Err(TxResult::InsufReserveOffer) };
    }
    rest(tx, sb, &pays, &gets, price, flags, domain)
}

/// The offer in its owner's directory and in its book.
fn rest(tx: &TxFields, sb: &mut Sandbox, pays: &StAmountJson, gets: &StAmountJson, price: u64, flags: u64, domain: Option<Hash256>) -> Step {
    let n = if tx.uses_ticket() { tx.ticket_seq.unwrap_or(0) } else { tx.sequence };
    let key = keylet::offer_key(&tx.account, n);
    let node = owner_dir_insert(sb, &tx.account, &key);
    owner_count_add(sb, &tx.account, 1);
    let filed = |sb: &mut Sandbox, domain: Option<Hash256>| {
        let dir = keylet::book_dir_key(&book_base(&pays.asset, &gets.asset, domain.as_ref()), price);
        let mut book = json!({"ExchangeRate": format!("{price:016x}")});
        for (side, a) in [("TakerPays", &pays.asset), ("TakerGets", &gets.asset)] {
            match a.token_id() {
                Some(id) => book[format!("{side}MPT")] = json!(hex::encode_upper(id)),
                None => {
                    book[format!("{side}Currency")] = json!(hex::encode(a.currency));
                    book[format!("{side}Issuer")] = json!(hex::encode(a.issuer.unwrap_or([0; 20])));
                }
            }
        }
        if let Some(d) = domain {
            book["DomainID"] = json!(hex::encode_upper(d.0));
        }
        let page = crate::ledger::directory::dir_insert_with(sb, &dir, None, &key, Some(&book), true);
        (hex::encode_upper(dir.0), format!("{page:x}"))
    };
    let (dir, page) = filed(sb, domain);
    let kept = [(PASSIVE, 0x0001_0000), (SELL, 0x0002_0000), (ALL_OR_NONE, 0x0008_0000)];
    let mut entry = json!({
        "LedgerEntryType": "Offer",
        "Account": hex::encode(tx.account),
        "Sequence": n,
        "BookDirectory": dir,
        "BookNode": page,
        "TakerPays": delivered_json(&tx.fields["TakerPays"], &pays.amount),
        "TakerGets": delivered_json(&tx.fields["TakerGets"], &gets.amount),
        "OwnerNode": format!("{node:x}"),
        "Flags": kept.iter().filter(|(f, _)| flags & f != 0).map(|(_, f)| f).sum::<u64>(),
    });
    for f in ["Expiration", "MinQuantity"] {
        if let Some(v) = tx.fields.get(f) {
            entry[f] = v.clone();
        }
    }
    if let Some(d) = domain {
        entry["DomainID"] = json!(hex::encode_upper(d.0));
        if flags & HYBRID != 0 {
            let (dir, page) = filed(sb, None);
            entry["AdditionalBooks"] = json!([{"Book": {"BookDirectory": dir, "BookNode": page}}]);
            entry["Flags"] = json!(entry["Flags"].as_u64().unwrap_or(0) | 0x0004_0000);
        }
    }
    put_json(sb, key, &entry);
    Ok(())
}

#[cfg(test)]
mod tests {
    use crate::ledger::invariants::testkit::{put, state_with, tx};
    use crate::ledger::keylet;
    use crate::ledger::sandbox::Sandbox;
    use crate::ledger::transactor::TxResult;
    use serde_json::json;

    /// Finding 511: under `MPTokensV2` no offer rests whose price cannot be written, with a token in it or not: 1e-81 dollars asked for 40 XRP.
    /// Nor does the issuer's tick size round such a price. Without the amendment it rests at the book's own page, and a tick size ends it.
    #[test]
    fn an_offer_whose_price_is_none_does_not_rest() {
        const A: [u8; 20] = [0xA1; 20];
        const GW: [u8; 20] = [0xC3; 20];
        let said = |rules: &[&str], tick: Option<u8>| {
            let mut state = state_with(rules);
            for id in [A, GW] {
                let mut root = json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode(id), "Balance": "1000000000", "Sequence": 5, "OwnerCount": 0, "Flags": 0});
                if let Some(t) = tick.filter(|_| id == GW) {
                    root["TickSize"] = json!(t);
                }
                put(&mut state, keylet::account_root_key(&id), &root);
            }
            let offer = tx(json!({"TransactionType": "OfferCreate", "Account": hex::encode(A), "Fee": "10", "Sequence": 5, "TakerGets": "40000000",
                "TakerPays": {"currency": "USD", "issuer": hex::encode(GW), "value": "1e-81"}}));
            let mut sb = Sandbox::new(&state);
            let (r, _) = crate::tx::dispatch::apply_on_sandbox(&offer, &mut sb);
            (r, sb.exists(&keylet::offer_key(&A, 5)))
        };
        assert_eq!(said(&["MPTokensV2"], None), (TxResult::Killed, false));
        assert_eq!(said(&["MPTokensV2"], Some(5)), (TxResult::Killed, false));
        assert_eq!(said(&[], None), (TxResult::Success, true));
        assert_eq!(said(&[], Some(5)), (TxResult::TefException, false));
    }
}
