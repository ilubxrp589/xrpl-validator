//! What a ledger will make of a transaction the main network knows too: its transactor (`xrpl_ledger::tx`, the one the
//! engine applies ledgers with) run on a view that is filled with what it asks for. It says so when it cannot tell:
//! - a transaction, or an entry it reads, that has a field AlphaNet added;
//! - whatever depends on a list of keys (an order book), which the mempool's reader does not have;
//! - a fee or a reserve somebody else pays, a delegate, an amount of a currency its issuer has locked.

use serde_json::{json, Value};
use xrpl_ledger::ledger::keylet;
use xrpl_ledger::ledger::transactor::TxFields;
use xrpl_ledger::tx::mpt::HeldAsset;

use super::super::alphanet_types::applies;
use super::super::amount::{amount, asset};
use super::super::own_rules::{empty_ledger, filled, is_locked};
use super::super::sign::State;
use super::super::stobject::{be_u32, fields, get, Field};
use super::super::confidential::parent_close_time;
use super::super::{preclaim, ter, Prediction};
use super::{additions, decoded, off, Tx};

/// The types whose results are told. Not: those of vaults and loans, which AlphaNet counts in ways of its own; an account's
/// end and a Batch, which need more of the ledger; an escrow's and a channel's (`escrow_key.rs`, `key_moves.rs`).
const TOLD: [&str; 43] = [
    "Payment", "OfferCreate", "OfferCancel", "TrustSet", "AccountSet", "TicketCreate", "SetRegularKey", "SignerListSet",
    "DepositPreauth", "Clawback", "CheckCreate", "CheckCash", "CheckCancel", "EscrowCreate", "EscrowCancel",
    "PaymentChannelCreate", "PaymentChannelFund", "CredentialCreate", "CredentialAccept", "CredentialDelete", "DIDSet",
    "DIDDelete", "OracleSet", "OracleDelete", "PermissionedDomainSet", "PermissionedDomainDelete", "NFTokenMint",
    "NFTokenBurn", "NFTokenModify", "NFTokenCreateOffer", "NFTokenCancelOffer", "NFTokenAcceptOffer", "MPTokenAuthorize",
    "MPTokenIssuanceCreate", "MPTokenIssuanceSet", "MPTokenIssuanceDestroy", "AMMCreate", "AMMDeposit", "AMMWithdraw",
    "AMMVote", "AMMBid", "AMMDelete", "AMMClawback",
];

/// What AlphaNet's entries have that the main network's do not, where it bears on these types (from both networks'
/// `server_definitions`). Not here: what only its own types and the Firewall read.
fn added(kind: &str) -> &'static [&'static str] {
    match kind {
        "AMM" => &["CurveType", "FeeTier", "Amplification", "BinStep"],
        // The accounts of things: nobody's to pay or to trust.
        "AccountRoot" => &["ManifestID", "PerpExchangeID", "LoanID", "ContractID", "VaultManagerID", "OptionPairID"],
        "MPToken" => &["ConfidentialAdds", "RedemptionAfter", "VoteLockedAmount", "BallotID", "CouponAccrued"],
        "MPTokenIssuance" => &["MPTokenSchema", "TokenIssuanceID", "BallotID"],
        "Offer" => &["MinQuantity"],
        "PayChannel" => &["TransferRate", "IssuerNode", "PreviousPublicKey"],
        _ => &[],
    }
}

const LSF_LOCKING: u64 = 0x4000_0000;

/// `isBlackholed`: nobody can sign for the account any more.
fn signs_no_more(root: &Value, id: &[u8; 20], state: State<'_>) -> bool {
    const MASTER_OFF: u64 = 0x0010_0000;
    let nobody = |k: &str| hex::decode(k).is_ok_and(|k| k.len() == 20 && k[..19] == [0; 19] && k[19] <= 2);
    root["Flags"].as_u64().unwrap_or(0) & MASTER_OFF != 0
        && root.get("RegularKey").is_none_or(|k| k.as_str().is_some_and(nobody))
        && state(&keylet::signers_key(id).0).is_none()
}

