//! An account's firewall (amendments `Firewall`, `FirewallLimits`): who may be paid without its counterparty's word
//! (`FirewallSet.cpp`, `FirewallDelete.cpp`, `WithdrawPreauth.cpp`), how much of an asset may leave it in a period
//! (`FirewallLimitSet.cpp`, `FirewallLimitHelpers.cpp`), what each of its transactions is charged for (`chargeFirewallLimits`) and
//! which are refused (`checkFirewall`, here for a Batch's inner ones; a transaction by itself is the mempool's to refuse, and so is
//! a counterparty's signature).

use super::*;
use crate::ledger::invariants::{Change, Ctx, Invariant};

const WALL: &str = "Firewall";
const PREAUTH: &str = "WithdrawPreauth";
const LIMITED: &str = "tefFIREWALL_LIMIT";
const BLOCKED: &str = "tefFIREWALL_BLOCK";
type Id = [u8; 20];

fn key(owner: &Id) -> Hash256 {
    index(b'U', &[owner])
}

fn preauth_key(from: &Id, to: &Id, tag: u32) -> Hash256 {
    index(b'W', &[from, to, &tag.to_be_bytes()])
}

fn tag(v: &Value) -> u32 {
    u32_of(v, "DestinationTag").unwrap_or(0)
}

fn refuses_unlisted(wall: &Value) -> bool {
    u32_of(wall, "UnlistedAssets") == Some(1)
}

// ---- FirewallSet, FirewallDelete, WithdrawPreauth -------------------------------------------------------------------

pub(super) fn set_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let f = &tx.fields;
    let there = |name: &str| account(f, name).is_some_and(|id| root(sb, &id).is_some());
    if !has(f, "FirewallID") {
        no(read(sb, &key(&tx.account), WALL).is_some(), TxResult::Duplicate)?;
        return no(!there("Counterparty") || !there("Backup"), TxResult::NoDst);
    }
    let wall = named(f, sb)?;
    no(account(&wall, "Owner") != Some(tx.account), TxResult::NoPermission)?;
    if has(f, "Counterparty") {
        no(account(&wall, "Counterparty") == account(f, "Counterparty"), TxResult::Duplicate)?;
        no(!there("Counterparty"), TxResult::NoDst)?;
    }
    Ok(())
}

/// The firewall a transaction names.
fn named(f: &Value, sb: &Sandbox) -> Said<Value> {
    hash(f, "FirewallID").and_then(|k| read(sb, &k, WALL)).ok_or(TxResult::NoTarget)
}

pub(super) fn set(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let no_cap = f["MaxFee"].as_str().is_none_or(|c| c == "0");
    if has(f, "FirewallID") {
        let mut wall = named(f, sb)?;
        if let Some(who) = account(f, "Counterparty") {
            wall["Counterparty"] = json!(hex::encode(who));
        }
        let drop = |wall: &mut Value, name: &str| drop(wall.as_object_mut().map(|o| o.remove(name)));
        match has(f, "MaxFee") {
            true if no_cap => drop(&mut wall, "MaxFee"),
            true => wall["MaxFee"] = f["MaxFee"].clone(),
            false => {}
        }
        match u32_of(f, "UnlistedAssets") {
            Some(1) => wall["UnlistedAssets"] = json!(1),
            Some(_) => drop(&mut wall, "UnlistedAssets"),
            None => {}
        }
        put_json(sb, hash(f, "FirewallID").ok_or(TxResult::TefInternal)?, &wall);
        return Ok(());
    }
    let me = tx.account;
    sponsor::affords(sb, tx, 2, TxResult::InsufficientReserve)?;
    let (other, backup) = account(f, "Counterparty").zip(account(f, "Backup")).ok_or(TxResult::Malformed)?;
    let k = key(&me);
    let mut wall = json!({"LedgerEntryType": WALL, "Flags": 0, "Owner": hex::encode(me), "Counterparty": hex::encode(other), "Backup": hex::encode(backup)});
    if has(f, "DestinationTag") {
        wall["DestinationTag"] = f["DestinationTag"].clone();
    }
    if !no_cap {
        wall["MaxFee"] = f["MaxFee"].clone();
    }
    if refuses_unlisted(f) {
        wall["UnlistedAssets"] = json!(1);
    }
    wall["OwnerNode"] = listed(sb, &me, &k);
    put_json(sb, k, &wall);
    owner_count_add(sb, &me, 1);
    let_out(sb, &me, &backup, tag(f));
    Ok(())
}

