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
//!
//! **AlphaNet's rules** ([`crate::pq::Profile::AlphaNet`], XRPLF `xrplf/alphanet-uov-falcon` @8b755aec22, "AUF") read
//! the same things under other numbers ([`crate::pq::ALPHANET_NUMBERS`]: `PQKeySet` 242, `SetManifest` 253, the
//! `PQPublicKey` entry 0x0214 in keylet space '8', `PQPublicKeyType` UInt8 247, `PQPublicKeyData` VL 245, `PQPublicKey`
//! VL 246, `PQKeySignature` VL 247, `Manifest` object 240), with these differences, each from AUF:
//! - an account reference names a **UOV** key: the entry holds type 1 and the 46,591-byte key, the key form is
//!   `F0 01 ‖ key`, and the key id is RIPEMD-160(SHA-256(key form)) (`verifyAnyKey`, `STTx.cpp:487-541`;
//!   `pqkey::readInlineKey`, `PQKeyLedger.cpp:35-53`). An entry with an unknown type byte is read as no entry (deferred),
//!   one whose key does not hash to the id as a bad signature;
//! - the gate for a reference is `QuantumUOV`, not `Quantum` ("Transaction signs with a UOV reference before
//!   QuantumUOV.", `apply.cpp:177-186`), and `Quantum` gates only a raw 1312-byte key (`quantumGatesSignature`,
//!   `apply.cpp:263-297`);
//! - the `SetManifest` envelope's `Sequence` is always 0 and its account's sequence is not read; its `Account` is that of
//!   the master key's *name*, the validator reference for a UOV master (`canonicalSetManifest`, `SetManifest.cpp:63-82`;
//!   `manifestMasterKey`, `:110-118`); and a canonical envelope whose manifest holds a UOV key form waits for
//!   `QuantumUOV` as it waits for `OnChainManifests` (`isSetManifestBeforeActivation`, `SetManifest.cpp:135-159`).

use xrpl_core::types::Hash256;

use super::preflight::{self, Refusal};
use super::sign::{self, KeyCheck, SignCtx};
use super::stobject::{be_u32, fields, get, has_duplicate, inner, xrp_drops, Field};
use super::validate::{TxFields, ValidationResult};
use crate::pq;

pub use super::sign::State;

/// The mempool's answer before Quantum, as for a 1312-byte key.
pub const BEFORE_QUANTUM: &str = "ML-DSA-44 (dilithium) key before Quantum";
/// A reference the state cannot resolve: held. The text after the code is xrpld's (`TER.cpp:238`).
pub const HELD_NO_PQ_KEY: &str = "terNO_PQ_KEY: The key that the signature references is not in the ledger.";
/// The same under AlphaNet's rules, in AUF's words (`TER.cpp:237`); `terNO_PQ_KEY` is −1 there.
pub const HELD_NO_UOV_KEY: &str = "terNO_PQ_KEY: The UOV key that the signature references is not in the ledger.";

/// [`HELD_NO_PQ_KEY`] or [`HELD_NO_UOV_KEY`], by the profile.
pub fn held_no_pq_key() -> &'static str {
    match pq::profile() {
        pq::Profile::Quantum => HELD_NO_PQ_KEY,
        pq::Profile::AlphaNet => HELD_NO_UOV_KEY,
    }
}
/// A validator reference names no account (`PQPublicKey.h:136-147`): xrpld's preflight answer
/// (`Transactor.cpp:125-133`); at ingress its signature check fails ("Invalid signature.").
pub const F2_SIGNS_NOTHING: &str = "temBAD_SIGNATURE: a validator reference (0xF2) is not a transaction signing key";

const STX: &[u8; 4] = sign::STX;
const SMT: &[u8; 4] = sign::SMT;

/// The transaction type, read from the first field (`12 tt tt`), without decoding the rest.
pub fn transaction_type(blob: &[u8]) -> Option<u16> {
    match blob {
        [0x12, a, b, ..] => Some(u16::from_be_bytes([*a, *b])),
        _ => None,
    }
}

