//! Feature `pq`: the mempool's side of XRPLF `xrplf/quantum` @683bd971f0's account references (`F1`), `PQKeySet`
//! and the unsigned `SetManifest` envelope, read from the transaction's own bytes.
//!
//! **Why bytes and not the codec.** The engine builds against an SDK whose codec has no `PQKeySet` (type 96),
//! `SetManifest` (97) or their fields, so it cannot decode those two transactions. The SDK branch that has them
//! (`pq/dilithium`) is on a newer SDK API than the engine. The few fields needed here are read with the same
//! field-header rules the engine already uses for validations and manifests ([`crate::consensus::sig_verify`]).
//! A transaction of any other type still goes through the codec ([`super::validate`]); this module only resolves
//! its references.
//!
//! What xrpld does, and so what this does:
//! - **Signing by reference** (`verifyAnyKey`, `STTx.cpp:452-488`): a `SigningPubKey` of `0xF1 ‖ key id` (21 bytes)
//!   signs only while Quantum is on. The key is the `PQPublicKey` entry at SHA-512Half(`00 6B` ‖ key id); the entry
//!   must have type 2, 1312 bytes and `calcKeyID(data) == key id`, else the signature is bad. No entry: the signature
//!   is not checked (deferred), and the transaction is held: xrpld neither applies nor relays a peer's transaction
//!   whose reference it cannot resolve (`PeerImp.cpp:3252-3261`), and `submit` answers `terNO_PQ_KEY`.
//! - **A `PQKeySet` that publishes a key** may sign by its own reference: verified with the key it carries, no entry
//!   needed (`STTx.cpp:469-471`). Its `PQKeySignature`, if any, is ML-DSA-44 by that key over
//!   `SMT\0 ‖ the signed fields ‖ Account` (`STTx.cpp:317-324`).
//! - **The `SetManifest` envelope** (`SetManifest.cpp:46-61`, `:132-189`; `apply.cpp:83-94`, `:126-131`, `:174-185`;
//!   `OnChainManifests.cpp:128-223`): empty `SigningPubKey` and `TxnSignature`, exactly the canonical fields, the
//!   manifest's own signatures as its authority.

use xrpl_core::crypto::signing::sha512_half;
use xrpl_core::types::Hash256;

use super::validate::{TxFields, ValidationResult};
use crate::consensus::sig_verify::{read_field_header, read_vl_length};
use crate::pq;

/// A reader of current state: an entry's binary bytes by its key ([`crate::pq::read_state`] in the engine).
pub type State<'a> = &'a dyn Fn(&[u8; 32]) -> Option<Vec<u8>>;

/// The mempool's answer before Quantum, as for a 1312-byte key.
pub const BEFORE_QUANTUM: &str = "ML-DSA-44 (dilithium) key before Quantum";
/// A reference the state cannot resolve: held. The text after the code is xrpld's (`TER.cpp:238`).
pub const HELD_NO_PQ_KEY: &str = "terNO_PQ_KEY: The key that the signature references is not in the ledger.";
/// A validator reference names no account (`PQPublicKey.h:136-147`): xrpld's preflight answer
/// (`Transactor.cpp:125-133`); at ingress its signature check fails ("Invalid signature.").
pub const F2_SIGNS_NOTHING: &str = "temBAD_SIGNATURE: a validator reference (0xF2) is not a transaction signing key";

const STX: &[u8; 4] = b"STX\0";
const SMT: &[u8; 4] = b"SMT\0";

/// Top-level fields that are not signed (`kNotSigning`, `sfields.macro:295-453`): TxnSignature, Signature,
/// MasterSignature, PQKeySignature, CounterpartySignature, SponsorSignature, Signers, BatchSigners.
const NOT_SIGNING: [(u8, u8); 8] = [(7, 4), (7, 6), (7, 18), (7, 53), (14, 37), (14, 38), (15, 3), (15, 31)];

/// One field: its type and field codes, its bytes from header to end, and its value (a VL field without its length
/// prefix; an object or array without its end marker).
pub(crate) struct Field<'a> {
    pub t: u8,
    pub f: u8,
    pub raw: &'a [u8],
    pub value: &'a [u8],
}

