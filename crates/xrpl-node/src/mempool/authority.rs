//! Feature `pq`, behind a switch ([`set_signing_authority`], off unless turned on): who may sign, as xrpld 5f17c29's
//! `Transactor::checkSign` judges it after the signatures themselves verified (`sign.rs`, `STTx::checkSign`). The
//! engine checked that each signature verifies under its key; this checks that the key may sign for the account.
//! Citations are `file:line` in xrpld 5f17c29 (`T` is `src/libxrpl/tx/Transactor.cpp`); the specification and the
//! known differences are `docs/post-quantum/signing-authority-2026-12-15.md`.
//!
//! In `invokePreclaim`'s order (`applySteps.cpp:181-201`) this runs where `checkSign` does: after the sequence and the
//! reference rule, before the fee. For the transaction's account (its `Delegate`'s when it has one: `T:1302-1304`):
//! - a pseudo-account cannot sign once LendingProtocol, BatchV1_1 or fixCleanup3_3_0 is on (`T:1206-1222`):
//!   `tefBAD_AUTH`;
//! - with `Signers`, `checkMultiSign` (`T:1724-1884`): the account's SignerList (else `tefNOT_MULTI_SIGNING`); each
//!   signer listed, and signing with its own key (not disabled: else `tefMASTER_DISABLED`) or its RegularKey, or a
//!   phantom account's own key (else `tefBAD_SIGNATURE`); the weights at least the quorum (else `tefBAD_QUORUM`);
//! - else `checkSingleSign` (`T:1655-1722`): the signer (`pq::signingKeyAccountID`: a key's account ID, or the account a
//!   PQ reference names) is the RegularKey, or the account itself with the master key enabled (disabled:
//!   `tefMASTER_DISABLED`), or a key of the account's PasskeyList; else `tefBAD_AUTH`.
//!
//! A Batch's `BatchSigners` pass the same check each (`Batch.cpp:568-627`), an account not yet created signing with
//! its own key. Since 2026-12-23 (the drill `places_drill.py`; read at AlphaNet `c755b98`'s code, where the line numbers
//! are a little higher):
//! - a `Sponsor` (`Transactor::checkSponsor`): its account exists (else `terNO_ACCOUNT`, held), and it signed, or a
//!   Sponsorship between the two allows it without (else `terNO_PERMISSION`, held); its `SponsorSignature` passes the
//!   same check for its account, before the sender's does;
//! - a LoanSet's `CounterpartySignature` (`LoanSet::checkSign`): the same check for the `Counterparty`, or the loan
//!   broker's owner when none is named (no such broker: `temBAD_SIGNER`, held: it may be new), after the sender's;
//! - the other eight types AlphaNet lets carry one: `authority/second.rs`.
//!
//! On AlphaNet's profile, since 2026-12-23: what a `Delegate` may do (`checkPermission`, before the signatures;
//! `authority/delegate.rs`), and what the account's firewall lets out (`checkFirewall`, after them;
//! `authority/firewall.rs`).
//!
//! What the engine cannot decide it does not refuse: it says why ([`authority_note`]).
//! - a `Delegate` on `xrplf/quantum`'s profile, whose permissions were not read;
//! - more than is left of a firewall limit's period, while the parent close time is unknown;
//! - the account's beneficiary signs (`T:1687-1701`; since 2026-12-23) while the parent close time, or whether
//!   Beneficiary is on, is unknown. Known: it may once the account has been silent for the TimeLock, else `tefBAD_AUTH`.
//!
//! xrpld's `tefBAD_AUTH_MASTER` is not a `checkSign` code at 5f17c29 (SetRegularKey and AccountSet give it); nothing
//! here returns it.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

use super::context::amendment_enabled;
use super::preflight::Refusal;
use super::sign::{State, TT_BATCH, TT_LOAN_SET};
use super::stobject::{account20, be_u16, be_u32, fields, get, inner, Field};
use super::ter;