/// `STObject::addWithoutSigningFields` of a transaction: its top-level signed fields in canonical order
/// (by type, then field), the top-level fields that are not signed (`kNotSigning`, `sfields.macro:295-453`, the
/// profile's PQKeySignature among them) left out. Nested objects are kept as they are.
fn signed_fields(fields: &[Field<'_>]) -> Vec<u8> {
    super::stobject::signed_fields(fields, &sign::not_signing())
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
    /// The key the entry holds, bound to the key id: a 1312-byte ML-DSA-44 key (`xrplf/quantum`) or a UOV key form
    /// (AlphaNet's rules).
    Key(Vec<u8>),
    /// No `PQPublicKey` entry there (or an entry of another type, which xrpld's read of the keylet does not return,
    /// `Ledger.cpp:464`, or one this reader cannot read): the signature cannot be checked yet.
    Missing,
    /// An entry that does not hold the key its id names: the signature is bad (`STTx.cpp:480-486`).
    NotBinding,
}

/// Resolve `key_id` through the `PQPublicKey` entry at its keylet (`STTx.cpp:473-487`), by the profile's numbers.
pub(crate) fn resolve(key_id: &[u8; 20], state: State<'_>) -> Resolved {
    let n = pq::numbers();
    let Some(sle) = state(&pq::pq_public_key_keylet(key_id)) else { return Resolved::Missing };
    let Some(f) = fields(&sle) else { return Resolved::Missing };
    if get(&f, 1, 1).map(|x| x.value) != Some(&n.pq_public_key_entry.to_be_bytes()[..]) {
        return Resolved::Missing; // another entry type there: xrpld's read of the keylet returns nothing (Ledger.cpp:464)
    }
    let kind = get(&f, n.pq_public_key_type.0, n.pq_public_key_type.1).map(|x| x.value);
    let data = get(&f, n.pq_public_key_data.0, n.pq_public_key_data.1).map(|x| x.value);
    match pq::profile() {
        // xrplf/quantum: type 2 and an ML-DSA-44 key whose id is the reference's (STTx.cpp:473-487).
        pq::Profile::Quantum => match (kind, data) {
            (Some([2]), Some(d)) if pq::is_dilithium_key(d) && pq::key_id(d) == *key_id => Resolved::Key(d.to_vec()),
            _ => Resolved::NotBinding,
        },
        // AUF: `readInlineKey` makes the key form from a known type byte and the data, and answers nothing for an unknown
        // type (PQKeyLedger.cpp:43-53): deferred. A form that is not a UOV key form, or whose key id is not the
        // reference's, is "PQ key reference does not match key." (STTx.cpp:528-531).
        pq::Profile::AlphaNet => match kind {
            Some([t]) if *t == pq::UOV_TYPE => {
                let form = [&[pq::KEY_FORM_PREFIX, pq::UOV_TYPE][..], data.unwrap_or_default()].concat();
                if pq::is_uov_key_form(&form) && pq::uov_key_id(&form) == *key_id {
                    Resolved::Key(form)
                } else {
                    Resolved::NotBinding
                }
            }
            _ => Resolved::Missing,
        },
    }
}

/// A signature by a key a reference resolved to, or a publishing `PQKeySet`'s own key: ML-DSA-44 or UOV, over the raw
/// data.
fn verify_pq_key(key: &[u8], data: &[u8], signature: &[u8]) -> bool {
    if pq::is_uov_key_form(key) {
        pq::uov_verify(key, data, signature)
    } else {
        pq::verify(key, data, signature)
    }
}

/// Whether an account reference may sign now: `Quantum` under `xrplf/quantum`, `QuantumUOV` under AlphaNet's rules.
fn references_enabled() -> bool {
    match pq::profile() {
        pq::Profile::Quantum => pq::quantum_enabled(),
        pq::Profile::AlphaNet => pq::quantum_uov_enabled(),
    }
}

/// The key id and key a publishing `PQKeySet` carries in `PQPublicKey`: under `xrplf/quantum` an ML-DSA-44 key form
/// (id of the raw key, `PQPublicKey.cpp:66-75`), under AlphaNet's rules a UOV key form (id of the form,
/// `STTx::publishedPQKeyID`, AUF `STTx.cpp:465-473`).
pub(crate) fn published_key<'a>(top: &[Field<'a>]) -> Option<([u8; 20], &'a [u8])> {
    let n = pq::numbers();
    let form = get(top, n.pq_public_key.0, n.pq_public_key.1)?.value;
    match pq::profile() {
        pq::Profile::Quantum => pq::raw_key_of_key_form(form).map(|raw| (pq::key_id(raw), raw)),
        pq::Profile::AlphaNet => pq::is_uov_key_form(form).then(|| (pq::uov_key_id(form), form)),
    }
}