/// A destination the account may pay by itself from now on.
fn let_out(sb: &mut Sandbox, me: &Id, to: &Id, tag: u32) {
    let k = preauth_key(me, to, tag);
    let page = listed(sb, me, &k);
    put_json(sb, k, &json!({"LedgerEntryType": PREAUTH, "Flags": 0, "Account": hex::encode(me), "Authorize": hex::encode(to), "DestinationTag": tag, "OwnerNode": page}));
    owner_count_add(sb, me, 1);
}

fn kept_in(sb: &mut Sandbox, k: &Hash256) -> Step {
    let e = read(sb, k, PREAUTH).ok_or(TxResult::NoEntry)?;
    let me = account(&e, "Account").ok_or(TxResult::TefInternal)?;
    crate::ledger::directory::owner_dir_remove(sb, &me, k, page(&e, "OwnerNode"), false);
    sponsor::gone(sb, &me, &e, 1);
    sb.delete(*k);
    Ok(())
}

pub(super) fn delete_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let wall = named(&tx.fields, sb)?;
    no(account(&wall, "Owner") != Some(tx.account), TxResult::NoPermission)?;
    no(u32_of(&wall, "LimitCount").unwrap_or(0) > 0, TxResult::HasObligations)
}

pub(super) fn delete(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let wall = named(&tx.fields, sb)?;
    let k = hash(&tx.fields, "FirewallID").ok_or(TxResult::TefInternal)?;
    for at in crate::ledger::directory::dir_items(sb, &keylet::owner_dir_key(&tx.account)) {
        if read(sb, &at, PREAUTH).is_some() {
            kept_in(sb, &at)?;
        }
    }
    crate::ledger::directory::owner_dir_remove(sb, &tx.account, &k, page(&wall, "OwnerNode"), false);
    sponsor::gone(sb, &tx.account, &wall, 1);
    sb.delete(k);
    Ok(())
}

pub(super) fn preauth_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let f = &tx.fields;
    let there = |who: &Id| read(sb, &preauth_key(&tx.account, who, tag(f)), PREAUTH).is_some();
    let gone = account(f, "Unauthorize");
    if let Some(to) = account(f, "Authorize") {
        no(root(sb, &to).is_none(), TxResult::NoTarget)?;
        no(there(&to), TxResult::Duplicate)?;
    } else {
        no(!there(&gone.ok_or(TxResult::Malformed)?), TxResult::NoEntry)?;
    }
    let wall = read(sb, &key(&tx.account), WALL).ok_or(TxResult::NoTarget)?;
    no(hash(f, "FirewallID") != Some(key(&tx.account)), TxResult::NoPermission)?;
    // The backup stays.
    no(gone.is_some() && gone == account(&wall, "Backup") && tag(f) == tag(&wall), TxResult::NoPermission)
}

pub(super) fn preauth(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let Some(to) = account(f, "Authorize") else {
        let from = account(f, "Unauthorize").ok_or(TxResult::Malformed)?;
        return kept_in(sb, &preauth_key(&tx.account, &from, tag(f)));
    };
    sponsor::affords(sb, tx, 1, TxResult::InsufficientReserve)?;
    let_out(sb, &tx.account, &to, tag(f));
    Ok(())
}

// ---- the limits -----------------------------------------------------------------------------------------------------

/// Where the account's limit on an asset is: its root, its side of the trust line, its place for the token. None: it issues it.
fn place(owner: &Id, asset: &HeldAsset) -> Option<(Hash256, &'static str)> {
    if *asset != HeldAsset::Xrp && issuer(asset) == *owner {
        return None;
    }
    Some(match asset {
        HeldAsset::Xrp => (keylet::account_root_key(owner), "FirewallLimit"),
        HeldAsset::Iou { currency, issuer } => (keylet::ripple_state_key(owner, issuer, currency), if owner < issuer { "LowFirewallLimit" } else { "HighFirewallLimit" }),
        HeldAsset::Mpt(id) => (keylet::mptoken_key(&keylet::mpt_issuance_key(id), owner), "FirewallLimit"),
    })
}

