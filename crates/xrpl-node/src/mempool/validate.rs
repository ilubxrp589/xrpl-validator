//! Transaction validation — decode, verify signature, extract fields.

use xrpl_core::crypto::signing::sha512_half;
use xrpl_core::types::Hash256;

/// The reason for a transaction whose own signature does not verify, or whose key is no key type the network knows
/// (xrpld's `STTx::checkSign` answers both "Invalid signature.": rippled 3.5.0 and AUF `STTx.cpp`, `singleSignHelper`
/// and `verifyAnyKey`), for every key type: secp256k1, Ed25519, ML-DSA-44, Falcon-512 and an account reference. The RPC
/// `submit` answers it as xrpld does (`rpc::handlers`: `invalidTransaction`, "fails local checks: Invalid
/// signature."); `live_viewer` counts it in `sig_fail`.
pub const BAD_SIGNATURE: &str = "signature verification failed";

/// Result of validating a transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationResult {
    /// Transaction is valid.
    Valid,
    /// Refused for good — reason provided, in xrpld's words where xrpld has them (a reason that starts with a result
    /// code, e.g. `temDISABLED: …`, is that code: [`super::ter`]).
    Invalid(String),
    /// Not judged for good. The same blob may be valid later (an account, a key reference or funds the current state
    /// does not hold yet, a fee below the floor, a `SetManifest` envelope before OnChainManifests or priced for another
    /// fee), so it is neither added nor relayed, and not called invalid. xrpld neither applies nor relays such a
    /// transaction either (its `ter` and `tel` results). Feature `pq` only until 2026-12-09; every build since the fee
    /// floor and the account check.
    Held(String),
}

/// Fields extracted from a decoded transaction.
#[derive(Debug, Clone)]
pub struct TxFields {
    pub tx_hash: Hash256,
    pub fee: u64,
    pub account: String,
    pub sequence: u32,
    pub last_ledger_seq: Option<u32>,
}

/// Validate a raw transaction blob as xrpld judges a submitted or relayed one: decode, every signature, the local
/// checks, the preflight subset and the preclaim subset ([`super::preflight`], [`super::preclaim`]).
///
/// Returns the validation result and extracted fields (if decodable). The ledger state is the one
/// [`super::context::read_state`] reads (with feature `pq`, key references are resolved there too).
pub fn validate_transaction(tx_blob: &[u8]) -> (ValidationResult, Hash256, Option<TxFields>) {
    validate_transaction_with_state(tx_blob, &super::context::read_state)
}

/// [`validate_transaction`], reading ledger entries (`FeeSettings`, `AccountRoot`, with feature `pq` the `PQPublicKey`
/// entries) from `state`: an entry's binary bytes by its key. Feature `pq` only until 2026-12-09.
pub fn validate_transaction_with_state(
    tx_blob: &[u8],
    state: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>,
) -> (ValidationResult, Hash256, Option<TxFields>) {
    validate(tx_blob, state)
}

