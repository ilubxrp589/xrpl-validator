//! Transaction validation — decode, verify signature, extract fields.

use xrpl_core::codec::{decode_transaction_binary, encode_transaction_json};
use xrpl_core::crypto::signing::sha512_half;
use xrpl_core::types::Hash256;

/// Result of validating a transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationResult {
    /// Transaction is valid.
    Valid,
    /// Transaction is invalid — reason provided.
    Invalid(String),
    /// Feature `pq`: not judged for good. The same blob may be valid later (a key reference the current state
    /// cannot resolve, a `SetManifest` envelope before OnChainManifests or priced for another fee), so it is neither
    /// added nor relayed, and not called invalid. xrpld neither applies nor relays such a peer transaction.
    #[cfg(feature = "pq")]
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

/// Validate a raw transaction blob: decode, verify signature, extract fields.
///
/// Returns the validation result and extracted fields (if decodable). With the `pq` feature, key references are
/// resolved in the state [`crate::pq::read_state`] reads.
pub fn validate_transaction(tx_blob: &[u8]) -> (ValidationResult, Hash256, Option<TxFields>) {
    #[cfg(feature = "pq")]
    return validate_transaction_with_state(tx_blob, &crate::pq::read_state);
    #[cfg(not(feature = "pq"))]
    validate(tx_blob)
}

/// The state reader the `pq` paths take.
#[cfg(feature = "pq")]
type State<'a> = &'a dyn Fn(&[u8; 32]) -> Option<Vec<u8>>;

/// Feature `pq`: [`validate_transaction`], reading `PQPublicKey` entries (and a `SetManifest` envelope's fee settings
/// and account) from `state`: an entry's binary bytes by its key.
#[cfg(feature = "pq")]
pub fn validate_transaction_with_state(
    tx_blob: &[u8],
    state: &dyn Fn(&[u8; 32]) -> Option<Vec<u8>>,
) -> (ValidationResult, Hash256, Option<TxFields>) {
    validate(tx_blob, state)
}