/// `firewallLimitPeriod`: what the period that `at` falls in has spent, and when it began.
fn period(limit: &Value, at: u32) -> Said<(Amount, u32)> {
    let spent = amount(limit, "Spent").ok_or(TxResult::TefInternal)?;
    let (start, long) = (u64::from(u32_of(limit, "StartDate").unwrap_or(0)), u64::from(u32_of(limit, "Period").unwrap_or(0)));
    let at = u64::from(at);
    if long == 0 || at < start + long {
        return Ok((spent, start as u32));
    }
    Ok((Amount::zero(spent.asset), (start + long * ((at - start) / long)) as u32))
}

fn asset(f: &Value) -> Option<HeldAsset> {
    crate::tx::mpt::parse_asset(f.get("Asset")?)
}

const LIMIT_DELETE: u32 = 1;

pub(super) fn limit_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    const RESERVE: [u32; 2] = [0x0001_0000, 0x0002_0000];
    no(!enabled(sb, WALL), TxResult::Disabled)?;
    no(read(sb, &key(&tx.account), WALL).is_none(), TxResult::NoTarget)?;
    let asset = asset(&tx.fields).ok_or(TxResult::Malformed)?;
    let (at, field) = place(&tx.account, &asset).ok_or(TxResult::TefInternal)?;
    let held = json_at(sb, &at);
    if let HeldAsset::Iou { issuer, .. } = &asset {
        let own = RESERVE[usize::from(field == "HighFirewallLimit")];
        no(held.as_ref().is_none_or(|l| flags(l) & own == 0), TxResult::NoLine)?;
        no(root(sb, issuer).is_some_and(|r| crate::tx::misc::is_pseudo_root(&r)), TxResult::NoPermission)?;
    }
    let held = held.ok_or(TxResult::ObjectNotFound)?;
    no(flags(&tx.fields) & LIMIT_DELETE != 0 && !has(&held, field), TxResult::NoEntry)
}

pub(super) fn limit(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let asset = asset(f).ok_or(TxResult::Malformed)?;
    let (at, field) = place(&tx.account, &asset).ok_or(TxResult::TefInternal)?;
    let mut held = json_at(sb, &at).ok_or(TxResult::TefInternal)?;
    let mut wall = read(sb, &key(&tx.account), WALL).ok_or(TxResult::TefInternal)?;
    let limits = i64::from(u32_of(&wall, "LimitCount").unwrap_or(0));
    let now = now(sb);
    let more = if flags(f) & LIMIT_DELETE != 0 {
        held.as_object_mut().map(|o| o.remove(field));
        -1
    } else if has(&held, field) {
        let (spent, start) = period(&held[field], now)?;
        held[field] = json!({"LimitAmount": f["LimitAmount"], "Period": f["Period"], "Spent": spent.to_json(), "StartDate": start});
        0
    } else {
        held[field] = json!({"LimitAmount": f["LimitAmount"], "Period": f["Period"], "Spent": Amount::zero(asset).to_json(), "StartDate": now});
        1
    };
    put_json(sb, at, &held);
    if more != 0 {
        sponsor::set_count(&mut wall, "LimitCount", limits + more);
        put_json(sb, key(&tx.account), &wall);
    }
    Ok(())
}

/// Whether the account's side of the line carries a limit: only `FirewallLimitSet` takes it away, and the line stays.
pub(crate) fn on_line(line: &Value, high: bool) -> bool {
    has(line, if high { "HighFirewallLimit" } else { "LowFirewallLimit" })
}

// ---- what a transaction lets out ------------------------------------------------------------------------------------

/// An entry a transaction changed, as it was and as it is.
type Moved = (Option<Value>, Option<Value>);

