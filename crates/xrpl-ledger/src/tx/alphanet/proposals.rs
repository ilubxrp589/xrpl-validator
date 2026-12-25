//! Transactions put into the ledger for others to sign (amendment `Cosign`): `TransactionProposalCreate.cpp`,
//! `TransactionProposalCancel.cpp`, `ProposalHelpers.cpp`. A proposal keeps the ticket its transaction will use for it, and goes when
//! the ticket is used. What the proposed transaction itself gets wrong is the mempool's to refuse.

use super::*;

const KIND: &str = "TransactionProposal";
type Id = [u8; 20];

pub(super) fn key(of: &Id, ticket: u32) -> Hash256 {
    index(b'y', &[of, &ticket.to_be_bytes()])
}

/// `proposalOwnerCount`: a Batch counts for more entries than another transaction.
pub(crate) fn counts(proposal: &Value) -> i64 {
    const ONE: i64 = 5;
    const BATCH: i64 = 10;
    if proposal["ProposedTransaction"]["TransactionType"] == "Batch" { BATCH } else { ONE }
}

fn past(sb: &Sandbox, proposed: &Value, at_it: bool) -> bool {
    let building = sb.base().header.sequence + 1;
    u32_of(proposed, "LastLedgerSequence").is_some_and(|last| building > last || at_it && building == last)
}

pub(super) fn create_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let p = &tx.fields["ProposedTransaction"];
    no(expired(sb, u32_of(&tx.fields, "Expiration")) || past(sb, p, true), TxResult::Expired)?;
    let of = account(p, "Account").ok_or(TxResult::Malformed)?;
    let theirs = root(sb, &of).ok_or(TxResult::NoTarget)?;
    no(crate::tx::misc::is_pseudo_root(&theirs), TxResult::NoPermission)?;
    let me = tx.account;
    // Who proposes is the account, one of its signers, or its delegate for this, or one of that one's signers.
    let speaks_for = |who: &Id| {
        let signers = json_at(sb, &keylet::signers_key(who)).unwrap_or_default();
        let listed = signers["SignerEntries"].as_array().into_iter().flatten().any(|e| account(&e["SignerEntry"], "Account") == Some(me));
        me == *who || listed
    };
    if !speaks_for(&of) {
        let delegate = account(p, "Delegate").ok_or(TxResult::NoPermission)?;
        let proposed = TxFields::from_json(p).ok_or(TxResult::Malformed)?;
        let may = crate::tx::delegate::check_delegate_permission(&proposed, sb).is_success();
        no(!may || !speaks_for(&delegate), TxResult::NoPermission)?;
    }
    let ticket = u32_of(p, "TicketSequence").ok_or(TxResult::Malformed)?;
    no(!sb.exists(&keylet::ticket_key(&of, ticket)), TxResult::Own("tefNO_TICKET"))?;
    no(read(sb, &key(&of, ticket), KIND).is_some(), TxResult::Duplicate)
}

pub(super) fn create(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let p = &tx.fields["ProposedTransaction"];
    let me = tx.account;
    let mut e = json!({"LedgerEntryType": KIND, "Flags": 0, "Owner": hex::encode(me), "ProposedTransaction": p, "Expiration": tx.fields["Expiration"]});
    let n = counts(&e);
    sponsor::affords(sb, tx, n, TxResult::InsufficientReserve)?;
    let (of, ticket) = account(p, "Account").zip(u32_of(p, "TicketSequence")).ok_or(TxResult::Malformed)?;
    let k = key(&of, ticket);
    let by = sponsor::payer(tx, &me);
    e["OwnerNode"] = listed(sb, &me, &k);
    sponsor::mark(&mut e, "Sponsor", by);
    put_json(sb, k, &e);
    sponsor::owner_count(sb, &me, by, n);
    Ok(())
}

pub(super) fn cancel_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let e = named(tx, sb).ok_or(TxResult::NoEntry)?;
    let p = &e["ProposedTransaction"];
    let over = expired(sb, u32_of(&e, "Expiration")) || past(sb, p, false);
    let theirs = [account(&e, "Owner"), account(p, "Account"), account(p, "Delegate")].contains(&Some(tx.account));
    no(!over && !theirs, TxResult::NoPermission)
}

fn named(tx: &TxFields, sb: &Sandbox) -> Option<Value> {
    read(sb, &hash(&tx.fields, "ProposalID")?, KIND)
}

pub(super) fn cancel(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let e = named(tx, sb).ok_or(TxResult::TefInternal)?;
    gone(sb, &hash(&tx.fields, "ProposalID").ok_or(TxResult::TefInternal)?, &e);
    Ok(())
}