fn validate(tx_blob: &[u8], #[cfg(feature = "pq")] state: State<'_>) -> (ValidationResult, Hash256, Option<TxFields>) {
    // Compute transaction hash: SHA512Half(TXN\0 || blob)
    let tx_hash = transaction_hash(tx_blob);

    // Size checks
    if tx_blob.len() < 20 {
        return (ValidationResult::Invalid("transaction too small".into()), tx_hash, None);
    }
    // SECURITY(3.4): Reduced from 1MB to 250KB to match rippled's practical limit.
    if tx_blob.len() > 250_000 {
        return (ValidationResult::Invalid("transaction too large".into()), tx_hash, None);
    }

    // Feature pq: PQKeySet and SetManifest (96 and 97 under xrplf/quantum, 242 and 253 on AlphaNet's numbers), which
    // this engine's codec cannot decode, are read from their bytes (pq_tx).
    #[cfg(feature = "pq")]
    if super::pq_tx::transaction_type(tx_blob)
        .is_some_and(|t| t == crate::pq::numbers().pq_key_set || t == crate::pq::numbers().set_manifest)
    {
        return super::pq_tx::validate(tx_blob, tx_hash, state);
    }

    // Decode via xrpl-core binary codec
    let decoded = match decode_transaction_binary(tx_blob) {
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

    // Fee sanity: reject absurdly high fees (> 10 XRP = 10,000,000 drops)
    if fee > 10_000_000 {
        return (
            ValidationResult::Invalid(format!("fee too high: {fee} drops")),
            tx_hash,
            None,
        );
    }

    // Before Quantum, a Dilithium key in ANY signature object refuses the transaction without verifying anything
    // (rippled checkValidity → quantumGatesSignature, before checkSign). This covers multi-signers, the
    // counterparty, the sponsor and batch signers, which the single-signature check below never reads.
    #[cfg(feature = "pq")]
    if quantum_gates_signature(&decoded) {
        return (
            ValidationResult::Invalid("ML-DSA-44 (dilithium) key before Quantum".into()),
            tx_hash,
            Some(TxFields { tx_hash, fee, account, sequence, last_ledger_seq }),
        );
    }
    // The same for a Falcon-512 key before QuantumFalcon (xrpld checks it right after the Quantum gate).
    #[cfg(feature = "pq")]
    if falcon_gates_signature(&decoded) {
        return (
            ValidationResult::Invalid(crate::pq::BEFORE_QUANTUM_FALCON.into()),
            tx_hash,
            Some(TxFields { tx_hash, fee, account, sequence, last_ledger_seq }),
        );
    }
    // On AlphaNet's rules, a UOV account reference in any signature object before QuantumUOV (checkValidity,
    // xrplf/alphanet-uov-falcon apply.cpp:177-186): refused unverified, no verdict cached.
    #[cfg(feature = "pq")]
    if uov_gates_signature(&decoded) {
        return (
            ValidationResult::Invalid(crate::pq::BEFORE_QUANTUM_UOV.into()),
            tx_hash,
            Some(TxFields { tx_hash, fee, account, sequence, last_ledger_seq }),
        );
    }

    // Feature pq: set when a key reference cannot be resolved in current state (the signature is not checked).
    #[cfg(feature = "pq")]
    let mut held = false;

    // Verify signature if both fields present
    if let (Some(pubkey_hex), Some(sig_hex)) = (signing_pub_key, txn_signature) {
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

        // Re-encode for signing: remove TxnSignature from JSON first
        // (belt-and-suspenders: encoder also skips non-signing fields)
        let mut signing_json = decoded.clone();
        if let Some(obj) = signing_json.as_object_mut() {
            obj.remove("TxnSignature");
        }
        match encode_transaction_json(&signing_json, true) {
            Ok(signing_bytes) => {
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
                            return (
                                ValidationResult::Invalid("ML-DSA-44 (dilithium) key before Quantum".into()),
                                tx_hash,
                                Some(TxFields { tx_hash, fee, account, sequence, last_ledger_seq }),
                            );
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
                    // Under xrplf/quantum, Quantum is on here (the gate above refused references before it). A
                    // validator reference names no account (PQPublicKey.h:136-147): xrpld's preflight says
                    // temBAD_SIGNATURE (Transactor.cpp:125-133), its ingress signature check "Invalid signature.". On
                    // AlphaNet's rules the same, whatever the amendments: `signingKeyAccountID` names no signer for an
                    // F2 value (AUF PQPublicKey.cpp:402-412), so `verifyAnyKey` says "Invalid signature."
                    // (STTx.cpp:505-508).
                    #[cfg(feature = "pq")]
                    if crate::pq::is_validator_reference(&pubkey) {
                        return (
                            ValidationResult::Invalid(super::pq_tx::F2_SIGNS_NOTHING.into()),
                            tx_hash,
                            Some(TxFields { tx_hash, fee, account, sequence, last_ledger_seq }),
                        );
                    }
                    // An account reference signs with the key of the PQPublicKey entry its key id names in current
                    // state (verifyAnyKey, STTx.cpp:452-488; on AlphaNet's rules a UOV key, AUF :487-541); no entry: not
                    // checked, held.
                    #[cfg(feature = "pq")]
                    if crate::pq::is_account_reference(&pubkey) {
                        match super::pq_tx::verify_any_key(&pubkey, &prefixed, &signature, None, state) {
                            super::pq_tx::KeyCheck::Good => ok = true,
                            super::pq_tx::KeyCheck::Deferred => {
                                held = true;
                                ok = true;
                            }
                            super::pq_tx::KeyCheck::Bad => {}
                        }
                    }
                    ok
                };

                if !valid {
                    tracing::debug!(
                        key_type = if pubkey[0] == 0xED { "ed25519" } else { "secp256k1" },
                        "signature verification failed"
                    );
                    return (
                        ValidationResult::Invalid("signature verification failed".into()),
                        tx_hash,
                        Some(TxFields { tx_hash, fee, account, sequence, last_ledger_seq }),
                    );
                }
            }
            Err(e) => {
                tracing::debug!("encode_for_signing failed: {e}");
                return (
                    ValidationResult::Invalid(format!("encode_for_signing failed: {e}")),
                    tx_hash,
                    Some(TxFields { tx_hash, fee, account, sequence, last_ledger_seq }),
                );
            }
        }
    }

    let fields = TxFields {
        tx_hash,
        fee,
        account,
        sequence,
        last_ledger_seq,
    };

    // Feature pq: an account reference in any signature object (the multi-signers, a counterparty, a batch signer)
    // must name an entry that holds its key; one the state cannot resolve holds the transaction, as xrpld neither
    // applies nor relays it (hasUnresolvedPQKeyReference, apply.cpp:262-269; PeerImp.cpp:3252-3261). Their signatures
    // are not verified here, for any key type (only the transaction's own signature is).
    #[cfg(feature = "pq")]
    match super::pq_tx::check_json_references(&decoded, state) {
        Err(reason) => return (ValidationResult::Invalid(reason), tx_hash, Some(fields)),
        Ok(unresolved) if unresolved || held => {
            return (ValidationResult::Held(super::pq_tx::held_no_pq_key().into()), tx_hash, Some(fields));
        }
        Ok(_) => {}
    }

    (ValidationResult::Valid, tx_hash, Some(fields))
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