/// `heldOn`: what the account has of the asset on the entry; what it owes of its own is less than nothing.
fn held_on(e: Option<&Value>, who: &Id, asset: &HeldAsset) -> Number {
    let Some(e) = e else { return ZERO };
    let is = |f: &str| account(e, f) == Some(*who);
    match (e["LedgerEntryType"].as_str(), asset) {
        (Some("AccountRoot"), HeldAsset::Xrp) if is("Account") => amount(e, "Balance").map_or(ZERO, |a| a.number()),
        (Some("MPToken"), HeldAsset::Mpt(id)) if is("Account") && e["MPTokenIssuanceID"].as_str().is_some_and(|i| i.eq_ignore_ascii_case(&hex::encode(id))) => {
            int(dec_field(e, "MPTAmount") as i64)
        }
        (Some("RippleState"), HeldAsset::Iou { currency, issuer }) => {
            let side = |f: &str| crate::tx::offer::amount_issuer20(&e[f]);
            let (Some(low), Some(high), Some(on)) = (side("LowLimit"), side("HighLimit"), amount(e, "Balance")) else { return ZERO };
            if !matches!(on.asset, HeldAsset::Iou { currency: c, .. } if c == *currency) || (*who != low && *who != high) {
                return ZERO;
            }
            let peer = if *who == low { high } else { low };
            let own = if *who == low { on.number() } else { on.negated().number() };
            if *issuer == peer {
                most(own, ZERO)
            } else if issuer == who {
                least(own, ZERO)
            } else {
                ZERO
            }
        }
        _ => ZERO,
    }
}

/// How much more of the asset the account has than before.
fn gained(moved: &[Moved], who: &Id, asset: &HeldAsset) -> Said<Number> {
    moved.iter().try_fold(ZERO, |sum, (was, is)| NEAR.add(sum, NEAR.sub(held_on(is.as_ref(), who, asset), held_on(was.as_ref(), who, asset))?))
}

/// `firewallCommitment`: what a transaction promises that leaves later, a check's and a buy offer's.
fn promised(tx: &TxFields) -> Option<Amount> {
    let a = match tx.tx_type.as_str() {
        "CheckCreate" => amount(&tx.fields, "SendMax"),
        "NFTokenCreateOffer" if flags(&tx.fields) & 1 == 0 => amount(&tx.fields, "Amount"),
        _ => None,
    };
    a.filter(|a| !a.is_zero() && !a.negative)
}

/// `firewallChargedAssets`.
fn assets(moved: &[Moved], tx: &TxFields, owner: &Id) -> Vec<HeldAsset> {
    let mut all: Vec<HeldAsset> = Vec::new();
    for (was, is) in moved {
        let Some(e) = was.as_ref().or(is.as_ref()) else { continue };
        let of = match e["LedgerEntryType"].as_str() {
            Some("AccountRoot") => vec![HeldAsset::Xrp],
            Some("MPToken") => crate::tx::mpt::parse_asset(&json!({"mpt_issuance_id": e["MPTokenIssuanceID"]})).into_iter().collect(),
            Some("RippleState") => {
                let side = |f: &str| crate::tx::offer::amount_issuer20(&e[f]);
                let currency = crate::tx::offer::amount_currency20(&e["Balance"]);
                let (Some(low), Some(high), Some(currency)) = (side("LowLimit"), side("HighLimit"), currency) else { continue };
                if *owner != low && *owner != high {
                    continue;
                }
                let peer = if *owner == low { high } else { low };
                [peer, *owner].map(|issuer| HeldAsset::Iou { currency, issuer }).to_vec()
            }
            _ => continue,
        };
        for a in of {
            if held_on(was.as_ref(), owner, &a) != held_on(is.as_ref(), owner, &a) && !all.contains(&a) {
                all.push(a);
            }
        }
    }
    if let Some(a) = promised(tx).filter(|a| !all.contains(&a.asset)) {
        all.push(a.asset);
    }
    all
}

/// `firewallCharge`: what left the account of an asset, the fee and what its backup got aside, and what is promised.
fn charge_of(moved: &[Moved], tx: &TxFields, owner: &Id, backup: &Id, asset: &HeldAsset, fee: u64) -> Said<Number> {
    let mut out = NEAR.sub(ZERO, gained(moved, owner, asset)?)?;
    let payer = sponsor::of(tx, sponsor::PAYS_FEE).or(tx.delegate()).unwrap_or(tx.account);
    if *asset == HeldAsset::Xrp && payer == *owner {
        out = NEAR.sub(out, int(fee as i64))?;
    }
    if let Some(a) = promised(tx).filter(|a| a.asset == *asset) {
        out = NEAR.add(out, a.number())?;
    }
    Ok(most(NEAR.sub(out, gained(moved, backup, asset)?)?, ZERO))
}