/// The fields from `i` to the end of `b`, or (with `end`) to that end marker; returns them and the index after the
/// marker. None: a type this reader does not know (PathSet, Issue, XChainBridge), or a malformed field.
fn walk(b: &[u8], mut i: usize, end: Option<u8>, depth: u8) -> Option<(Vec<Field<'_>>, usize)> {
    if depth > 8 {
        return None;
    }
    let mut out = Vec::new();
    loop {
        if i >= b.len() {
            return end.is_none().then_some((out, i));
        }
        if end == Some(b[i]) {
            return Some((out, i + 1));
        }
        let start = i;
        let (t, f, hdr) = read_field_header(b, i)?;
        let v = i + hdr;
        let fixed = |n: usize| (v, v + n, v + n);
        let (vs, ve, e) = match t {
            1 => fixed(2),
            2 | 10 => fixed(4),
            3 | 11 => fixed(8),
            4 => fixed(16),
            5 => fixed(32),
            9 | 20 => fixed(12),
            16 => fixed(1),
            17 | 26 => fixed(20),
            21 => fixed(24),
            22 => fixed(48),
            23 => fixed(64),
            // Amount: an IOU (first bit) is 48 bytes, an MPT amount (bit 0x20) 33, XRP 8.
            6 => {
                let first = *b.get(v)?;
                fixed(if first & 0x80 != 0 { 48 } else if first & 0x20 != 0 { 33 } else { 8 })
            }
            7 | 8 | 19 => {
                let (n, p) = read_vl_length(b, v)?;
                (v + p, v + p + n, v + p + n)
            }
            14 => {
                let (_, after) = walk(b, v, Some(0xE1), depth + 1)?;
                (v, after - 1, after)
            }
            15 => {
                let (_, after) = walk(b, v, Some(0xF1), depth + 1)?;
                (v, after - 1, after)
            }
            _ => return None,
        };
        if e > b.len() {
            return None;
        }
        out.push(Field { t, f, raw: &b[start..e], value: &b[vs..ve] });
        i = e;
    }
}

/// Every field of a whole STObject (a transaction or a ledger entry), or None.
pub(crate) fn fields(b: &[u8]) -> Option<Vec<Field<'_>>> {
    let (f, n) = walk(b, 0, None, 0)?;
    (n == b.len()).then_some(f)
}

fn get<'a, 'b>(fields: &'b [Field<'a>], t: u8, f: u8) -> Option<&'b Field<'a>> {
    fields.iter().find(|x| (x.t, x.f) == (t, f))
}

/// The inner fields of an object field, or the members of an array field.
fn inner<'a>(field: &Field<'a>) -> Option<Vec<Field<'a>>> {
    fields(field.value)
}

/// The transaction type, read from the first field (`12 tt tt`), without decoding the rest.
pub fn transaction_type(blob: &[u8]) -> Option<u16> {
    match blob {
        [0x12, a, b, ..] => Some(u16::from_be_bytes([*a, *b])),
        _ => None,
    }
}

