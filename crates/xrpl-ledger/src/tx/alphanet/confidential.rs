//! Tokens whose balances are encrypted, under AlphaNet's lattice rules (amendments `ConfidentialTransfer` with
//! `ConfidentialTransferLattice`): an issuer's key (`MPTokenIssuanceSet.cpp`), and what goes into an encrypted balance, is taken in, sent,
//! brought out and clawed back (`ConfidentialMPTConvert.cpp`, `…MergeInbox.cpp`, `…Send.cpp`, `…ConvertBack.cpp`, `…Clawback.cpp`), and comes over
//! from the older form (`…Migrate.cpp`). A
//! holding has three ciphertexts: what may be spent, an inbox, and a mirror of both for the issuer; they are added without being read. The
//! arithmetic and the proofs are the node's ([`Lattice`]). The older form
//! with elliptic curves, which is 3.5.0's, is in [`super::confidential_curve`].
//!
//! Also what `MPTokenIssuanceSet` changes with `DynamicMPT`: flags that are set for good, and what is made unchangeable.

use std::sync::OnceLock;

use super::*;

pub(super) type Id = [u8; 20];
pub(super) type Token = [u8; 24];

/// What a proof is about.
pub enum Claim<'a> {
    /// The key is the issuer's own, or the holder's.
    IssuerKey { key: &'a [u8] },
    HolderKey { key: &'a [u8] },
    /// The two new ciphertexts hold what the spending balance and the inbox hold together.
    Refresh { version: u32, holder: &'a [u8], issuer: &'a [u8], spending: &'a [u8], inbox: &'a [u8], parts: [&'a [u8]; 2] },
    /// The spending balance holds at least the amount.
    Back { version: u32, holder: &'a [u8], spending: &'a [u8], amount: u32 },
    /// The three ciphertexts hold one amount, and the spending balance at least that much.
    Send { version: u32, to: &'a Id, keys: [&'a [u8]; 3], spending: &'a [u8], parts: [&'a [u8]; 3] },
    /// The mirror holds the amount that the proof's end tells.
    Clawback { holder: &'a Id, issuer: &'a [u8], mirror: &'a [u8] },
}

/// The lattice, as the node has it: keys and ciphertexts are the ledger's own bytes.
pub trait Lattice: Sync {
    fn is_key(&self, b: &[u8]) -> bool;
    fn is_balance(&self, b: &[u8]) -> bool;
    /// A balance of nothing, an inbox with nothing in it, and an amount that everybody may read.
    fn no_balance(&self) -> Vec<u8>;
    fn empty_inbox(&self) -> Vec<u8>;
    fn open(&self, amount: u32) -> Vec<u8>;
    fn sum(&self, a: &[u8], b: &[u8], minus: bool) -> Option<Vec<u8>>;
    /// One of the ciphertexts that these parts make together.
    fn part(&self, parts: &[&[u8]], n: usize) -> Option<Vec<u8>>;
    fn proven(&self, by: &Id, token: &Token, sequence: u32, claim: &Claim<'_>, proof: &[u8]) -> bool;
    /// Whether the metadata is what the schema describes (`dataMatchesSchema`).
    fn describes(&self, schema: &[u8], data: &[u8]) -> bool;
    /// Whether it is a schema at all (`isWellFormedSchema`).
    fn is_schema(&self, schema: &[u8]) -> bool;
}

static LATTICE: OnceLock<&'static dyn Lattice> = OnceLock::new();

/// Give this crate the node's lattice. The first one stays.
pub fn set_lattice(l: &'static dyn Lattice) {
    let _ = LATTICE.set(l);
}

fn lattice() -> Said<&'static dyn Lattice> {
    LATTICE.get().copied().ok_or(TxResult::Unsupported)
}

/// `ValidMPTIssuance`, `MPTStructuredData`: an issuance's schema is one, and its metadata is what the schema describes.
pub(crate) fn describes_itself(issuance: &Value) -> bool {
    let bytes = |f: &str| issuance.get(f).and_then(Value::as_str).and_then(|s| hex::decode(s).ok());
    let (Some(schema), Ok(l)) = (bytes("MPTokenSchema"), lattice()) else { return true };
    l.is_schema(&schema) && bytes("MPTokenMetadata").is_none_or(|data| l.describes(&schema, &data))
}

pub(super) const NO: TxResult = TxResult::NoPermission;
pub(super) const CAN_HOLD: u32 = 0x80;
const MOST: u64 = u32::MAX as u64;
const MOST_ADDS: u64 = 23;
pub(super) const INBOX: &str = "ConfidentialBalanceInbox";
pub(super) const SPENDING: &str = "ConfidentialBalanceSpending";
pub(super) const MIRROR: &str = "IssuerEncryptedBalance";
pub(super) const HOLDER: &str = "HolderEncryptionKey";
pub(super) const ISSUER: &str = "IssuerEncryptionKey";
pub(super) const OUT: &str = "ConfidentialOutstandingAmount";
const ADDS: &str = "ConfidentialAdds";
pub(super) const VERSION: &str = "ConfidentialBalanceVersion";

pub(super) fn bytes(v: &Value, f: &str) -> Vec<u8> {
    v.get(f).and_then(|b| hex::decode(b.as_str()?).ok()).unwrap_or_default()
}

pub(super) fn keep(v: &mut Value, f: &str, b: &[u8]) {
    v[f] = json!(hex::encode_upper(b));
}

pub(super) fn count(v: &Value, f: &str) -> u64 {
    v.get(f).and_then(Value::as_u64).unwrap_or(0)
}

/// The token a transaction names, with its issuance: its key and the entry.
pub(super) fn issuance(tx: &TxFields, sb: &Sandbox) -> Said<(Token, Hash256, Value)> {
    let id: Token = bytes(&tx.fields, "MPTokenIssuanceID").try_into().map_err(|_| TxResult::Malformed)?;
    let key = keylet::mpt_issuance_key(&id);
    let e = read(sb, &key, "MPTokenIssuance").ok_or(TxResult::ObjectNotFound)?;
    Ok((id, key, e))
}

pub(super) fn held(sb: &Sandbox, issuance: &Hash256, who: &Id) -> Said<(Hash256, Value)> {
    let key = keylet::mptoken_key(issuance, who);
    read(sb, &key, "MPToken").map(|e| (key, e)).ok_or(TxResult::ObjectNotFound)
}

fn all(v: &Value, fields: &[&str]) -> bool {
    fields.iter().all(|f| has(v, f))
}

/// Whether each of these is a balance the lattice reads.
fn balances(v: &Value, fields: &[&str]) -> Said<bool> {
    let l = lattice()?;
    Ok(fields.iter().all(|f| has(v, f) && l.is_balance(&bytes(v, f))))
}

fn is_key(v: &Value, f: &str) -> Said<bool> {
    Ok(has(v, f) && lattice()?.is_key(&bytes(v, f)))
}

/// `areMirrorsCurrent`: the issuer's and the auditor's copies are under the keys of today.
fn current(iss: &Value, m: &Value) -> bool {
    let same = |a: &str, b: &str| count(m, a) == count(iss, b);
    let issuers = has(m, MIRROR) && same("IssuerKeyMirrorEpoch", "IssuerKeyEpoch");
    issuers && (!has(iss, "AuditorEncryptionKey") || has(m, "AuditorEncryptedBalance") && same("AuditorKeyMirrorEpoch", "AuditorKeyEpoch"))
}

pub(super) fn stale(sb: &Sandbox, iss: &Value, m: &Value) -> bool {
    enabled(sb, "ConfidentialMPTKeyRotation") && !current(iss, m)
}

/// `setMirrorsCurrent`.
pub(super) fn set_current(sb: &Sandbox, iss: &Value, m: &mut Value) {
    if !enabled(sb, "ConfidentialMPTKeyRotation") {
        return;
    }
    if count(iss, "IssuerKeyEpoch") != 0 {
        m["IssuerKeyMirrorEpoch"] = iss["IssuerKeyEpoch"].clone();
        m["IssuerMirrorEncryptionKey"] = iss[ISSUER].clone();
    }
    if has(m, "AuditorEncryptedBalance") && count(iss, "AuditorKeyEpoch") != 0 {
        m["AuditorKeyMirrorEpoch"] = iss["AuditorKeyEpoch"].clone();
    }
}

/// `checkFrozen`, `requireAuth`.
pub(super) fn free(sb: &Sandbox, id: &Token, who: &[&Id]) -> Step {
    let asset = HeldAsset::Mpt(*id);
    who.iter().try_for_each(|w| step(holding::check_frozen(sb, w, &asset)))?;
    who.iter().try_for_each(|w| step(holding::require_auth(sb, &asset, w, AuthType::Legacy)))
}

pub(super) fn next_version(m: &mut Value) {
    let n = (count(m, VERSION) as u32).wrapping_add(1);
    sponsor::set_count(m, VERSION, i64::from(n));
}

fn one_more(m: &mut Value) {
    m[ADDS] = json!((count(m, ADDS) + 1) & 0xFF);
}

fn put_sum(m: &mut Value, f: &str, more: &[u8], minus: bool) -> Step {
    let b = lattice()?.sum(&bytes(m, f), more, minus).ok_or(TxResult::TecInternal)?;
    keep(m, f, &b);
    Ok(())
}

fn proven(tx: &TxFields, id: &Token, claim: &Claim<'_>) -> Step {
    let ok = lattice()?.proven(&tx.account, id, sequence(tx), claim, &bytes(&tx.fields, "ZKProof"));
    no(!ok, TxResult::Own("tecBAD_PROOF"))
}

/// Whether the lattice's rules are on; without them balances are on the elliptic curve ([`confidential_curve`]).
fn on(sb: &Sandbox) -> bool {
    enabled(sb, "ConfidentialTransferLattice")
}

// ---- ConfidentialMPTConvert -----------------------------------------------------------------------------------------

pub(super) fn convert_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    if !on(sb) {
        return confidential_curve::convert_preclaim(tx, sb);
    }
    let f = &tx.fields;
    let (id, key, iss) = issuance(tx, sb)?;
    no(flags(&iss) & CAN_HOLD == 0 || !has(&iss, ISSUER), NO)?;
    no(has(&iss, "AuditorEncryptionKey") != has(f, "AuditorEncryptedAmount"), NO)?;
    let (_, m) = held(sb, &key, &tx.account)?;
    no(has(&m, MIRROR) && stale(sb, &iss, &m), NO)?;
    free(sb, &id, &[&tx.account])?;
    let n = dec_field(f, "MPTAmount");
    no(crate::tx::mpt::account_holds(sb, &id, &tx.account, true, true) < n, TxResult::InsufficientFunds)?;
    no(!has(&m, HOLDER) && !has(f, HOLDER), NO)?;
    no(has(&m, HOLDER) && has(f, HOLDER), TxResult::Duplicate)?;
    no(dec_field(&iss, OUT).saturating_add(n) > MOST, TxResult::LimitExceeded)?;
    no(!is_key(&iss, ISSUER)?, NO)?;
    if has(&m, INBOX) {
        no(!balances(&m, &[INBOX, MIRROR])?, NO)?;
        no(count(&m, ADDS) >= MOST_ADDS, TxResult::LimitExceeded)?;
    }
    if !has(f, HOLDER) {
        return Ok(());
    }
    proven(tx, &id, &Claim::HolderKey { key: &bytes(f, HOLDER) })
}

pub(super) fn convert(tx: &TxFields, sb: &mut Sandbox) -> Step {
    if !on(sb) {
        return confidential_curve::convert(tx, sb);
    }
    let f = &tx.fields;
    let l = lattice()?;
    let (_, key, mut iss) = issuance(tx, sb)?;
    let (at, mut m) = held(sb, &key, &tx.account)?;
    if has(f, HOLDER) {
        m[HOLDER] = f[HOLDER].clone();
    }
    let n = dec_field(f, "MPTAmount");
    coupons::settle(sb, &iss, &mut m);
    let left = dec_field(&m, "MPTAmount").checked_sub(n).ok_or(TxResult::TecInternal)?;
    set_dec_field(&mut m, "MPTAmount", left, false);
    let out = dec_field(&iss, OUT) + n;
    set_dec_field(&mut iss, OUT, out, false);
    let added = l.open(n as u32);
    if has(&m, INBOX) {
        put_sum(&mut m, INBOX, &added, false)?;
        put_sum(&mut m, MIRROR, &added, false)?;
        one_more(&mut m);
    } else {
        keep(&mut m, SPENDING, &l.no_balance());
        keep(&mut m, INBOX, &added);
        keep(&mut m, MIRROR, &l.no_balance());
        put_sum(&mut m, MIRROR, &added, false)?;
        sponsor::set_count(&mut m, VERSION, 0);
        m[ADDS] = json!(1);
        set_current(sb, &iss, &mut m);
    }
    put_json(sb, key, &iss);
    put_json(sb, at, &m);
    Ok(())
}

// ---- ConfidentialMPTMergeInbox --------------------------------------------------------------------------------------

pub(super) fn merge_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    if !on(sb) {
        return confidential_curve::merge_preclaim(tx, sb);
    }
    let f = &tx.fields;
    let (id, key, iss) = issuance(tx, sb)?;
    no(flags(&iss) & CAN_HOLD == 0, NO)?;
    let (_, m) = held(sb, &key, &tx.account)?;
    no(!all(&m, &[INBOX, SPENDING, HOLDER]), NO)?;
    free(sb, &id, &[&tx.account])?;
    if !has(f, "ZKProof") {
        return no(!balances(&m, &[SPENDING, INBOX])?, NO);
    }
    no(!is_key(&m, HOLDER)? || !is_key(&iss, ISSUER)? || !balances(&m, &[SPENDING, INBOX])?, NO)?;
    let [holder, issuer] = [bytes(&m, HOLDER), bytes(&iss, ISSUER)];
    let [spending, inbox] = [bytes(&m, SPENDING), bytes(&m, INBOX)];
    let parts = [bytes(f, "HolderEncryptedAmount"), bytes(f, "IssuerEncryptedAmount")];
    let parts = [&parts[0][..], &parts[1][..]];
    proven(tx, &id, &Claim::Refresh { version: count(&m, VERSION) as u32, holder: &holder, issuer: &issuer, spending: &spending, inbox: &inbox, parts })
}