fn amount_of(asset: HeldAsset, n: Number) -> Said<Amount> {
    Amount::from_number(asset, n, Rounding::ToNearest).map_err(|_| TxResult::TefException)
}

/// `chargeFirewallLimits`, after a transaction of the account's that succeeded: what left it counts in its limits, and more than
/// they allow is refused, with all it did. `entry`: the ledger's entries as the transaction found them, over the sandbox's base.
pub(crate) fn charge(tx: &TxFields, sb: &mut Sandbox, entry: &std::collections::HashMap<Hash256, crate::ledger::sandbox::SandboxEntry>) -> Step {
    use crate::ledger::sandbox::SandboxEntry;
    const OVER: TxResult = TxResult::Own("tecFIREWALL_LIMIT");
    if !enabled(sb, "FirewallLimits") || tx.tx_type == "FirewallLimitSet" {
        return Ok(());
    }
    let owner = tx.account;
    let Some(wall) = read(sb, &key(&owner), WALL) else { return Ok(()) };
    let strict = refuses_unlisted(&wall);
    if !strict && u32_of(&wall, "LimitCount").unwrap_or(0) == 0 {
        return Ok(());
    }
    let parse = |b: &[u8]| serde_json::from_slice::<Value>(b).ok();
    let moved: Vec<Moved> = sb
        .modifications()
        .iter()
        .map(|(k, e)| {
            let is = match e {
                SandboxEntry::Created(b) | SandboxEntry::Modified(b) => parse(b),
                SandboxEntry::Deleted => None,
            };
            let was = match entry.get(k) {
                Some(SandboxEntry::Created(b) | SandboxEntry::Modified(b)) => parse(b),
                Some(SandboxEntry::Deleted) => None,
                None => sb.read_base(k).as_deref().and_then(parse),
            };
            (was, is)
        })
        .collect();
    let backup = account(&wall, "Backup").ok_or(TxResult::TefInternal)?;
    let now = now(sb);
    for a in assets(&moved, tx, &owner) {
        let out = charge_of(&moved, tx, &owner, &backup, &a, tx.fee)?;
        let limited = place(&owner, &a).and_then(|(at, field)| Some((at, field, json_at(sb, &at).filter(|e| has(e, field))?)));
        let Some((at, field, mut held)) = limited else {
            no(strict && ZERO < out, OVER)?;
            continue;
        };
        let (spent, start) = period(&held[field], now)?;
        let spent = NEAR.add(spent.number(), out)?;
        let most = amount(&held[field], "LimitAmount").ok_or(TxResult::TefInternal)?;
        no(ZERO < out && most.number() < spent, OVER)?;
        let spent = amount_of(a, spent)?.to_json();
        if held[field]["Spent"] != spent || held[field]["StartDate"] != json!(start) {
            held[field]["Spent"] = spent;
            held[field]["StartDate"] = json!(start);
            put_json(sb, at, &held);
        }
    }
    Ok(())
}

// ---- what a firewall refuses: a Batch's inner transactions ----------------------------------------------------------

