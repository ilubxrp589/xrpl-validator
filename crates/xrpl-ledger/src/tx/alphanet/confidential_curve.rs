//! Tokens whose balances are encrypted on the elliptic curve: `ConfidentialTransfer` as XRPLF's 3.5.0 has it (`ConfidentialMPT….cpp`,
//! `ConfidentialTransfer.cpp`). It is off on the main network, where its validators may switch it on, and AlphaNet put the lattice in its place
//! ([`super::confidential`], which hands over to this file while `ConfidentialTransferLattice` is off). Every amount comes encrypted from the
//! sender, once for each who may read it: the holder, the issuer and, if the token has one, an auditor. The ledger adds the ciphertexts, and the
//! proofs say that all hold one amount and that nobody spends more than there is.

use super::ballots::curve;
use super::confidential::{bytes, count, free, held, issuance, keep, next_version, set_current, stale, Id, Token};
use super::confidential::{CAN_HOLD, HOLDER, INBOX, ISSUER, MIRROR, NO, OUT, SPENDING, VERSION};
use super::*;

const AUDITOR: &str = "AuditorEncryptionKey";
const SHOWN: &str = "AuditorEncryptedBalance";
const BAD: TxResult = TxResult::Own("tecBAD_PROOF");
const MOST: u64 = i64::MAX as u64;
const POINT: usize = 33;
/// The parts of the two proofs that end with one about a range.
const SENT: usize = 192;
const TAKEN: usize = 128;

/// What a proof is about (`mpt_get_…_context_hash`): the type, who, which token, the sequence, somebody else (or the same) and the balance's version.
fn about(kind: u16, tx: &TxFields, id: &Token, other: &Id, version: u32) -> [u8; 32] {
    sha512_half(&[&kind.to_be_bytes()[..], &tx.account, id, &sequence(tx).to_be_bytes(), other, &version.to_be_bytes()].concat())
}

fn version(m: &Value) -> u32 {
    count(m, VERSION) as u32
}

/// `encryptCanonicalZeroAmount`: the nothing that everybody writes the same.
fn nothing(key: &[u8], who: &Id, id: &Token) -> Said<Vec<u8>> {
    curve()?.nothing(key, who, id).ok_or(TxResult::TecInternal)
}

/// Add an amount to a balance, or take it off.
fn moved(m: &mut Value, f: &str, by: &[u8], off: bool) -> Step {
    let (c, was) = (curve()?, bytes(m, f));
    let now = if off { c.difference(&was, by) } else { c.sum(&was, by) };
    keep(m, f, &now.ok_or(TxResult::TecInternal)?);
    Ok(())
}

/// The auditor's part is there exactly when the token has an auditor.
fn auditor_fits(tx: &TxFields, iss: &Value) -> Step {
    no(has(iss, AUDITOR) != has(&tx.fields, "AuditorEncryptedAmount"), NO)
}

/// `verifyRevealedAmount`: each ciphertext is this amount under its reader's key, with the number that the transaction tells.
fn told(tx: &TxFields, iss: &Value, holder: &[u8], n: u64) -> Said<bool> {
    let (f, c) = (&tx.fields, curve()?);
    let with = bytes(f, "BlindingFactor");
    let same = |key: &[u8], part: &str| c.encrypt(n, key, &with).is_some_and(|e| e == bytes(f, part));
    let all = same(holder, "HolderEncryptedAmount") && same(&bytes(iss, ISSUER), "IssuerEncryptedAmount");
    Ok(all && (!has(iss, AUDITOR) || same(&bytes(iss, AUDITOR), "AuditorEncryptedAmount")))
}

// ---- ConfidentialMPTConvert -----------------------------------------------------------------------------------------