pub(crate) mod delegate;
pub(crate) mod firewall;
pub(crate) mod second;

static ON: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Why this thread's last check could not decide (it is read right after, on the same thread).
    static NOTE: RefCell<Option<String>> = const { RefCell::new(None) };
    /// Whether this thread's last check refused (L9: such a refusal is held while who may sign is in flight).
    static REFUSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Turn the signing-authority check on or off (off by default: it refuses transactions, so it runs where it is asked
/// for: `pq_mempool_check` turns it on).
pub fn set_signing_authority(on: bool) {
    ON.store(on, Ordering::Relaxed);
}

/// Why this thread's last check could not decide who may sign (None: it decided, or did not run).
pub fn authority_note() -> Option<String> {
    NOTE.with(|n| n.borrow().clone())
}

fn set_note(why: Option<String>) {
    NOTE.with(|n| *n.borrow_mut() = why);
}

/// Forget the last note, before a transaction whose checks may stop before this one runs.
pub(crate) fn forget_note() {
    set_note(None);
    REFUSED.with(|r| r.set(false));
}

/// Run `f` (a check of another transaction, a pending one) and put back what this thread's last check said.
pub(crate) fn undisturbed<T>(f: impl FnOnce() -> T) -> T {
    let (note, refused) = (authority_note(), refused());
    let out = f();
    set_note(note);
    REFUSED.with(|r| r.set(refused));
    out
}

/// Whether this thread's last check refused the transaction (the refusal came from here, not from another check).
pub(crate) fn refused() -> bool {
    REFUSED.with(|r| r.get())
}

const LT_ACCOUNT_ROOT: u16 = 0x0061;
const LT_SIGNER_LIST: u16 = 0x0053;
const LT_PASSKEY_LIST: u16 = 0x0201;
const LT_BENEFICIARY: u16 = 0x0200;
const LT_LOAN_BROKER: u16 = 0x0088;
const LT_SPONSORSHIP: u16 = 0x0090;
const LSF_DISABLE_MASTER: u32 = 0x0010_0000;
/// `spfSponsorFee`, `spfSponsorReserve` (SponsorFlags), and a Sponsorship's flags that want a signature for each.
const SPONSORED: [(u32, u32); 2] = [(1, 0x0001_0000), (2, 0x0002_0000)];
/// The AccountRoot fields that make a pseudo-account (`kSmdPseudoAccount`, `sfields.macro`): AMMID, VaultID,
/// LoanBrokerID, LoanID, PerpExchangeID, ContractID, VaultManagerID, OptionPairID (all UInt256).
const PSEUDO: [(u8, u8); 8] = [(5, 14), (5, 35), (5, 37), (5, 38), (5, 244), (5, 44), (5, 243), (5, 240)];

/// Why the check stops without a verdict, or the refusal.
enum Stop {
    Refuse(&'static str),
    /// A `ter` code: not now, perhaps later.
    Hold(&'static str),
    Unknown(String),
}

type Step = Result<(), Stop>;

fn refuse(code: &'static str) -> Stop {
    Stop::Refuse(code)
}

/// An entry of `ty` at `key` (a typed read: another type there is none).
fn read(state: State<'_>, key: &[u8; 32], ty: u16) -> Option<Vec<u8>> {
    let b = state(key)?;
    let f = fields(&b)?;
    (get(&f, 1, 1).and_then(|x| be_u16(x.value)) == Some(ty)).then_some(b)
}

fn root(state: State<'_>, id: &[u8; 20]) -> Option<Vec<u8>> {
    read(state, &xrpl_ledger::ledger::keylet::account_root_key(id).0, LT_ACCOUNT_ROOT)
}

fn flags(f: &[Field<'_>]) -> u32 {
    get(f, 2, 2).and_then(|x| be_u32(x.value)).unwrap_or(0)
}

fn acct(f: &[Field<'_>], t: u8, n: u8) -> Option<[u8; 20]> {
    get(f, t, n).and_then(|x| account20(x.value))
}

/// `pq::signingKeyAccountID` (`PQPublicKey.cpp:403-412`): the account a SigningPubKey signs for.
fn signer_of(key: &[u8]) -> Option<[u8; 20]> {
    super::preclaim::signing_key_account(key)
}

/// `T:1206-1222` (a top-level transaction has no parent batch, so a contract's pseudo-account is no exception).
fn pseudo(r: &[Field<'_>]) -> Step {
    if !PSEUDO.iter().any(|(t, n)| get(r, *t, *n).is_some()) {
        return Ok(());
    }
    let gates = ["LendingProtocol", "BatchV1_1", "fixCleanup3_3_0"].map(amendment_enabled);
    if gates.contains(&Some(true)) {
        return Err(refuse("tefBAD_AUTH"));
    }
    if gates.contains(&None) {
        return Err(Stop::Unknown("a pseudo-account signs, and the amendments that bar it are unknown".into()));
    }
    Ok(())
}

/// The state the check reads: the validated state, and (L10b) the in-flight changes to who may sign on top of it.
struct View<'a> {
    state: State<'a>,
    ov: Option<&'a super::in_flight::Overlay>,
}

impl View<'_> {
    /// The account's RegularKey (`rf`: its root's fields in the state).
    fn regular_key(&self, id: &[u8; 20], rf: &[Field<'_>]) -> Option<[u8; 20]> {
        match self.ov.and_then(|o| o.regular_key(id)) {
            Some(k) => k,
            None => acct(rf, 8, 8),
        }
    }
    fn master_disabled(&self, id: &[u8; 20], rf: &[Field<'_>]) -> bool {
        self.ov.and_then(|o| o.master_disabled(id)).unwrap_or(flags(rf) & LSF_DISABLE_MASTER != 0)
    }
    /// The SignerList: its quorum and entries sorted by account (None: no list).
    fn signer_list(&self, account: &[u8; 20]) -> Result<Option<(u32, Vec<([u8; 20], u32)>)>, Stop> {
        if let Some(l) = self.ov.and_then(|o| o.signer_list(account)) {
            return Ok(l);
        }
        let key = xrpl_ledger::ledger::keylet::signers_key(account).0;
        let Some(list) = read(self.state, &key, LT_SIGNER_LIST) else { return Ok(None) };
        let l = fields(&list).unwrap_or_default();
        let mut entries: Vec<([u8; 20], u32)> = Vec::new();
        for e in get(&l, 15, 4).and_then(inner).unwrap_or_default() {
            let o = inner(&e).unwrap_or_default();
            let (Some(a), Some(w)) = (acct(&o, 8, 1), get(&o, 1, 3).and_then(|x| be_u16(x.value))) else {
                return Err(Stop::Unknown("a SignerEntry without its Account or SignerWeight".into()));
            };
            entries.push((a, u32::from(w)));
        }
        if entries.is_empty() {
            return Err(Stop::Unknown("a SignerList without SignerEntries".into()));
        }
        entries.sort();
        Ok(Some((get(&l, 2, 35).and_then(|x| be_u32(x.value)).unwrap_or(0), entries)))
    }
    /// The accounts the PasskeyList's keys sign for.
    fn passkeys(&self, account: &[u8; 20]) -> Vec<[u8; 20]> {
        if let Some(p) = self.ov.and_then(|o| o.passkeys(account)) {
            return p;
        }
        let key = sha512_half(&[&[0x00, 0x47][..], &account[..], &0u32.to_be_bytes()].concat());
        let Some(list) = read(self.state, &key, LT_PASSKEY_LIST) else { return Vec::new() };
        let f = fields(&list).unwrap_or_default();
        get(&f, 15, 254)
            .and_then(inner)
            .unwrap_or_default()
            .iter()
            .filter_map(|p| {
                let o = inner(p)?;
                Some(xrpl_core::crypto::signing::public_key_to_account_id(get(&o, 7, 1)?.value))
            })
            .collect()
    }
}

/// `checkSingleSign`'s Beneficiary rule: None when the signer is not the account's beneficiary; else whether the account
/// has been silent for the TimeLock at the parent close time.
fn beneficiary(v: &View<'_>, signer: &[u8; 20], account: &[u8; 20], r: &[Field<'_>]) -> Result<Option<bool>, Stop> {
    let on = amendment_enabled("Beneficiary");
    if on == Some(false) {
        return Ok(None);
    }
    let key = sha512_half(&[&[0x00, 0x46][..], &account[..]].concat());
    let Some(sle) = read(v.state, &key, LT_BENEFICIARY) else { return Ok(None) };
    let e = fields(&sle).unwrap_or_default();
    if acct(&e, 8, 254).as_ref() != Some(signer) {
        return Ok(None);
    }
    if on.is_none() {
        return Err(Stop::Unknown("the account's beneficiary signs, and whether Beneficiary is on is unknown".into()));
    }
    let Some(now) = super::confidential::parent_close_time() else {
        return Err(Stop::Unknown("the account's beneficiary signs, and the parent close time is unknown".into()));
    };
    let u32_of = |f: &[Field<'_>], n| get(f, 2, n).and_then(|x| be_u32(x.value));
    let (last, lock) = (u32_of(r, 253), u32_of(&e, 254).unwrap_or(0));
    Ok(Some(last.is_some_and(|l| now >= l && now - l >= lock)))
}

/// `checkSingleSign` (`T:1655-1722`).
fn single(v: &View<'_>, signer: &[u8; 20], account: &[u8; 20], r: &[Field<'_>]) -> Step {
    if v.regular_key(account, r).as_ref() == Some(signer) {
        return Ok(());
    }
    if signer == account {
        return if v.master_disabled(account, r) { Err(refuse("tefMASTER_DISABLED")) } else { Ok(()) };
    }
    if let Some(may) = beneficiary(v, signer, account, r)? {
        return if may { Ok(()) } else { Err(refuse("tefBAD_AUTH")) };
    }
    if v.passkeys(account).contains(signer) {
        return Ok(());
    }
    Err(refuse("tefBAD_AUTH"))
}

fn sha512_half(b: &[u8]) -> [u8; 32] {
    xrpl_core::crypto::signing::sha512_half(b)
}

/// `checkMultiSign` (`T:1724-1884`).
fn multi(v: &View<'_>, account: &[u8; 20], signers: &[Field<'_>]) -> Step {
    let Some((quorum, entries)) = v.signer_list(account)? else {
        return Err(refuse("tefNOT_MULTI_SIGNING"));
    };
    if entries.is_empty() {
        return Err(Stop::Unknown("a SignerList without SignerEntries".into()));
    }
    let mut sum: u32 = 0;
    let mut at = 0usize;
    for s in signers {
        let o = inner(s).unwrap_or_default();
        let Some(id) = acct(&o, 8, 1) else { return Err(refuse("tefBAD_SIGNATURE")) };
        while entries[at].0 < id {
            at += 1;
            if at == entries.len() {
                return Err(refuse("tefBAD_SIGNATURE"));
            }
        }
        if entries[at].0 != id {
            return Err(refuse("tefBAD_SIGNATURE"));
        }
        let spk = get(&o, 7, 3).map(|x| x.value).unwrap_or_default();
        let from = if spk.is_empty() { Some(id) } else { signer_of(spk) };
        let Some(from) = from else { return Err(refuse("tefBAD_SIGNATURE")) };
        let r = root(v.state, &id);
        let rf = r.as_deref().and_then(fields).unwrap_or_default();
        if from == id {
            if r.is_some() && v.master_disabled(&id, &rf) {
                return Err(refuse("tefMASTER_DISABLED"));
            }
        } else if r.is_none() || v.regular_key(&id, &rf) != Some(from) {
            return Err(refuse("tefBAD_SIGNATURE"));
        }
        sum = sum.saturating_add(entries[at].1);
    }
    if sum < quorum {
        return Err(refuse("tefBAD_QUORUM"));
    }
    Ok(())
}

/// `Transactor::checkSign(view, …, idAccount, sigObject, …, permitUncreatedAccount)` (`T:1196-1293`).
fn check_one(v: &View<'_>, account: &[u8; 20], obj: &[Field<'_>], permit_uncreated: bool) -> Step {
    let r = root(v.state, account);
    let rf = r.as_deref().and_then(fields).unwrap_or_default();
    pseudo(&rf)?;
    if let Some(signers) = get(obj, 15, 3).and_then(inner) {
        return multi(v, account, &signers);
    }
    let spk = get(obj, 7, 3).map(|x| x.value).unwrap_or_default();
    let Some(signer) = signer_of(spk) else { return Err(refuse("tefBAD_AUTH")) };
    if r.is_none() {
        // The transaction's own account was found by checkSeqProxy; a BatchSigner's may not exist yet.
        if !permit_uncreated {
            return Err(Stop::Unknown("the signing account has no root in the state".into()));
        }
        return if signer == *account { Ok(()) } else { Err(refuse("tefBAD_AUTH")) };
    }
    single(v, &signer, account, &rf)
}

/// `Transactor::checkSponsor`, for a transaction that has a `Sponsor`: `account` is its initiator, the `Delegate` when it
/// has one, whose reserve no one may sponsor.
fn check_sponsor(v: &View<'_>, sponsor: &[u8; 20], account: &[u8; 20], top: &[Field<'_>]) -> Step {
    let asked = get(top, 2, 74).and_then(|x| be_u32(x.value)).unwrap_or(0);
    if get(top, 8, 12).is_some() && asked & SPONSORED[1].0 != 0 {
        return Err(refuse("temINVALID"));
    }
    if root(v.state, sponsor).is_none() {
        return Err(Stop::Hold("terNO_ACCOUNT"));
    }
    if get(top, 14, 38).is_some() {
        return Ok(());
    }
    let key = super::preclaim::sponsorship_key(sponsor, account);
    let Some(sle) = read(v.state, &key, LT_SPONSORSHIP) else { return Err(Stop::Hold("terNO_PERMISSION")) };
    let allowed = flags(&fields(&sle).unwrap_or_default());
    if SPONSORED.iter().any(|(what, wants)| asked & what != 0 && allowed & wants != 0) {
        return Err(Stop::Hold("terNO_PERMISSION"));
    }
    Ok(())
}

/// `LoanSet::checkSign`'s second half: the loan's other party.
fn check_counterparty(v: &View<'_>, top: &[Field<'_>]) -> Step {
    let named = acct(top, 8, 26);
    let owner = || {
        let id = get(top, 5, 37).and_then(|x| <[u8; 32]>::try_from(x.value).ok())?;
        acct(&fields(&read(v.state, &id, LT_LOAN_BROKER)?)?, 8, 2)
    };
    // Not final: the open ledger may hold the broker already.
    let Some(party) = named.or_else(owner) else { return Err(Stop::Hold("temBAD_SIGNER")) };
    second::signs(v, top, &party)
}

/// The check, where `preclaim` runs `checkSign` (`T:1295-1310`). `tt` is the transaction type.
///
/// L10b (the in-flight overlay on, `in_flight.rs`): judged on the overlay. A pass is a pass. A refusal is final when
/// it read no in-flight change, or when the validated state alone refuses too (and no pending Batch may change what it
/// read: `in_flight.rs`); otherwise it is `Held`, naming the in-flight transactions it read.
pub(crate) fn check(top: &[Field<'_>], tt: u16, state: State<'_>) -> Result<(), Refusal> {
    forget_note();
    decide(state, |v| judge(top, tt, v))
}

/// The same where a type's own `preclaim` checks a signature, after the fee: the Firewall's types (`authority/second.rs`).
pub(crate) fn check_after_fee(top: &[Field<'_>], tt: u16, state: State<'_>) -> Result<(), Refusal> {
    decide(state, |v| second::own_types(v, top, tt))
}

fn decide(state: State<'_>, judge: impl Fn(&View<'_>) -> Step) -> Result<(), Refusal> {
    if !ON.load(Ordering::Relaxed) {
        return Ok(());
    }
    let unknown = |why: String| -> Result<(), Refusal> {
        set_note(Some(why));
        Ok(())
    };
    let Some(ov) = super::in_flight::overlay() else {
        return match judge(&View { state, ov: None }) {
            Ok(()) => Ok(()),
            Err(Stop::Refuse(code)) => {
                REFUSED.with(|r| r.set(true));
                Err(Refusal::Invalid(ter::reason(code)))
            }
            Err(Stop::Hold(code)) => Err(Refusal::Held(ter::reason(code))),
            Err(Stop::Unknown(why)) => unknown(why),
        };
    };
    match judge(&View { state, ov: Some(&ov) }) {
        Ok(()) => Ok(()),
        Err(Stop::Unknown(why)) => unknown(why),
        Err(Stop::Hold(code)) => Err(Refusal::Held(ter::reason(code))),
        Err(Stop::Refuse(code)) => {
            let used = ov.used();
            if used.is_empty() || matches!(judge(&View { state, ov: None }), Err(Stop::Refuse(_))) {
                // Final, unless a change the overlay does not hold is pending (inside a Batch: `in_flight::hit`).
                REFUSED.with(|r| r.set(true));
                return Err(Refusal::Invalid(ter::reason(code)));
            }
            Err(Refusal::Held(format!("{} (not final: in flight: {})", ter::reason(code), used.join("; "))))
        }
    }
}

fn judge(top: &[Field<'_>], tt: u16, v: &View<'_>) -> Step {
    // A SetManifest under OnChainManifests passes; its signatures are the manifest's (`T:1298-1300`).
    if tt == crate::pq::numbers().set_manifest {
        return if crate::pq::on_chain_manifests_enabled() {
            Ok(())
        } else {
            Err(Stop::Unknown("a SetManifest without OnChainManifests".into()))
        };
    }
    let Some(account) = acct(top, 8, 1) else { return Ok(()) };
    let named = acct(top, 8, 12);
    if named.is_some() && !super::alphanet_types::applies() {
        return Err(Stop::Unknown("a Delegate: its permissions are AlphaNet's rules".into()));
    }
    let signer = named.unwrap_or(account);
    let sponsor = acct(top, 8, 27);
    if let Some(sponsor) = &sponsor {
        check_sponsor(v, sponsor, &signer, top)?;
    }
    if let Some(delegate) = &named {
        delegate::check(v, top, tt, &account, delegate)?;
    }
    if let (Some(sponsor), Some(signature)) = (&sponsor, get(top, 14, 38).and_then(inner)) {
        // `Transactor::checkSign` looks at the sender's root first, then at the sponsor's signature.
        pseudo(&root(v.state, &signer).as_deref().and_then(fields).unwrap_or_default())?;
        check_one(v, sponsor, &signature, false)?;
    }
    if named.is_some() && get(top, 15, 3).is_none() && root(v.state, &signer).is_none() {
        return Err(Stop::Hold("terNO_ACCOUNT"));
    }
    check_one(v, &signer, top, false)?;
    if tt == TT_LOAN_SET {
        check_counterparty(v, top)?;
    }
    second::loan_transfer(v, top, tt, &account)?;
    // Batch::checkBatchSign (`Batch.cpp:568-590`).
    if tt == TT_BATCH {
        for b in get(top, 15, 31).and_then(inner).unwrap_or_default() {
            let o = inner(&b).unwrap_or_default();
            let Some(a) = acct(&o, 8, 1) else { return Err(refuse("tefBAD_AUTH")) };
            check_one(v, &a, &o, true)?;
        }
    }
    firewall::check(v, top, tt, &account)
}