/// `checkFirewall`, of a transaction inside a Batch, where no counterparty can sign.
pub(crate) fn lets(tx: &TxFields, sb: &Sandbox) -> Step {
    const NO: TxResult = TxResult::Own(BLOCKED);
    const FREE: [&str; 40] = [
        "EscrowFinish", "AccountSet", "EscrowCancel", "SetRegularKey", "OfferCancel", "TicketCreate", "SignerListSet", "PaymentChannelClaim", "CheckCash", "CheckCancel",
        "DepositPreauth", "TrustSet", "AccountDelete", "NFTokenBurn", "NFTokenCancelOffer", "Clawback", "AMMClawback", "DIDSet", "DIDDelete", "OracleDelete", "LedgerStateFix",
        "MPTokenIssuanceCreate", "MPTokenIssuanceDestroy", "MPTokenIssuanceSet", "MPTokenAuthorize", "CredentialCreate", "CredentialAccept", "CredentialDelete", "NFTokenModify",
        "PermissionedDomainSet", "PermissionedDomainDelete", "DelegateSet", "Batch", "ConfidentialMPTMergeInbox", "ConfidentialMPTClawback", "SponsorshipTransfer",
        "SponsorshipSet", "ConfidentialMPTMirrorUpdate", "ConfidentialMPTHolderKeyUpdate", "TransactionProposalCancel",
    ];
    const CHECKED: [&str; 7] = ["Payment", "EscrowCreate", "PaymentChannelCreate", "PaymentChannelFund", "CheckCreate", "NFTokenMint", "NFTokenCreateOffer"];
    if !enabled(sb, WALL) {
        return Ok(());
    }
    let Some(wall) = read(sb, &key(&tx.account), WALL) else { return Ok(()) };
    let (f, kind) = (&tx.fields, tx.tx_type.as_str());
    let checked = CHECKED.contains(&kind);
    no(!checked && !FREE.contains(&kind), NO)?;
    let out = |to: &Id, tag: u32| read(sb, &preauth_key(&tx.account, to, tag), PREAUTH).is_some();
    let channel = || hash(f, "Channel").and_then(|k| read(sb, &k, "PayChannel"));
    let channel_out = |c: &Value| account(c, "Destination").is_some_and(|to| out(&to, tag(c)));
    match kind {
        // The master key off, or rippling by default.
        "AccountSet" => no(matches!(u32_of(f, "SetFlag"), Some(4 | 8)), NO)?,
        "SetRegularKey" | "SignerListSet" => return Err(NO),
        "DelegateSet" if enabled(sb, "FirewallLimits") => {
            let listed = |v: &Value| -> Vec<Value> { v["Permissions"].as_array().into_iter().flatten().map(|p| p["Permission"]["PermissionValue"].clone()).collect() };
            let has_now = account(f, "Authorize").and_then(|to| json_at(sb, &keylet::delegate_key(&tx.account, &to))).map(|d| listed(&d)).unwrap_or_default();
            no(listed(f).iter().any(|p| !has_now.contains(p)), NO)?;
        }
        "TrustSet" => no(ripples(tx, sb), NO)?,
        "PaymentChannelClaim" if has(f, "Balance") => no(channel().is_some_and(|c| account(&c, "Account") == Some(tx.account) && !channel_out(&c)), NO)?,
        "PaymentChannelFund" => no(!channel().is_some_and(|c| channel_out(&c)), NO)?,
        "Payment" => {
            let crosses = amount(f, "SendMax").is_some_and(|m| Some(m.asset) != amount(f, "Amount").map(|a| a.asset));
            no(account(f, "Destination") == Some(tx.account) || has(f, "Paths") || crosses, NO)?;
        }
        _ => {}
    }
    if checked && kind != "PaymentChannelFund" {
        no(!account(f, "Destination").is_some_and(|to| out(&to, tag(f))), NO)?;
    }
    within(tx, sb, &wall)
}

/// Whether a TrustSet leaves a line with a limit that ripples on the account's side.
fn ripples(tx: &TxFields, sb: &Sandbox) -> bool {
    const SET: u32 = 0x0002_0000;
    const CLEAR: u32 = 0x0004_0000;
    const NO_RIPPLE: [u32; 2] = [0x0010_0000, 0x0020_0000];
    let Some(limit) = amount(&tx.fields, "LimitAmount").filter(|l| !l.is_zero()) else { return false };
    let HeldAsset::Iou { currency, issuer: peer } = limit.asset else { return false };
    let asked = flags(&tx.fields);
    if asked & (SET | CLEAR) != 0 {
        return asked & SET == 0;
    }
    json_at(sb, &keylet::ripple_state_key(&tx.account, &peer, &currency)).is_none_or(|l| flags(&l) & NO_RIPPLE[usize::from(tx.account > peer)] == 0)
}