pub(super) fn merge(tx: &TxFields, sb: &mut Sandbox) -> Step {
    if !on(sb) {
        return confidential_curve::merge(tx, sb);
    }
    let f = &tx.fields;
    let l = lattice()?;
    let (_, key, _) = issuance(tx, sb)?;
    let (at, mut m) = held(sb, &key, &tx.account)?;
    if has(f, "ZKProof") {
        let parts = [bytes(f, "HolderEncryptedAmount"), bytes(f, "IssuerEncryptedAmount")];
        let part = |n| l.part(&[&parts[0], &parts[1]], n).ok_or(TxResult::TecInternal);
        keep(&mut m, SPENDING, &part(0)?);
        keep(&mut m, MIRROR, &part(1)?);
        m[ADDS] = json!(1);
    } else {
        let inbox = bytes(&m, INBOX);
        put_sum(&mut m, SPENDING, &inbox, false)?;
    }
    keep(&mut m, INBOX, &l.empty_inbox());
    next_version(&mut m);
    put_json(sb, at, &m);
    Ok(())
}

// ---- ConfidentialMPTConvertBack -------------------------------------------------------------------------------------

pub(super) fn back_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    if !on(sb) {
        return confidential_curve::back_preclaim(tx, sb);
    }
    let f = &tx.fields;
    let (id, key, iss) = issuance(tx, sb)?;
    no(flags(&iss) & CAN_HOLD == 0 || !has(&iss, ISSUER), NO)?;
    no(has(&iss, "AuditorEncryptionKey") != has(f, "AuditorEncryptedAmount"), NO)?;
    let (_, m) = held(sb, &key, &tx.account)?;
    no(!all(&m, &[HOLDER, SPENDING, MIRROR]) || stale(sb, &iss, &m), NO)?;
    let n = dec_field(f, "MPTAmount");
    no(dec_field(&iss, OUT) < n, TxResult::InsufficientFunds)?;
    free(sb, &id, &[&tx.account])?;
    no(!is_key(&m, HOLDER)? || !balances(&m, &[SPENDING, MIRROR])?, NO)?;
    no(count(&m, ADDS) >= MOST_ADDS, TxResult::LimitExceeded)?;
    proven(tx, &id, &Claim::Back { version: count(&m, VERSION) as u32, holder: &bytes(&m, HOLDER), spending: &bytes(&m, SPENDING), amount: n as u32 })
}