pub(super) fn convert_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let f = &tx.fields;
    let (id, key, iss) = issuance(tx, sb)?;
    no(flags(&iss) & CAN_HOLD == 0 || !has(&iss, ISSUER), NO)?;
    auditor_fits(tx, &iss)?;
    let (_, m) = held(sb, &key, &tx.account)?;
    no(has(&m, MIRROR) && stale(sb, &iss, &m), NO)?;
    free(sb, &id, &[&tx.account])?;
    let n = dec_field(f, "MPTAmount");
    no(crate::tx::mpt::account_holds(sb, &id, &tx.account, true, true) < n, TxResult::InsufficientFunds)?;
    no(!has(&m, HOLDER) && !has(f, HOLDER), NO)?;
    no(has(&m, HOLDER) && has(f, HOLDER), TxResult::Duplicate)?;
    let holder = bytes(if has(f, HOLDER) { f } else { &m }, HOLDER);
    let owned = !has(f, HOLDER) || curve()?.owns(&holder, &bytes(f, "ZKProof"), &about(85, tx, &id, &tx.account, 0));
    no(!owned || !told(tx, &iss, &holder, n)?, BAD)
}

pub(super) fn convert(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let (id, key, mut iss) = issuance(tx, sb)?;
    let (at, mut m) = held(sb, &key, &tx.account)?;
    if has(f, HOLDER) {
        m[HOLDER] = f[HOLDER].clone();
    }
    let n = dec_field(f, "MPTAmount");
    coupons::settle(sb, &iss, &mut m);
    let out = dec_field(&iss, OUT).checked_add(n).filter(|o| *o <= MOST).ok_or(TxResult::TecInternal)?;
    let left = dec_field(&m, "MPTAmount").checked_sub(n).ok_or(TxResult::TecInternal)?;
    set_dec_field(&mut m, "MPTAmount", left, false);
    set_dec_field(&mut iss, OUT, out, false);
    let parts = [(INBOX, "HolderEncryptedAmount"), (MIRROR, "IssuerEncryptedAmount"), (SHOWN, "AuditorEncryptedAmount")];
    let parts = parts.iter().filter(|(_, part)| has(f, part));
    if has(&m, INBOX) {
        for (balance, part) in parts {
            moved(&mut m, balance, &bytes(f, part), false)?;
        }
    } else {
        parts.for_each(|(balance, part)| m[*balance] = f[*part].clone());
        sponsor::set_count(&mut m, VERSION, 0);
        set_current(sb, &iss, &mut m);
        let none = nothing(&bytes(&m, HOLDER), &tx.account, &id)?;
        keep(&mut m, SPENDING, &none);
    }
    put_json(sb, key, &iss);
    put_json(sb, at, &m);
    Ok(())
}

// ---- ConfidentialMPTMergeInbox --------------------------------------------------------------------------------------

pub(super) fn merge_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let (id, key, iss) = issuance(tx, sb)?;
    no(flags(&iss) & CAN_HOLD == 0, NO)?;
    let (_, m) = held(sb, &key, &tx.account)?;
    no(![INBOX, SPENDING, HOLDER].iter().all(|f| has(&m, f)), NO)?;
    free(sb, &id, &[&tx.account])
}

pub(super) fn merge(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (id, key, _) = issuance(tx, sb)?;
    let (at, mut m) = held(sb, &key, &tx.account)?;
    let inbox = bytes(&m, INBOX);
    moved(&mut m, SPENDING, &inbox, false)?;
    let none = nothing(&bytes(&m, HOLDER), &tx.account, &id)?;
    keep(&mut m, INBOX, &none);
    next_version(&mut m);
    put_json(sb, at, &m);
    Ok(())
}

// ---- ConfidentialMPTConvertBack -------------------------------------------------------------------------------------

pub(super) fn back_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let f = &tx.fields;
    let (id, key, iss) = issuance(tx, sb)?;
    no(flags(&iss) & CAN_HOLD == 0 || !has(&iss, ISSUER), NO)?;
    auditor_fits(tx, &iss)?;
    let (_, m) = held(sb, &key, &tx.account)?;
    no(![HOLDER, SPENDING, MIRROR].iter().all(|f| has(&m, f)) || stale(sb, &iss, &m), NO)?;
    let n = dec_field(f, "MPTAmount");
    no(dec_field(&iss, OUT) < n, TxResult::InsufficientFunds)?;
    free(sb, &id, &[&tx.account])?;
    let holder = bytes(&m, HOLDER);
    let about = about(87, tx, &id, &tx.account, version(&m));
    let proof = bytes(f, "ZKProof");
    let enough = proof.len() > TAKEN && curve()?.has_left(&holder, &bytes(&m, SPENDING), &bytes(f, "BalanceCommitment"), n, proof.split_at(TAKEN), &about);
    no(!enough || !told(tx, &iss, &holder, n)?, BAD)
}