/// `checkFirewallLimits`: the most its own fields let out, against what is left of the limit.
fn within(tx: &TxFields, sb: &Sandbox, wall: &Value) -> Step {
    const NO: TxResult = TxResult::Own(LIMITED);
    if !enabled(sb, "FirewallLimits") {
        return Ok(());
    }
    let f = &tx.fields;
    let most = match tx.tx_type.as_str() {
        "Payment" if account(f, "Destination") == account(wall, "Backup") => None,
        "Payment" => amount(f, "SendMax").or_else(|| amount(f, "Amount")),
        "EscrowCreate" | "PaymentChannelCreate" | "PaymentChannelFund" => amount(f, "Amount"),
        _ => promised(tx),
    };
    let Some(most) = most.filter(|a| !a.is_zero() && !a.negative) else { return Ok(()) };
    let limit = place(&tx.account, &most.asset).and_then(|(at, field)| json_at(sb, &at)?.get(field).cloned());
    let Some(limit) = limit else { return no(refuses_unlisted(wall), NO) };
    let (spent, _) = period(&limit, now(sb))?;
    let room = amount(&limit, "LimitAmount").ok_or(TxResult::TefInternal)?;
    no(room.number() < NEAR.add(spent.number(), most.number())?, NO)
}

// ---- the invariants -------------------------------------------------------------------------------------------------

/// `ValidFirewall`: a firewall has an owner, always the same, and a counterparty that is somebody else.
#[derive(Default)]
pub struct ValidFirewall(Vec<Moved>);

impl Invariant for ValidFirewall {
    const NAME: &'static str = "ValidFirewall";
    const ABOUT: &'static str = "a firewall keeps its owner, and another's word";
    fn visit(&mut self, c: &Change<'_>) {
        if c.after.is_some_and(|a| a["LedgerEntryType"] == WALL) {
            self.0.push((c.before.cloned(), c.after.cloned()));
        }
    }
    fn finalize(&mut self, _: &Ctx<'_>) -> Result<(), String> {
        for (was, is) in &self.0 {
            let is = is.as_ref().unwrap_or(&Value::Null);
            let (Some(owner), Some(other)) = (account(is, "Owner"), account(is, "Counterparty")) else {
                return Err("a firewall is missing its owner or its counterparty".into());
            };
            if owner == other {
                return Err("a firewall's counterparty is its owner".into());
            }
            if was.as_ref().is_some_and(|w| account(w, "Owner") != Some(owner)) {
                return Err("a firewall's owner changed".into());
            }
        }
        Ok(())
    }
}

/// `ValidFirewallOutflow`: limits change by their owner only, and count exactly what left.
#[derive(Default)]
pub struct ValidFirewallOutflow(Vec<(Hash256, Moved)>);

fn limit_fields(e: &Value) -> &'static [&'static str] {
    match e["LedgerEntryType"].as_str() {
        Some("AccountRoot" | "MPToken") => &["FirewallLimit"],
        Some("RippleState") => &["LowFirewallLimit", "HighFirewallLimit"],
        _ => &[],
    }
}

fn limit_owner(e: &Value, field: &str) -> Option<Id> {
    match field {
        "LowFirewallLimit" => crate::tx::offer::amount_issuer20(&e["LowLimit"]),
        "HighFirewallLimit" => crate::tx::offer::amount_issuer20(&e["HighLimit"]),
        _ => account(e, "Account"),
    }
}

impl Invariant for ValidFirewallOutflow {
    const NAME: &'static str = "ValidFirewallOutflow";
    const ABOUT: &'static str = "a firewall's limits count what left the account";
    fn visit(&mut self, c: &Change<'_>) {
        let e = c.before.or(c.after);
        if e.is_some_and(|e| matches!(e["LedgerEntryType"].as_str(), Some("AccountRoot" | "RippleState" | "MPToken" | WALL))) {
            self.0.push((*c.key, (c.before.cloned(), if c.is_delete { None } else { c.after.cloned() })));
        }
    }
    fn finalize(&mut self, cx: &Ctx<'_>) -> Result<(), String> {
        if !cx.view.enabled("FirewallLimits") {
            return Ok(());
        }
        let of = |e: &Option<Value>, field: &str| e.as_ref().and_then(|e| e.get(field).cloned());
        let is_set = cx.tx.tx_type == "FirewallLimitSet";
        let is_delete = is_set && flags(&cx.tx.fields) & LIMIT_DELETE != 0;
        for (_, (was, is)) in &self.0 {
            let Some(e) = was.as_ref().or(is.as_ref()) else { continue };
            for field in limit_fields(e) {
                let (before, after) = (of(was, field), of(is, field));
                if before == after {
                    continue;
                }
                let by_owner = cx.is_tes() && limit_owner(e, field) == Some(cx.tx.account);
                if before.is_none() && (!by_owner || !is_set || is_delete) {
                    return Err("a firewall limit was added other than by its owner's FirewallLimitSet".into());
                }
                if after.is_none() && (!by_owner || !is_delete) {
                    return Err("a firewall limit was removed other than by its owner's FirewallLimitSet".into());
                }
                if !by_owner {
                    return Err("a firewall limit changed other than by a successful transaction of its owner".into());
                }
            }
        }
        let owner = cx.tx.account;
        let Some(wall) = cx.view.read(&key(&owner)).filter(|_| cx.is_tes()) else { return Ok(()) };
        let now = cx.parent_close_time.unwrap_or(0);
        if is_set {
            return self.set(&owner, now);
        }
        self.charges(cx, &owner, &wall, now).map_err(|why| why.unwrap_or_else(|| "a sum that cannot be made".into()))
    }
}