pub(super) fn back(tx: &TxFields, sb: &mut Sandbox) -> Step {
    if !on(sb) {
        return confidential_curve::back(tx, sb);
    }
    let (_, key, mut iss) = issuance(tx, sb)?;
    let (at, mut m) = held(sb, &key, &tx.account)?;
    let n = dec_field(&tx.fields, "MPTAmount");
    let more = dec_field(&m, "MPTAmount").checked_add(n).filter(|s| *s <= i64::MAX as u64).ok_or(TxResult::TecInternal)?;
    coupons::settle(sb, &iss, &mut m);
    set_dec_field(&mut m, "MPTAmount", more, false);
    let out = dec_field(&iss, OUT).checked_sub(n).ok_or(TxResult::TecInternal)?;
    set_dec_field(&mut iss, OUT, out, false);
    let taken = lattice()?.open(n as u32);
    put_sum(&mut m, SPENDING, &taken, true)?;
    put_sum(&mut m, MIRROR, &taken, true)?;
    one_more(&mut m);
    next_version(&mut m);
    put_json(sb, key, &iss);
    put_json(sb, at, &m);
    Ok(())
}

// ---- ConfidentialMPTSend --------------------------------------------------------------------------------------------

const SENT: [&str; 3] = ["SenderEncryptedAmount", "DestinationEncryptedAmount", "IssuerEncryptedAmount"];