pub(super) fn back(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let (_, key, mut iss) = issuance(tx, sb)?;
    let (at, mut m) = held(sb, &key, &tx.account)?;
    let n = dec_field(f, "MPTAmount");
    coupons::settle(sb, &iss, &mut m);
    let more = dec_field(&m, "MPTAmount").checked_add(n).filter(|s| *s <= MOST).ok_or(TxResult::TecInternal)?;
    set_dec_field(&mut m, "MPTAmount", more, false);
    let out = dec_field(&iss, OUT).checked_sub(n).ok_or(TxResult::TecInternal)?;
    set_dec_field(&mut iss, OUT, out, false);
    for (balance, part) in [(SPENDING, "HolderEncryptedAmount"), (MIRROR, "IssuerEncryptedAmount"), (SHOWN, "AuditorEncryptedAmount")] {
        if has(f, part) {
            moved(&mut m, balance, &bytes(f, part), true)?;
        }
    }
    next_version(&mut m);
    put_json(sb, key, &iss);
    put_json(sb, at, &m);
    Ok(())
}

// ---- ConfidentialMPTSend --------------------------------------------------------------------------------------------

pub(super) fn send_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    const TAG_NEEDED: u32 = 0x0002_0000;
    const CAN_TRANSFER: u32 = 0x20;
    let (f, me) = (&tx.fields, tx.account);
    let to = account(f, "Destination").ok_or(TxResult::Malformed)?;
    let theirs = root(sb, &to).ok_or(TxResult::NoTarget)?;
    no(flags(&theirs) & TAG_NEEDED != 0 && !has(f, "DestinationTag"), TxResult::DstTagNeeded)?;
    let (id, key, iss) = issuance(tx, sb)?;
    no(flags(&iss) & CAN_TRANSFER == 0, TxResult::NoAuth)?;
    no(flags(&iss) & CAN_HOLD == 0 || count(&iss, "TransferFee") > 0 || !has(&iss, ISSUER), NO)?;
    auditor_fits(tx, &iss)?;
    let (_, mine) = held(sb, &key, &me)?;
    no(![HOLDER, SPENDING, MIRROR].iter().all(|f| has(&mine, f)), NO)?;
    let (_, their) = held(sb, &key, &to)?;
    no(![HOLDER, INBOX, MIRROR].iter().all(|f| has(&their, f)), NO)?;
    no(stale(sb, &iss, &mine) || stale(sb, &iss, &their), NO)?;
    free(sb, &id, &[&me, &to])?;
    step(crate::tx::credential::credentials_valid(sb, tx, &me))?;
    step(crate::tx::misc::deposit_allowed(sb, tx, &me, &to, &theirs))?;

    // `verifySendProof`: all parts share their first point.
    let mut readers = vec![(bytes(&mine, HOLDER), "SenderEncryptedAmount"), (bytes(&their, HOLDER), "DestinationEncryptedAmount"), (bytes(&iss, ISSUER), "IssuerEncryptedAmount")];
    if has(&iss, AUDITOR) {
        readers.push((bytes(&iss, AUDITOR), "AuditorEncryptedAmount"));
    }
    let parts: Vec<Vec<u8>> = readers.iter().map(|(_, part)| bytes(f, part)).collect();
    let proof = bytes(f, "ZKProof");
    no(proof.len() <= SENT || parts.iter().any(|p| p.len() != 2 * POINT || p[..POINT] != parts[0][..POINT]), BAD)?;
    let keys: Vec<&[u8]> = readers.iter().map(|(key, _)| &key[..]).collect();
    let seconds: Vec<&[u8]> = parts.iter().map(|p| &p[POINT..]).collect();
    let about = about(88, tx, &id, &to, version(&mine));
    let commitments = [&bytes(f, "AmountCommitment")[..], &bytes(f, "BalanceCommitment")[..]];
    no(!curve()?.can_send(&keys, &parts[0][..POINT], &seconds, commitments, &bytes(&mine, SPENDING), proof.split_at(SENT), &about), BAD)
}