/// `STObject::addWithoutSigningFields` of a transaction: its top-level signed fields in canonical order
/// (by type, then field). Nested objects are kept as they are.
fn signed_fields(fields: &[Field<'_>]) -> Vec<u8> {
    let mut kept: Vec<&Field<'_>> = fields.iter().filter(|x| !NOT_SIGNING.contains(&(x.t, x.f))).collect();
    kept.sort_by_key(|x| (x.t, x.f));
    kept.iter().flat_map(|x| x.raw.iter().copied()).collect()
}

/// The `SigningPubKey` of each signature object: the transaction, its `Signers`, `CounterpartySignature` and
/// `SponsorSignature` (and their `Signers`), and each `BatchSigner` (and its `Signers`), as xrpld's
/// `pqKeyReferences` (`STTx.cpp:401-430`) and `quantumGatesSignature` (`apply.cpp:227-260`) read them. A
/// `SetManifest`'s manifest is not a signature object. None: an object that does not parse.
fn signature_keys<'a>(top: &[Field<'a>]) -> Option<Vec<&'a [u8]>> {
    fn object_keys<'a>(fields: &[Field<'a>], out: &mut Vec<&'a [u8]>) -> Option<()> {
        if let Some(k) = get(fields, 7, 3) {
            out.push(k.value);
        }
        if let Some(signers) = get(fields, 15, 3) {
            for signer in inner(signers)? {
                if let Some(k) = get(&inner(&signer)?, 7, 3) {
                    out.push(k.value);
                }
            }
        }
        Some(())
    }
    let mut out = Vec::new();
    object_keys(top, &mut out)?;
    for (t, f) in [(14, 37), (14, 38)] {
        if let Some(o) = get(top, t, f) {
            object_keys(&inner(o)?, &mut out)?;
        }
    }
    if let Some(batch) = get(top, 15, 31) {
        for b in inner(batch)? {
            object_keys(&inner(&b)?, &mut out)?;
        }
    }
    Some(out)
}

/// What the current state says about a key id.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Resolved {
    /// The entry's 1312-byte key, bound to the key id.
    Key(Vec<u8>),
    /// No `PQPublicKey` entry there (or an entry of another type, which xrpld's read of the keylet does not return,
    /// `Ledger.cpp:464`, or one this reader cannot read): the signature cannot be checked yet.
    Missing,
    /// An entry that does not hold the key its id names: the signature is bad (`STTx.cpp:480-486`).
    NotBinding,
}

/// Resolve `key_id` through the `PQPublicKey` entry at its keylet (`STTx.cpp:473-487`).
pub(crate) fn resolve(key_id: &[u8; 20], state: State<'_>) -> Resolved {
    let Some(sle) = state(&pq::pq_public_key_keylet(key_id)) else { return Resolved::Missing };
    let Some(f) = fields(&sle) else { return Resolved::Missing };
    if get(&f, 1, 1).map(|x| x.value) != Some(&[0x00, 0x92][..]) {
        return Resolved::Missing; // LedgerEntryType 0x0092 = PQPublicKey (ledger_entries.macro:671)
    }
    let kind = get(&f, 16, 23).map(|x| x.value); // PQPublicKeyType, UInt8 23
    let data = get(&f, 7, 51).map(|x| x.value); // PQPublicKeyData, VL 51
    match (kind, data) {
        (Some([2]), Some(d)) if pq::is_dilithium_key(d) && pq::key_id(d) == *key_id => Resolved::Key(d.to_vec()),
        _ => Resolved::NotBinding,
    }
}

/// The outcome of one signature check.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KeyCheck {
    Good,
    Bad,
    /// A reference the state cannot resolve: not checked.
    Deferred,
}

/// xrpld's `verifyAnyKey` (`STTx.cpp:452-488`): `signature` of `data` by `key`, a key the rules accept or, while
/// Quantum is on, an account reference. `own` is the key id and key a publishing `PQKeySet` carries.
pub(crate) fn verify_any_key(
    key: &[u8],
    data: &[u8],
    signature: &[u8],
    own: Option<(&[u8; 20], &[u8])>,
    state: State<'_>,
) -> KeyCheck {
    let check = |ok: bool| if ok { KeyCheck::Good } else { KeyCheck::Bad };
    if key.len() == 33 && key[0] == 0xED {
        return check(matches!(xrpl_core::crypto::ed25519::verify(key, data, signature), Ok(true)));
    }
    if key.len() == 33 && (key[0] == 0x02 || key[0] == 0x03) {
        return check(matches!(xrpl_core::crypto::secp256k1::verify(key, &sha512_half(data), signature), Ok(true)));
    }
    if pq::is_dilithium_key(key) {
        return check(pq::quantum_enabled() && pq::verify(key, data, signature));
    }
    // A Falcon-512 key signs in full (Falcon has no account reference), over the raw data, once QuantumFalcon is on.
    if pq::is_falcon_key(key) {
        return check(pq::quantum_falcon_enabled() && pq::falcon_verify(key, data, signature));
    }
    if !pq::quantum_enabled() || !pq::is_account_reference(key) {
        return KeyCheck::Bad; // a key form, a validator reference, or anything else names no signer
    }
    let mut id = [0u8; 20];
    id.copy_from_slice(&key[1..]);
    if let Some((own_id, own_key)) = own {
        if *own_id == id {
            return check(pq::verify(own_key, data, signature));
        }
    }
    match resolve(&id, state) {
        Resolved::Key(k) => check(pq::verify(&k, data, signature)),
        Resolved::Missing => KeyCheck::Deferred,
        Resolved::NotBinding => KeyCheck::Bad,
    }
}