impl ValidFirewallOutflow {
    fn set(&self, owner: &Id, now: u32) -> Result<(), String> {
        let (mut limits, mut counted) = (0, 0);
        for (_, (was, is)) in &self.0 {
            let Some(e) = was.as_ref().or(is.as_ref()) else { continue };
            if e["LedgerEntryType"] == WALL {
                let n = |e: &Option<Value>| e.as_ref().map_or(0, |e| i64::from(u32_of(e, "LimitCount").unwrap_or(0)));
                if account(e, "Owner") == Some(*owner) {
                    counted = n(is) - n(was);
                }
                continue;
            }
            for field in limit_fields(e) {
                let of = |e: &Option<Value>| e.as_ref().and_then(|e| e.get(*field).cloned());
                match (of(was), of(is)) {
                    (None, Some(new)) => {
                        limits += 1;
                        if amount(&new, "Spent").is_none_or(|s| !s.is_zero()) {
                            return Err("a created firewall limit has spent".into());
                        }
                    }
                    (Some(_), None) => limits -= 1,
                    (Some(old), Some(new)) if old != new => {
                        let (spent, start) = period(&old, now).map_err(|_| "a limit that cannot be read")?;
                        if amount(&new, "Spent").map(|s| s.number()) != Some(spent.number()) || u32_of(&new, "StartDate") != Some(start) {
                            return Err("a firewall limit update changed what was spent".into());
                        }
                    }
                    _ => {}
                }
            }
        }
        if limits != counted { Err("a firewall's limit count does not match its limits".into()) } else { Ok(()) }
    }

    fn charges(&self, cx: &Ctx<'_>, owner: &Id, wall: &Value, now: u32) -> Result<(), Option<String>> {
        let moved: Vec<Moved> = self.0.iter().map(|m| m.1.clone()).collect();
        let bad = |why: &str| Err(Some(why.to_string()));
        let backup = account(wall, "Backup").ok_or(None)?;
        for a in assets(&moved, cx.tx, owner) {
            let out = charge_of(&moved, cx.tx, owner, &backup, &a, cx.fee_drops).map_err(|_| None)?;
            let (mut before, mut after) = (None, None);
            if let Some((at, field)) = place(owner, &a) {
                let of = |e: Option<&Value>| e.and_then(|e| e.get(field).cloned());
                (before, after) = match self.0.iter().find(|m| m.0 == at) {
                    Some((_, (was, is))) => (of(was.as_ref()), of(is.as_ref())),
                    None => {
                        let now = of(cx.view.read(&at).as_ref());
                        (now.clone(), now)
                    }
                };
            }
            let Some(before) = before else {
                if refuses_unlisted(wall) && ZERO < out {
                    return bad("an asset with no firewall limit left an account that refuses unlisted assets");
                }
                continue;
            };
            let (spent, _) = period(&before, now).map_err(|_| None)?;
            let spent = NEAR.add(spent.number(), out).map_err(|_| None)?;
            if ZERO < out && amount(&before, "LimitAmount").is_none_or(|most| most.number() < spent) {
                return bad("an outflow exceeded a firewall limit");
            }
            let told = after.and_then(|l| amount(&l, "Spent")).map(|s| s.number());
            if told != Some(amount_of(a, spent).map_err(|_| None)?.number()) {
                return bad("a firewall limit's spent does not match its charge");
            }
        }
        Ok(())
    }
}