/// Feature `pq`: [`validate_transaction_with_state`] and, for a transaction it calls `Valid`, the result the engine
/// predicts xrpld will apply (E6's plumbing, `docs/post-quantum/lether-l2-2026-12-14.md` §6): on AlphaNet's profile,
/// a confidential MPT transaction's `preclaim` state checks up to its proof ([`super::confidential::predict`]). A
/// refused transaction, or any other, predicts nothing ([`super::Prediction::None`]); the verdict is the same as
/// [`validate_transaction_with_state`]'s, except (L9, with the in-flight record on: `in_flight.rs`) a refusal of who
/// may sign while a transaction in flight changes it, which is held.
#[cfg(feature = "pq")]
pub fn validate_transaction_predicted(
    tx_blob: &[u8],
    state: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>,
) -> (ValidationResult, Hash256, Option<TxFields>, super::Prediction) {
    // With the in-flight overlay on, what was noted since the last check joins it first (`ledger_overlay.rs`).
    super::ledger_overlay::prepare(state);
    super::authority::forget_note();
    super::in_flight::forget_note();
    super::in_flight::set_judging(Some(transaction_hash(tx_blob).0));
    // Every entry the checks read, for the in-flight record (L9's option A, `in_flight.rs`).
    let reads = std::cell::RefCell::new(Vec::<[u8; 32]>::new());
    let watched = |k: &[u8; 32]| {
        reads.borrow_mut().push(*k);
        state(k)
    };
    let (mut result, hash, fields) = validate(tx_blob, &watched);
    let mut predicted = super::Prediction::None;
    let mut through = None;
    if result == ValidationResult::Valid {
        if let Some(top) = super::stobject::fields(tx_blob) {
            let tt = super::preflight::tx_type(&top).unwrap_or(u16::MAX);
            // On the validated state and what is pending, with the overlay on and a type it covers.
            through = super::ledger_overlay::predict(&hash.0, &top, tt, &watched);
            predicted = match &through {
                Some(t) => t.prediction.clone(),
                None => super::confidential::predict(&top, tt, &watched),
            };
            // AlphaNet `c755b98`'s key moves, and a claim's key against a rotated channel (`key_moves::predict`).
            if predicted == super::Prediction::None {
                predicted = super::key_moves::predict(&top, tt, &watched);
            }
            // An escrow that a key releases (`escrow_key::predict`).
            if predicted == super::Prediction::None {
                predicted = super::escrow_key::predict(&top, tt, &watched);
            }
            // AlphaNet's own types (`own_rules::predict`).
            if predicted == super::Prediction::None {
                predicted = super::own_rules::predict(&top, tt, &watched);
            }
            // The types the main network has too, by its rules (`known_types::predict`), a change to a token's issuance
            // that is not about confidential amounts among them.
            let not_there = matches!(&predicted, super::Prediction::Unknown(why) if why == super::confidential::OTHER_RULES);
            if predicted == super::Prediction::None || not_there {
                match super::known_types::predict(&top, &watched) {
                    super::Prediction::None => {}
                    told => predicted = told,
                }
            }
            // Who may sign was not decided (`authority.rs`): xrpld may refuse before the type's own checks.
            if let (super::Prediction::Code(_), Some(why)) = (&predicted, super::authority_note()) {
                predicted = super::Prediction::Unknown(format!("who may sign: {why}"));
            }
        }
    }
    // A transaction the engine judged and no validated ledger holds yet writes an entry these checks read: a refusal
    // of who may sign is not final while who may sign is in flight, nor a firewall's while what it lets out is; a
    // prediction is not made. No refusal is added.
    let hit = super::in_flight::hit(&hash.0, &reads.borrow());
    if let Some(hit) = hit {
        let held = match &result {
            ValidationResult::Invalid(r) if super::authority::refused() => {
                let firewall = hit.firewall.as_ref().filter(|_| r.starts_with("tefFIREWALL"));
                hit.authority.as_ref().or(firewall).map(|why| format!("{r} (not final: in flight: {why})"))
            }
            _ => None,
        };
        if let Some(why) = held {
            result = ValidationResult::Held(why);
        }
        if let (super::Prediction::Code(_), None) = (&predicted, &through) {
            predicted = super::Prediction::Unknown(format!("in flight: {}", hit.note));
        }
    }
    // A confidential or ballot prediction, while a transaction is pending that does not name every entry it writes.
    if let (super::Prediction::Code(_), None, true) = (&predicted, &through, super::ledger_overlay::reads_tokens(tx_blob)) {
        if let Some(why) = super::in_flight::names_nothing(&hash.0) {
            predicted = super::Prediction::Unknown(format!("in flight: {why}"));
            super::in_flight::set_note(why);
        }
    }
    // Made through the overlay: the note names what it relied on.
    if let Some(note) = through.and_then(|t| t.note) {
        super::in_flight::set_note(note);
    }
    if super::in_flight::overlay_on() {
        super::ledger_overlay::judged(&hash.0, result == ValidationResult::Valid);
    }
    super::in_flight::set_judging(None);
    (result, hash, fields, predicted)
}