/// Every account reference among `keys`, other than `own`, resolved: `Err` with a reason when one names an entry
/// that does not hold its key (xrpld's signature check fails on it), else whether one is still unresolved (held).
fn check_references(keys: &[&[u8]], own: Option<&[u8; 20]>, state: State<'_>) -> Result<bool, String> {
    let mut unresolved = false;
    for k in keys.iter().filter(|k| pq::is_account_reference(k)) {
        let mut id = [0u8; 20];
        id.copy_from_slice(&k[1..]);
        if own == Some(&id) {
            continue;
        }
        match resolve(&id, state) {
            Resolved::Key(_) => {}
            Resolved::Missing => unresolved = true,
            Resolved::NotBinding => {
                return Err(format!("signature verification failed: the PQPublicKey entry of {} does not hold its key", hex::encode_upper(id)))
            }
        }
    }
    Ok(unresolved)
}

/// The account references of a transaction the codec decoded (every signature object), checked against `state`:
/// `Err` with a reason when one names an entry that does not hold its key, else whether one is unresolved.
pub(crate) fn check_json_references(tx: &serde_json::Value, state: State<'_>) -> Result<bool, String> {
    let keys = json_signature_keys(tx);
    check_references(&keys.iter().map(Vec::as_slice).collect::<Vec<_>>(), None, state)
}

/// The `SigningPubKey` of each signature object of a decoded transaction (the JSON form of [`signature_keys`]).
pub(crate) fn json_signature_keys(tx: &serde_json::Value) -> Vec<Vec<u8>> {
    use serde_json::Value;
    // The decoder writes an array member as {"Signer": {...}} / {"BatchSigner": {...}}.
    fn member<'a>(o: &'a Value, name: &str) -> &'a Value {
        o.get(name).unwrap_or(o)
    }
    fn object_keys(o: &Value, out: &mut Vec<Vec<u8>>) {
        if let Some(k) = o.get("SigningPubKey").and_then(Value::as_str).and_then(|h| hex::decode(h).ok()) {
            out.push(k);
        }
        for s in o.get("Signers").and_then(Value::as_array).into_iter().flatten() {
            if let Some(k) = member(s, "Signer").get("SigningPubKey").and_then(Value::as_str).and_then(|h| hex::decode(h).ok()) {
                out.push(k);
            }
        }
    }
    let mut out = Vec::new();
    object_keys(tx, &mut out);
    for f in ["CounterpartySignature", "SponsorSignature"] {
        if let Some(o) = tx.get(f) {
            object_keys(o, &mut out);
        }
    }
    for b in tx.get("BatchSigners").and_then(Value::as_array).into_iter().flatten() {
        object_keys(member(b, "BatchSigner"), &mut out);
    }
    out
}

/// An XRP amount's drops, or None for an IOU or MPT amount or a negative one.
fn xrp_drops(v: &[u8]) -> Option<u64> {
    let a: [u8; 8] = v.try_into().ok()?;
    let n = u64::from_be_bytes(a);
    (n & 0x8000_0000_0000_0000 == 0 && n & 0x2000_0000_0000_0000 == 0 && n & 0x4000_0000_0000_0000 != 0)
        .then_some(n & 0x1FFF_FFFF_FFFF_FFFF)
}

fn be_u32(v: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(v.try_into().ok()?))
}

