//! Feature `pq`, AlphaNet's profile, with the in-flight overlay on ([`super::set_in_flight_overlay`]): the Lether half
//! of option B (`docs/post-quantum/open-ledger-2026-12-15.md` §10). The entries a confidential prediction reads, as
//! xrpld's open ledger would hold them: the validated state, and on top of it what each pending transaction writes, in
//! the order they arrived. A later prediction is made against that.
//!
//! **A pending transaction writes only what is certain.** It must be `Valid`, in sequence, payable, of a type ported
//! here, and its own result, predicted against the same overlay, `tesSUCCESS`. Then its `doApply` is applied:
//! - the seven confidential types (`confidential/effects.rs`);
//! - CredentialCreate, CredentialAccept, CredentialDelete, DepositPreauth, and an AccountSet that sets or clears
//!   asfDepositAuth or asfRequireDest and nothing else ([`classic`]);
//! - a direct XRP Payment moves only its sender's sequence and a bound on its balance.
//!
//! **Everything else makes the entries it may write unclear** (`touched`): a prediction that reads one is
//! `Unknown`, naming the transaction and why. A transaction whose entries cannot be told from its own fields
//! ([`names_its_entries`]) makes every confidential prediction `Unknown` while it is pending.
//!
//! **Bounds.** At most [`MAX_KEPT`] pending transactions and [`MAX_KEPT_BYTES`] of them are applied. A proof is
//! verified once for a statement ([`proof`]): the checks after it read the verdict. One check makes at most
//! [`PROOFS_PER_CHECK`] verifications for pending transactions; one it has no budget for is unclear until a later check.
//! The overlay is kept between checks: a new pending transaction is applied on top of it, and it is built again, the
//! proofs' verdicts kept, when a validated ledger arrives.
//!
//! Citations are `file:line` in XRPLF's code for AlphaNet with the three branches of `c755b98` merged (`T` is
//! `src/libxrpl/tx/transactors`).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};

use xrpl_ledger::ledger::keylet;

use super::confidential::{self, effects::Entry, effects::Write, Prediction};
use super::context::amendment_enabled;
use super::in_flight::{self, Kind, Pending};
use super::sign::State;
use super::stobject::{account20, be_u32, fields, get, inner, is_native, xrp_drops, Field};

/// The most pending transactions the overlay applies.
pub(crate) const MAX_KEPT: usize = 256;
/// The most bytes of them it keeps (a Send is about 51,000 bytes, a Migrate about 280,000).
pub(crate) const MAX_KEPT_BYTES: usize = 16 << 20;
/// The proofs of pending transactions one check verifies, and the signatures of those no check judged.
const PROOFS_PER_CHECK: u32 = 4;
const SIGNATURES_PER_CHECK: u32 = 32;
/// The verdicts kept: of proofs, and of whole transactions.
const MAX_VERDICTS: usize = 4_096;

type F = (u8, u8);
const FLAGS: F = (2, 2);
const SEQUENCE: F = (2, 4);
const EXPIRATION: F = (2, 10);
const OWNER_COUNT: F = (2, 13);
const SET_FLAG: F = (2, 33);
const CLEAR_FLAG: F = (2, 34);
const TICKET_SEQUENCE: F = (2, 41);
const AMOUNT: F = (6, 1);
const BALANCE: F = (6, 2);
const FEE: F = (6, 8);
const URI: F = (7, 5);
const CREDENTIAL_TYPE: F = (7, 31);
const ISSUER: F = (8, 4);
const DESTINATION: F = (8, 3);
const AUTHORIZE: F = (8, 5);
const UNAUTHORIZE: F = (8, 6);
const HOLDER: F = (8, 11);
const SUBJECT: F = (8, 24);
const SPONSOR: F = (8, 27);
const ACCOUNT: F = (8, 1);
const AUTHORIZE_CREDENTIALS: F = (15, 26);
const UNAUTHORIZE_CREDENTIALS: F = (15, 27);
const RAW_TRANSACTIONS: F = (15, 30);
const CREDENTIAL_IDS: F = (19, 5);
const ISSUANCE_ID: F = (21, 1);
const PATHS: F = (18, 1);

const LT_ACCOUNT_ROOT: u16 = 0x61;
const LT_DEPOSIT_PREAUTH: u16 = 0x70;
const LT_CREDENTIAL: u16 = 0x81;
const LSF_ACCEPTED: u32 = 0x0001_0000;
const LSF_REQUIRE_DEST_TAG: u32 = 0x0002_0000;
const LSF_DEPOSIT_AUTH: u32 = 0x0100_0000;
const ASF_REQUIRE_DEST: u32 = 1;
const ASF_DEPOSIT_AUTH: u32 = 9;
const TF_FULLY_CANONICAL_SIG: u32 = 0x8000_0000;

/// The common fields a transaction may carry and still be applied here (`TxFormats.cpp`'s, less those that change what
/// it does or when: AccountTxnID, TicketSequence, Delegate, Sponsor and its fields, OperationLimit).
const PLAIN_COMMON: [F; 13] = [(1, 2), (2, 1), FLAGS, (2, 3), SEQUENCE, (2, 27), FEE, (7, 3), (7, 4), ACCOUNT, (15, 3),
                               (15, 9), (14, 254)];

fn val<'a>(o: &[Field<'a>], f: F) -> Option<&'a [u8]> {
    get(o, f.0, f.1).map(|x| x.value)
}