/// xrpld's `verifyAnyKey` (`STTx.cpp:452-488`; AUF `:487-541`): `signature` of `data` by `key`, a key the rules accept
/// or, while account references are enabled (Quantum, or QuantumUOV on AlphaNet's rules), an account reference. `own`
/// is the key id and key a publishing `PQKeySet` carries.
pub(crate) fn verify_any_key(
    key: &[u8],
    data: &[u8],
    signature: &[u8],
    own: Option<(&[u8; 20], &[u8])>,
    state: State<'_>,
) -> KeyCheck {
    let check = |ok: bool| if ok { KeyCheck::Good } else { KeyCheck::Bad };
    if key.len() == 33 && matches!(key[0], 0xED | 0x02 | 0x03) {
        return sign::verify_classic(key, data, signature);
    }
    // P-256 on AlphaNet's profile (xrpld 5f17c29 `verifySignature`, `STTx.cpp:769-791`): a plain signature, DER and
    // low S over SHA-256, whatever the rules. (A passkey stands only beside a transaction's own key:
    // `sign::check_object`.)
    if super::passkey::is_p256_key(key) {
        return check(super::passkey::verify_p256(key, data, signature));
    }
    if pq::is_dilithium_key(key) {
        return check(pq::quantum_enabled() && pq::verify(key, data, signature));
    }
    // A Falcon-512 key signs in full (Falcon has no account reference), over the raw data, once QuantumFalcon is on.
    if pq::is_falcon_key(key) {
        return check(pq::quantum_falcon_enabled() && pq::falcon_verify(key, data, signature));
    }
    // ML-DSA-65, SLH-DSA and SHRINCS (xrpld 5f17c29 `verifyAnyKey`, STTx.cpp:538-560): `enabledPublicKeyType(key,
    // rules)` (each needs its own amendment, PublicKey.cpp:329-334), then `verify(PublicKey(key), data, sig)`: ML-DSA-65
    // and SLH-DSA over the raw data, SHRINCS over SHA-512Half(data) (PublicKey.cpp:611-616). None has a reference form.
    if let Some(algo) = pq::Algo::of(key) {
        return check(algo.enabled() && pq::algo_verify(key, data, signature) == Some(true));
    }
    if !references_enabled() || !pq::is_account_reference(key) {
        return KeyCheck::Bad; // a key form, a validator reference, or anything else names no signer
    }
    let mut id = [0u8; 20];
    id.copy_from_slice(&key[1..]);
    if let Some((own_id, own_key)) = own {
        if *own_id == id {
            return check(verify_pq_key(own_key, data, signature));
        }
    }
    match resolve(&id, state) {
        Resolved::Key(k) => check(verify_pq_key(&k, data, signature)),
        Resolved::Missing => KeyCheck::Deferred,
        Resolved::NotBinding => KeyCheck::NotBinding,
    }
}

/// xrpld 5f17c29's three gates after `falconGatesSignature`, in its order (`checkValidity`, `apply.cpp:160-169`):
/// `shrincsGatesSignature`, `sphincsGatesSignature`, `mldsa65GatesSignature`, each `!rules.enabled(feature) &&
/// pq::signsWith…(tx)` (`:354-370`; `STTx.cpp:467-496` reads every signature object, as `keys` holds them). xrpld
/// answers "Invalid signature." without verifying anything and caches no verdict (`sigBadIsFinal`, `:264-279`); the
/// engine answers with the gate's name ([`pq::BEFORE_QUANTUM_SHRINCS`] and the others). None: no gate refuses.
pub(crate) fn algo_gate<K: AsRef<[u8]>>(keys: &[K]) -> Option<&'static str> {
    [pq::Algo::Shrincs, pq::Algo::SlhDsa, pq::Algo::MlDsa65]
        .into_iter()
        .find(|&a| !a.enabled() && keys.iter().any(|k| pq::Algo::of(k.as_ref()) == Some(a)))
        .map(pq::Algo::before)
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

/// A refusal as the mempool's verdict.
fn refused(r: Refusal, tx_hash: Hash256, tf: TxFields) -> (ValidationResult, Hash256, Option<TxFields>) {
    match r {
        Refusal::Invalid(m) => (ValidationResult::Invalid(m), tx_hash, Some(tf)),
        Refusal::Held(m) => (ValidationResult::Held(m), tx_hash, Some(tf)),
    }
}