pub(super) fn send_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    if !on(sb) {
        return confidential_curve::send_preclaim(tx, sb);
    }
    const TAG_NEEDED: u32 = 0x0002_0000;
    const DEPOSIT_AUTH: u32 = 0x0100_0000;
    const CAN_TRANSFER: u32 = 0x20;
    let (f, me) = (&tx.fields, tx.account);
    let to = account(f, "Destination").ok_or(TxResult::Malformed)?;
    let theirs = root(sb, &to).ok_or(TxResult::NoTarget)?;
    no(flags(&theirs) & TAG_NEEDED != 0 && !has(f, "DestinationTag"), TxResult::DstTagNeeded)?;
    let (id, key, iss) = issuance(tx, sb)?;
    no(flags(&iss) & CAN_TRANSFER == 0, TxResult::NoAuth)?;
    no(flags(&iss) & CAN_HOLD == 0 || count(&iss, "TransferFee") > 0 || !has(&iss, ISSUER), NO)?;
    no(has(&iss, "AuditorEncryptionKey") != has(f, "AuditorEncryptedAmount"), NO)?;
    let (_, mine) = held(sb, &key, &me)?;
    no(!all(&mine, &[HOLDER, SPENDING, MIRROR]), NO)?;
    let (_, their) = held(sb, &key, &to)?;
    no(!all(&their, &[HOLDER, INBOX, MIRROR]), NO)?;
    no(stale(sb, &iss, &mine) || stale(sb, &iss, &their), NO)?;
    free(sb, &id, &[&me, &to])?;
    step(crate::tx::credential::credentials_valid(sb, tx, &me))?;
    step(crate::tx::misc::deposit_allowed(sb, tx, &me, &to, &theirs))?;
    no(flags(&theirs) & DEPOSIT_AUTH == 0, NO)?;
    let keys = is_key(&mine, HOLDER)? && is_key(&their, HOLDER)? && is_key(&iss, ISSUER)?;
    no(!keys || !balances(&mine, &[SPENDING, MIRROR])? || !balances(&their, &[INBOX, MIRROR])?, NO)?;
    no(count(&mine, ADDS) >= MOST_ADDS || count(&their, ADDS) >= MOST_ADDS, TxResult::LimitExceeded)?;
    let keys = [bytes(&mine, HOLDER), bytes(&their, HOLDER), bytes(&iss, ISSUER)];
    let parts = SENT.map(|p| bytes(f, p));
    let claim = Claim::Send {
        version: count(&mine, VERSION) as u32,
        to: &to,
        keys: [&keys[0], &keys[1], &keys[2]],
        spending: &bytes(&mine, SPENDING),
        parts: [&parts[0], &parts[1], &parts[2]],
    };
    proven(tx, &id, &claim)
}