/// Feature `pq`: the prediction alone ([`super::confidential::predict`]), without [`validate_transaction_with_state`]'s
/// checks (signature, sequence, fee, preflight). For replaying a recorded transaction with a field changed (a flipped
/// proof byte, another sequence), which no longer matches its signature; the listener never calls it
/// (`docs/post-quantum/lether-l4-2026-12-15.md` §0.4).
#[cfg(feature = "pq")]
pub fn predict_unchecked(tx_blob: &[u8], state: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>) -> super::Prediction {
    let Some(top) = super::stobject::fields(tx_blob) else {
        return super::Prediction::Unknown("the transaction's fields do not parse".into());
    };
    let tt = super::preflight::tx_type(&top).unwrap_or(u16::MAX);
    match super::confidential::predict(&top, tt, state) {
        super::Prediction::None => super::key_moves::predict(&top, tt, state),
        p => p,
    }
}

/// The largest blob the mempool reads: 250,000 bytes, or with `pq` on AlphaNet's profile xrpld's 1 MB.
fn max_tx_bytes() -> usize {
    #[cfg(feature = "pq")]
    if super::key_moves::applies() {
        return 1 << 20;
    }
    250_000
}

/// The state reader the checks take.
type State<'a> = &'a dyn Fn(&[u8; 32]) -> Option<Vec<u8>>;