/// A `PQKeySet` or a `SetManifest`, which the codec this engine builds with cannot decode, checked from its bytes.
pub fn validate(blob: &[u8], tx_hash: Hash256, state: State<'_>) -> (ValidationResult, Hash256, Option<TxFields>) {
    let invalid = |r: String, f: Option<TxFields>| (ValidationResult::Invalid(r), tx_hash, f);
    let Some(top) = fields(blob) else { return invalid("decode failed: unreadable fields".into(), None) };
    for (i, a) in top.iter().enumerate() {
        if top[..i].iter().any(|b| (a.t, a.f) == (b.t, b.f)) {
            return invalid("decode failed: duplicate field".into(), None);
        }
    }
    let Some(account20) = get(&top, 8, 1).and_then(|x| <[u8; 20]>::try_from(x.value).ok()) else {
        return invalid("missing Account".into(), None);
    };
    let Some(fee) = get(&top, 6, 8).and_then(|x| xrp_drops(x.value)) else {
        return invalid("missing or invalid Fee".into(), None);
    };
    let Some(sequence) = get(&top, 2, 4).and_then(|x| be_u32(x.value)) else {
        return invalid("missing Sequence".into(), None);
    };
    if fee > 10_000_000 {
        return invalid(format!("fee too high: {fee} drops"), None);
    }
    let tf = TxFields {
        tx_hash,
        fee,
        account: xrpl_core::address::encode_account_id(&account20),
        sequence,
        last_ledger_seq: get(&top, 2, 27).and_then(|x| be_u32(x.value)),
    };
    let Some(keys) = signature_keys(&top) else { return invalid("decode failed: unreadable signature object".into(), None) };

    // quantumGatesSignature: before Quantum, a Dilithium key or a reference in any signature object refuses the
    // transaction without checking anything (apply.cpp:123-124, :227-260).
    if !pq::quantum_enabled() && keys.iter().any(|k| pq::is_dilithium_or_reference(k)) {
        return invalid(BEFORE_QUANTUM.into(), Some(tf));
    }
    // falconGatesSignature (xrplf/alphanet-uov-falcon @8b755aec22, apply.cpp:153-157, :299-334): the same for a
    // Falcon-512 key before QuantumFalcon.
    if keys.iter().any(|k| pq::falcon_key_waits(k)) {
        return invalid(pq::BEFORE_QUANTUM_FALCON.into(), Some(tf));
    }

    let tt = get(&top, 1, 2).and_then(|x| <[u8; 2]>::try_from(x.value).ok()).map(u16::from_be_bytes);
    let spk = get(&top, 7, 3).map(|x| x.value);
    let txn_sig = get(&top, 7, 4).map(|x| x.value);
    if tt == Some(97) && spk == Some(&[][..]) && txn_sig == Some(&[][..]) {
        return set_manifest_envelope(blob, &top, tf, tx_hash, state);
    }

    // A PQKeySet that publishes a key form signs for that key's id with that key (STTx.cpp:438-448).
    let own = (tt == Some(96))
        .then(|| get(&top, 7, 52).and_then(|x| pq::raw_key_of_key_form(x.value)))
        .flatten()
        .map(|raw| (pq::key_id(raw), raw));
    let own_ref = own.as_ref().map(|(id, raw)| (id, *raw));
    let signed = signed_fields(&top);
    let mut held = false;
    match spk {
        None => return invalid("missing SigningPubKey".into(), Some(tf)),
        Some([]) => {
            // Multi-signed (STTx.cpp:619-640). As on the codec path, the mempool verifies no multi-signature.
            if get(&top, 15, 3).is_none() {
                return invalid("Empty SigningPubKey.".into(), Some(tf));
            }
            if txn_sig.is_some() {
                return invalid("Cannot both single- and multi-sign.".into(), Some(tf));
            }
        }
        Some(key) => {
            if get(&top, 15, 3).is_some() {
                return invalid("Cannot both single- and multi-sign.".into(), Some(tf));
            }
            if pq::is_validator_reference(key) {
                return invalid(F2_SIGNS_NOTHING.into(), Some(tf));
            }
            let data = [&STX[..], &signed].concat();
            match verify_any_key(key, &data, txn_sig.unwrap_or(&[]), own_ref, state) {
                KeyCheck::Good => {}
                KeyCheck::Deferred => held = true,
                KeyCheck::Bad => return invalid("signature verification failed".into(), Some(tf)),
            }
        }
    }
    // PQKeySignature: the published key signs for the account that publishes it (STTx.cpp:317-324).
    if let (Some((_, raw)), Some(pks)) = (own_ref, get(&top, 7, 53)) {
        let data = [&SMT[..], &signed, &account20[..]].concat();
        if !pq::verify(raw, &data, pks.value) {
            return invalid("PQKeySignature: Invalid signature.".into(), Some(tf));
        }
    }
    match check_references(&keys, own_ref.map(|(id, _)| id), state) {
        Err(r) => invalid(r, Some(tf)),
        Ok(unresolved) if unresolved || held => (ValidationResult::Held(HELD_NO_PQ_KEY.into()), tx_hash, Some(tf)),
        Ok(_) => (ValidationResult::Valid, tx_hash, Some(tf)),
    }
}