pub(super) fn send(tx: &TxFields, sb: &mut Sandbox) -> Step {
    if !on(sb) {
        return confidential_curve::send(tx, sb);
    }
    let f = &tx.fields;
    let to = account(f, "Destination").ok_or(TxResult::TecInternal)?;
    let theirs = root(sb, &to).ok_or(TxResult::TecInternal)?;
    // Only what has expired can stop it now.
    step(crate::tx::misc::verify_deposit_preauth(sb, tx, &tx.account, &to, &theirs))?;
    let (_, key, _) = issuance(tx, sb)?;
    let parts = SENT.map(|p| bytes(f, p));
    let part = |n| lattice()?.part(&[&parts[0], &parts[1], &parts[2]], n).ok_or(TxResult::TecInternal);
    let (out, into, copy) = (part(0)?, part(1)?, part(2)?);
    let (at, mut mine) = held(sb, &key, &tx.account)?;
    put_sum(&mut mine, SPENDING, &out, false)?;
    put_sum(&mut mine, MIRROR, &copy, true)?;
    one_more(&mut mine);
    next_version(&mut mine);
    put_json(sb, at, &mine);
    let (at, mut their) = held(sb, &key, &to)?;
    put_sum(&mut their, INBOX, &into, false)?;
    put_sum(&mut their, MIRROR, &copy, false)?;
    one_more(&mut their);
    put_json(sb, at, &their);
    Ok(())
}