pub(crate) fn validate(tx_blob: &[u8], state: State<'_>) -> (ValidationResult, Hash256, Option<TxFields>) {
    // Compute transaction hash: SHA512Half(TXN\0 || blob)
    let tx_hash = transaction_hash(tx_blob);

    // Size checks
    if tx_blob.len() < 20 {
        return (ValidationResult::Invalid("transaction too small".into()), tx_hash, None);
    }
    // SECURITY(3.4): Reduced from 1MB to 250KB to match rippled's practical limit. With `pq` on AlphaNet's profile,
    // xrpld's own limit (`kTxMaxSizeBytes`, 1 MB, `STTx.cpp:86`): a `c755b98` ConfidentialMPTMigrate carries a
    // 223,290-byte receipt, an 8,800-byte key, a 10,560-byte encryption and its register proof.
    if tx_blob.len() > max_tx_bytes() {
        return (ValidationResult::Invalid("transaction too large".into()), tx_hash, None);
    }

    // Deserialization: xrpld refuses a field it does not know before it reads anything else ("Unknown field",
    // `STObject::set`, AUF `STObject.cpp:246-251`; rippled 3.5.0 the same), and its `submit` answers `invalidTransaction`.
    // The engine refuses a field its numbering does not hold the same way, at any depth. The numbering is the build's
    // and the profile's ([`crate::numbering::active`]: rippled 3.5.0's without `pq`, develop's under `xrplf/quantum`,
    // AlphaNet's on AlphaNet's code, or the network's own `server_definitions`), so the engine knows the fields the xrpld
    // of that build knows: since 2026-12-09 (the SDK's codec) every field rippled 3.5.0 has, `IssuerEncryptionKey` and
    // `VaultCreate`'s dates among them (the AlphaNet soak's findings 2 and 3, refused until then as fields the old codec
    // did not know). Bytes the field reader cannot walk at all go on to the codec, which says why ("decode failed").
    let defs = crate::numbering::active();
    if let Some(top) = super::stobject::fields(tx_blob) {
        if let Some((t, f)) = super::stobject::first_unknown(&top, &|t, f| crate::numbering::knows_field(&defs, t, f)) {
            return (ValidationResult::Invalid(unknown_field_reason(t, f)), tx_hash, None);
        }
    }

    // Feature pq: PQKeySet and SetManifest (96 and 97 under xrplf/quantum, 242 and 253 on AlphaNet's numbers) are read
    // from their bytes (pq_tx), as before the codec knew them.
    #[cfg(feature = "pq")]
    if super::pq_tx::transaction_type(tx_blob)
        .is_some_and(|t| t == crate::pq::numbers().pq_key_set || t == crate::pq::numbers().set_manifest)
    {
        return super::pq_tx::validate(tx_blob, tx_hash, state);
    }

    // Decode with the same numbering (the codec of the SDK, halcyon-xrpl-core 0.9), as a server of that build reads it.
    let decoded = match crate::numbering::decode(&defs, tx_blob) {
        Ok(v) => v,
        Err(e) => {
            return (
                ValidationResult::Invalid(format!("decode failed: {e}")),
                tx_hash,
                None,
            );
        }
    };

    // Extract required fields
    let account = match decoded.get("Account").and_then(|v| v.as_str()) {
        Some(a) => a.to_string(),
        None => return (ValidationResult::Invalid("missing Account".into()), tx_hash, None),
    };

    let fee = match decoded.get("Fee").and_then(|v| v.as_str()).and_then(|s| s.parse::<u64>().ok()) {
        Some(f) => f,
        None => return (ValidationResult::Invalid("missing or invalid Fee".into()), tx_hash, None),
    };

    let sequence = match decoded.get("Sequence").and_then(|v| v.as_u64()) {
        Some(s) => s as u32,
        None => return (ValidationResult::Invalid("missing Sequence".into()), tx_hash, None),
    };

    let last_ledger_seq = decoded
        .get("LastLedgerSequence")
        .and_then(|v| v.as_u64())
        .map(|v| v as u32);

    // Extract signature fields
    let signing_pub_key = decoded.get("SigningPubKey").and_then(|v| v.as_str());
    let txn_signature = decoded.get("TxnSignature").and_then(|v| v.as_str());

    // The mempool's fee cap (default 10 XRP): a local policy, not an xrpld rule (`context::DEFAULT_MAX_FEE_DROPS`).
    if let Some(cap) = super::context::max_fee_drops() {
        if fee > cap {
            return (ValidationResult::Invalid(super::context::fee_cap_reason(fee, cap)), tx_hash, None);
        }
    }

    let fields = TxFields { tx_hash, fee, account, sequence, last_ledger_seq };
    let refuse = |r: String| (ValidationResult::Invalid(r), tx_hash, Some(fields.clone()));

    // The same transaction read from its bytes, field by field, as xrpld reads it: the signature checks build the
    // exact bytes xrpld signs from it, whatever fields the codec knows.
    let Some(top) = super::stobject::fields(tx_blob) else { return refuse("decode failed: unreadable fields".into()) };
    if super::stobject::has_duplicate(&top) {
        return refuse("decode failed: duplicate field".into());
    }
    let tt = super::preflight::tx_type(&top).unwrap_or(u16::MAX);
    // What xrpld refuses when it builds the transaction (the role-signature fields' placement, a Batch's shape).
    if let Err(r) = super::preflight::structure(&top, tt) {
        return refuse(r);
    }

    // checkValidity (apply.cpp:116-249). First: an inner Batch transaction alone is never valid.
    if super::preflight::is_inner_batch_txn(&top) {
        return refuse(super::preflight::INNER_ALONE.into());
    }

    // Before Quantum, a Dilithium key in ANY signature object refuses the transaction without verifying anything
    // (rippled checkValidity → quantumGatesSignature, before checkSign). This covers multi-signers, the
    // counterparty, the sponsor and batch signers.
    #[cfg(feature = "pq")]
    if quantum_gates_signature(&decoded) {
        return refuse("ML-DSA-44 (dilithium) key before Quantum".into());
    }
    // The same for a Falcon-512 key before QuantumFalcon (xrpld checks it right after the Quantum gate).
    #[cfg(feature = "pq")]
    if falcon_gates_signature(&decoded) {
        return refuse(crate::pq::BEFORE_QUANTUM_FALCON.into());
    }
    // xrpld 5f17c29: then a SHRINCS, a SLH-DSA and an ML-DSA-65 key before its amendment, in that order
    // (`checkValidity`, apply.cpp:160-169): refused unverified, no verdict cached.
    #[cfg(feature = "pq")]
    if let Some(reason) = super::pq_tx::algo_gate(&super::pq_tx::json_signature_keys(&decoded)) {
        return refuse(reason.into());
    }
    // AlphaNet `c755b98`: once QuantumSunset is enabled, a secp256k1 or Ed25519 key in any signature object signs
    // nothing (`sunsetGatesSignature`, `checkValidity`, right after the ML-DSA-65 gate): refused unverified, no verdict
    // cached, with xrpld's reason. A P-256 key is not retired.
    #[cfg(feature = "pq")]
    if super::key_moves::sunset_gates(&top) {
        return refuse(super::key_moves::RETIRED_BY_SUNSET.into());
    }
    // On AlphaNet's rules, a UOV account reference in any signature object before QuantumUOV (checkValidity,
    // xrplf/alphanet-uov-falcon apply.cpp:177-186): refused unverified, no verdict cached.
    #[cfg(feature = "pq")]
    if uov_gates_signature(&decoded) {
        return refuse(crate::pq::BEFORE_QUANTUM_UOV.into());
    }

    // Set when a key reference cannot be resolved in current state (the signature is not checked).
    #[allow(unused_mut)]
    let mut held = false;
    // Whether the transaction's own single signature was verified here.
    let mut main_verified = false;

    // A P-256 key (AlphaNet's profile) is verified by `sign::check_sign` below, with its PasskeySignature when it has
    // one (xrpld 5f17c29 `verifySigObject`, `STTx.cpp:732-755`): not here.
    #[cfg(feature = "pq")]
    let p256 = signing_pub_key.and_then(|k| hex::decode(k).ok()).is_some_and(|k| super::passkey::is_p256_key(&k));
    #[cfg(not(feature = "pq"))]
    let p256 = false;

    // Verify signature if both fields present
    if let (false, Some(pubkey_hex), Some(sig_hex)) = (p256, signing_pub_key, txn_signature) {
        let pubkey = match hex::decode(pubkey_hex) {
            Ok(k) if !k.is_empty() => k,
            _ => {
                return (
                    ValidationResult::Invalid("invalid SigningPubKey".into()),
                    tx_hash,
                    None,
                );
            }
        };
        let signature = match hex::decode(sig_hex) {
            Ok(s) => s,
            Err(_) => {
                return (
                    ValidationResult::Invalid("invalid TxnSignature hex".into()),
                    tx_hash,
                    None,
                );
            }
        };

        // The signing data from the transaction's own bytes, as xrpld builds it (`getSigningData`, `STTx.cpp:171-178`;
        // `STObject::addWithoutSigningFields`): the top-level fields less the not-signing ones, in canonical order.
        // Until 2026-12-09 the codec re-encoded its decode for this, and wherever the codec does not read a field back
        // as it was written the genuine signature was called forged: a `MaximumAmount` (decoded base 10, encoded as hex:
        // the AlphaNet soak's finding 1), the `PQPublicKey` and `PQKeySignature` of a `PQKeySet` inside a `Batch`
        // (skipped: finding 4). The multi-signers, role and batch signatures were already checked over the bytes.
        let signing_bytes = super::stobject::signed_fields(&top, &super::sign::not_signing());
        // Signing hash = SHA512Half(STX\0 || signing_bytes)
        let mut prefixed = Vec::with_capacity(4 + signing_bytes.len());
        prefixed.extend_from_slice(&[0x53, 0x54, 0x58, 0x00]); // STX\0
        prefixed.extend_from_slice(&signing_bytes);
        let signing_hash = sha512_half(&prefixed);

        // Determine key type and verify.
        // Ed25519: verify against raw prefixed message (Ed25519 does internal hashing)
        // Secp256k1: verify against SHA512-half hash (ECDSA signs a hash)
        let valid = if pubkey.len() == 33 && pubkey[0] == 0xED {
            // Ed25519 — sign/verify the raw message, not the hash
            xrpl_core::crypto::ed25519::verify(&pubkey, &prefixed, &signature)
                .unwrap_or(false)
        } else if pubkey.len() == 33 && (pubkey[0] == 0x02 || pubkey[0] == 0x03) {
            // Secp256k1 — sign/verify the SHA512-half hash
            xrpl_core::crypto::secp256k1::verify(&pubkey, &signing_hash, &signature)
                .unwrap_or(false)
        } else {
            #[allow(unused_mut)]
            let mut ok = false;
            #[cfg(feature = "pq")]
            if crate::pq::is_dilithium_key(&pubkey) {
                // rippled STTx::checkSign → verify(): ML-DSA over the raw 'STX\0' ‖ fields, as Ed25519.
                // Before Quantum, rippled refuses the key itself (Transactor.cpp:127).
                if !crate::pq::quantum_enabled() {
                    return refuse("ML-DSA-44 (dilithium) key before Quantum".into());
                }
                ok = crate::pq::verify(&pubkey, &prefixed, &signature);
            }
            // A Falcon-512 key (the gate above refused it before QuantumFalcon): STTx::checkSign → verify →
            // verifyFalcon over the raw 'STX\0' ‖ fields, exactly 666 bytes (xrplf/alphanet-uov-falcon
            // PublicKey.cpp:456-457).
            #[cfg(feature = "pq")]
            if crate::pq::is_falcon_key(&pubkey) {
                ok = crate::pq::quantum_falcon_enabled() && crate::pq::falcon_verify(&pubkey, &prefixed, &signature);
            }
            // ML-DSA-65, SLH-DSA and SHRINCS (the gates above refused each before its amendment): STTx::checkSign →
            // `verifyAnyKey` → `verify` (xrpld 5f17c29 STTx.cpp:538-560; PublicKey.cpp:611-616): ML-DSA-65 and SLH-DSA over
            // the raw 'STX\0' ‖ fields, SHRINCS over its SHA-512Half, the signing hash.
            #[cfg(feature = "pq")]
            if let Some(algo) = crate::pq::Algo::of(&pubkey) {
                ok = algo.enabled() && crate::pq::algo_verify(&pubkey, &prefixed, &signature) == Some(true);
            }
            // Under xrplf/quantum, Quantum is on here (the gate above refused references before it). A
            // validator reference names no account (PQPublicKey.h:136-147): xrpld's preflight says
            // temBAD_SIGNATURE (Transactor.cpp:125-133), its ingress signature check "Invalid signature.". On
            // AlphaNet's rules the same, whatever the amendments: `signingKeyAccountID` names no signer for an
            // F2 value (AUF PQPublicKey.cpp:402-412), so `verifyAnyKey` says "Invalid signature."
            // (STTx.cpp:505-508).
            #[cfg(feature = "pq")]
            if crate::pq::is_validator_reference(&pubkey) {
                return refuse(super::pq_tx::F2_SIGNS_NOTHING.into());
            }
            // An account reference signs with the key of the PQPublicKey entry its key id names in current
            // state (verifyAnyKey, STTx.cpp:452-488; on AlphaNet's rules a UOV key, AUF :487-541); no entry: not
            // checked, held.
            #[cfg(feature = "pq")]
            if crate::pq::is_account_reference(&pubkey) {
                match super::pq_tx::verify_any_key(&pubkey, &prefixed, &signature, None, state) {
                    super::sign::KeyCheck::Good => ok = true,
                    super::sign::KeyCheck::Deferred => {
                        held = true;
                        ok = true;
                    }
                    super::sign::KeyCheck::Bad | super::sign::KeyCheck::NotBinding => {}
                }
            }
            ok
        };

        if !valid {
            tracing::debug!(
                key_type = if pubkey[0] == 0xED { "ed25519" } else { "secp256k1" },
                "{BAD_SIGNATURE}"
            );
            return refuse(BAD_SIGNATURE.into());
        }
        main_verified = true;
    }

    // The rest of STTx::checkSign (STTx.cpp:277-330): the multi-signers (or an empty key with none), a counterparty's
    // and a sponsor's signature, each batch signer, for every key type; references resolved in `state`, an unresolved
    // one holding the transaction (sign.rs).
    let ctx = super::sign::SignCtx { own: None, state, main_single_verified: main_verified };
    match super::sign::check_sign(&top, &ctx) {
        Err(r) => return refuse(r),
        Ok(deferred) => held |= deferred,
    }
    // passesLocalChecks (STTx.cpp:1092-1120).
    if let Err(r) = super::preflight::local_checks(&top) {
        return refuse(r);
    }
    // preflight (Transactor.h:687-714). A Batch runs each inner transaction's own preflight; with `pq` that includes a
    // `PQKeySet`'s (`type_preflight`).
    match super::preflight::preflight(&top, tt, false, &type_preflight) {
        Err(super::preflight::Refusal::Invalid(r)) => return refuse(r),
        Err(super::preflight::Refusal::Held(r)) => return (ValidationResult::Held(r), tx_hash, Some(fields.clone())),
        Ok(()) => {}
    }
    // preclaim: the account, a used sequence, an unresolved reference, the fee floor and the balance.
    let pc = super::preclaim::PreclaimCtx { tx_type: tt, state, deferred: held, fee_pinned: false, sequence_free: false };
    match super::preclaim::preclaim(&top, &pc) {
        Err(super::preflight::Refusal::Invalid(r)) => refuse(r),
        Err(super::preflight::Refusal::Held(r)) => (ValidationResult::Held(r), tx_hash, Some(fields.clone())),
        Ok(()) => (ValidationResult::Valid, tx_hash, Some(fields.clone())),
    }
}

