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
//! its own key. What the engine cannot decide it does not refuse: it says why ([`authority_note`]).
//! - a `Delegate` (`checkPermission` runs first and is not ported) or a `Sponsor` (`checkSponsor`, and the sponsor's
//!   own signature check, are not ported);
//! - the Beneficiary rule (`T:1687-1701`; Beneficiary is `Supported::No` in 5f17c29, so it is never on there).
//!
//! xrpld's `tefBAD_AUTH_MASTER` is not a `checkSign` code at 5f17c29 (SetRegularKey and AccountSet give it); nothing
//! here returns it.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

use super::context::amendment_enabled;
use super::preflight::Refusal;
use super::sign::{State, TT_BATCH};
use super::stobject::{account20, be_u16, be_u32, fields, get, inner, Field};
use super::ter;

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

/// Whether this thread's last check refused the transaction (the refusal came from here, not from another check).
pub(crate) fn refused() -> bool {
    REFUSED.with(|r| r.get())
}

const LT_ACCOUNT_ROOT: u16 = 0x0061;
const LT_SIGNER_LIST: u16 = 0x0053;
const LT_PASSKEY_LIST: u16 = 0x0201;
const LSF_DISABLE_MASTER: u32 = 0x0010_0000;
/// The AccountRoot fields that make a pseudo-account (`kSmdPseudoAccount`, `sfields.macro`): AMMID, VaultID,
/// LoanBrokerID, LoanID, PerpExchangeID, ContractID, VaultManagerID, OptionPairID (all UInt256).
const PSEUDO: [(u8, u8); 8] = [(5, 14), (5, 35), (5, 37), (5, 38), (5, 244), (5, 44), (5, 243), (5, 240)];

/// Why the check stops without a verdict, or the refusal.
enum Stop {
    Refuse(&'static str),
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

/// `checkSingleSign` (`T:1655-1722`).
fn single(state: State<'_>, signer: &[u8; 20], account: &[u8; 20], r: &[Field<'_>]) -> Step {
    let disabled = flags(r) & LSF_DISABLE_MASTER != 0;
    if acct(r, 8, 8).as_ref() == Some(signer) {
        return Ok(());
    }
    if signer == account {
        return if disabled { Err(refuse("tefMASTER_DISABLED")) } else { Ok(()) };
    }
    // Beneficiary is `Supported::No` at 5f17c29: a server whose ledger enabled it is amendment-blocked.
    if amendment_enabled("Beneficiary") == Some(true) {
        return Err(Stop::Unknown("Beneficiary is on, and its rule (checkSingleSign) is not ported".into()));
    }
    let key = sha512_half(&[&[0x00, 0x47][..], &account[..], &0u32.to_be_bytes()].concat());
    if let Some(list) = read(state, &key, LT_PASSKEY_LIST) {
        let f = fields(&list).unwrap_or_default();
        for p in get(&f, 15, 254).and_then(inner).unwrap_or_default() {
            let o = inner(&p).unwrap_or_default();
            if let Some(pk) = get(&o, 7, 1) {
                if xrpl_core::crypto::signing::public_key_to_account_id(pk.value) == *signer {
                    return Ok(());
                }
            }
        }
    }
    Err(refuse("tefBAD_AUTH"))
}

fn sha512_half(b: &[u8]) -> [u8; 32] {
    xrpl_core::crypto::signing::sha512_half(b)
}

/// `checkMultiSign` (`T:1724-1884`).
fn multi(state: State<'_>, account: &[u8; 20], signers: &[Field<'_>]) -> Step {
    let Some(list) = read(state, &xrpl_ledger::ledger::keylet::signers_key(account).0, LT_SIGNER_LIST) else {
        return Err(refuse("tefNOT_MULTI_SIGNING"));
    };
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
    let quorum = get(&l, 2, 35).and_then(|x| be_u32(x.value)).unwrap_or(0);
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
        let r = root(state, &id);
        let rf = r.as_deref().and_then(fields).unwrap_or_default();
        if from == id {
            if r.is_some() && flags(&rf) & LSF_DISABLE_MASTER != 0 {
                return Err(refuse("tefMASTER_DISABLED"));
            }
        } else if r.is_none() || acct(&rf, 8, 8) != Some(from) {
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
fn check_one(state: State<'_>, account: &[u8; 20], obj: &[Field<'_>], permit_uncreated: bool) -> Step {
    let r = root(state, account);
    let rf = r.as_deref().and_then(fields).unwrap_or_default();
    pseudo(&rf)?;
    if let Some(signers) = get(obj, 15, 3).and_then(inner) {
        return multi(state, account, &signers);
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
    single(state, &signer, account, &rf)
}

/// The check, where `preclaim` runs `checkSign` (`T:1295-1310`). `tt` is the transaction type.
pub(crate) fn check(top: &[Field<'_>], tt: u16, state: State<'_>) -> Result<(), Refusal> {
    set_note(None);
    REFUSED.with(|r| r.set(false));
    if !ON.load(Ordering::Relaxed) {
        return Ok(());
    }
    match judge(top, tt, state) {
        Ok(()) => Ok(()),
        Err(Stop::Refuse(code)) => {
            REFUSED.with(|r| r.set(true));
            Err(Refusal::Invalid(ter::reason(code)))
        }
        Err(Stop::Unknown(why)) => {
            set_note(Some(why));
            Ok(())
        }
    }
}

fn judge(top: &[Field<'_>], tt: u16, state: State<'_>) -> Step {
    // A SetManifest under OnChainManifests passes; its signatures are the manifest's (`T:1298-1300`).
    if tt == crate::pq::numbers().set_manifest {
        return if crate::pq::on_chain_manifests_enabled() {
            Ok(())
        } else {
            Err(Stop::Unknown("a SetManifest without OnChainManifests".into()))
        };
    }
    if get(top, 8, 12).is_some() {
        return Err(Stop::Unknown("a Delegate: checkPermission, which runs first, is not ported".into()));
    }
    if get(top, 8, 27).is_some() || get(top, 14, 38).is_some() {
        return Err(Stop::Unknown("a Sponsor: checkSponsor and the sponsor's signature check are not ported".into()));
    }
    let Some(account) = acct(top, 8, 1) else { return Ok(()) };
    check_one(state, &account, top, false)?;
    // Batch::checkBatchSign (`Batch.cpp:568-590`).
    if tt == TT_BATCH {
        for b in get(top, 15, 31).and_then(inner).unwrap_or_default() {
            let o = inner(&b).unwrap_or_default();
            let Some(a) = acct(&o, 8, 1) else { return Err(refuse("tefBAD_AUTH")) };
            check_one(state, &a, &o, true)?;
        }
    }
    Ok(())
}