/// `PQKeySet::preflight` (AUF `PQKeySet.cpp:62-110`; `xrplf/quantum` `PQKeySet.cpp:62-104`): exactly one of
/// `PQPublicKey` and `PQKeyID`; a `PQKeySignature` only with a key; the key a key form of the profile's algorithm (a UOV
/// key form on AlphaNet's rules, an ML-DSA-44 one under `xrplf/quantum`); a `PQKeySignature` of that algorithm's length
/// (135 or 2,420 bytes); without one, the transaction signed by the published key's own reference. Each refusal is
/// `temMALFORMED`.
fn pq_key_set_preflight(top: &[Field<'_>]) -> Result<(), Refusal> {
    let n = pq::numbers();
    let malformed = || Refusal::Invalid(super::ter::reason("temMALFORMED"));
    let key = get(top, n.pq_public_key.0, n.pq_public_key.1).map(|f| f.value);
    if key.is_some() == get(top, n.pq_key_id.0, n.pq_key_id.1).is_some() {
        return Err(malformed());
    }
    let signature = get(top, n.pq_key_signature.0, n.pq_key_signature.1).map(|f| f.value);
    let Some(key) = key else { return if signature.is_some() { Err(malformed()) } else { Ok(()) } };
    let (id, sig_len) = match pq::profile() {
        pq::Profile::AlphaNet if pq::is_uov_key_form(key) => (pq::uov_key_id(key), pq::UOV_SIGNATURE_LEN),
        pq::Profile::Quantum => match pq::raw_key_of_key_form(key) {
            Some(raw) => (pq::key_id(raw), pq::SIGNATURE_LEN),
            None => return Err(malformed()),
        },
        pq::Profile::AlphaNet => return Err(malformed()),
    };
    if let Some(s) = signature {
        return if s.len() == sig_len { Ok(()) } else { Err(malformed()) };
    }
    let reference = [&[pq::ACCOUNT_REFERENCE_PREFIX][..], &id[..]].concat();
    if get(top, 7, 3).map(|f| f.value) != Some(&reference[..]) {
        return Err(malformed());
    }
    Ok(())
}

/// The type's own preflight for the two types this module reads: `PQKeySet` above; a `SetManifest` that reaches it is
/// not the canonical envelope, which `SetManifest::preflight` refuses (`temMALFORMED`, AUF `SetManifest.cpp:216-233`;
/// the same in `xrplf/quantum`).
///
/// **A `PQKeySet` inside a `Batch`** (the AlphaNet soak's finding 4, 2026-12-09). Both branches let a `Batch` hold one
/// (only `SetManifest`, and before LendingProtocolV1_2 the vault and lending types, are refused as inner transactions:
/// AUF `Batch.cpp:320-336`, `xrplf/quantum` `Batch.cpp:326-343`), and `Batch::preflight` runs each inner transaction's
/// whole preflight (`xrpl::preflight`, AUF `Batch.cpp:375-391`), any failure making the Batch `temINVALID_INNER_BATCH`.
/// For an inner `PQKeySet` that is `PQKeySet::preflight` above and then `preflightSigValidated`, which verifies its
/// `PQKeySignature` (the published key over `SMT\0` ‖ its signed fields ‖ its `Account`): AUF for every `PQKeySet`
/// (`PQKeySet.cpp:112-128`), `xrplf/quantum` only for an inner one, since `STTx::checkSign` verifies a top-level one at
/// ingress (`PQKeySet.cpp:114-131`, `STTx.cpp:317-324`); a bad one is `tefBAD_SIGNATURE`. An inner transaction carries
/// no key of its own (`SigningPubKey` empty), so an inner `PQKeySet` that publishes a key must carry a `PQKeySignature`.
/// This hook is called by the `Batch`'s preflight for each inner transaction ([`super::preflight`]); a top-level
/// `PQKeySet` never carries the inner flag (refused before, `checkValidity`), and its `PQKeySignature` is checked in
/// [`validate`].
pub(crate) fn type_preflight(top: &[Field<'_>], tt: u16) -> Result<(), Refusal> {
    let n = pq::numbers();
    if tt == n.pq_key_set {
        pq_key_set_preflight(top)?;
        if preflight::is_inner_batch_txn(top) {
            let account = get(top, 8, 1).and_then(|x| <[u8; 20]>::try_from(x.value).ok()).unwrap_or_default();
            if !pq_key_signature_ok(top, published_key(top), &account) {
                return Err(Refusal::Invalid(super::ter::reason("tefBAD_SIGNATURE")));
            }
        }
        Ok(())
    } else if tt == n.set_manifest {
        Err(Refusal::Invalid(super::ter::reason("temMALFORMED")))
    } else if tt == super::passkey::TT_PASSKEY_LIST_SET && super::passkey::applies() {
        super::passkey::list_set_preflight(top)
    } else {
        Ok(())
    }
}

/// The `PQKeySignature` of a publishing `PQKeySet`: the published key signs `SMT\0` ‖ the signed fields ‖ `Account`,
/// the multi-signing data of the account (`STTx.cpp:317-324`; AUF `PQKeySet.cpp:112-128`).
fn pq_key_signature_ok(top: &[Field<'_>], own: Option<([u8; 20], &[u8])>, account: &[u8; 20]) -> bool {
    let n = pq::numbers();
    match (own, get(top, n.pq_key_signature.0, n.pq_key_signature.1)) {
        (Some((_, key)), Some(pks)) => {
            let data = [&SMT[..], &signed_fields(top), &account[..]].concat();
            verify_pq_key(key, &data, pks.value)
        }
        _ => true,
    }
}

/// A `PQKeySet` or a `SetManifest`, which the codec this engine builds with cannot decode, checked from its bytes, in
/// xrpld's order: the ingress checks (`checkValidity`: the inner-Batch rule, the amendment gates, the envelope or the
/// signatures, the local checks), `preflight`, then the `preclaim` subset ([`super::preclaim`]).
pub fn validate(blob: &[u8], tx_hash: Hash256, state: State<'_>) -> (ValidationResult, Hash256, Option<TxFields>) {
    let invalid = |r: String, f: Option<TxFields>| (ValidationResult::Invalid(r), tx_hash, f);
    let Some(top) = fields(blob) else { return invalid("decode failed: unreadable fields".into(), None) };
    if has_duplicate(&top) {
        return invalid("decode failed: duplicate field".into(), None);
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
    // The mempool's fee cap: a local policy, not an xrpld rule (`super::context::DEFAULT_MAX_FEE_DROPS`).
    if let Some(cap) = super::context::max_fee_drops() {
        if fee > cap {
            return invalid(super::context::fee_cap_reason(fee, cap), None);
        }
    }
    let tf = TxFields {
        tx_hash,
        fee,
        account: xrpl_core::address::encode_account_id(&account20),
        sequence,
        last_ledger_seq: get(&top, 2, 27).and_then(|x| be_u32(x.value)),
    };
    let Some(keys) = signature_keys(&top) else { return invalid("decode failed: unreadable signature object".into(), None) };

    let n = pq::numbers();
    let tt = preflight::tx_type(&top).unwrap_or(u16::MAX);
    let spk = get(&top, 7, 3).map(|x| x.value);
    let txn_sig = get(&top, 7, 4).map(|x| x.value);
    let envelope = tt == n.set_manifest && spk == Some(&[][..]) && txn_sig == Some(&[][..]);

    // checkValidity's first rule (apply.cpp:127-135): an inner Batch transaction alone is never valid.
    if preflight::is_inner_batch_txn(&top) {
        return invalid(preflight::INNER_ALONE.into(), Some(tf));
    }
    // quantumGatesSignature: before Quantum, a Dilithium key (under xrplf/quantum a reference too) in any signature
    // object refuses the transaction without checking anything (apply.cpp:123-124, :227-260; AUF :263-297). A
    // SetManifest's manifest is not a signature object, so none of the three gates ever refuses a canonical envelope,
    // whose only key is the empty SigningPubKey (AUF checks the envelope's activation first, apply.cpp:142-143).
    if !pq::quantum_enabled() && keys.iter().any(|k| pq::quantum_gated(k)) {
        return invalid(BEFORE_QUANTUM.into(), Some(tf));
    }
    // falconGatesSignature (xrplf/alphanet-uov-falcon @8b755aec22, apply.cpp:153-157, :299-334): the same for a
    // Falcon-512 key before QuantumFalcon.
    if keys.iter().any(|k| pq::falcon_key_waits(k)) {
        return invalid(pq::BEFORE_QUANTUM_FALCON.into(), Some(tf));
    }
    // xrpld 5f17c29: the SHRINCS, SLH-DSA and ML-DSA-65 gates (apply.cpp:160-169), in that order.
    if let Some(reason) = algo_gate(&keys) {
        return invalid(reason.into(), Some(tf));
    }
    // AlphaNet `c755b98`: QuantumSunset's gate, right after the ML-DSA-65 gate (`key_moves::sunset_gates`).
    if super::key_moves::sunset_gates(&top) {
        return invalid(super::key_moves::RETIRED_BY_SUNSET.into(), Some(tf));
    }
    // AlphaNet's rules: a UOV account reference before QuantumUOV (apply.cpp:177-186).
    if pq::profile() == pq::Profile::AlphaNet && !pq::quantum_uov_enabled() && keys.iter().any(|k| pq::is_account_reference(k)) {
        return invalid(pq::BEFORE_QUANTUM_UOV.into(), Some(tf));
    }
    if envelope {
        return set_manifest_envelope(blob, &top, tf, tx_hash, state);
    }

    // A PQKeySet that publishes a key form signs for that key's id with that key (STTx.cpp:438-448; AUF :281-296).
    let own = (tt == n.pq_key_set).then(|| published_key(&top)).flatten();
    let own_ref = own.as_ref().map(|(id, key)| (id, *key));
    let signed = signed_fields(&top);
    let mut held = false;
    match spk {
        None => return invalid("missing SigningPubKey".into(), Some(tf)),
        // Multi-signed (STTx.cpp:619-640): every signer is verified by `sign::check_sign` below.
        Some([]) => {}
        // A P-256 key: `sign::check_sign` below verifies it, with its PasskeySignature when it has one.
        Some(key) if super::passkey::is_p256_key(key) => {}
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
                KeyCheck::Bad | KeyCheck::NotBinding => return invalid(super::validate::BAD_SIGNATURE.into(), Some(tf)),
            }
        }
    }
    // The rest of STTx::checkSign: the multi-signers, a counterparty or sponsor, the batch signers.
    let ctx = SignCtx { own: own.as_ref().map(|(id, key)| (*id, *key)), state, main_single_verified: true };
    match sign::check_sign(&top, &ctx) {
        Err(r) => return invalid(r, Some(tf)),
        Ok(deferred) => held |= deferred,
    }
    // xrplf/quantum verifies the PQKeySignature in STTx::checkSign, at ingress (STTx.cpp:317-324).
    if pq::profile() == pq::Profile::Quantum && !pq_key_signature_ok(&top, ctx.own, &account20) {
        return invalid("PQKeySignature: Invalid signature.".into(), Some(tf));
    }
    if let Err(r) = preflight::local_checks(&top) {
        return invalid(r, Some(tf));
    }
    if let Err(r) = preflight::preflight(&top, tt, false, &type_preflight) {
        return refused(r, tx_hash, tf);
    }
    // AlphaNet's rules check it in PQKeySet::preflightSigValidated (PQKeySet.cpp:112-128), after preflight, and refuse
    // a bad one with tefBAD_SIGNATURE, which is just as final.
    if pq::profile() == pq::Profile::AlphaNet && !pq_key_signature_ok(&top, ctx.own, &account20) {
        return invalid("PQKeySignature: Invalid signature.".into(), Some(tf));
    }
    let pc = super::preclaim::PreclaimCtx { tx_type: tt, state, deferred: held, fee_pinned: false, sequence_free: false };
    match super::preclaim::preclaim(&top, &pc) {
        Err(r) => refused(r, tx_hash, tf),
        Ok(()) => (ValidationResult::Valid, tx_hash, Some(tf)),
    }
}

/// The manifest's master key and its fields' bytes when `blob` is exactly the canonical envelope of the manifest it
/// carries (`hasCanonicalSetManifestShape`, `SetManifest.cpp:132-157`; AUF `:160-182`): TransactionType (97, or 253 on
/// AlphaNet's numbers), NetworkID only above 1024 (this server's), the Sequence (the transaction's own under
/// `xrplf/quantum`, checked against the account's later; always 0 under AlphaNet's rules, `canonicalSetManifest`, AUF
/// `SetManifest.cpp:63-82`), the XRP Fee, empty SigningPubKey and TxnSignature, Account = the account of the master
/// key's name (a UOV master is named by its validator reference, `manifestMasterKey`, AUF `:110-118`), the manifest's
/// fields in canonical order (object 40, or 240), and nothing else.
fn canonical_envelope<'a>(blob: &[u8], top: &[Field<'a>]) -> Option<(&'a [u8], &'a [u8])> {
    let n = pq::numbers();
    let alphanet = pq::profile() == pq::Profile::AlphaNet;
    let manifest = get(top, n.manifest.0, n.manifest.1)?;
    let mfields = inner(manifest)?;
    let master = get(&mfields, 7, 1)?.value;
    // publicKeyType without rules: a 33-byte secp256k1 or Ed25519 key, a 1312-byte key, or a reference; AlphaNet's
    // branch also names a Falcon key and a UOV key form (`manifestMasterKey`, AUF SetManifest.cpp:110-118).
    // xrpld 5f17c29 (`manifestMasterKey`, SetManifest.cpp:112-120) also names a SLH-DSA or SHRINCS key, and refuses an
    // ML-DSA-65 one ("an account key: no manifest names one").
    let typed = (master.len() == 33 && matches!(master[0], 0x02 | 0x03 | 0xED))
        || pq::is_dilithium_or_reference(master)
        || (alphanet && (pq::is_falcon_key(master) || pq::is_uov_key_form(master)))
        || (alphanet && matches!(pq::Algo::of(master), Some(pq::Algo::SlhDsa | pq::Algo::Shrincs)));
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
    let tt = n.set_manifest.to_be_bytes();
    let mut want = vec![0x12, tt[0], tt[1]];
    let network = pq::network_id();
    if network > 1024 {
        want.push(0x21);
        want.extend_from_slice(&network.to_be_bytes());
    }
    want.push(0x24);
    if alphanet {
        want.extend_from_slice(&[0, 0, 0, 0]);
    } else {
        want.extend_from_slice(get(top, 2, 4)?.value);
    }
    want.push(0x68);
    want.extend_from_slice(fee);
    want.extend_from_slice(&[0x73, 0x00, 0x74, 0x00, 0x81, 0x14]);
    want.extend_from_slice(&pq::key_id(&pq::manifest_key_name(master)));
    // An STObject with a field code above 15: E0, then the code (40 = 0x28, 240 = 0xF0).
    want.extend_from_slice(&[0xE0, n.manifest.1]);
    want.extend_from_slice(manifest.value);
    want.push(0xE1);
    (want == blob).then_some((master, manifest.value))
}