/// The refusal for a field the engine cannot read: xrpld's words for a field it does not know (`STObject.cpp:250`),
/// which its `submit` answers as `invalidTransaction`, and the field's code.
pub fn unknown_field_reason(t: u8, f: u8) -> String {
    format!("invalidTransaction: Unknown field (type {t}, field {f})")
}

/// The type's own preflight that [`super::preflight::preflight`] leaves to a hook, for an inner `Batch` transaction on
/// this path: with `pq`, a `PQKeySet` (its preflight and, for an inner one, its `PQKeySignature`) and a `SetManifest`
/// ([`super::pq_tx::type_preflight`]); nothing without it. (A top-level `PQKeySet` or `SetManifest` is `pq_tx`'s.)
fn type_preflight(top: &[super::stobject::Field<'_>], tt: u16) -> Result<(), super::preflight::Refusal> {
    #[cfg(feature = "pq")]
    {
        super::pq_tx::type_preflight(top, tt)
    }
    #[cfg(not(feature = "pq"))]
    {
        let _ = (top, tt);
        Ok(())
    }
}

/// rippled `quantumGatesSignature` (`src/libxrpl/tx/apply.cpp`, xrplf/quantum @d3b91dc310, commits 5c919aaa4a,
/// 268a1a6ec6 and 681fa6b1b8 of 12-03): while Quantum is not enabled, whether any signature object of `tx` signs
/// with a Dilithium (ML-DSA-44, 1312-byte) key or, since @683bd971f0, a 21-byte account or 33-byte validator
/// reference. A signature object signs with its own `SigningPubKey` or through
/// its `Signers`; the objects are the transaction itself, its `CounterpartySignature` and `SponsorSignature`, and
/// each `BatchSigner`. Such a transaction is refused because the amendment is off, not because a signature is
/// bad, so nothing here is cached: once Quantum is on the same blob is judged again (this mempool keeps no
/// per-hash verdicts). `SponsorSignature` is not in the codec this engine builds with today, so such a
/// transaction already fails to decode; it is read here for when it is.
#[cfg(feature = "pq")]
fn quantum_gates_signature(tx: &serde_json::Value) -> bool {
    // xrplf/quantum @683bd971f0 (apply.cpp:227-260) asks the rules-free publicKeyType, which also calls a 21-byte
    // account reference or a 33-byte validator reference Dilithium (PublicKey.cpp:186-198).
    //
    // AlphaNet's branch (xrplf/alphanet-uov-falcon @8b755aec22, apply.cpp:263-297) counts the 1312-byte key only: its
    // references are UOV's, gated on QuantumUOV ([`uov_gates_signature`]).
    !crate::pq::quantum_enabled() && super::pq_tx::json_signature_keys(tx).iter().any(|k| crate::pq::quantum_gated(k))
}

/// AlphaNet's rules (XRPLF `xrplf/alphanet-uov-falcon` @8b755aec22, `checkValidity`, `apply.cpp:177-186`): while
/// QuantumUOV is not enabled, whether any signature object of `tx` signs with a UOV account reference (`F1`, 21 bytes:
/// `STTx::pqKeyReferences`, `STTx.cpp:426-434`, reads the same objects as the Quantum gate). xrpld answers "Transaction
/// signs with a UOV reference before QuantumUOV." without verifying anything and keeps no verdict; a relaying peer is
/// charged but the transaction is not marked bad (`sigBadIsFinal`, `apply.cpp:251-262`). Never under `xrplf/quantum`,
/// whose references are ML-DSA-44's.
#[cfg(feature = "pq")]
fn uov_gates_signature(tx: &serde_json::Value) -> bool {
    crate::pq::profile() == crate::pq::Profile::AlphaNet
        && !crate::pq::quantum_uov_enabled()
        && super::pq_tx::json_signature_keys(tx).iter().any(|k| crate::pq::is_account_reference(k))
}

/// xrpld's `falconGatesSignature` (XRPLF `xrplf/alphanet-uov-falcon` @8b755aec22, `apply.cpp:299-334`, called from
/// `checkValidity` at `:153-157` right after the Quantum gate): while QuantumFalcon is not enabled, whether any
/// signature object of `tx` signs with a Falcon-512 key: the transaction itself, its `Signers`, its
/// `CounterpartySignature` and `SponsorSignature` (and their `Signers`), and each `BatchSigner` (and its `Signers`).
/// xrpld answers "Invalid signature." without verifying anything and caches no verdict, so the same blob is judged
/// again once the amendment is on; this mempool keeps no verdicts either. A peer that relays such a transaction is
/// charged but the transaction is not marked bad (`PeerImp.cpp`, `NetworkOPs.cpp`).
#[cfg(feature = "pq")]
fn falcon_gates_signature(tx: &serde_json::Value) -> bool {
    !crate::pq::quantum_falcon_enabled()
        && super::pq_tx::json_signature_keys(tx).iter().any(|k| crate::pq::is_falcon_key(k))
}

/// Compute the transaction hash from a raw blob.
pub fn transaction_hash(tx_blob: &[u8]) -> Hash256 {
    let mut hash_input = Vec::with_capacity(4 + tx_blob.len());
    hash_input.extend_from_slice(&[0x54, 0x58, 0x4E, 0x00]); // TXN\0
    hash_input.extend_from_slice(tx_blob);
    let h = sha512_half(&hash_input);
    Hash256(h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn too_small() {
        let (result, _, _) = validate_transaction(&[0u8; 5]);
        assert!(matches!(result, ValidationResult::Invalid(_)));
    }

    #[test]
    fn too_large() {
        let (result, _, _) = validate_transaction(&vec![0u8; 300_000]);
        assert!(matches!(result, ValidationResult::Invalid(_)));
    }

    #[test]
    fn hash_deterministic() {
        let blob = vec![1, 2, 3, 4, 5];
        let h1 = transaction_hash(&blob);
        let h2 = transaction_hash(&blob);
        assert_eq!(h1, h2);
    }

    #[test]
    fn hash_uses_txn_prefix() {
        let blob = vec![1, 2, 3];
        let tx_hash = transaction_hash(&blob);
        let raw_hash = Hash256(sha512_half(&blob));
        assert_ne!(tx_hash, raw_hash);
    }

    /// The fields no single signature covers in rippled 3.5.0's definitions, as the codec embeds them, are the seven
    /// this build's list holds (production reads them from the definitions; this branch keeps the list, `sign`).
    #[test]
    fn the_not_signing_fields_are_rippled_3_5_0s() {
        let defs: serde_json::Value =
            serde_json::from_str(xrpl_core::codec::definitions::DEFINITIONS_JSON).expect("definitions");
        let mut got: Vec<(u8, u8)> = defs["FIELDS"]
            .as_array()
            .expect("FIELDS")
            .iter()
            .filter(|f| f[1]["isSerialized"] == true && f[1]["isSigningField"] == false)
            .filter_map(|f| {
                let def = xrpl_core::codec::lookup_field_def(f[0].as_str()?)?;
                Some((u8::try_from(def.type_code).ok()?, u8::try_from(def.field_code).ok()?))
            })
            .collect();
        got.sort_unstable();
        // This branch's SDK embeds rippled 3.5.0's definitions with XRPLF's `xrplf/quantum` items added (workspace
        // Cargo.toml), and one of those is not signed either: PQKeySignature (7,53). It must be there, and only it.
        let mut want = super::super::sign::NOT_SIGNING_CLASSIC.to_vec();
        want.push((7, 53));
        want.sort_unstable();
        assert_eq!(got, want);
    }

    #[test]
    fn invalid_blob_fails_decode() {
        // Random bytes won't decode as a valid XRPL transaction
        let blob = vec![0xFF; 100];
        let (result, _, fields) = validate_transaction(&blob);
        // Should fail at decode or missing fields
        assert!(
            matches!(result, ValidationResult::Invalid(_)) || fields.is_none(),
            "random blob should not validate"
        );
    }
}