/// The manifest's master key and its fields' bytes when `blob` is exactly the canonical envelope of the manifest it
/// carries (`hasCanonicalSetManifestShape`, `SetManifest.cpp:132-157`): TransactionType 97, NetworkID only above
/// 1024 (this server's), the transaction's Sequence and XRP Fee, empty SigningPubKey and TxnSignature, Account =
/// the master key's account, the manifest's fields in canonical order, and nothing else.
fn canonical_envelope<'a>(blob: &[u8], top: &[Field<'a>]) -> Option<(&'a [u8], &'a [u8])> {
    let manifest = get(top, 14, 40)?;
    let mfields = inner(manifest)?;
    let master = get(&mfields, 7, 1)?.value;
    // publicKeyType without rules: a 33-byte secp256k1 or Ed25519 key, a 1312-byte key, or a reference.
    let typed = (master.len() == 33 && matches!(master[0], 0x02 | 0x03 | 0xED)) || pq::is_dilithium_or_reference(master);
    if !typed {
        return None;
    }
    let mut sorted: Vec<&Field<'_>> = mfields.iter().collect();
    sorted.sort_by_key(|x| (x.t, x.f));
    if sorted.iter().flat_map(|x| x.raw.iter().copied()).ne(manifest.value.iter().copied()) {
        return None;
    }
    let fee = get(top, 6, 8)?.value;
    xrp_drops(fee)?;
    let mut want = vec![0x12, 0x00, 0x61];
    let network = pq::network_id();
    if network > 1024 {
        want.push(0x21);
        want.extend_from_slice(&network.to_be_bytes());
    }
    want.push(0x24);
    want.extend_from_slice(get(top, 2, 4)?.value);
    want.push(0x68);
    want.extend_from_slice(fee);
    want.extend_from_slice(&[0x73, 0x00, 0x74, 0x00, 0x81, 0x14]);
    want.extend_from_slice(&pq::key_id(master));
    want.extend_from_slice(&[0xE0, 0x28]);
    want.extend_from_slice(manifest.value);
    want.push(0xE1);
    (want == blob).then_some((master, manifest.value))
}

/// The base fee in drops of the current fee settings: `BaseFeeDrops` (XRPFees) or `BaseFee`.
fn base_fee(state: State<'_>) -> Option<u64> {
    let sle = state(&xrpl_ledger::ledger::keylet::fee_settings_key().0)?;
    let f = fields(&sle)?;
    if let Some(d) = get(&f, 6, 22) {
        return xrp_drops(d.value);
    }
    Some(u64::from_be_bytes(get(&f, 3, 5)?.value.try_into().ok()?))
}