/// Why the main network's rules cannot tell this one, from the transaction alone.
fn beyond(tx: &Tx, kind: &str, top: &[Field<'_>], state: State<'_>) -> Option<&'static str> {
    let mut plain = tx.clone();
    if additions(&mut plain, kind, top).is_none_or(|r| r.is_err()) || plain != *tx {
        return Some("it uses what AlphaNet adds to its type");
    }
    if ["Sponsor", "SponsorSignature", "SponsorFlags", "Delegate", "AccountTxnID"].iter().any(|f| tx.contains_key(*f)) {
        return Some("somebody else has a part in it");
    }
    let named: Vec<HeldAsset> = top
        .iter()
        .filter_map(|x| match x.t {
            6 => amount(x.value).map(|a| a.asset),
            24 => asset(x.value),
            _ => None,
        })
        .collect();
    if named.iter().any(|a| is_locked(state, a)) {
        return Some("its issuer has locked the currency");
    }
    let token = named.iter().any(|a| *a != HeldAsset::Xrp);
    match kind {
        "PaymentChannelCreate" | "PaymentChannelFund" if token => Some("a channel of tokens"),
        "EscrowCreate" if ["Bytecode", "Condition"].iter().any(|f| tx.contains_key(*f)) => Some("what releases it is AlphaNet's"),
        _ => None,
    }
}

/// Whether a prediction for a transaction of this type is made here (it reads balances and freezes).
pub(crate) fn tells(top: &[Field<'_>]) -> bool {
    applies() && decoded(top).is_some_and(|(_, kind)| TOLD.contains(&kind.as_str()))
}

/// What the main network's rules say of it.
pub(super) enum Told {
    Code(String),
    Unknown(String),
}

/// What xrpld will answer to a transaction that nothing refuses.
pub(crate) fn predict(top: &[Field<'_>], state: State<'_>) -> Prediction {
    match told(top, state) {
        None => Prediction::None,
        Some(Told::Code(c)) if c.starts_with("tes") || c.starts_with("tec") => Prediction::Code(ter::reason_with(&c, "by the main network's rules")),
        Some(Told::Code(c)) => Prediction::Unknown(format!("the main network's rules say {c}")),
        Some(Told::Unknown(why)) => Prediction::Unknown(why),
    }
}

/// The result, as if its turn had come. None: not one of these types, or no ledger to say it of.
pub(super) fn told(top: &[Field<'_>], state: State<'_>) -> Option<Told> {
    let unknown = |why: &str| Some(Told::Unknown(why.into()));
    let (mut tx, kind) = decoded(top).filter(|(_, k)| applies() && TOLD.contains(&k.as_str()))?;
    // Without a ledger, its time and its rules there is nothing to say.
    let base = parent_close_time().filter(|_| preclaim::read_fees(state).is_some()).and_then(|now| empty_ledger(Some(now)));
    let mut base = base?;
    if let Some(why) = beyond(&tx, &kind, top, state) {
        return unknown(why);
    }
    let me = get(top, 8, 1).and_then(|f| <[u8; 20]>::try_from(f.value).ok())?;
    // As if its turn had come, and in time: what waits before it, and the ledger's number, are not looked at here.
    tx.remove("LastLedgerSequence");
    let mine = state(&keylet::account_root_key(&me).0);
    let turn = mine.as_deref().and_then(fields).and_then(|f| get(&f, 2, 4).and_then(|x| be_u32(x.value)));
    if let (Some(turn), false) = (turn, tx.contains_key("TicketSequence")) {
        tx.insert("Sequence".into(), json!(turn));
    }
    let Some(tx) = TxFields::from_json(&Value::Object(tx)) else { return unknown("it is not read") };
    let locking = kind == "EscrowCreate" && !off("fixTokenEscrowV1_1");
    let mut new = None;
    let (code, listed) = filled(
        &mut base,
        state,
        |e| {
            crate::native_apply::hexify_addresses(e);
            let what = e["LedgerEntryType"].as_str().unwrap_or_default().to_string();
            if let Some(f) = added(&what).iter().find(|f| e.get(**f).is_some()) {
                new = Some(format!("the {what} it reads has AlphaNet's {f}"));
            }
            // `fixTokenEscrowV1_1`: a pool's tokens, and those of an issuer that signs no more, may be locked.
            let id = e["Account"].as_str().and_then(|a| hex::decode(a).ok()).and_then(|a| <[u8; 20]>::try_from(a).ok());
            if locking && what == "AccountRoot" && (e.get("AMMID").is_some() || id.is_some_and(|id| signs_no_more(e, &id, state))) {
                e["Flags"] = json!(e["Flags"].as_u64().unwrap_or(0) | LSF_LOCKING);
            }
        },
        |ledger| crate::native_apply::native_apply_one(ledger, &tx).0,
    );
    match new {
        Some(why) => Some(Told::Unknown(why)),
        None if listed => unknown("it turns on what an order book or a directory holds"),
        None => Some(Told::Code(code)),
    }
}