// ---- ConfidentialMPTClawback ----------------------------------------------------------------------------------------

pub(super) fn clawback_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    if !on(sb) {
        return confidential_curve::clawback_preclaim(tx, sb);
    }
    const CAN_CLAWBACK: u32 = 0x40;
    let f = &tx.fields;
    let from = account(f, "Holder").ok_or(TxResult::Malformed)?;
    no(root(sb, &from).is_none(), TxResult::NoTarget)?;
    let (id, key, iss) = issuance(tx, sb)?;
    no(!has(&iss, ISSUER) || flags(&iss) & CAN_CLAWBACK == 0 || flags(&iss) & CAN_HOLD == 0, NO)?;
    let (_, m) = held(sb, &key, &from)?;
    no(!all(&m, &[MIRROR, HOLDER]), NO)?;
    let n = dec_field(f, "MPTAmount");
    no(n > dec_field(&iss, OUT) || n > dec_field(&iss, "OutstandingAmount"), TxResult::InsufficientFunds)?;
    no(!is_key(&iss, ISSUER)? || !balances(&m, &[MIRROR])?, NO)?;
    proven(tx, &id, &Claim::Clawback { holder: &from, issuer: &bytes(&iss, ISSUER), mirror: &bytes(&m, MIRROR) })
}

pub(super) fn clawback(tx: &TxFields, sb: &mut Sandbox) -> Step {
    if !on(sb) {
        return confidential_curve::clawback(tx, sb);
    }
    let l = lattice()?;
    let from = account(&tx.fields, "Holder").ok_or(TxResult::TecInternal)?;
    let (_, key, mut iss) = issuance(tx, sb)?;
    let (at, mut m) = held(sb, &key, &from)?;
    keep(&mut m, SPENDING, &l.no_balance());
    keep(&mut m, INBOX, &l.empty_inbox());
    keep(&mut m, MIRROR, &l.no_balance());
    m[ADDS] = json!(0);
    next_version(&mut m);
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

// ---- ConfidentialMPTMigrate ------------------------------------------------------------------------------------------

const MOVED: [&str; 2] = ["HolderEncryptedAmount", "IssuerEncryptedAmount"];

pub(super) fn migrate_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    no(!on(sb), TxResult::Disabled)?;
    let f = &tx.fields;
    let r = moves::receipts()?;
    let (id, key, iss) = issuance(tx, sb)?;
    no(flags(&iss) & CAN_HOLD == 0 || !is_key(&iss, ISSUER)?, NO)?;
    let (_, m) = held(sb, &key, &tx.account)?;
    let old = [HOLDER, SPENDING, INBOX].map(|p| bytes(&m, p));
    let old = [&old[0][..], &old[1][..], &old[2][..]];
    no(!r.on_curve(&old), NO)?;
    free(sb, &id, &[&tx.account])?;
    let parts = MOVED.map(|p| bytes(f, p));
    let moved = moves::Moved {
        by: &tx.account,
        token: &id,
        sequence: sequence(tx),
        version: count(&m, VERSION) as u32,
        old,
        issuer: &bytes(&iss, ISSUER),
        key: &bytes(f, HOLDER),
        parts: [&parts[0], &parts[1]],
    };
    no(!r.moves(&moved, &bytes(f, "ZKProof")), moves::BAD_PROOF)
}