/// The unsigned `SetManifest` envelope (`hasManifestAuthorityMarkers`, `SetManifest.cpp:46-54`), as
/// `checkIngressValidity` checks it (`OnChainManifests.cpp:181-223`).
fn set_manifest_envelope(
    blob: &[u8],
    top: &[Field<'_>],
    tf: TxFields,
    tx_hash: Hash256,
    state: State<'_>,
) -> (ValidationResult, Hash256, Option<TxFields>) {
    let held = |r: &str, tf: TxFields| (ValidationResult::Held(r.into()), tx_hash, Some(tf));
    let invalid = |r: &str, tf: TxFields| (ValidationResult::Invalid(r.into()), tx_hash, Some(tf));
    let canonical = canonical_envelope(blob, top);
    if !pq::on_chain_manifests_enabled() {
        // Canonical: refused for now, not for good (IngressRefusal::BeforeActivation, apply.cpp:126-131). Anything
        // else takes the ordinary path, where an empty SigningPubKey with no Signers fails (STTx.cpp:628-629).
        return match canonical {
            Some(_) => held("OnChainManifests is not enabled.", tf),
            None => invalid("Empty SigningPubKey.", tf),
        };
    }
    let Some((master, manifest)) = canonical else { return invalid("Manifest-authorized envelope is not canonical", tf) };
    // checkManifestIngressFee (OnChainManifests.cpp:128-179): the Fee and the Sequence are pinned to the current
    // ledger; a mismatch is not final, and neither is having no ledger to price it against.
    let Some(base) = base_fee(state) else { return held("no ledger to price the SetManifest envelope against", tf) };
    let canonical_fee = (base > 0)
        .then(|| base.checked_mul(100 + 10 * manifest.len() as u64))
        .flatten();
    if canonical_fee != Some(tf.fee) {
        return held("Fee is not the canonical SetManifest fee for this server's open ledger", tf);
    }
    // The envelope's Account is the master key's account (the shape check compared it).
    let account_seq = state(&xrpl_ledger::ledger::keylet::account_root_key(&pq::key_id(master)).0)
        .and_then(|sle| fields(&sle).and_then(|f| get(&f, 2, 4).and_then(|x| be_u32(x.value))))
        .unwrap_or(0);
    if tf.sequence != account_seq {
        return held("Sequence is not the SetManifest sequence for this server's open ledger", tf);
    }
    match crate::unl_verify::verify_set_manifest_manifest(manifest) {
        Ok(_) => (ValidationResult::Valid, tx_hash, Some(tf)),
        Err(_) => invalid("Manifest signature is bad", tf),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reader_walks_objects_and_arrays_and_sorts_signed_fields() {
        // TransactionType, a Memos array with one Memo holding a MemoData, Sequence (out of order), TxnSignature.
        let blob: Vec<u8> = [
            &[0x12, 0x00, 0x00][..],
            &[0xF9, 0xEA, 0x7D, 0x02, 0xAB, 0xCD, 0xE1, 0xF1],
            &[0x24, 0, 0, 0, 7],
            &[0x74, 0x02, 0x11, 0x22],
        ]
        .concat();
        let f = fields(&blob).expect("reads");
        assert_eq!(f.iter().map(|x| (x.t, x.f)).collect::<Vec<_>>(), vec![(1, 2), (15, 9), (2, 4), (7, 4)]);
        assert_eq!(inner(&f[1]).expect("members").len(), 1);
        // Signed: canonical order, TxnSignature left out.
        assert_eq!(signed_fields(&f), [&[0x12, 0x00, 0x00][..], &[0x24, 0, 0, 0, 7], &[0xF9, 0xEA, 0x7D, 0x02, 0xAB, 0xCD, 0xE1, 0xF1]].concat());
        assert!(fields(&blob[..blob.len() - 1]).is_none(), "a truncated field");
        assert_eq!(transaction_type(&[0x12, 0x00, 0x60, 0x24]), Some(96));
    }

    #[test]
    fn xrp_amounts() {
        assert_eq!(xrp_drops(&0x4000_0000_0000_000Au64.to_be_bytes()), Some(10));
        assert_eq!(xrp_drops(&0x0000_0000_0000_000Au64.to_be_bytes()), None, "negative");
        assert_eq!(xrp_drops(&[0x60, 0, 0, 0, 0, 0, 0, 1]), None, "MPT");
    }
}