fn gone(sb: &mut Sandbox, k: &Hash256, e: &Value) {
    let Some(owner) = account(e, "Owner") else { return };
    unlisted(sb, &owner, k, page(e, "OwnerNode"));
    sponsor::gone(sb, &owner, e, counts(e));
    sb.delete(*k);
}

/// The proposal that waits for this ticket of the account's, if there is one.
fn waiting(sb: &Sandbox, of: &Id, ticket: u32) -> Option<(Hash256, Value)> {
    let k = key(of, ticket);
    if !enabled(sb, "Cosign") {
        return None;
    }
    read(sb, &k, KIND).map(|e| (k, e))
}

/// A ticket is used, and so is what was proposed for it (`ticketDelete`).
pub(crate) fn ticket_used(sb: &mut Sandbox, of: &Id, ticket: u32) {
    if let Some((k, e)) = waiting(sb, of, ticket) {
        gone(sb, &k, &e);
    }
}

/// By how much the count of the account's own entries falls when this transaction uses its ticket: the ticket, and what was proposed
/// for it if the account pays for that. Asked before the ticket is used, by the types that judge a reserve so early.
pub(crate) fn spent(tx: &TxFields, sb: &Sandbox) -> i64 {
    if !tx.uses_ticket() {
        return 0;
    }
    let proposal = waiting(sb, &tx.account, tx.ticket_seq.unwrap_or(0)).map(|(_, e)| e);
    let payer = |e: &Value| account(e, "Sponsor").or(account(e, "Owner"));
    1 + proposal.filter(|e| payer(e) == Some(tx.account)).map_or(0, |e| counts(&e))
}

/// `canConsumeTicket`, of a transaction in a Batch: it is never the proposed one, which cannot be marked as an inner one.
pub(crate) fn ticket_kept(sb: &Sandbox, tx: &TxFields) -> bool {
    tx.uses_ticket() && tx.ticket_seq.is_some_and(|n| waiting(sb, &tx.account, n).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::invariants::testkit::{put, state_with};
    use crate::ledger::sandbox::apply_modifications;

    /// Finding 509: a transaction of a Batch that is refused with a `tef` leaves no trace, whatever code it is, and takes no number from the next:
    /// the ticket that was to be kept is not there, so the proposal is no entry, and the payment after it, one number on, waits for ever.
    #[test]
    fn a_proposal_for_no_ticket_leaves_no_trace_in_a_batch() {
        const A: Id = [0xA1; 20];
        const B: Id = [0xB2; 20];
        let mut state = state_with(&["Cosign", "BatchV1_1", "BatchV1_2"]);
        for id in [A, B] {
            put(&mut state, keylet::account_root_key(&id), &json!({"LedgerEntryType": "AccountRoot", "Account": hex::encode(id), "Balance": "1000000000",
                "Sequence": 5, "OwnerCount": 0, "Flags": 0}));
        }
        let pay = |more: Value| {
            let mut t = json!({"TransactionType": "Payment", "Account": hex::encode(A), "Destination": hex::encode(B), "Amount": "1", "Fee": "0", "SigningPubKey": ""});
            t.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
            t
        };
        let proposal = json!({"TransactionType": "TransactionProposalCreate", "Account": hex::encode(A), "Fee": "0", "Sequence": 6, "Flags": 0x4000_0000u64,
            "SigningPubKey": "", "ProposedTransaction": pay(json!({"Sequence": 0, "TicketSequence": 77}))});
        let after = pay(json!({"Sequence": 7, "Flags": 0x4000_0000u64}));
        let batch = TxFields { account: A, tx_type: "Batch".into(), fee: 10, sequence: 5, ticket_seq: None, last_ledger_seq: None, inner_batch: false,
            fields: json!({"Flags": 0x0008_0000, "RawTransactions": [{"RawTransaction": proposal}, {"RawTransaction": after}]}) };
        let mut sb = Sandbox::new(&state);
        let (r, _) = crate::tx::dispatch::apply_on_sandbox(&batch, &mut sb);
        assert_eq!((r, crate::tx::batch::take_inner_results()[0].as_str()), (TxResult::Success, "tefNO_TICKET"));
        let mods = sb.into_modifications();
        let mut now = state.clone();
        apply_modifications(&mut now, mods).unwrap();
        assert_eq!(root(&Sandbox::new(&now), &A).unwrap()["Sequence"], json!(6), "only the Batch's own number is used");
    }
}
