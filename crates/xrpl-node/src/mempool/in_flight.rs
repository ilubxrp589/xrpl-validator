//! Feature `pq`, behind a switch ([`set_in_flight`], off unless turned on): L9's option A
//! (`docs/post-quantum/open-ledger-2026-12-15.md`). The engine's state stays the last validated ledger; the engine
//! also keeps the transactions it has judged `Valid` or `Held` that no validated ledger holds yet (its own mempool;
//! here, what `pq_mempool_check` judged), and the ledger entries each one writes, named from its own fields. When a
//! later check reads one of those entries, the engine says so instead of guessing. (It knows which entries a check
//! read, not which fields: a transaction in flight from the same account changes its sequence and balance, so every
//! later prediction that reads that account's root says so.)
//! - a refusal from the signing-authority check (`authority.rs`: `tefBAD_AUTH`, `tefMASTER_DISABLED`,
//!   `tefBAD_QUORUM`, `tefNOT_MULTI_SIGNING`, `tefBAD_SIGNATURE`) is `Held`, not final, while an in-flight transaction
//!   changes who may sign for an entry the check read (SetRegularKey, SignerListSet, AccountSet setting or clearing
//!   asfDisableMaster, PasskeyListSet, and AlphaNet c755b98's QuantumRecover for its Owner);
//! - so is a refusal of an account's firewall (`authority/firewall.rs`: `tefFIREWALL_BLOCK`, `tefFIREWALL_LIMIT`) while one
//!   changes what it lets out for an entry the check read (the Firewall's own types, a TrustSet, a PaymentChannelCreate);
//! - a predicted result becomes `Unknown`, naming the in-flight transaction;
//! - a `Valid` verdict stays `Valid`, with the note.
//!
//! L10b, option B for who may sign only ([`set_in_flight_overlay`], on top of the record): the signing-authority check
//! runs on the validated state plus the in-flight effects of SetRegularKey (the RegularKey), AccountSet setting or
//! clearing asfDisableMaster (the master flag), SignerListSet (the list, or none at quorum 0), PasskeyListSet (the
//! list, replaced) and QuantumRecover (Owner's RegularKey, and its master flag when the proof names the master key),
//! in the order they arrived. A pass through that view is `Valid`, as xrpld's open ledger would say;
//! a refusal that the in-flight changes decide (it read one, and the validated state alone does not refuse) is
//! `Held`, naming them, since they may still fail; a refusal both views make is final.
//!
//! The tokens a transaction names in an amount, and the types whose fields do not name what they write (a confidential
//! or ballot prediction is `Unknown` while one is pending), are in the record since 2026-12-22 ([`Touched`], the
//! overlay's own list).
//!
//! Who may sign, changed inside a pending Batch (since 2026-12-22, [`authority_inside`]): in the record for the inner
//! transaction's own account (a QuantumRecover's Owner), never in the overlay. xrpld applies the inner transactions
//! only when it builds a closed ledger, and one may not apply, so a refusal that reads what one may change is `Held`.
//!
//! With the overlay on, a confidential prediction is made on the entries the pending transactions leave
//! (`ledger_overlay.rs`, the Lether half of option B): this file keeps the record both read.
//!
//! Without the overlay it never adds a refusal. What it cannot see: transactions the engine never judged, and the order xrpld applies them
//! in. A PQKeySet publishes or deletes a key that references name (`PQKeySet.cpp:160-204`), not who may sign: a
//! reference to a key not yet published is already held (`terNO_PQ_KEY`), and one to a key being deleted is noted.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use xrpl_ledger::ledger::keylet;

use super::alphanet_types as types;
use super::amount::{amount, asset};
use super::authority::{firewall, second};
use super::ledger_overlay::{touched, Touched};
use super::sign::State;
use super::stobject::{account20, be_u32, fields, get, inner, Field};

static ON: AtomicBool = AtomicBool::new(false);
static OVERLAY: AtomicBool = AtomicBool::new(false);
static CONSIDERED: AtomicBool = AtomicBool::new(true);
static FLIGHT: Mutex<Vec<Arc<Pending>>> = Mutex::new(Vec::new());
/// Raised when a validated ledger arrives or settles one of the record's transactions: the overlay is built again.
static EPOCH: AtomicU64 = AtomicU64::new(0);
/// The last validated ledger [`prune_in_flight`] was given.
static VALIDATED: AtomicU32 = AtomicU32::new(0);
/// With the overlay on, the most transactions the record keeps: every check walks it.
const MAX_RECORDED: usize = 4_096;
/// A transaction the full record did not take: until this ledger is behind (`u32::MAX`: it has no
/// LastLedgerSequence, so until the record is switched off). 0: none.
static NOT_TAKEN: AtomicU32 = AtomicU32::new(0);