fn acct(o: &[Field<'_>], f: F) -> Option<[u8; 20]> {
    val(o, f).and_then(account20)
}

fn u32_of(o: &[Field<'_>], f: F) -> Option<u32> {
    val(o, f).and_then(be_u32)
}

fn root_key(id: &[u8; 20]) -> [u8; 32] {
    keylet::account_root_key(id).0
}

// ---- what a transaction may write -------------------------------------------------------------------------------------

/// What a transaction may write among the entries a confidential prediction reads, told from its own fields. The record
/// (option A, `in_flight.rs`) and the overlay both read this.
#[derive(Clone, Debug, Default)]
pub(crate) struct Touched {
    /// The entries, the most telling first, and what of each it changes.
    pub(crate) keys: Vec<([u8; 32], Kind)>,
    /// An account whose root this may create.
    creates: Vec<[u8; 20]>,
    /// The entries cannot be told from its fields: why.
    pub(crate) wide: Option<&'static str>,
    /// It may take XRP from an account that did not send it (an offer crossed, a check cashed).
    debits: bool,
}

/// What this overlay does with a pending transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Class {
    /// A direct XRP Payment of so many drops.
    Xrp(u64),
    /// Its effects are ported.
    Ported,
    /// They are not: why.
    Unported(&'static str),
}

/// What the record keeps of a pending transaction for the overlay.
#[derive(Clone, Debug)]
pub(crate) struct Kept {
    class: Class,
    fee: u64,
    /// Its bytes, for a transaction whose effects or sequence count.
    pub(crate) blob: Option<Arc<[u8]>>,
}

/// The types whose writes, among the entries a confidential prediction reads, are named by their own fields. The rest
/// reach entries they do not name (an escrow's or a vault's token, a contract's calls, an account's objects).
fn names_its_entries(tt: u16) -> bool {
    matches!(tt,
        0 | 1 | 3 | 5 | 7 | 8 | 10 | 12..=14 | 16..=20 | 25..=28 | 30 | 49..=52 | 54..=64 | 71 | 85..=89 | 92 | 93
        | 198 | 199 | 201 | 214..=217 | 242 | 253 | 254)
}

/// The types with a confidential prediction the overlay answers.
pub(crate) fn covers(tt: u16) -> bool {
    confidential::applies()
        && matches!(tt, confidential::TT_ISSUANCE_SET | confidential::TT_CONVERT..=confidential::TT_CLAWBACK | confidential::TT_MIGRATE)
}

/// Whether a transaction's prediction reads a token's entries: the types [`covers`] has, the ballot types, and AlphaNet's
/// own types whose rules the engine has (`own_rules.rs`), which read balances, freezes and one another's entries.
pub(crate) fn reads_tokens(tx_blob: &[u8]) -> bool {
    let Some(top) = fields(tx_blob) else { return false };
    let tt = super::preflight::tx_type(&top);
    tt.is_some_and(|tt| covers(tt) || super::known_types::tells(&top) || super::own_rules::has(tt) || (confidential::applies() && confidential::is_ballot(tt)))
}

/// Every MPTokenIssuanceID an amount or an issue names, at any depth (`STAmount`: a 33-byte MPT amount ends with it;
/// `STIssue`: `stobject::mpt_of_issue`).
fn tokens_named(f: &[Field<'_>], out: &mut Vec<[u8; 24]>) {
    for x in f {
        match (x.t, x.value.len()) {
            (6, 33) => out.extend(<[u8; 24]>::try_from(&x.value[9..])),
            (24, 44) => out.extend(super::stobject::mpt_of_issue(x.value)),
            (21, 24) => out.extend(<[u8; 24]>::try_from(x.value)),
            (14 | 15, _) => tokens_named(&inner(x).unwrap_or_default(), out),
            _ => {}
        }
    }
}

/// See [`Touched`]; `writes` are the entries the record names for the same transaction (`in_flight::writes_of`).
pub(crate) fn touched(top: &[Field<'_>], tt: u16, account: &[u8; 20], writes: &[([u8; 32], Kind)]) -> Touched {
    touched_at(top, tt, account, writes, 0)
}

fn touched_at(top: &[Field<'_>], tt: u16, account: &[u8; 20], writes: &[([u8; 32], Kind)], depth: u8) -> Touched {
    let mut t = Touched::default();
    if !names_its_entries(tt) {
        t.wide = Some("its fields do not name every entry it writes");
        return t;
    }
    // A Batch: each inner transaction, of its own account.
    if tt == super::sign::TT_BATCH {
        for m in get(top, RAW_TRANSACTIONS.0, RAW_TRANSACTIONS.1).and_then(inner).unwrap_or_default() {
            let one = inner(&m).unwrap_or_default();
            let itt = super::preflight::tx_type(&one).unwrap_or(u16::MAX);
            let Some(who) = acct(&one, ACCOUNT).filter(|_| depth == 0) else {
                t.wide = Some("an inner transaction is not read");
                return t;
            };
            let i = touched_at(&one, itt, &who, &in_flight::writes_of(&one, itt, &who), depth + 1);
            t.keys.push((root_key(&who), Kind::Account));
            t.keys.extend(i.keys);
            t.creates.extend(i.creates);
            t.wide = t.wide.or(i.wide);
            t.debits |= i.debits;
        }
        return t;
    }
    let id = val(top, ISSUANCE_ID).and_then(|v| <[u8; 24]>::try_from(v).ok());
    let holder = acct(top, HOLDER);
    let dest = acct(top, DESTINATION);
    let token = |id: &[u8; 24], who: &[u8; 20]| (keylet::mptoken_key(&keylet::mpt_issuance_key(id), who).0, Kind::Holding);
    let issuance = |id: &[u8; 24]| (keylet::mpt_issuance_key(id).0, Kind::Issuance);
    match (tt, id) {
        // `MPTokenIssuanceSet.cpp:445-452`: the Holder's MPToken, or the issuance.
        (56, Some(id)) => t.keys.push(holder.map_or_else(|| issuance(&id), |h| token(&id, &h))),
        // `MPTokenHelpers.cpp:209-340`: the Holder's MPToken, or the account's own.
        (57, Some(id)) => t.keys.push(token(&id, &holder.unwrap_or(*account))),
        (86 | 254, Some(id)) => t.keys.push(token(&id, account)),
        (88, Some(id)) => t.keys.extend([Some(*account), dest].into_iter().flatten().map(|w| token(&id, &w))),
        // Every other type with a MPTokenIssuanceID: the parties' MPTokens and the issuance.
        (_, Some(id)) => {
            t.keys.extend([Some(*account), dest, holder].into_iter().flatten().map(|w| token(&id, &w)));
            t.keys.push(issuance(&id));
        }
        // MPTokenIssuanceCreate: the issuance of its sequence or ticket.
        (54, None) => {
            let seq = u32_of(top, SEQUENCE).filter(|s| *s != 0).or_else(|| u32_of(top, TICKET_SEQUENCE)).unwrap_or(0);
            let mut id = [0u8; 24];
            id[..4].copy_from_slice(&seq.to_be_bytes());
            id[4..].copy_from_slice(account);
            t.keys.push(issuance(&id));
        }
        (0, None) if get(top, PATHS.0, PATHS.1).is_some() => t.wide = Some("a payment's paths are not read"),
        _ => {
            // A token named in an amount. A Payment of it with no other amount, and a Clawback, move it between the
            // parties; between two holders the outstanding amount stays. Any other type may reach another holder: the
            // issuance is unclear, and every prediction about the token reads it.
            let mut ids = Vec::new();
            tokens_named(top, &mut ids);
            ids.sort_unstable();
            ids.dedup();
            let amounts = top.iter().filter(|x| x.t == 6 && (x.t, x.f) != FEE).count();
            for id in &ids {
                let parties = [Some(*account), dest, holder];
                t.keys.extend(parties.into_iter().flatten().map(|w| token(id, &w)));
                let direct = tt == 0 && amounts == 1;
                if !direct || parties.iter().flatten().any(|w| w[..] == id[4..]) {
                    t.keys.push(issuance(id));
                }
            }
        }
    }
    // The credentials, the DepositPreauths and the ballots, as the record names them.
    t.keys.extend(writes.iter().filter(|(_, k)| matches!(k, Kind::Credential | Kind::Preauth | Kind::Ballot)));
    // The roots whose flags a prediction reads: an AccountSet's; a vote's (its lock is on the voter's MPToken, which
    // no field names, and every prediction about that MPToken reads the voter's root); a QuantumRecover's Owner.
    if matches!(tt, 3 | 214..=217) {
        t.keys.push((root_key(account), if tt == 3 { Kind::Flags } else { Kind::VoteLock }));
    }
    if tt == super::key_moves::TT_QUANTUM_RECOVER {
        t.keys.extend(acct(top, (8, 2)).map(|o| (root_key(&o), Kind::Authority)));
    }
    t.creates.extend(dest);
    t.debits = matches!(tt, 7 | 17) || (tt == 0 && get(top, 6, 9).is_some());
    let mut seen = std::collections::HashSet::new();
    t.keys.retain(|(k, _)| seen.insert(*k));
    t
}

/// Whether `top` has only the plain common fields and `more`, and no flag but tfFullyCanonicalSig.
fn plain(top: &[Field<'_>], more: &[F]) -> bool {
    u32_of(top, FLAGS).unwrap_or(0) & !TF_FULLY_CANONICAL_SIG == 0
        && top.iter().all(|x| PLAIN_COMMON.contains(&(x.t, x.f)) || more.contains(&(x.t, x.f)))
}

fn class(top: &[Field<'_>], tt: u16) -> Class {
    if u32_of(top, SEQUENCE).unwrap_or(0) == 0 {
        return Class::Unported("it uses a ticket, whose place among the others is not known");
    }
    let known: &[F] = match tt {
        0 => &[AMOUNT, DESTINATION, (2, 14), (5, 17)],
        3 => &[SET_FLAG, CLEAR_FLAG],
        19 => &[AUTHORIZE, UNAUTHORIZE, AUTHORIZE_CREDENTIALS, UNAUTHORIZE_CREDENTIALS],
        58 => &[SUBJECT, CREDENTIAL_TYPE, EXPIRATION, URI],
        59 => &[ISSUER, CREDENTIAL_TYPE],
        60 => &[SUBJECT, ISSUER, CREDENTIAL_TYPE],
        // The template (`confidential::structure`) limits these to their own fields: all but the common ones.
        t if covers(t) => &[ISSUANCE_ID, HOLDER, (3, 26), (7, 37), (7, 36), (7, 35), (7, 38), (7, 39), (7, 40), (7, 41),
                            DESTINATION, (2, 14), CREDENTIAL_IDS],
        _ => return Class::Unported("its effects are not ported"),
    };
    if tt == 0 && val(top, AMOUNT).is_some_and(|a| !is_native(a)) {
        return Class::Unported("a payment of a token is not ported");
    }
    if !plain(top, known) {
        return Class::Unported("a field or a flag it carries is not ported");
    }
    if tt != 0 {
        return Class::Ported;
    }
    // A direct XRP Payment that xrpld's preflight accepts (`Payment.cpp`: an amount above 0, not to oneself).
    match val(top, AMOUNT).and_then(xrp_drops) {
        Some(n) if n > 0 && acct(top, DESTINATION).is_some_and(|d| Some(d) != acct(top, ACCOUNT)) => Class::Xrp(n),
        _ => Class::Unported("a payment xrpld may refuse"),
    }
}

impl Kept {
    pub(crate) fn of(tx_blob: &[u8], top: &[Field<'_>], tt: u16, room: bool) -> Self {
        let mut class = class(top, tt);
        if !room && !matches!(class, Class::Unported(_)) {
            class = Class::Unported("more are pending than the overlay applies");
        }
        let blob = (!matches!(class, Class::Unported(_))).then(|| Arc::from(tx_blob));
        Kept {
            class,
            fee: val(top, FEE).and_then(xrp_drops).unwrap_or(0),
            blob,
        }
    }
}

// ---- verdicts kept ----------------------------------------------------------------------------------------------------

/// The newest [`MAX_VERDICTS`] verdicts, by hash.
#[derive(Default)]
struct Verdicts {
    of: HashMap<[u8; 32], bool>,
    order: VecDeque<[u8; 32]>,
}

impl Verdicts {
    fn put(&mut self, k: [u8; 32], ok: bool) {
        if self.of.insert(k, ok).is_none() {
            self.order.push_back(k);
            if self.order.len() > MAX_VERDICTS {
                if let Some(old) = self.order.pop_front() {
                    self.of.remove(&old);
                }
            }
        }
    }
}

static PROOFS: LazyLock<Mutex<Verdicts>> = LazyLock::new(Mutex::default);
static JUDGED: LazyLock<Mutex<Verdicts>> = LazyLock::new(Mutex::default);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// How this thread's proofs are checked.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Proofs {
    /// Each one verified (the overlay is off).
    Each,
    /// A verdict kept is read; a new one is verified and kept.
    Kept,
    /// The same, with so many new ones left.
    Budget(u32),
}

thread_local! {
    static HOW: Cell<Proofs> = const { Cell::new(Proofs::Each) };
    /// A proof was not checked: the budget was used.
    static UNCHECKED: Cell<bool> = const { Cell::new(false) };
}

/// A proof's verdict. With the overlay off, `verify()`. On, the verdict kept for the same relation and the same public
/// inputs (`parts`: the proof, its context, the keys and the ciphertexts, in full), or `verify()`, kept.
pub(crate) fn proof(relation: &str, parts: &[&[u8]], verify: impl FnOnce() -> bool) -> bool {
    #[cfg(test)]
    if tests::EVERY_PROOF_HOLDS.with(Cell::get) {
        return true;
    }
    let how = HOW.with(Cell::get);
    if how == Proofs::Each {
        return verify();
    }
    let mut b = Vec::with_capacity(64 + parts.iter().map(|p| p.len() + 8).sum::<usize>());
    for p in std::iter::once(relation.as_bytes()).chain(parts.iter().copied()) {
        b.extend_from_slice(&(p.len() as u64).to_be_bytes());
        b.extend_from_slice(p);
    }
    let key = xrpl_core::crypto::signing::sha512_half(&b);
    if let Some(ok) = lock(&PROOFS).of.get(&key) {
        return *ok;
    }
    match how {
        Proofs::Budget(0) => {
            UNCHECKED.with(|u| u.set(true));
            return false;
        }
        Proofs::Budget(n) => HOW.with(|h| h.set(Proofs::Budget(n - 1))),
        _ => {}
    }
    let ok = verify();
    lock(&PROOFS).put(key, ok);
    ok
}

/// Whether the check just made called the transaction `Valid`: what it may write later turns on it.
pub(crate) fn judged(hash: &[u8; 32], valid: bool) {
    lock(&JUDGED).put(*hash, valid);
}

// ---- the overlay ------------------------------------------------------------------------------------------------------

type Name = Arc<str>;

#[derive(Clone)]
struct Node {
    /// What the state held when the first pending transaction wrote it: a state that holds another entry now is
    /// another ledger, and the overlay is built again.
    base: Option<Arc<[u8]>>,
    now: Option<Arc<[u8]>>,
    by: Vec<Name>,
}

/// A sender's place in the overlay.
#[derive(Clone)]
struct Sender {
    /// The sequence of its validated root, and the next one after what is pending.
    base: u32,
    next: u32,
    /// Its balance is at least this, and its owner count at most this.
    balance: u64,
    owners: u32,
    by: Vec<Name>,
}

#[derive(Clone, Default)]
struct View {
    epoch: u64,
    close: Option<u32>,
    /// How many of the record's transactions it holds.
    applied: usize,
    /// A pending transaction was not judged for want of budget: the next check builds it again.
    incomplete: bool,
    nodes: HashMap<[u8; 32], Node>,
    senders: HashMap<[u8; 20], Sender>,
    /// Entries a pending transaction may write in a way not known: why.
    unclear: HashMap<[u8; 32], Name>,
    /// Accounts whose sequence, balance and owner count are not known: why.
    broken: HashMap<[u8; 20], Name>,
    everything: Option<Name>,
    debits: Option<Name>,
}

/// The overlay's entries, read as a state; what was read is kept.
struct Reader<'a> {
    view: &'a View,
    state: State<'a>,
    used: RefCell<Vec<Name>>,
    unclear: RefCell<Option<Name>>,
    stale: Cell<bool>,
}

impl<'a> Reader<'a> {
    fn new(view: &'a View, state: State<'a>) -> Self {
        Reader { view, state, used: RefCell::default(), unclear: RefCell::default(), stale: Cell::new(false) }
    }
    fn uses(&self, by: &[Name]) {
        let mut u = self.used.borrow_mut();
        for b in by {
            if !u.contains(b) {
                u.push(b.clone());
            }
        }
    }
    fn get(&self, k: &[u8; 32]) -> Option<Vec<u8>> {
        if let Some(why) = self.view.unclear.get(k) {
            self.unclear.borrow_mut().get_or_insert_with(|| why.clone());
        }
        let below = (self.state)(k);
        let Some(n) = self.view.nodes.get(k) else { return below };
        if below.as_deref() != n.base.as_deref() {
            self.stale.set(true);
        }
        self.uses(&n.by);
        n.now.as_deref().map(<[u8]>::to_vec)
    }
    /// A typed read.
    fn entry(&self, k: &[u8; 32], ty: u16) -> Option<Vec<u8>> {
        let b = self.get(k)?;
        let f = fields(&b)?;
        (val(&f, (1, 1)) == Some(&ty.to_be_bytes()[..])).then_some(b)
    }
    fn root(&self, id: &[u8; 20]) -> Option<Vec<u8>> {
        self.entry(&root_key(id), LT_ACCOUNT_ROOT)
    }
}

static VIEW: Mutex<Option<Arc<View>>> = Mutex::new(None);

/// Forget the overlay and the verdicts.
pub(crate) fn clear() {
    *lock(&VIEW) = None;
    *lock(&PROOFS) = Verdicts::default();
    *lock(&JUDGED) = Verdicts::default();
}

/// What one check may still do for pending transactions.
struct Budget {
    proofs: u32,
    signatures: u32,
}

/// Why a pending transaction writes nothing here.
enum Not {
    /// A validated ledger settled it: its sequence is used.
    Settled,
    Unclear(String),
    /// This check has no budget left to judge it.
    Later,
}

impl From<&str> for Not {
    fn from(s: &str) -> Self {
        Not::Unclear(s.to_string())
    }
}

impl From<String> for Not {
    fn from(s: String) -> Self {
        Not::Unclear(s)
    }
}

/// A reason quoted inside another: its start, so that a chain of them stays short.
fn start_of(why: &str) -> String {
    const LONGEST: usize = 240;
    if why.chars().count() <= LONGEST {
        return why.to_string();
    }
    why.chars().take(LONGEST).chain(std::iter::once('…')).collect()
}

impl View {
    fn new(epoch: u64, close: Option<u32>) -> Self {
        View { epoch, close, ..View::default() }
    }

    /// The sender's place: what is pending left it, or its validated root's.
    fn sender(&self, account: &[u8; 20], state: State<'_>) -> Option<Sender> {
        if let Some(s) = self.senders.get(account) {
            return Some(s.clone());
        }
        let raw = state(&root_key(account))?;
        let f = fields(&raw)?;
        let sequence = u32_of(&f, SEQUENCE)?;
        Some(Sender {
            base: sequence,
            next: sequence,
            balance: val(&f, BALANCE).and_then(xrp_drops).unwrap_or(0),
            owners: u32_of(&f, OWNER_COUNT).unwrap_or(0),
            by: Vec::new(),
        })
    }

    /// Apply one pending transaction, or note what it makes unclear.
    fn fold(&mut self, e: &Pending, same_sequence: bool, state: State<'_>, budget: &mut Budget) {
        self.applied += 1;
        let Some(kept) = &e.kept else {
            // Noted before the overlay was turned on: what it writes was not kept.
            self.everything.get_or_insert_with(|| format!("{}: noted before the overlay was on", in_flight::name(e)).into());
            return;
        };
        let name: Name = in_flight::name(e).into();
        let why = match self.outcome(e, kept, same_sequence, state, budget) {
            Ok((writes, sender)) => {
                for (k, now) in writes {
                    let n = self.nodes.entry(k).or_insert_with(|| {
                        let base: Option<Arc<[u8]>> = state(&k).map(Arc::from);
                        Node { base, now: None, by: Vec::new() }
                    });
                    n.now = now.map(Arc::from);
                    n.by.push(name.clone());
                }
                let mut sender = sender;
                sender.by.push(name.clone());
                self.senders.insert(e.account, sender);
                if let Class::Xrp(_) = kept.class {
                    self.created(e, &format!("{name}: it may create this account").into(), state);
                }
                return;
            }
            Err(Not::Settled) => return,
            Err(Not::Later) => {
                self.incomplete = true;
                "not judged yet".to_string()
            }
            Err(Not::Unclear(why)) => why,
        };
        let why: Name = format!("{name}: {why}").into();
        self.broken.entry(e.account).or_insert_with(|| why.clone());
        for (k, _) in &e.touched.keys {
            self.unclear.entry(*k).or_insert_with(|| why.clone());
        }
        self.created(e, &why, state);
        if e.touched.wide.is_some() {
            self.everything.get_or_insert_with(|| why.clone());
        }
        if e.touched.debits {
            self.debits.get_or_insert_with(|| why.clone());
        }
    }

    /// A destination that has no root yet: whether it has one now is not known.
    fn created(&mut self, e: &Pending, why: &Name, state: State<'_>) {
        for a in &e.touched.creates {
            let k = root_key(a);
            if !self.unclear.contains_key(&k) && state(&k).is_none() {
                self.unclear.insert(k, why.clone());
            }
        }
    }

    /// The entries a pending transaction writes and its sender after it, when both are certain.
    fn outcome(&self, e: &Pending, kept: &Kept, same_sequence: bool, state: State<'_>, budget: &mut Budget)
        -> Result<(Vec<Write>, Sender), Not> {
        let mut s = self.sender(&e.account, state).ok_or("its account has no root in the validated ledger")?;
        if e.sequence.is_some_and(|q| q < s.base) {
            return Err(Not::Settled);
        }
        // `checkPriorTxAndLastLedger` (`Transactor.cpp`): tefMAX_LEDGER in every ledger after it.
        if e.last_ledger.is_some_and(|l| l <= in_flight::validated()) {
            return Err("its last ledger is behind, so it can no longer apply".into());
        }
        let (Some(blob), Some(sequence)) = (&kept.blob, e.sequence) else {
            return Err(match kept.class {
                Class::Unported(why) => e.touched.wide.unwrap_or(why).into(),
                _ => "its bytes were not kept".into(),
            });
        };
        if let Some(why) = self.broken.get(&e.account) {
            return Err(format!("it follows {}", start_of(why)).into());
        }
        if same_sequence {
            return Err("another pending transaction has its sequence".into());
        }
        if sequence != s.next {
            return Err(format!("its sequence is {sequence}, and the next one known is {}", s.next).into());
        }
        let top = fields(blob).ok_or("its fields do not parse")?;
        self.valid(e, blob, &top, state, budget)?;
        let spent = kept.fee.saturating_add(if let Class::Xrp(n) = kept.class { n } else { 0 });
        if s.balance < kept.fee {
            return Err("its account may not be able to pay its fee".into());
        }
        let mut writes = Vec::new();
        if kept.class == Class::Ported {
            let r = Reader::new(self, state);
            let read = |k: &[u8; 32]| r.get(k);
            let made = if covers(e.tt) {
                HOW.with(|h| h.set(Proofs::Budget(budget.proofs)));
                UNCHECKED.with(|u| u.set(false));
                let p = confidential::predict(&top, e.tt, &read);
                if let Proofs::Budget(left) = HOW.with(|h| h.replace(Proofs::Each)) {
                    budget.proofs = left;
                }
                if UNCHECKED.with(Cell::get) {
                    return Err(Not::Later);
                }
                match p {
                    Prediction::Code(c) if c == "tesSUCCESS" => confidential::effects::effects(&top, e.tt, &e.account, &read),
                    Prediction::Code(c) => Err(format!("its own prediction is {c}")),
                    Prediction::Unknown(w) => Err(format!("its own prediction is not known ({w})")),
                    Prediction::None => Err("it has no prediction".into()),
                }
            } else {
                classic(&top, e.tt, &e.account, &r, &s, self.debits.as_deref()).map(|(w, owners)| {
                    s.owners = s.owners.saturating_add(owners);
                    w
                })
            };
            if let Some(why) = r.unclear.borrow().as_ref() {
                return Err(format!("it reads what is not clear: {}", start_of(why)).into());
            }
            writes = made.map_err(Not::Unclear)?;
        }
        s.next = s.next.wrapping_add(1);
        s.balance = s.balance.saturating_sub(spent);
        Ok((writes, s))
    }

    /// Whether the engine calls it `Valid`: what its own check said, or, for one no check judged, a check here; and
    /// whether the validated state still lets its signer sign.
    fn valid(&self, e: &Pending, blob: &[u8], top: &[Field<'_>], state: State<'_>, budget: &mut Budget) -> Result<(), Not> {
        let known = lock(&JUDGED).of.get(&e.hash).copied();
        let ok = match known {
            Some(ok) => ok,
            None => {
                if budget.signatures == 0 {
                    return Err(Not::Later);
                }
                budget.signatures -= 1;
                let ok = super::authority::undisturbed(|| in_flight::without_overlay(|| super::validate::validate(blob, state).0));
                let ok = ok == super::ValidationResult::Valid;
                judged(&e.hash, ok);
                ok
            }
        };
        if !ok {
            return Err("the engine does not call it Valid".into());
        }
        let signs = super::authority::undisturbed(|| {
            in_flight::without_overlay(|| super::authority::check(top, e.tt, state)).is_ok() && super::authority_note().is_none()
        });
        if !signs {
            return Err("whether its signer may sign is not certain".into());
        }
        Ok(())
    }
}

/// `checkReserve` (`AccountRootHelpers.cpp:441-519`) for one more owned object, certain to pass: the least the balance
/// can be (before the fee) covers the reserve of the most the owner count can be, plus one.
fn reserve(r: &Reader<'_>, account: &[u8; 20], s: &Sender, debits: Option<&str>) -> Result<(), String> {
    let raw = r.root(account).ok_or("no account root")?;
    let root = fields(&raw).unwrap_or_default();
    // SponsoredOwnerCount, SponsoringOwnerCount, SponsoringAccountCount (`accountReserve`, `:424-438`): not ported.
    if [(2, 70), (2, 71), (2, 72)].iter().any(|f| val(&root, *f).is_some()) {
        return Err("a sponsored account's reserve is not ported".into());
    }
    let fees = (r.state)(&keylet::fee_settings_key().0).ok_or("no FeeSettings")?;
    let f = fields(&fees).ok_or("no FeeSettings")?;
    let drops = |new: F, old: F| val(&f, new).and_then(xrp_drops).or_else(|| u32_of(&f, old).map(u64::from));
    let (Some(base), Some(step)) = (drops((6, 23), (2, 31)), drops((6, 24), (2, 32))) else {
        return Err("the reserve is not known".into());
    };
    if s.owners > 0 {
        if let Some(by) = debits {
            return Err(format!("its account's balance is not certain: {by}"));
        }
    }
    let need = base.saturating_add(step.saturating_mul(u64::from(s.owners) + 1));
    if s.balance < need {
        return Err("its account may not meet the reserve".into());
    }
    Ok(())
}

/// Whether `raw` is a pseudo-account's root.
fn is_pseudo(raw: &[u8]) -> bool {
    fields(raw).is_some_and(|f| confidential::PSEUDO.iter().any(|p| val(&f, *p).is_some()))
}

fn credential_type(v: Option<&[u8]>) -> Result<&[u8], String> {
    v.filter(|t| (1..=64).contains(&t.len())).ok_or_else(|| "its CredentialType is malformed".into())
}

/// An `Expiration` before the parent close time (`checkExpired`, `CredentialHelpers.cpp:38-45`).
fn expired(expiration: Option<u32>) -> Result<bool, String> {
    let Some(e) = expiration else { return Ok(false) };
    Ok(confidential::parent_close_time().ok_or("an Expiration needs the parent close time")? > e)
}

/// The credential pairs of an AuthorizeCredentials or UnauthorizeCredentials (`checkArray`, `CredentialHelpers.cpp`: 1
/// to 8, no duplicate), sorted as the ledger holds them, each with its serialized member.
fn pairs(top: &[Field<'_>], f: F) -> Result<Vec<([u8; 20], Vec<u8>, Vec<u8>)>, String> {
    let bad = || "its credentials array is malformed".to_string();
    let mut out = Vec::new();
    for m in get(top, f.0, f.1).and_then(inner).ok_or_else(bad)? {
        let o = inner(&m).ok_or_else(bad)?;
        let issuer = acct(&o, ISSUER).filter(|i| *i != [0; 20]).ok_or_else(bad)?;
        out.push((issuer, credential_type(val(&o, CREDENTIAL_TYPE))?.to_vec(), m.raw.to_vec()));
    }
    out.sort();
    let n = out.len();
    out.dedup_by(|a, b| (a.0, &a.1) == (b.0, &b.1));
    if n == 0 || n > 8 || out.len() != n {
        return Err(bad());
    }
    Ok(out)
}

/// The classic types whose effects are ported: their `preflight`, `preclaim` and `doApply`, when the result is certain
/// to be `tesSUCCESS`. Returns the entries written and by how many the sender's owner count rises. A field that holds a
/// directory page (`OwnerNode`, `IssuerNode`, `SubjectNode`) is not written: no prediction reads one.
fn classic(top: &[Field<'_>], tt: u16, account: &[u8; 20], r: &Reader<'_>, s: &Sender, debits: Option<&str>)
    -> Result<(Vec<Write>, u32), String> {
    let no = |code: &str| Err(format!("its own result is {code}"));
    if matches!(tt, 58..=60) && amendment_enabled("Credentials") != Some(true) {
        return Err("Credentials is not known to be on".into());
    }
    match tt {
        // `T/account/AccountSet.cpp:225-395`: asfRequireDest (`:268-278`) and asfDepositAuth (`:386-395`).
        3 => {
            let flag = |f: F| u32_of(top, f).filter(|x| *x != 0);
            let (set, cleared) = (flag(SET_FLAG), flag(CLEAR_FLAG));
            let known = |x: Option<u32>| x.is_none_or(|x| matches!(x, ASF_REQUIRE_DEST | ASF_DEPOSIT_AUTH));
            if !known(set) || !known(cleared) || (set.is_some() && set == cleared) {
                return Err("its effects are not ported".into());
            }
            let raw = r.root(account).ok_or("no account root")?;
            let f = fields(&raw).unwrap_or_default();
            let mut flags = u32_of(&f, FLAGS).unwrap_or(0);
            let bit = |x: Option<u32>| match x {
                Some(ASF_REQUIRE_DEST) => LSF_REQUIRE_DEST_TAG,
                Some(ASF_DEPOSIT_AUTH) => LSF_DEPOSIT_AUTH,
                _ => 0,
            };
            flags = (flags | bit(set)) & !bit(cleared);
            let mut out = Entry::read(&raw).ok_or("no account root")?;
            out.u32(FLAGS, flags);
            Ok((vec![(root_key(account), Some(out.bytes()))], 0))
        }
        // `T/payment/DepositPreauth.cpp:44-269`.
        19 => {
            let ways = [AUTHORIZE, UNAUTHORIZE, AUTHORIZE_CREDENTIALS, UNAUTHORIZE_CREDENTIALS];
            let mut present = ways.iter().filter(|f| val(top, **f).is_some());
            let (Some(way), None) = (present.next(), present.next()) else { return Err("it is malformed".into()) };
            let mut new = Entry::new(LT_DEPOSIT_PREAUTH, 0);
            new.raw(ACCOUNT, get(top, 8, 1).map(|x| x.raw.to_vec()).ok_or("no Account")?);
            let key = if let Some(who) = acct(top, *way) {
                if who == [0; 20] || (*way == AUTHORIZE && who == *account) {
                    return Err("it is malformed".into());
                }
                if *way == AUTHORIZE {
                    let Some(root) = r.root(&who) else { return no("tecNO_TARGET") };
                    if is_pseudo(&root) {
                        return Err("it authorizes a pseudo-account".into());
                    }
                    new.vl(AUTHORIZE, &who);
                }
                keylet::deposit_preauth_key(account, &who).0
            } else {
                if amendment_enabled("Credentials") != Some(true) {
                    return Err("Credentials is not known to be on".into());
                }
                let list = pairs(top, *way)?;
                if *way == AUTHORIZE_CREDENTIALS && list.iter().any(|(i, _, _)| r.root(i).is_none()) {
                    return no("tecNO_ISSUER");
                }
                let members: Vec<u8> = list.iter().flat_map(|(_, _, m)| m.iter().copied()).collect();
                // The array's header (type 15, field 26), its members, its end marker.
                new.raw(AUTHORIZE_CREDENTIALS, [&[0xF0, AUTHORIZE_CREDENTIALS.1][..], &members, &[0xF1]].concat());
                let sorted: Vec<_> = list.into_iter().map(|(i, t, _)| (i, t)).collect();
                keylet::deposit_preauth_credentials_key(account, &sorted).0
            };
            let there = r.entry(&key, LT_DEPOSIT_PREAUTH).is_some();
            if matches!(*way, UNAUTHORIZE | UNAUTHORIZE_CREDENTIALS) {
                return if there { Ok((vec![(key, None)], 0)) } else { no("tecNO_ENTRY") };
            }
            if there {
                return no("tecDUPLICATE");
            }
            reserve(r, account, s, debits)?;
            Ok((vec![(key, Some(new.bytes()))], 1))
        }
        // `T/credentials/CredentialCreate.cpp:53-186`.
        58 => {
            let kind = credential_type(val(top, CREDENTIAL_TYPE))?;
            let subject = acct(top, SUBJECT).filter(|x| *x != [0; 20]).ok_or("it is malformed")?;
            if val(top, URI).is_some_and(|u| !(1..=256).contains(&u.len())) {
                return Err("it is malformed".into());
            }
            let Some(root) = r.root(&subject) else { return no("tecNO_TARGET") };
            if is_pseudo(&root) {
                return Err("its subject is a pseudo-account".into());
            }
            let key = keylet::credential_key(&subject, account, kind).0;
            if r.entry(&key, LT_CREDENTIAL).is_some() {
                return no("tecDUPLICATE");
            }
            if expired(u32_of(top, EXPIRATION))? {
                return no("tecEXPIRED");
            }
            reserve(r, account, s, debits)?;
            let mut new = Entry::new(LT_CREDENTIAL, if subject == *account { LSF_ACCEPTED } else { 0 });
            new.vl(SUBJECT, &subject);
            new.vl(ISSUER, account);
            for f in [CREDENTIAL_TYPE, EXPIRATION, URI] {
                if let Some(x) = get(top, f.0, f.1) {
                    new.raw(f, x.raw.to_vec());
                }
            }
            Ok((vec![(key, Some(new.bytes()))], 1))
        }
        // `T/credentials/CredentialAccept.cpp:35-137`.
        59 => {
            let kind = credential_type(val(top, CREDENTIAL_TYPE))?;
            let issuer = acct(top, ISSUER).filter(|x| *x != [0; 20]).ok_or("it is malformed")?;
            if r.root(&issuer).is_none() {
                return no("tecNO_ISSUER");
            }
            let key = keylet::credential_key(account, &issuer, kind).0;
            let Some(raw) = r.entry(&key, LT_CREDENTIAL) else { return no("tecNO_ENTRY") };
            let f = fields(&raw).unwrap_or_default();
            if u32_of(&f, FLAGS).unwrap_or(0) & LSF_ACCEPTED != 0 {
                return no("tecDUPLICATE");
            }
            reserve(r, account, s, debits)?;
            if expired(u32_of(&f, EXPIRATION))? {
                return no("tecEXPIRED");
            }
            let mut out = Entry::read(&raw).ok_or("no credential")?;
            out.u32(FLAGS, LSF_ACCEPTED);
            out.remove(SPONSOR);
            Ok((vec![(key, Some(out.bytes()))], 1))
        }
        // `T/credentials/CredentialDelete.cpp:31-95`.
        60 => {
            let kind = credential_type(val(top, CREDENTIAL_TYPE))?;
            let (subject, issuer) = (acct(top, SUBJECT), acct(top, ISSUER));
            if (subject.is_none() && issuer.is_none()) || [subject, issuer].contains(&Some([0; 20])) {
                return Err("it is malformed".into());
            }
            let (subject, issuer) = (subject.unwrap_or(*account), issuer.unwrap_or(*account));
            let key = keylet::credential_key(&subject, &issuer, kind).0;
            let Some(raw) = r.entry(&key, LT_CREDENTIAL) else { return no("tecNO_ENTRY") };
            let ends = fields(&raw).and_then(|f| u32_of(&f, EXPIRATION));
            if subject != *account && issuer != *account && !expired(ends)? {
                return no("tecNO_PERMISSION");
            }
            Ok((vec![(key, None)], 0))
        }
        _ => Err("its effects are not ported".into()),
    }
}

// ---- keeping it, and a check through it -------------------------------------------------------------------------------

/// The pending transactions that share their account and sequence with another: which one a ledger takes is not known.
fn same_sequence(list: &[Arc<Pending>]) -> Vec<bool> {
    let mut n: HashMap<([u8; 20], u32), u32> = HashMap::new();
    for e in list {
        if let Some(s) = e.sequence {
            *n.entry((e.account, s)).or_default() += 1;
        }
    }
    list.iter().map(|e| e.sequence.is_some_and(|s| n.get(&(e.account, s)).is_some_and(|c| *c > 1))).collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Refresh {
    /// Before a check: one not judged for want of budget is judged with this check's.
    Before,
    /// During the same check.
    Within,
    /// The state is not the one it was built on.
    Again,
}

/// The overlay of what is pending now, on `state`: the one kept, with what arrived since; or built from the start when a
/// validated ledger arrived.
fn refresh(state: State<'_>, how: Refresh) -> Arc<View> {
    let mut g = lock(&VIEW);
    let (epoch, list) = in_flight::pending();
    let close = confidential::parent_close_time();
    let kept = g.take().filter(|v| how != Refresh::Again && !(v.incomplete && how == Refresh::Before) && v.epoch == epoch && v.close == close && v.applied <= list.len());
    if let Some(v) = &kept {
        if v.applied == list.len() {
            let v = v.clone();
            *g = Some(v.clone());
            return v;
        }
    }
    let same = same_sequence(&list);
    // One that arrived now with the sequence of one applied already: that one's effects are not certain either.
    let kept = kept.filter(|v| !list[v.applied..].iter().any(|e| {
        list[..v.applied].iter().any(|o| o.sequence.is_some() && (o.account, o.sequence) == (e.account, e.sequence))
    }));
    let mut v = kept.map_or_else(|| View::new(epoch, close), Arc::unwrap_or_clone);
    let mut budget = Budget { proofs: PROOFS_PER_CHECK, signatures: SIGNATURES_PER_CHECK };
    for (e, same) in list.iter().zip(same).skip(v.applied) {
        v.fold(e, same, state, &mut budget);
    }
    let v = Arc::new(v);
    *g = Some(v.clone());
    v
}

/// Bring the overlay up to what is pending, before a check: a transaction noted since is judged here when no check did.
pub(crate) fn prepare(state: State<'_>) {
    if in_flight::overlay_on() {
        refresh(state, Refresh::Before);
    }
}

/// A prediction made through the overlay, and the note that names the pending transactions it relied on (None: it read
/// nothing they write).
pub(crate) struct Through {
    pub prediction: Prediction,
    pub note: Option<String>,
}

fn names(list: &[Name]) -> String {
    const SHOWN: usize = 4;
    let mut s = list.iter().take(SHOWN).map(|n| &**n).collect::<Vec<_>>().join("; ");
    if list.len() > SHOWN {
        s.push_str(&format!("; and {} more", list.len() - SHOWN));
    }
    s
}

/// The prediction for `top` (of a type [`covers`] has) on the validated `state` and what is pending. None: the overlay
/// is off, or not consulted for this check.
pub(crate) fn predict(hash: &[u8; 32], top: &[Field<'_>], tt: u16, state: State<'_>) -> Option<Through> {
    if !in_flight::overlay_on() || !covers(tt) {
        return None;
    }
    let account = acct(top, ACCOUNT)?;
    let unknown = |why: &str| Some(Through { prediction: Prediction::Unknown(format!("in flight: {why}")), note: Some(why.to_string()) });
    if in_flight::overflowed() {
        return unknown("more transactions are pending than the record holds");
    }
    for how in [Refresh::Within, Refresh::Again] {
        let mut view = refresh(state, how);
        // One that is pending itself, judged again: against what arrived before it.
        let (_, list) = in_flight::pending();
        if let Some(at) = list.iter().position(|e| e.hash == *hash) {
            let same = same_sequence(&list[..at]);
            let mut v = View::new(view.epoch, view.close);
            let mut budget = Budget { proofs: PROOFS_PER_CHECK, signatures: SIGNATURES_PER_CHECK };
            for (e, same) in list[..at].iter().zip(same) {
                v.fold(e, same, state, &mut budget);
            }
            view = Arc::new(v);
        }
        if let Some(why) = view.everything.as_ref().or_else(|| view.broken.get(&account)) {
            return unknown(why);
        }
        let r = Reader::new(&view, state);
        if let Some(s) = view.senders.get(&account) {
            let base = state(&root_key(&account)).and_then(|b| fields(&b).and_then(|f| u32_of(&f, SEQUENCE)));
            r.stale.set(base != Some(s.base));
            let seq = u32_of(top, SEQUENCE).unwrap_or(0);
            let fee = val(top, FEE).and_then(xrp_drops).unwrap_or(0);
            if !r.stale.get() && seq != 0 && seq != s.next {
                let what = if seq < s.next { "has this sequence or a later one" } else { "leaves a gap before this sequence" };
                return unknown(&format!("{}: what is pending {what}", names(&s.by[s.by.len().saturating_sub(1)..])));
            }
            if !r.stale.get() && s.balance < fee {
                return unknown(&format!("{}: the account may not be able to pay the fee", names(&s.by)));
            }
            r.uses(&s.by);
        }
        HOW.with(|h| h.set(Proofs::Kept));
        let p = confidential::predict(top, tt, &|k: &[u8; 32]| r.get(k));
        HOW.with(|h| h.set(Proofs::Each));
        if r.stale.get() {
            continue;
        }
        let why = r.unclear.borrow().clone();
        if let (Prediction::Code(_), Some(why)) = (&p, why) {
            return unknown(&why);
        }
        let used = r.used.borrow();
        let note = (!used.is_empty()).then(|| format!("through the overlay of pending transactions: {}", names(&used)));
        return Some(Through { prediction: p, note });
    }
    unknown("the state changed during the check")
}

/// An entry as the overlay holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayEntry {
    /// Its bytes; None: a pending transaction deletes it. `PreviousTxnID`, `PreviousTxnLgrSeq` and the directory page of
    /// a new entry are not modeled.
    pub bytes: Option<Vec<u8>>,
    /// The pending transactions that wrote it, in order.
    pub by: Vec<String>,
    /// Why it is not known, when a pending transaction may write it in a way that is not certain: predictions that
    /// read it are `Unknown`, and `bytes` is not to be relied on.
    pub unclear: Option<String>,
}

/// The entry at `key` when a pending transaction writes it, or may (None: none does, or the overlay is off). To compare
/// the overlay with what xrpld's open ledger, or a later validated one, holds.
pub fn overlay_entry(key: &[u8; 32], state: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>) -> Option<OverlayEntry> {
    if !in_flight::overlay_on() {
        return None;
    }
    let v = refresh(state, Refresh::Before);
    let (n, unclear) = (v.nodes.get(key), v.everything.as_ref().or_else(|| v.unclear.get(key)));
    if n.is_none() && unclear.is_none() {
        return None;
    }
    Some(OverlayEntry {
        bytes: n.map_or_else(|| state(key), |n| n.now.as_deref().map(<[u8]>::to_vec)),
        by: n.map_or_else(Vec::new, |n| n.by.iter().map(|b| b.to_string()).collect()),
        unclear: unclear.map(|u| u.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;
    use crate::mempool::{context, note_in_flight, validate_transaction_predicted, ValidationResult};

    thread_local! {
        /// Junk proofs pass on this thread. No receipt of XRPLF's guest exists for a transaction (its vector is of an
        /// input that is none), so what follows one is tested here so, and in the drill with our build's receipt
        /// (`docs/post-quantum/open-ledger-2026-12-15.md` §12).
        pub(super) static EVERY_PROOF_HOLDS: Cell<bool> = const { Cell::new(false) };
    }

    struct Key(Vec<u8>, Vec<u8>);

    impl Key {
        fn new(seed: u8) -> Self {
            let (s, p) = xrpl_core::crypto::secp256k1::derive_keypair(&[seed; 16]).unwrap();
            Key(s.to_vec(), p)
        }
        fn id(&self) -> [u8; 20] {
            xrpl_core::crypto::signing::public_key_to_account_id(&self.1)
        }
        fn addr(&self) -> String {
            xrpl_core::address::encode_account_id(&self.id())
        }
        fn tx(&self, kind: &str, seq: u32, extra: Value) -> Vec<u8> {
            let defs = crate::numbering::alphanet();
            let mut t = json!({"TransactionType": kind, "Account": self.addr(), "Fee": "400", "Sequence": seq, "Flags": 0,
                               "SigningPubKey": hex::encode_upper(&self.1)});
            for (k, v) in extra.as_object().unwrap() {
                t[k] = v.clone();
            }
            let data = defs.encode_for_signing(&t).unwrap();
            let sig = xrpl_core::crypto::secp256k1::sign(&self.0, &xrpl_core::crypto::signing::sha512_half(&data)).unwrap();
            t["TxnSignature"] = json!(hex::encode_upper(sig));
            defs.encode(&t).unwrap()
        }
    }

    fn hexed(b: u8, n: usize) -> String {
        hex::encode_upper(vec![b; n])
    }

    /// The balance move: the issuer's lattice key over its EC key, a holder's ConfidentialMPTMigrate, then its Send and a
    /// MergeInbox. The rules are the process's, so this runs in a process of its own.
    #[test]
    fn an_issuer_key_move_then_a_migrate_then_a_send() {
        const NAME: &str = "mempool::ledger_overlay::tests::an_issuer_key_move_then_a_migrate_then_a_send";
        if std::env::var("LETHER_OVERLAY_ALONE").is_err() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env("LETHER_OVERLAY_ALONE", "1")
                .output()
                .unwrap();
            let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
            assert!(out.status.success() && said.contains("1 passed"), "{said}");
            return;
        }
        crate::pq::force_profile(Some(crate::pq::Profile::AlphaNet));
        let on = ["MPTokensV1", "ConfidentialTransfer", "ConfidentialTransferLattice", "ConfidentialMPTMigration",
                  "ConfidentialMPTKeyRotation", "Credentials"];
        context::force_amendments(Some(on.iter().map(|n| context::amendment_id(n)).collect()));
        let (i, a, b) = (Key::new(1), Key::new(2), Key::new(3));
        let mut id = [0u8; 24];
        id[..4].copy_from_slice(&1u32.to_be_bytes());
        id[4..].copy_from_slice(&i.id());
        let ik = keylet::mpt_issuance_key(&id);
        let defs = crate::numbering::alphanet();
        let ec = hex::encode_upper(&a.1);
        let mut w: HashMap<[u8; 32], Vec<u8>> = HashMap::new();
        let mut put = |k: [u8; 32], v: Value| w.insert(k, defs.encode(&v).unwrap());
        put(keylet::fee_settings_key().0, json!({"LedgerEntryType": "FeeSettings", "BaseFeeDrops": "10",
            "ReserveBaseDrops": "1000000", "ReserveIncrementDrops": "200000", "Flags": 0}));
        for (k, flags) in [(&i, 0), (&a, 0), (&b, LSF_DEPOSIT_AUTH)] {
            put(root_key(&k.id()), json!({"LedgerEntryType": "AccountRoot", "Account": k.addr(), "Balance": "1000000000",
                "Flags": flags, "OwnerCount": 0, "Sequence": 5}));
        }
        put(keylet::deposit_preauth_key(&b.id(), &a.id()).0, json!({"LedgerEntryType": "DepositPreauth",
            "Account": b.addr(), "Authorize": a.addr(), "OwnerNode": "0", "Flags": 0}));
        // The issuer's EC key was rotated once; A's EC balance has every field of the EC path.
        put(ik.0, json!({"LedgerEntryType": "MPTokenIssuance", "Issuer": i.addr(), "Sequence": 1, "Flags": 0xE2,
            "OutstandingAmount": "250", "ConfidentialOutstandingAmount": "100", "OwnerNode": "0",
            "IssuerEncryptionKey": ec, "IssuerKeyEpoch": 1, "InitialIssuerEncryptionKey": ec}));
        put(keylet::mptoken_key(&ik, &a.id()).0, json!({"LedgerEntryType": "MPToken", "Account": a.addr(), "OwnerNode": "0",
            "MPTokenIssuanceID": hex::encode_upper(id), "Flags": 0, "MPTAmount": "50", "HolderEncryptionKey": ec,
            "ConfidentialBalanceSpending": format!("{ec}{ec}"), "ConfidentialBalanceInbox": format!("{ec}{ec}"),
            "IssuerEncryptedBalance": format!("{ec}{ec}"), "IssuerKeyMirrorEpoch": 1, "IssuerMirrorEncryptionKey": ec,
            "RecoveryKey": ec, "ConfidentialBalanceVersion": 4}));
        put(keylet::mptoken_key(&ik, &b.id()).0, json!({"LedgerEntryType": "MPToken", "Account": b.addr(), "OwnerNode": "0",
            "MPTokenIssuanceID": hex::encode_upper(id), "Flags": 0, "HolderEncryptionKey": hexed(0x11, 8_800),
            "ConfidentialBalanceSpending": hexed(0x11, 10_208), "ConfidentialBalanceInbox": hexed(0x11, 10_208),
            "IssuerEncryptedBalance": hexed(0x11, 10_208), "ConfidentialAdds": 1}));
        let state = |k: &[u8; 32]| w.get(k).cloned();
        in_flight::set_in_flight(true);
        in_flight::set_in_flight_overlay(true);
        EVERY_PROOF_HOLDS.with(|e| e.set(true));

        let token = json!(hex::encode_upper(id));
        let set_key = i.tx("MPTokenIssuanceSet", 5, json!({"MPTokenIssuanceID": token, "IssuerEncryptionKey": hexed(0x11, 8_800),
            "ZKProof": hexed(0xAB, 3_000)}));
        let migrate = a.tx("ConfidentialMPTMigrate", 5, json!({"MPTokenIssuanceID": token, "HolderEncryptionKey": hexed(0x11, 8_800),
            "HolderEncryptedAmount": hexed(0x11, 10_208), "IssuerEncryptedAmount": hexed(0x12, 352),
            "ZKProof": hexed(0xAB, 223_290 + 3_000)}));
        let send = a.tx("ConfidentialMPTSend", 6, json!({"MPTokenIssuanceID": token, "Destination": b.addr(),
            "SenderEncryptedAmount": hexed(0x11, 10_208), "DestinationEncryptedAmount": hexed(0x11, 352),
            "IssuerEncryptedAmount": hexed(0x11, 352), "ZKProof": hexed(0xAB, 2_000)}));
        let judge = |blob: &[u8]| {
            let (v, _, _, p) = validate_transaction_predicted(blob, &state);
            assert_eq!(v, ValidationResult::Valid);
            (p, in_flight::in_flight_note().unwrap_or_default())
        };
        let code = |s: &str| Prediction::Code(s.to_string());
        // Each needs the one before it.
        assert!(matches!(judge(&migrate).0, Prediction::Code(c) if c.starts_with("tecNO_PERMISSION")));
        assert!(matches!(judge(&send).0, Prediction::Code(c) if c.starts_with("tecNO_PERMISSION")));
        assert_eq!(judge(&set_key).0, code("tesSUCCESS"));
        assert!(note_in_flight(&set_key));
        let (p, note) = judge(&migrate);
        assert!(p == code("tesSUCCESS") && note.contains("MPTokenIssuanceSet"), "{p:?} {note}");
        assert!(note_in_flight(&migrate));
        let (p, note) = judge(&send);
        assert!(p == code("tesSUCCESS") && note.contains("ConfidentialMPTMigrate"), "{p:?} {note}");

        // MPTokenIssuanceSet.cpp:588-598 and ConfidentialMPTMigrate.cpp:151-168, field by field.
        let entry = |k: [u8; 32]| defs.decode(&overlay_entry(&k, &state).unwrap().bytes.unwrap()).unwrap();
        let iss = entry(ik.0);
        assert_eq!(iss["IssuerEncryptionKey"], hexed(0x11, 8_800));
        assert!(iss.get("IssuerKeyEpoch").is_none() && iss.get("InitialIssuerEncryptionKey").is_none());
        assert_eq!(iss["ConfidentialOutstandingAmount"], "100");
        let m = entry(keylet::mptoken_key(&ik, &a.id()).0);
        assert_eq!(m["HolderEncryptionKey"], hexed(0x11, 8_800));
        assert_eq!(m["ConfidentialBalanceSpending"], hexed(0x11, 10_208), "the shared part, then the holder's");
        assert_eq!(m["IssuerEncryptedBalance"], format!("{}{}", hexed(0x11, 9_856), hexed(0x12, 352)));
        assert_eq!(m["ConfidentialBalanceInbox"], hexed(0, 10_208));
        assert_eq!((&m["ConfidentialAdds"], &m["ConfidentialBalanceVersion"], &m["MPTAmount"]), (&json!(1), &json!(5), &json!("50")));
        for gone in ["IssuerKeyMirrorEpoch", "IssuerMirrorEncryptionKey", "RecoveryKey", "AuditorEncryptedBalance"] {
            assert!(m.get(gone).is_none(), "{gone}");
        }
    }
}
