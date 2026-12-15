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
//!   asfDisableMaster, PasskeyListSet);
//! - a predicted result becomes `Unknown`, naming the in-flight transaction;
//! - a `Valid` verdict stays `Valid`, with the note.
//!
//! It never adds a refusal. What it cannot see: transactions the engine never judged, and the order xrpld applies them
//! in. A PQKeySet publishes or deletes a key that references name (`PQKeySet.cpp:160-204`), not who may sign: a
//! reference to a key not yet published is already held (`terNO_PQ_KEY`), and one to a key being deleted is noted.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use xrpl_ledger::ledger::keylet;

use super::sign::State;
use super::stobject::{account20, be_u32, fields, get, inner, Field};

static ON: AtomicBool = AtomicBool::new(false);
static CONSIDERED: AtomicBool = AtomicBool::new(true);
static FLIGHT: Mutex<Vec<Entry>> = Mutex::new(Vec::new());

thread_local! {
    static NOTE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// What an in-flight transaction changes in an entry it writes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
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
}

impl Kind {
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
        }
    }
}

#[derive(Clone, Debug)]
struct Entry {
    hash: [u8; 32],
    account: [u8; 20],
    sequence: Option<u32>,
    last_ledger: Option<u32>,
    tt: u16,
    writes: Vec<([u8; 32], Kind)>,
}

/// Turn the in-flight record on (off by default; `pq_mempool_check --in-flight on`). Off, nothing is recorded or
/// consulted. Turning it on or off forgets what was recorded.
pub fn set_in_flight(on: bool) {
    ON.store(on, Ordering::Relaxed);
    FLIGHT.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// L10b: the signing-authority check also runs on the overlay of in-flight changes to who may sign (the switch only:
/// nothing is overlaid yet).
pub fn set_in_flight_overlay(_on: bool) {}

/// Whether the checks consult the record (true unless set): `pq_mempool_check` judges against xrpld's open ledger too,
/// where the in-flight transactions already are, and turns it off there.
pub fn set_in_flight_considered(on: bool) {
    CONSIDERED.store(on, Ordering::Relaxed);
}

/// The number of transactions in flight.
pub fn in_flight_count() -> usize {
    FLIGHT.lock().unwrap_or_else(|e| e.into_inner()).len()
}

/// Why this thread's last check named an in-flight transaction (None: it named none).
pub fn in_flight_note() -> Option<String> {
    NOTE.with(|n| n.borrow().clone())
}

pub(crate) fn forget_note() {
    NOTE.with(|n| *n.borrow_mut() = None);
}

const TT_PAYMENT: u16 = 0;
const TT_ACCOUNT_SET: u16 = 3;
const TT_SET_REGULAR_KEY: u16 = 5;
const TT_SIGNER_LIST_SET: u16 = 12;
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
        85 => "ConfidentialMPTConvert",
        86 => "ConfidentialMPTMergeInbox",
        87 => "ConfidentialMPTConvertBack",
        88 => "ConfidentialMPTSend",
        89 => "ConfidentialMPTClawback",
        t if t == super::passkey::TT_PASSKEY_LIST_SET => "PasskeyListSet",
        t if t == crate::pq::numbers().pq_key_set => "PQKeySet",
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
fn writes_of(top: &[Field<'_>], tt: u16, account: &[u8; 20]) -> Vec<([u8; 32], Kind)> {
    let root = |id: &[u8; 20]| keylet::account_root_key(id).0;
    let n = crate::pq::numbers();
    let mut w = Vec::new();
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
    if let Some(d) = acct(top, 8, 3) {
        w.push((root(&d), Kind::Destination));
    }
    w.push((root(account), Kind::Account));
    w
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
    let mut f = FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
    if f.iter().any(|e| e.hash == hash) {
        return false;
    }
    // A ticketed transaction (Sequence 0) is settled only by its LastLedgerSequence here.
    let sequence = u32_of(&top, 2, 4).filter(|s| *s != 0);
    let writes = writes_of(&top, tt, &account);
    f.push(Entry { hash, account, sequence, last_ledger: u32_of(&top, 2, 27), tt, writes });
    true
}

/// Forget what a validated ledger settled: a transaction whose account's sequence has passed it (applied, or its
/// sequence used by another), or whose LastLedgerSequence is behind `validated`.
pub fn prune_in_flight(validated: u32, state: State<'_>) {
    let mut f = FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
    f.retain(|e| {
        if e.last_ledger.is_some_and(|l| validated > l) {
            return false;
        }
        match (e.sequence, super::preclaim::read_account(state, &e.account)) {
            (Some(s), Some(root)) => root.sequence <= s,
            _ => true,
        }
    });
}

/// What a check that read `reads` should know: the in-flight transaction (not `hash` itself) that writes one of them.
pub(crate) struct Hit {
    pub note: String,
    /// The note of an in-flight transaction that changes who may sign for an entry the check read.
    pub authority: Option<String>,
}

fn describe(e: &Entry, kind: Kind) -> String {
    let h: String = e.hash.iter().take(8).map(|b| format!("{b:02X}")).collect();
    format!(
        "{} {h}… from {} (not yet in a validated ledger) changes {}",
        type_name(e.tt),
        xrpl_core::address::encode_account_id(&e.account),
        kind.words()
    )
}

pub(crate) fn hit(hash: &[u8; 32], reads: &[[u8; 32]]) -> Option<Hit> {
    if !ON.load(Ordering::Relaxed) || !CONSIDERED.load(Ordering::Relaxed) {
        return None;
    }
    let f = FLIGHT.lock().unwrap_or_else(|e| e.into_inner());
    let mut first = None;
    let mut authority = None;
    for e in f.iter().filter(|e| e.hash != *hash) {
        for (k, kind) in &e.writes {
            if reads.contains(k) {
                first.get_or_insert_with(|| describe(e, *kind));
                if *kind == Kind::Authority {
                    authority.get_or_insert_with(|| describe(e, *kind));
                }
            }
        }
    }
    let note = first?;
    NOTE.with(|n| *n.borrow_mut() = Some(authority.clone().unwrap_or_else(|| note.clone())));
    Some(Hit { note, authority })
}