pub(super) fn migrate(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let f = &tx.fields;
    let l = lattice()?;
    let (_, key, _) = issuance(tx, sb)?;
    let (at, mut m) = held(sb, &key, &tx.account)?;
    let parts = MOVED.map(|p| bytes(f, p));
    let part = |n| l.part(&[&parts[0], &parts[1]], n).ok_or(TxResult::TecInternal);
    m[HOLDER] = f[HOLDER].clone();
    keep(&mut m, SPENDING, &part(0)?);
    keep(&mut m, MIRROR, &part(1)?);
    keep(&mut m, INBOX, &l.empty_inbox());
    m[ADDS] = json!(1);
    next_version(&mut m);
    for gone in ["AuditorEncryptedBalance", "IssuerKeyMirrorEpoch", "AuditorKeyMirrorEpoch", "IssuerMirrorEncryptionKey", "RecoveryKey"] {
        m.as_object_mut().map(|o| o.remove(gone));
    }
    put_json(sb, at, &m);
    Ok(())
}

// ---- MPTokenIssuanceSet: what may change ----------------------------------------------------------------------------

/// The transaction's flag, and the issuance's: from "it can be locked" to "it can hold encrypted balances".
const FLAGS: [(u32, u32); 7] = [(0x04, 0x02), (0x08, 0x04), (0x10, 0x08), (0x20, 0x10), (0x40, 0x20), (0x80, 0x40), (0x100, 0x80)];

/// `isIssuerKeyMigration`: a key of the older kind gives way to a lattice key.
fn moves_key(sb: &Sandbox, iss: &Value) -> Said<bool> {
    let may = enabled(sb, "ConfidentialMPTMigration") && enabled(sb, "ConfidentialTransferLattice") && has(iss, ISSUER);
    Ok(may && !is_key(iss, ISSUER)?)
}