thread_local! {
    static NOTE: RefCell<Option<String>> = const { RefCell::new(None) };
    /// The transaction this thread is judging (it is not in flight for its own check).
    static JUDGING: std::cell::Cell<Option<[u8; 32]>> = const { std::cell::Cell::new(None) };
    /// Checks on this thread do not see the overlay ([`without_overlay`]).
    static PLAIN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// What an in-flight transaction changes in an entry it writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// The account root: its sequence and balance.
    Account,
    /// Who may sign: the RegularKey or master flag, the SignerList, the PasskeyList.
    Authority,
    /// Another account flag (DepositAuth among them).
    Flags,
    /// The destination's root: its balance, or its creation.
    Destination,
    /// An MPToken: for a confidential holder, its counter, version, balances and key.
    Holding,
    /// The MPTokenIssuance: its key and amounts.
    Issuance,
    /// A Credential: created, accepted, deleted.
    Credential,
    /// A DepositPreauth.
    Preauth,
    /// A PQ key a signature's reference names.
    PqKey,
    /// A vote's account root: the voter's sequence and balance, and the vote lock on its MPToken (whose holder is the
    /// vote's own account; `docs/post-quantum/ballots-2026-12-17.md` §2).
    VoteLock,
    /// A Ballot or a BallotVote.
    Ballot,
    /// A payment channel: its key (PaymentChannelRotate) or its funds and balance.
    Channel,
    /// What an account's firewall lets out: its fee cap, a destination it allows, a limit (`authority/firewall.rs`).
    Firewall,
    /// A trust line's limit and flags, which a firewall asks about.
    Line,
    /// A payment channel that does not exist yet.
    NewChannel,
    /// An escrow: created, finished or cancelled.
    Escrow,
    /// An entry of one of AlphaNet's own types (`own_rules.rs`).
    Own,
}

impl Kind {
    /// Whether it may change what an account's firewall lets out (beside who may sign for the firewall).
    fn of_a_firewall(self) -> bool {
        matches!(self, Kind::Firewall | Kind::Line | Kind::NewChannel)
    }
    fn words(self) -> &'static str {
        match self {
            Kind::Account => "the account's sequence and balance",
            Kind::Authority => "who may sign",
            Kind::Flags => "the account's flags",
            Kind::Destination => "the destination's account",
            Kind::Holding => "an MPToken (its confidential counter, version, balances or key)",
            Kind::Issuance => "the issuance",
            Kind::Credential => "a credential",
            Kind::Preauth => "a DepositPreauth",
            Kind::PqKey => "a PQ key that signatures reference",
            Kind::VoteLock => "the voter's sequence and balance, and its vote lock (VoteLockedAmount on its MPToken)",
            Kind::Ballot => "a ballot or a ballot vote",
            Kind::Channel => "a payment channel (its key, funds or balance)",
            Kind::Firewall => "what the account's firewall lets out",
            Kind::Line => "a trust line's limit and flags",
            Kind::NewChannel => "whether a payment channel exists",
            Kind::Escrow => "an escrow",
            Kind::Own => "an entry of its type",
        }
    }
}

/// What an in-flight transaction changes in who may sign (L10b's overlay).
#[derive(Clone, Debug)]
pub(crate) enum Effect {
    /// The RegularKey set, or removed (None).
    RegularKey(Option<[u8; 20]>),
    /// The master key disabled (true) or enabled again.
    Master(bool),
    /// The SignerList: its quorum and entries (account, weight), or none (SignerQuorum 0 deletes it).
    SignerList(Option<(u32, Vec<([u8; 20], u32)>)>),
    /// The PasskeyList replaced: the accounts its keys sign for.
    Passkeys(Vec<[u8; 20]>),
    /// AlphaNet `c755b98`'s QuantumRecover (`QuantumRecover::doApply`): `Owner`'s RegularKey becomes the sender, and
    /// its master key is disabled when the proof was for it. (owner, regular key, master disabled)
    Recover([u8; 20], [u8; 20], bool),
}

#[derive(Clone, Debug)]
pub(crate) struct Pending {
    pub(crate) hash: [u8; 32],
    pub(crate) account: [u8; 20],
    pub(crate) sequence: Option<u32>,
    /// Its TicketSequence, when it uses a ticket instead of a sequence.
    ticket: Option<u32>,
    pub(crate) last_ledger: Option<u32>,
    pub(crate) tt: u16,
    writes: Vec<([u8; 32], Kind)>,
    effect: Option<Effect>,
    /// What it may write among the entries a confidential prediction reads.
    pub(crate) touched: Touched,
    /// With the overlay on: what it needs of the transaction (`ledger_overlay.rs`).
    pub(crate) kept: Option<super::ledger_overlay::Kept>,
}

fn flight() -> MutexGuard<'static, Vec<Arc<Pending>>> {
    FLIGHT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Forget the overlay with the record it was built from.
fn forget_overlay() {
    EPOCH.fetch_add(1, Ordering::Relaxed);
    NOT_TAKEN.store(0, Ordering::Relaxed);
    VALIDATED.store(0, Ordering::Relaxed);
    super::ledger_overlay::clear();
}

