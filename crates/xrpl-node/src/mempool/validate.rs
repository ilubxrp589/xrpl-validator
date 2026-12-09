//! Transaction validation — decode, verify signature, extract fields.

use xrpl_core::codec::decode_transaction_binary;
use xrpl_core::crypto::signing::sha512_half;
use xrpl_core::types::Hash256;

/// The reason for a transaction whose own signature does not verify (or whose key is no key type xrpld knows): as
/// xrpld's `singleSignHelper` answers both, "Invalid signature." (rippled 3.5.0 `STTx.cpp`). The RPC `submit` answers it
/// as xrpld does (`rpc::handlers`); `live_viewer` counts it in `sig_fail`.
pub const BAD_SIGNATURE: &str = "signature verification failed";

/// Result of validating a transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationResult {
    /// Transaction is valid.
    Valid,
    /// Transaction is invalid — reason provided.
    Invalid(String),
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
/// Returns the validation result and extracted fields (if decodable).
pub fn validate_transaction(tx_blob: &[u8]) -> (ValidationResult, Hash256, Option<TxFields>) {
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

    // Deserialization: xrpld refuses a field it does not know before it reads anything else ("Unknown field",
    // `STObject::set`, rippled 3.5.0 `STObject.cpp`), and its `submit` answers `invalidTransaction`. The engine
    // refuses a field its codec does not know the same way, at any depth, with no fields reported (`live_viewer`
    // shows it "undecoded", not `sig=FAIL`). The codec's definitions are rippled 3.5.0's (the SDK's 0.9 core), so
    // the two know the same fields. Until 2026-12-09 the codec (0.1) skipped a field it did not know and the
    // signature was checked over the transaction without it: a genuine signature called forged. Bytes the field
    // reader cannot walk at all go on to the codec, which says why ("decode failed").
    if let Some(top) = super::stobject::fields(tx_blob) {
        if let Some((t, f)) = super::stobject::first_unknown(&top, &field_is_known) {
            return (ValidationResult::Invalid(unknown_field_reason(t, f)), tx_hash, None);
        }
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

        // The signing data from the transaction's own bytes, as xrpld builds it (`STTx::getSigningData`;
        // `STObject::addWithoutSigningFields`): `STX\0`, then the top-level fields less the not-signing ones, in
        // canonical order. Until 2026-12-09 the codec's re-encoding of its own decode stood in for the bytes, and
        // wherever the codec did not write a field back as it was signed the genuine signature was called forged:
        // an `MPTokenIssuanceCreate` with a `MaximumAmount` (the 0.1 codec decoded it base 10 and encoded it as hex)
        // was answered `temMALFORMED` by RPC `submit` and shown `sig=FAIL` in the live feed.
        let Some(top) = super::stobject::fields(tx_blob) else {
            return (
                ValidationResult::Invalid("decode failed: unreadable fields".into()),
                tx_hash,
                Some(TxFields { tx_hash, fee, account, sequence, last_ledger_seq }),
            );
        };
        let signing_bytes = super::stobject::signed_fields(&top, not_signing());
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
            false
        };

        if !valid {
            tracing::debug!(
                key_type = if pubkey[0] == 0xED { "ed25519" } else { "secp256k1" },
                "{BAD_SIGNATURE}"
            );
            return (
                ValidationResult::Invalid(BAD_SIGNATURE.into()),
                tx_hash,
                Some(TxFields { tx_hash, fee, account, sequence, last_ledger_seq }),
            );
        }
    }

    let fields = TxFields {
        tx_hash,
        fee,
        account,
        sequence,
        last_ledger_seq,
    };

    (ValidationResult::Valid, tx_hash, Some(fields))
}

/// Whether the engine can read a field with this `(type, field)` code: its codec's definitions (rippled 3.5.0's)
/// hold it.
fn field_is_known(t: u8, f: u8) -> bool {
    xrpl_core::codec::lookup_field_def_by_id(u16::from(t), u16::from(f)).is_some()
}

/// The refusal for a field the engine cannot read: xrpld's words for a field it does not know
/// (`STObject::set`: "Unknown field"), which its `submit` answers as `invalidTransaction`, and the field's code.
pub fn unknown_field_reason(t: u8, f: u8) -> String {
    format!("invalidTransaction: Unknown field (type {t}, field {f})")
}

/// The top-level fields no single signature covers (`kNotSigning`; rippled 3.5.0 `sfields.macro`): from the codec's
/// definitions, every serialized field whose `isSigningField` is false. rippled 3.5.0 has seven: TxnSignature (7,4),
/// Signature (7,6), MasterSignature (7,18), CounterpartySignature (14,37), SponsorSignature (14,38), Signers (15,3),
/// BatchSigners (15,31) (`the_not_signing_fields_are_rippled_3_5_0s`).
fn not_signing() -> &'static [(u8, u8)] {
    static NOT_SIGNING: std::sync::LazyLock<Vec<(u8, u8)>> = std::sync::LazyLock::new(|| {
        let defs: serde_json::Value =
            serde_json::from_str(xrpl_core::codec::definitions::DEFINITIONS_JSON).unwrap_or_default();
        defs["FIELDS"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|f| f[1]["isSerialized"] == true && f[1]["isSigningField"] == false)
            .filter_map(|f| {
                let def = xrpl_core::codec::lookup_field_def(f[0].as_str()?)?;
                Some((u8::try_from(def.type_code).ok()?, u8::try_from(def.field_code).ok()?))
            })
            .collect()
    });
    &NOT_SIGNING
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

    /// The fields no single signature covers, from the codec's definitions: rippled 3.5.0's `kNotSigning` ones
    /// (`sfields.macro`), no more and no fewer.
    #[test]
    fn the_not_signing_fields_are_rippled_3_5_0s() {
        let mut got = not_signing().to_vec();
        got.sort_unstable();
        // TxnSignature, Signature, MasterSignature, CounterpartySignature, SponsorSignature, Signers, BatchSigners.
        assert_eq!(got, vec![(7, 4), (7, 6), (7, 18), (14, 37), (14, 38), (15, 3), (15, 31)]);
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