pub(super) fn send(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let to = account(f, "Destination").ok_or(TxResult::TecInternal)?;
    let theirs = root(sb, &to).ok_or(TxResult::TecInternal)?;
    // Only what has expired can stop it now.
    step(crate::tx::misc::verify_deposit_preauth(sb, tx, &tx.account, &to, &theirs))?;
    let (_, key, iss) = issuance(tx, sb)?;
    let (at, mut mine) = held(sb, &key, &tx.account)?;
    for (balance, part) in [(SPENDING, "SenderEncryptedAmount"), (MIRROR, "IssuerEncryptedAmount"), (SHOWN, "AuditorEncryptedAmount")] {
        if has(f, part) {
            moved(&mut mine, balance, &bytes(f, part), true)?;
        }
    }
    next_version(&mut mine);
    put_json(sb, at, &mine);
    // What arrives is written anew with the proof's first number, so that it is not the sender's own writing.
    let anew = bytes(f, "ZKProof")[..32].to_vec();
    let (at, mut their) = held(sb, &key, &to)?;
    let readers = [(INBOX, "DestinationEncryptedAmount", bytes(&their, HOLDER)), (MIRROR, "IssuerEncryptedAmount", bytes(&iss, ISSUER)), (SHOWN, "AuditorEncryptedAmount", bytes(&iss, AUDITOR))];
    for (balance, part, reader) in readers {
        if has(f, part) {
            let zero = curve()?.encrypt(0, &reader, &anew).ok_or(TxResult::TecInternal)?;
            let again = curve()?.sum(&bytes(f, part), &zero).ok_or(TxResult::TecInternal)?;
            moved(&mut their, balance, &again, false)?;
        }
    }
    put_json(sb, at, &their);
    Ok(())
}

// ---- ConfidentialMPTClawback ----------------------------------------------------------------------------------------

pub(super) fn clawback_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    const CAN_CLAWBACK: u32 = 0x40;
    let f = &tx.fields;
    let from = account(f, "Holder").ok_or(TxResult::Malformed)?;
    no(root(sb, &from).is_none(), TxResult::NoTarget)?;
    let (id, key, iss) = issuance(tx, sb)?;
    no(!has(&iss, ISSUER) || flags(&iss) & CAN_CLAWBACK == 0 || flags(&iss) & CAN_HOLD == 0, NO)?;
    let (_, m) = held(sb, &key, &from)?;
    no(!has(&m, MIRROR) || !has(&m, HOLDER), NO)?;
    let n = dec_field(f, "MPTAmount");
    no(n > dec_field(&iss, OUT) || n > dec_field(&iss, "OutstandingAmount"), TxResult::InsufficientFunds)?;
    no(!curve()?.holds(n, &bytes(&iss, ISSUER), &bytes(&m, MIRROR), &bytes(f, "ZKProof"), &about(89, tx, &id, &from, 0)), BAD)
}

pub(super) fn clawback(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let from = account(&tx.fields, "Holder").ok_or(TxResult::TecInternal)?;
    let (id, key, mut iss) = issuance(tx, sb)?;
    let (at, mut m) = held(sb, &key, &from)?;
    let theirs = nothing(&bytes(&m, HOLDER), &from, &id)?;
    keep(&mut m, INBOX, &theirs);
    keep(&mut m, SPENDING, &theirs);
    keep(&mut m, MIRROR, &nothing(&bytes(&iss, ISSUER), &from, &id)?);
    next_version(&mut m);
    if has(&m, SHOWN) {
        keep(&mut m, SHOWN, &nothing(&bytes(&iss, AUDITOR), &from, &id)?);
    }
    set_current(sb, &iss, &mut m);
    let n = dec_field(&tx.fields, "MPTAmount");
    for f in [OUT, "OutstandingAmount"] {
        let left = dec_field(&iss, f).checked_sub(n).ok_or(TxResult::TecInternal)?;
        set_dec_field(&mut iss, f, left, f != OUT);
    }
    put_json(sb, at, &m);
    put_json(sb, key, &iss);
    Ok(())
}