/// Whether a manifest's master or signing key is a UOV key form (`holdsUovKeyForm`, AUF `SetManifest.cpp:123-131`).
fn holds_uov_key_form(manifest: &[u8]) -> bool {
    fields(manifest).is_some_and(|f| [get(&f, 7, 1), get(&f, 7, 3)].into_iter().flatten().any(|k| pq::is_uov_key_form(k.value)))
}

/// The unsigned `SetManifest` envelope (`hasManifestAuthorityMarkers`, `SetManifest.cpp:46-54`), as
/// `checkIngressValidity` checks it (`OnChainManifests.cpp:181-223`; AUF `checkManifestIngressFee`,
/// `OnChainManifests.cpp:47-93`, and `checkValidity`, `apply.cpp:136-143`, `:102-114`).
fn set_manifest_envelope(
    blob: &[u8],
    top: &[Field<'_>],
    tf: TxFields,
    tx_hash: Hash256,
    state: State<'_>,
) -> (ValidationResult, Hash256, Option<TxFields>) {
    let held = |r: &str, tf: TxFields| (ValidationResult::Held(r.into()), tx_hash, Some(tf));
    let invalid = |r: &str, tf: TxFields| (ValidationResult::Invalid(r.into()), tx_hash, Some(tf));
    let alphanet = pq::profile() == pq::Profile::AlphaNet;
    // AUF's words for either amendment (isSetManifestBeforeActivation, apply.cpp:136-143).
    const BEFORE_ACTIVATION: &str = "An amendment this SetManifest needs is not enabled.";
    let canonical = canonical_envelope(blob, top);
    if !pq::on_chain_manifests_enabled() {
        // Canonical: refused for now, not for good (IngressRefusal::BeforeActivation, apply.cpp:126-131). Anything
        // else takes the ordinary path, where an empty SigningPubKey with no Signers fails (STTx.cpp:628-629).
        return match canonical {
            Some(_) => held(if alphanet { BEFORE_ACTIVATION } else { "OnChainManifests is not enabled." }, tf),
            None => invalid("Empty SigningPubKey.", tf),
        };
    }
    let Some((master, manifest)) = canonical else { return invalid("Manifest-authorized envelope is not canonical", tf) };
    // AlphaNet's rules: a manifest holding a UOV key form waits for QuantumUOV as well; refused for now, no verdict
    // cached, its relayer not charged (isSetManifestBeforeActivation, AUF SetManifest.cpp:135-159).
    if alphanet && !pq::quantum_uov_enabled() && holds_uov_key_form(manifest) {
        return held(BEFORE_ACTIVATION, tf);
    }
    // checkManifestIngressFee (OnChainManifests.cpp:128-179; AUF :47-93): the Fee is pinned to the current ledger's
    // base fee, base × (100 + 10 × manifest bytes) (`canonicalSetManifestFee`, AUF SetManifest.cpp:183-213); a mismatch is
    // not final, and neither is having no ledger to price it against.
    let Some(base) = super::preclaim::read_fees(state).map(|f| f.base) else {
        return held("no ledger to price the SetManifest envelope against", tf);
    };
    let canonical_fee = (base > 0)
        .then(|| base.checked_mul(100 + 10 * manifest.len() as u64))
        .flatten();
    if canonical_fee != Some(tf.fee) {
        return held("Fee is not the canonical SetManifest fee for this server's open ledger", tf);
    }
    // xrplf/quantum pins the Sequence to the account's too (the shape check compared the Account); AlphaNet's envelope
    // always has Sequence 0 and the account's sequence is neither checked nor consumed.
    if !alphanet {
        let account_seq = state(&xrpl_ledger::ledger::keylet::account_root_key(&pq::key_id(master)).0)
            .and_then(|sle| fields(&sle).and_then(|f| get(&f, 2, 4).and_then(|x| be_u32(x.value))))
            .unwrap_or(0);
        if tf.sequence != account_seq {
            return held("Sequence is not the SetManifest sequence for this server's open ledger", tf);
        }
    }
    let Ok(split) = crate::unl_verify::verify_set_manifest_manifest(manifest) else {
        return invalid("Manifest signature is bad", tf);
    };
    // AlphaNet's SetManifest::preflight (xrpld 5f17c29 SetManifest.cpp:244-260): the manifest within the bound of a
    // manifest from a peer under these rules (`maxManifestBytes`), and every key of a type these rules enable for a
    // manifest (`validatorKeysEnabled`: a SHRINCS key needs QuantumShrincs, a SLH-DSA key QuantumSphincs, a Falcon key
    // QuantumFalcon, ...), else temMALFORMED. Found reading xrpld for the three-algorithm drill (2026-12-14): before
    // it the engine took such an envelope whenever its signatures verified. `xrplf/quantum`'s preflight is not read
    // here, so its profile keeps the checks it had.
    if alphanet && manifest.len() > pq::max_manifest_bytes() {
        let why = "the manifest is over the bound of a manifest from a peer under these rules";
        return invalid(&super::ter::reason_with("temMALFORMED", why), tf);
    }
    if alphanet && !crate::manifests::keys_enabled(&split) {
        return invalid(&super::ter::reason_with("temMALFORMED", "the manifest's keys are not accepted under these rules"), tf);
    }
    // preclaim: the master's account must exist (checkSeqProxy and SetManifest::preclaim, AUF Transactor.cpp:709-716,
    // SetManifest.cpp:279-286), and pay the fee. The fee is pinned above; the sequence is not the account's to check
    // here (AlphaNet's envelope has Sequence 0; xrplf/quantum's was pinned above).
    let pc = super::preclaim::PreclaimCtx {
        tx_type: pq::numbers().set_manifest,
        state,
        deferred: false,
        fee_pinned: true,
        sequence_free: true,
    };
    match super::preclaim::preclaim(top, &pc) {
        Err(r) => refused(r, tx_hash, tf),
        Ok(()) => (ValidationResult::Valid, tx_hash, Some(tf)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_type_is_read_from_the_first_field() {
        assert_eq!(transaction_type(&[0x12, 0x00, 0x60, 0x24]), Some(96));
        assert_eq!(transaction_type(&[0x12, 0x00, 0xF2]), Some(242));
        assert_eq!(transaction_type(&[0x24, 0, 0]), None);
    }
}