/// What `MPTokenIssuanceSet::preclaim` asks of a change to the issuance, after who may change it and its domain.
pub(crate) fn may_change(tx: &TxFields, sb: &Sandbox, iss: &Value) -> Step {
    const FIXED_METADATA: u32 = 0x0001_0000;
    const FIXED_FEE: u32 = 0x0002_0000;
    const COUPONS: u32 = 0x100;
    let f = &tx.fields;
    let (asked, fixed) = (flags(f), count(iss, "ImmutableFlags") as u32);
    // The issuance's own bits name what is fixed.
    no(FLAGS.iter().any(|(set, bit)| asked & set != 0 && fixed & bit != 0), NO)?;
    no(fixed & FIXED_METADATA != 0 && (has(f, "MPTokenMetadata") || has(f, "MPTokenSchema")), NO)?;
    let new = |name: &str| bytes(if has(f, name) { f } else { iss }, name);
    let (schema, data) = (new("MPTokenSchema"), new("MPTokenMetadata"));
    no(!schema.is_empty() && !data.is_empty() && !lattice()?.describes(&schema, &data), NO)?;
    if has(f, "TransferFee") {
        let some = count(f, "TransferFee") > 0;
        no(some && (flags(iss) & 0x20 == 0 && asked & 0x40 == 0 || flags(iss) & CAN_HOLD != 0), NO)?;
        no(fixed & FIXED_FEE != 0, NO)?;
    }
    let (opens, key) = (asked & 0x100 != 0, has(f, ISSUER));
    if !key && !opens {
        return Ok(());
    }
    // `ConfidentialMPTKeyRotation` on the curve: XRPLF's own code for it is not finished (its two types do not check their proofs yet).
    no(!on(sb) && enabled(sb, "ConfidentialMPTKeyRotation") && has(iss, ISSUER), TxResult::Unsupported)?;
    let moves = key && moves_key(sb, iss)?;
    no(key && has(iss, ISSUER) && !moves, NO)?;
    no(opens && (count(iss, "TransferFee") > 0 || flags(iss) & COUPONS != 0), NO)?;
    no(key && flags(iss) & CAN_HOLD == 0 && !opens, NO)?;
    let out = dec_field(iss, OUT);
    no(key && out > 0 && !moves, NO)?;
    no(moves && out > MOST, TxResult::LimitExceeded)?;
    no(opens && out > 0, NO)?;
    if !key {
        return Ok(());
    }
    // A key on the curve is taken without a proof that somebody has its secret.
    if !on(sb) {
        return Ok(());
    }
    let id: Token = bytes(f, "MPTokenIssuanceID").try_into().map_err(|_| TxResult::Malformed)?;
    proven(tx, &id, &Claim::IssuerKey { key: &bytes(f, ISSUER) })
}

/// The change itself, beside the lock, the fee, the metadata and the domain.
pub(crate) fn change(tx: &TxFields, sb: &Sandbox, iss: &mut Value) -> Step {
    let f = &tx.fields;
    let set = FLAGS.iter().filter(|(set, _)| flags(f) & set != 0).fold(flags(iss), |now, (_, bit)| now | bit);
    if set != flags(iss) {
        iss["Flags"] = json!(set);
    }
    if let Some(more) = u32_of(f, "ImmutableFlags") {
        iss["ImmutableFlags"] = json!(count(iss, "ImmutableFlags") as u32 | more);
    }
    match f.get("MPTokenSchema").and_then(Value::as_str) {
        Some("") => drop(iss.as_object_mut().map(|o| o.remove("MPTokenSchema"))),
        Some(_) => iss["MPTokenSchema"] = f["MPTokenSchema"].clone(),
        None => {}
    }
    if has(f, ISSUER) {
        if moves_key(sb, iss)? {
            for gone in ["AuditorEncryptionKey", "IssuerKeyEpoch", "AuditorKeyEpoch", "InitialIssuerEncryptionKey"] {
                iss.as_object_mut().map(|o| o.remove(gone));
            }
        }
        iss[ISSUER] = f[ISSUER].clone();
    }
    if has(f, "AuditorEncryptionKey") {
        iss["AuditorEncryptionKey"] = f["AuditorEncryptionKey"].clone();
    }
    Ok(())
}