/// The record, and the epoch the overlay of it belongs to.
pub(crate) fn pending() -> (u64, Vec<Arc<Pending>>) {
    let f = flight();
    (EPOCH.load(Ordering::Relaxed), f.clone())
}

/// Whether this check sees the overlay.
pub(crate) fn overlay_on() -> bool {
    [&ON, &OVERLAY, &CONSIDERED].iter().all(|x| x.load(Ordering::Relaxed)) && !PLAIN.with(|p| p.get())
}

/// The last validated ledger the record was told of (0: none).
pub(crate) fn validated() -> u32 {
    VALIDATED.load(Ordering::Relaxed)
}

/// Whether the record is full and left out a transaction that may still apply.
pub(crate) fn overflowed() -> bool {
    NOT_TAKEN.load(Ordering::Relaxed) != 0
}

/// `f` on the validated state alone: who may sign, without what is in flight.
pub(crate) fn without_overlay<T>(f: impl FnOnce() -> T) -> T {
    let was = PLAIN.with(|p| p.replace(true));
    let out = f();
    PLAIN.with(|p| p.set(was));
    out
}

/// Turn the in-flight record on (off by default; `pq_mempool_check --in-flight on`). Off, nothing is recorded or
/// consulted. Turning it on or off forgets what was recorded.
pub fn set_in_flight(on: bool) {
    ON.store(on, Ordering::Relaxed);
    flight().clear();
    forget_overlay();
}

/// L10b: the signing-authority check also runs on the overlay of in-flight changes to who may sign, and a confidential
/// prediction is made on the entries the pending transactions leave (`ledger_overlay.rs`). Off by default; it works
/// only with the record on, for transactions noted after it was turned on.
pub fn set_in_flight_overlay(on: bool) {
    OVERLAY.store(on, Ordering::Relaxed);
    forget_overlay();
}

/// The transaction about to be judged on this thread (None after).
pub(crate) fn set_judging(hash: Option<[u8; 32]>) {
    JUDGING.with(|j| j.set(hash));
}

/// Whether the checks consult the record (true unless set): `pq_mempool_check` judges against xrpld's open ledger too,
/// where the in-flight transactions already are, and turns it off there.
pub fn set_in_flight_considered(on: bool) {
    CONSIDERED.store(on, Ordering::Relaxed);
}

/// The number of transactions in flight.
pub fn in_flight_count() -> usize {
    flight().len()
}

/// Why this thread's last check named an in-flight transaction (None: it named none).
pub fn in_flight_note() -> Option<String> {
    NOTE.with(|n| n.borrow().clone())
}

pub(crate) fn forget_note() {
    NOTE.with(|n| *n.borrow_mut() = None);
}

/// The note of a prediction made through the overlay: the pending transactions it relied on, or could not rely on.
pub(crate) fn set_note(note: String) {
    NOTE.with(|n| *n.borrow_mut() = Some(note));
}

const TT_PAYMENT: u16 = 0;
const TT_ACCOUNT_SET: u16 = 3;
const TT_SET_REGULAR_KEY: u16 = 5;
const TT_SIGNER_LIST_SET: u16 = 12;
const TT_PAYCHAN_CREATE: u16 = 13;
const TT_DEPOSIT_PREAUTH: u16 = 19;
const TT_CREDENTIAL_CREATE: u16 = 58;
const TT_CREDENTIAL_ACCEPT: u16 = 59;
const TT_CREDENTIAL_DELETE: u16 = 60;
const ASF_DISABLE_MASTER: u32 = 4;

fn type_name(tt: u16) -> String {
    let name = match tt {
        TT_PAYMENT => "Payment",
        TT_ACCOUNT_SET => "AccountSet",
        TT_SET_REGULAR_KEY => "SetRegularKey",
        TT_SIGNER_LIST_SET => "SignerListSet",
        TT_DEPOSIT_PREAUTH => "DepositPreauth",
        TT_CREDENTIAL_CREATE => "CredentialCreate",
        TT_CREDENTIAL_ACCEPT => "CredentialAccept",
        TT_CREDENTIAL_DELETE => "CredentialDelete",
        56 => "MPTokenIssuanceSet",
        57 => "MPTokenAuthorize",
        71 => "Batch",
        85 => "ConfidentialMPTConvert",
        86 => "ConfidentialMPTMergeInbox",
        87 => "ConfidentialMPTConvertBack",
        88 => "ConfidentialMPTSend",
        89 => "ConfidentialMPTClawback",
        t if t == super::passkey::TT_PASSKEY_LIST_SET => "PasskeyListSet",
        t if t == crate::pq::numbers().pq_key_set => "PQKeySet",
        super::confidential::TT_BALLOT_CREATE => "BallotCreate",
        super::confidential::TT_BALLOT_CAST_VOTE => "BallotCastVote",
        super::confidential::TT_BALLOT_FINALIZE => "BallotFinalize",
        super::confidential::TT_BALLOT_DELETE => "BallotDelete",
        super::confidential::TT_MIGRATE => "ConfidentialMPTMigrate",
        super::key_moves::TT_QUANTUM_RECOVER => "QuantumRecover",
        super::key_moves::TT_PAYCHAN_ROTATE => "PaymentChannelRotate",
        types::TT_DELEGATE_SET => "DelegateSet",
        types::TT_FIREWALL_SET if types::applies() => "FirewallSet",
        types::TT_FIREWALL_DELETE if types::applies() => "FirewallDelete",
        types::TT_LOAN_TRANSFER if types::applies() => "LoanTransfer",
        types::TT_WITHDRAW_PREAUTH if types::applies() => "WithdrawPreauth",
        types::TT_FIREWALL_LIMIT_SET if types::applies() => "FirewallLimitSet",
        firewall::TT_TRUST_SET => "TrustSet",
        TT_PAYCHAN_CREATE => "PaymentChannelCreate",
        1 => "EscrowCreate",
        2 => "EscrowFinish",
        4 => "EscrowCancel",
        14 => "PaymentChannelFund",
        15 => "PaymentChannelClaim",
        t => return format!("transaction type {t}"),
    };
    name.to_string()
}

fn acct(f: &[Field<'_>], t: u8, n: u8) -> Option<[u8; 20]> {
    get(f, t, n).and_then(|x| account20(x.value))
}

fn u32_of(f: &[Field<'_>], t: u8, n: u8) -> Option<u32> {
    get(f, t, n).and_then(|x| be_u32(x.value))
}

/// The entries `top` writes, named from its fields, the most telling first: a check that reads an entry is told the
/// first write that names it.
pub(crate) fn writes_of(top: &[Field<'_>], tt: u16, account: &[u8; 20]) -> Vec<([u8; 32], Kind)> {
    let root = |id: &[u8; 20]| keylet::account_root_key(id).0;
    let n = crate::pq::numbers();
    let mut w = Vec::new();
    // The ballot types (AlphaNet's profile; `docs/post-quantum/ballots-2026-12-17.md` §2): a vote locks the voter's
    // balance, which every later check of the voter's own transactions reads through its root; and each type's Ballot
    // and BallotVote (`keylet::ballot`, `keylet::ballotVote`).
    if super::confidential::applies() && super::confidential::is_ballot(tt) {
        let ballot = get(top, 5, 251).and_then(|x| <[u8; 32]>::try_from(x.value).ok());
        let seq = match u32_of(top, 2, 4).unwrap_or(0) {
            0 => u32_of(top, 2, 41).unwrap_or(0),
            s => s,
        };
        match tt {
            super::confidential::TT_BALLOT_CAST_VOTE => {
                w.push((root(account), Kind::VoteLock));
                if let Some(b) = ballot {
                    w.push((b, Kind::Ballot));
                    w.push((super::confidential::ballot_vote_key(&b, account), Kind::Ballot));
                }
            }
            super::confidential::TT_BALLOT_CREATE => w.push((super::confidential::ballot_key(account, seq), Kind::Ballot)),
            super::confidential::TT_BALLOT_DELETE => {
                if let Some(b) = ballot {
                    w.push((super::confidential::ballot_vote_key(&b, account), Kind::Ballot));
                    w.push((b, Kind::Ballot));
                }
            }
            _ => w.extend(ballot.map(|b| (b, Kind::Ballot))),
        }
    }
    // Who may sign (`checkSingleSign`, `checkMultiSign`: the RegularKey and the master flag, the SignerList, the
    // PasskeyList).
    match tt {
        TT_SET_REGULAR_KEY => w.push((root(account), Kind::Authority)),
        TT_SIGNER_LIST_SET => w.push((keylet::signers_key(account).0, Kind::Authority)),
        TT_ACCOUNT_SET => {
            let master = [u32_of(top, 2, 33), u32_of(top, 2, 34)].contains(&Some(ASF_DISABLE_MASTER));
            w.push((root(account), if master { Kind::Authority } else { Kind::Flags }));
        }
        t if t == super::passkey::TT_PASSKEY_LIST_SET => {
            let key = sha512_half(&[&[0x00, 0x47][..], &account[..], &0u32.to_be_bytes()].concat());
            w.push((key, Kind::Authority));
        }
        // AlphaNet `c755b98`: a QuantumRecover changes who may sign for Owner (its RegularKey, and maybe its master
        // flag).
        super::key_moves::TT_QUANTUM_RECOVER if super::key_moves::applies() => {
            if let Some(owner) = acct(top, 8, 2) {
                w.push((root(&owner), Kind::Authority));
            }
        }
        // Whose second signature a later transaction needs (`authority/second.rs`): the firewall's counterparty, the
        // permissions a delegate has already, the broker a loan is with.
        types::TT_FIREWALL_SET if types::applies() && acct(top, 8, 26).is_some() => {
            w.push((second::firewall_key(account), Kind::Authority));
        }
        // What the firewall lets out (`authority/firewall.rs`): the entry's other fields, a destination, a limit; and a
        // trust line that ripples or not, a channel's destination.
        types::TT_FIREWALL_SET if types::applies() => w.push((second::firewall_key(account), Kind::Firewall)),
        types::TT_WITHDRAW_PREAUTH if types::applies() => {
            for to in [acct(top, 8, 5), acct(top, 8, 6)].into_iter().flatten() {
                w.push((firewall::preauth_key(account, &to, u32_of(top, 2, 14).unwrap_or(0)), Kind::Firewall));
            }
        }
        types::TT_FIREWALL_LIMIT_SET if types::applies() => {
            let at = get(top, 24, 3).and_then(|x| asset(x.value)).and_then(|a| firewall::place(account, &a));
            w.extend(at.map(|p| (p.key, Kind::Firewall)));
            // One destination's limit (not on AlphaNet yet).
            if let Some(to) = acct(top, 8, 3) {
                w.push((firewall::preauth_key(account, &to, u32_of(top, 2, 14).unwrap_or(0)), Kind::Firewall));
            }
        }
        firewall::TT_TRUST_SET if types::applies() => {
            let at = get(top, 6, 3).and_then(|x| amount(x.value)).and_then(|a| firewall::place(account, &a.asset));
            w.extend(at.map(|p| (p.key, Kind::Line)));
        }
        TT_PAYCHAN_CREATE if types::applies() => {
            let number = u32_of(top, 2, 4).filter(|s| *s != 0).or_else(|| u32_of(top, 2, 41));
            if let (Some(to), Some(number)) = (acct(top, 8, 3), number) {
                w.push((keylet::pay_channel_key(account, &to, number).0, Kind::NewChannel));
            }
        }
        types::TT_FIREWALL_DELETE if types::applies() => w.push((second::firewall_key(account), Kind::Authority)),
        types::TT_DELEGATE_SET if types::applies() => {
            if let Some(to) = acct(top, 8, 5) {
                w.push((second::delegate_key(account, &to), Kind::Authority));
            }
        }
        types::TT_LOAN_TRANSFER if types::applies() => {
            if let Some(loan) = get(top, 5, 38).and_then(|x| <[u8; 32]>::try_from(x.value).ok()) {
                w.push((loan, Kind::Authority));
            }
        }
        // A PQKeySet publishes a key under its id, or deletes the one its PQKeyID names (`PQKeySet.cpp:160-204`).
        t if t == n.pq_key_set => {
            let id = super::pq_tx::published_key(top)
                .map(|(id, _)| id)
                .or_else(|| get(top, n.pq_key_id.0, n.pq_key_id.1).and_then(|x| <[u8; 20]>::try_from(x.value).ok()));
            if let Some(id) = id {
                w.push((crate::pq::pq_public_key_keylet(&id), Kind::PqKey));
            }
        }
        _ => {}
    }
    // An MPT transaction: the MPToken of the account, the destination and the holder, then the issuance.
    if let Some(id) = get(top, 21, 1).and_then(|x| <[u8; 24]>::try_from(x.value).ok()) {
        let ik = keylet::mpt_issuance_key(&id);
        for who in [Some(*account), acct(top, 8, 3), acct(top, 8, 11)].into_iter().flatten() {
            w.push((keylet::mptoken_key(&ik, &who).0, Kind::Holding));
        }
        w.push((ik.0, Kind::Issuance));
    }
    // Credentials: the one a Credential transaction names, and those a transaction carries (an expired one is deleted).
    let ty = get(top, 7, 31).map(|x| x.value);
    let cred = match tt {
        TT_CREDENTIAL_CREATE => acct(top, 8, 24).map(|s| (s, *account)),
        TT_CREDENTIAL_ACCEPT => acct(top, 8, 4).map(|i| (*account, i)),
        TT_CREDENTIAL_DELETE => Some((acct(top, 8, 24).unwrap_or(*account), acct(top, 8, 4).unwrap_or(*account))),
        _ => None,
    };
    if let (Some((subject, issuer)), Some(ty)) = (cred, ty) {
        w.push((keylet::credential_key(&subject, &issuer, ty).0, Kind::Credential));
    }
    if let Some(ids) = get(top, 19, 5) {
        for id in ids.value.chunks_exact(32) {
            if let Ok(k) = <[u8; 32]>::try_from(id) {
                w.push((k, Kind::Credential));
            }
        }
    }
    // A DepositPreauth: of an account (Authorize, Unauthorize) or of credentials (AuthorizeCredentials,
    // UnauthorizeCredentials, sorted as `keylet::depositPreauth` sorts them).
    if tt == TT_DEPOSIT_PREAUTH {
        for f in [5, 6] {
            if let Some(a) = acct(top, 8, f) {
                w.push((keylet::deposit_preauth_key(account, &a).0, Kind::Preauth));
            }
        }
        for f in [26, 27] {
            if let Some(list) = get(top, 15, f).and_then(inner) {
                let mut pairs: Vec<([u8; 20], Vec<u8>)> = list
                    .iter()
                    .filter_map(|c| {
                        let o = inner(c)?;
                        Some((acct(&o, 8, 4)?, get(&o, 7, 31)?.value.to_vec()))
                    })
                    .collect();
                pairs.sort();
                w.push((keylet::deposit_preauth_credentials_key(account, &pairs).0, Kind::Preauth));
            }
        }
    }
    // The escrow a transaction makes, by its own sequence or ticket, or names (`escrow_key.rs` reads it).
    let own = || u32_of(top, 2, 4).filter(|s| *s != 0).or_else(|| u32_of(top, 2, 41));
    let escrow = match tt {
        1 => own().map(|n| (*account, n)),
        2 | 4 => acct(top, 8, 2).zip(u32_of(top, 2, 25)),
        _ => None,
    };
    w.extend(escrow.map(|(owner, n)| (keylet::escrow_key(&owner, n).0, Kind::Escrow)));
    w.extend(super::own_rules::writes(top, tt, account).into_iter().map(|k| (k, Kind::Own)));
    // A payment channel a transaction names (Fund, Claim; AlphaNet `c755b98`'s Rotate replaces its key).
    if matches!(tt, 14 | 15 | super::key_moves::TT_PAYCHAN_ROTATE) {
        if let Some(c) = get(top, 5, 22).and_then(|x| <[u8; 32]>::try_from(x.value).ok()) {
            w.push((c, Kind::Channel));
        }
    }
    if let Some(d) = acct(top, 8, 3) {
        w.push((root(&d), Kind::Destination));
    }
    w.push((root(account), Kind::Account));
    w
}

/// The entries of who may sign, and of what a firewall lets out, that a Batch's inner transactions may change, each for its
/// own account. The Batch's
/// result does not say whether they apply: `applyBatchTransactions` (`apply.cpp:447-509`) runs them in order, each on
/// what the ones before it left. AllOrNothing undoes all when one is not `tesSUCCESS`; UntilFailure stops there; OnlyOne
/// stops at the first `tesSUCCESS`; Independent runs them all. And only a closed ledger's build runs it
/// (`applyTransaction`, `apply.cpp:536-542`, from `BuildLedger.cpp:141`, `:258`): the open ledger applies the outer
/// transaction alone (`OpenLedger::applyOne`, `OpenLedger.cpp:172-189`).
fn authority_inside(top: &[Field<'_>]) -> Vec<([u8; 32], Kind)> {
    let mut out = Vec::new();
    for m in get(top, 15, 30).and_then(inner).unwrap_or_default() {
        let one = inner(&m).unwrap_or_default();
        let (Some(who), Some(tt)) = (acct(&one, 8, 1), super::preflight::tx_type(&one)) else { continue };
        out.extend(writes_of(&one, tt, &who).into_iter().filter(|(_, k)| *k == Kind::Authority || k.of_a_firewall()));
    }
    out
}

fn sha512_half(b: &[u8]) -> [u8; 32] {
    xrpl_core::crypto::signing::sha512_half(b)
}

/// Record a transaction the engine judged and kept: `Valid`, or `Held` (xrpld may still apply a held one; noting it
/// only makes later answers more careful). Nothing when the record is off, or the blob does not parse.
pub fn note_in_flight(tx_blob: &[u8]) -> bool {
    if !ON.load(Ordering::Relaxed) {
        return false;
    }
    let Some(top) = fields(tx_blob) else { return false };
    let Some(account) = acct(&top, 8, 1) else { return false };
    let tt = super::preflight::tx_type(&top).unwrap_or(u16::MAX);
    let hash = super::validate::transaction_hash(tx_blob).0;
    let mut f = flight();
    if f.iter().any(|e| e.hash == hash) {
        return false;
    }
    let sequence = u32_of(&top, 2, 4).filter(|s| *s != 0);
    let ticket = if sequence.is_none() { u32_of(&top, 2, 41) } else { None };
    let mut writes = writes_of(&top, tt, &account);
    let touched = touched(&top, tt, &account, &writes);
    // The entries `writes_of` does not name (a token in an amount, an inner transaction's), before the account's root.
    let more: Vec<_> = touched.keys.iter().filter(|(k, _)| !writes.iter().any(|(w, _)| w == k)).copied().collect();
    writes.splice(0..0, more);
    if tt == super::sign::TT_BATCH {
        writes.splice(0..0, authority_inside(&top));
    }
    let effect = effect_of(&top, tt);
    let last_ledger = u32_of(&top, 2, 27);
    let kept = OVERLAY.load(Ordering::Relaxed).then(|| {
        let held = || f.iter().filter_map(|e| e.kept.as_ref()?.blob.as_ref()).map(|b| b.len());
        let room = held().count() < super::ledger_overlay::MAX_KEPT
            && held().sum::<usize>() + tx_blob.len() <= super::ledger_overlay::MAX_KEPT_BYTES;
        super::ledger_overlay::Kept::of(tx_blob, &top, tt, room)
    });
    if kept.is_some() && f.len() >= MAX_RECORDED {
        NOT_TAKEN.fetch_max(last_ledger.unwrap_or(u32::MAX).max(1), Ordering::Relaxed);
        return false;
    }
    f.push(Arc::new(Pending { hash, account, sequence, ticket, last_ledger, tt, writes, effect, touched, kept }));
    true
}

/// What `top` changes in who may sign (SetRegularKey.cpp, SetAccount.cpp's asfDisableMaster, SignerListSet.cpp,
/// SetPasskeyList.cpp:81-115).
fn effect_of(top: &[Field<'_>], tt: u16) -> Option<Effect> {
    match tt {
        TT_SET_REGULAR_KEY => Some(Effect::RegularKey(acct(top, 8, 8))),
        TT_ACCOUNT_SET if u32_of(top, 2, 33) == Some(ASF_DISABLE_MASTER) => Some(Effect::Master(true)),
        TT_ACCOUNT_SET if u32_of(top, 2, 34) == Some(ASF_DISABLE_MASTER) => Some(Effect::Master(false)),
        TT_SIGNER_LIST_SET => {
            let quorum = u32_of(top, 2, 35).unwrap_or(0);
            if quorum == 0 {
                return Some(Effect::SignerList(None));
            }
            let mut entries = Vec::new();
            for e in get(top, 15, 4).and_then(inner).unwrap_or_default() {
                let o = inner(&e)?;
                let w = get(&o, 1, 3).and_then(|x| super::stobject::be_u16(x.value))?;
                entries.push((acct(&o, 8, 1)?, u32::from(w)));
            }
            entries.sort();
            Some(Effect::SignerList(Some((quorum, entries))))
        }
        super::key_moves::TT_QUANTUM_RECOVER if super::key_moves::applies() => {
            super::key_moves::recover_effect(top).map(|(owner, key, master)| Effect::Recover(owner, key, master))
        }
        t if t == super::passkey::TT_PASSKEY_LIST_SET => {
            let mut ids = Vec::new();
            for p in get(top, 15, 254).and_then(inner).unwrap_or_default() {
                let o = inner(&p)?;
                ids.push(xrpl_core::crypto::signing::public_key_to_account_id(get(&o, 7, 1)?.value));
            }
            Some(Effect::Passkeys(ids))
        }
        _ => None,
    }
}

/// L10b: the in-flight changes to who may sign, by account, the last arrival winning; and which of them a check read.
pub(crate) struct Overlay {
    regular_key: HashMap<[u8; 20], (Option<[u8; 20]>, String)>,
    master: HashMap<[u8; 20], (bool, String)>,
    signer_list: HashMap<[u8; 20], (Option<(u32, Vec<([u8; 20], u32)>)>, String)>,
    passkeys: HashMap<[u8; 20], (Vec<[u8; 20]>, String)>,
    used: RefCell<Vec<String>>,
}

impl Overlay {
    fn mark(&self, by: &str) {
        let mut u = self.used.borrow_mut();
        if !u.iter().any(|x| x == by) {
            u.push(by.to_string());
        }
    }
    /// The RegularKey after what is in flight: `Some(None)` removed, None not changed.
    pub(crate) fn regular_key(&self, a: &[u8; 20]) -> Option<Option<[u8; 20]>> {
        self.regular_key.get(a).map(|(v, by)| {
            self.mark(by);
            *v
        })
    }
    pub(crate) fn master_disabled(&self, a: &[u8; 20]) -> Option<bool> {
        self.master.get(a).map(|(v, by)| {
            self.mark(by);
            *v
        })
    }
    pub(crate) fn signer_list(&self, a: &[u8; 20]) -> Option<Option<(u32, Vec<([u8; 20], u32)>)>> {
        self.signer_list.get(a).map(|(v, by)| {
            self.mark(by);
            v.clone()
        })
    }
    pub(crate) fn passkeys(&self, a: &[u8; 20]) -> Option<Vec<[u8; 20]>> {
        self.passkeys.get(a).map(|(v, by)| {
            self.mark(by);
            v.clone()
        })
    }
    /// The in-flight transactions the check read, described.
    pub(crate) fn used(&self) -> Vec<String> {
        self.used.borrow().clone()
    }
}

/// The overlay for a check against a validated ledger (None: the overlay is off, or nothing in flight changes who may
/// sign).
pub(crate) fn overlay() -> Option<Overlay> {
    if !overlay_on() {
        return None;
    }
    let judging = JUDGING.with(|j| j.get());
    let f = flight();
    let mut o = Overlay {
        regular_key: HashMap::new(),
        master: HashMap::new(),
        signer_list: HashMap::new(),
        passkeys: HashMap::new(),
        used: RefCell::new(Vec::new()),
    };
    let mut any = false;
    for e in f.iter().filter(|e| Some(e.hash) != judging) {
        let Some(effect) = &e.effect else { continue };
        let by = describe(e, Kind::Authority);
        any = true;
        match effect {
            Effect::RegularKey(k) => {
                o.regular_key.insert(e.account, (*k, by));
            }
            Effect::Master(d) => {
                o.master.insert(e.account, (*d, by));
            }
            Effect::SignerList(l) => {
                o.signer_list.insert(e.account, (l.clone(), by));
            }
            Effect::Passkeys(p) => {
                o.passkeys.insert(e.account, (p.clone(), by));
            }
            Effect::Recover(owner, key, master) => {
                o.regular_key.insert(*owner, (Some(*key), by.clone()));
                if *master {
                    o.master.insert(*owner, (true, by));
                }
            }
        }
    }
    any.then_some(o)
}

/// Forget what a validated ledger settled: a transaction whose account's sequence has passed it (applied, or its
/// sequence used by another), one whose ticket is used (applied, or the ticket used by another or deleted), or one
/// whose LastLedgerSequence is behind `validated`. A ticket is used when the account's sequence is past its number
/// and the ledger does not hold it (`checkSeqProxy`'s `tefNO_TICKET`); before that it may still be created
/// (`terPRE_TICKET`). The account's root is read after the ticket: a state that cannot be read settles nothing.
pub fn prune_in_flight(validated: u32, state: State<'_>) {
    let mut f = flight();
    let before = f.len();
    f.retain(|e| {
        if e.last_ledger.is_some_and(|l| validated > l) {
            return false;
        }
        let ticket_held = e.ticket.is_some_and(|t| state(&keylet::ticket_key(&e.account, t).0).is_some());
        match (e.sequence.or(e.ticket), super::preclaim::read_account(state, &e.account)) {
            (Some(s), Some(root)) => ticket_held || root.sequence <= s,
            _ => true,
        }
    });
    if VALIDATED.swap(validated, Ordering::Relaxed) != validated || f.len() != before {
        EPOCH.fetch_add(1, Ordering::Relaxed);
    }
    let not_taken = NOT_TAKEN.load(Ordering::Relaxed);
    if not_taken != u32::MAX && validated > not_taken {
        NOT_TAKEN.store(0, Ordering::Relaxed);
    }
}

/// What a check that read `reads` should know: the in-flight transaction (not `hash` itself) that writes one of them.
pub(crate) struct Hit {
    pub note: String,
    /// The note of an in-flight transaction that changes who may sign for an entry the check read. With the overlay on,
    /// only one whose change the overlay does not hold (inside a Batch): the check itself has judged the others.
    pub authority: Option<String>,
    /// The note of one that changes what an account's firewall lets out, in an entry the check read.
    pub firewall: Option<String>,
}

/// A pending transaction as the notes name it.
pub(crate) fn name(e: &Pending) -> String {
    let h: String = e.hash.iter().take(8).map(|b| format!("{b:02X}")).collect();
    format!(
        "{} {h}… from {} (not yet in a validated ledger)",
        type_name(e.tt),
        xrpl_core::address::encode_account_id(&e.account)
    )
}

fn describe(e: &Pending, kind: Kind) -> String {
    format!("{} changes {}", name(e), kind.words())
}

/// A pending transaction (not `hash` itself) that does not name every entry it writes: what it is, and why.
pub(crate) fn names_nothing(hash: &[u8; 32]) -> Option<String> {
    if !ON.load(Ordering::Relaxed) || !CONSIDERED.load(Ordering::Relaxed) {
        return None;
    }
    flight().iter().filter(|e| e.hash != *hash).find_map(|e| Some(format!("{}: {}", name(e), e.touched.wide?)))
}

pub(crate) fn hit(hash: &[u8; 32], reads: &[[u8; 32]]) -> Option<Hit> {
    if !ON.load(Ordering::Relaxed) || !CONSIDERED.load(Ordering::Relaxed) {
        return None;
    }
    let f = flight();
    let mut first = None;
    let mut authority = None;
    let mut not_held = None;
    let mut firewall = None;
    let overlay = overlay_on();
    for e in f.iter().filter(|e| e.hash != *hash) {
        for (k, kind) in &e.writes {
            if reads.contains(k) {
                first.get_or_insert_with(|| describe(e, *kind));
                if kind.of_a_firewall() {
                    firewall.get_or_insert_with(|| describe(e, *kind));
                }
                if *kind == Kind::Authority {
                    authority.get_or_insert_with(|| describe(e, *kind));
                    if !overlay || e.effect.is_none() {
                        not_held.get_or_insert_with(|| describe(e, *kind));
                    }
                }
            }
        }
    }
    let note = first?;
    NOTE.with(|n| *n.borrow_mut() = Some(authority.unwrap_or_else(|| note.clone())));
    Some(Hit { note, authority: not_held, firewall })
}
