//! Post-quantum signatures: ML-DSA-44, which XRPLF's `xrplf/quantum` branch of rippled calls
//! `dilithium`, behind the `Quantum` amendment. **Test branch `pq/verify-dilithium`, feature `pq`.**
//!
//! Without this module the engine counts a validation, proposal, manifest or transaction signed with a
//! 1312-byte ML-DSA-44 key as a forgery (`SigOutcome::Invalid`), so a trusted validator that switches drops
//! out of our quorum tally. With it, the four signature sites check those keys as rippled does:
//!
//! | Site | rippled (`xrplf/quantum` @ee54310ad4) | The ML-DSA message |
//! |---|---|---|
//! | proposals ([`crate::consensus::sig_verify::verify_proposal`]) | `RCLCxPeerPos.cpp:38` `verifyDigest` | the 32-byte signing hash |
//! | validations ([`crate::consensus::sig_verify::verify_validation_blob`]) | `STValidation.cpp:130` `verifyDigest` | the 32-byte signing hash |
//! | manifests and validator lists ([`crate::unl_verify`]) | `Manifest::verify`, `ValidatorList::verify` → `verify` | the raw data (`MAN\0`‖fields, the list blob) |
//! | transactions ([`crate::mempool::validate`]) | `STTx::checkSign` → `verify` | the raw data (`STX\0`‖fields) |
//!
//! `verify` and `verifyDigest` (`PublicKey.cpp:253-273`, `:335-339`) both call the reference
//! `pqcrystals_dilithium2_ref_verify` with an empty context: FIPS 204 ML-DSA.Verify, pure. A key is ML-DSA-44
//! when it is exactly 1312 bytes (no prefix byte, `PublicKey.cpp:204-215`); a signature is exactly 2420 bytes.
//!
//! **When they count.** rippled accepts a Dilithium key only while `Quantum` is enabled in the rules of its
//! last validated ledger (`enabledPublicKeyType`, `PublicKey.cpp:244-251`), and with no validated ledger yet,
//! in the config's `[features]`. Before that it drops Dilithium validations ("Dilithium key before
//! featureQuantum", `PeerImp.cpp:2532-2537`), calls Dilithium proposals malformed (`PeerImp.cpp:1939-1948`),
//! refuses Dilithium manifests and lists (`ValidatorList.cpp:1130`) and transactions (`Transactor.cpp:127`).
//! [`quantum_enabled`] is our equivalent: the Amendments object the native shadow read last
//! ([`crate::amendment_guard::enabled`]), or `XRPL_FEATURE_QUANTUM=1` in place of `[features] Quantum`. Until
//! then a Dilithium-keyed proposal or validation is `Unsupported` (not counted, and not called a forgery).
//!
//! The crate is RustCrypto `ml-dsa` 0.1.2, the one the SDK's `pq/dilithium` branch checked against NIST's
//! ACVP vectors, rippled's own vectors and xrpld-signed transactions. Its authors say it has not been
//! independently audited.

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

use ml_dsa::{EncodedSignature, EncodedVerifyingKey, MlDsa44, Signature, VerifyingKey};

/// An ML-DSA-44 public key: 1312 bytes (FIPS 204 `pkEncode`), written as it is, with no prefix byte.
pub const PUBLIC_KEY_LEN: usize = 1312;

/// An ML-DSA-44 signature: 2420 bytes (FIPS 204 `sigEncode`).
pub const SIGNATURE_LEN: usize = 2420;

/// The `Quantum` amendment's ID: SHA-512Half("Quantum").
pub const QUANTUM_ID: [u8; 32] = [
    0x8B, 0xDE, 0x7A, 0x46, 0xA9, 0x4C, 0x20, 0x8C, 0x96, 0x8B, 0x69, 0x46, 0x59, 0xD9, 0x9F, 0x89, 0xD5, 0x55,
    0x2A, 0x1F, 0x89, 0xF1, 0x87, 0x9B, 0x73, 0x15, 0xAF, 0x2A, 0xDB, 0x3F, 0x39, 0x0B,
];

/// Whether `key` is an ML-DSA-44 public key, as rippled's `publicKeyType` decides it: by its length alone.
pub fn is_dilithium_key(key: &[u8]) -> bool {
    key.len() == PUBLIC_KEY_LEN
}

/// rippled's `verify` for a Dilithium key: FIPS 204 ML-DSA.Verify, pure, empty context, over `message` as
/// given. False for a key that is not 1312 bytes, a signature that is not exactly 2420 bytes or does not decode,
/// and a signature that does not match. Never panics.
pub fn verify(key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    if key.len() != PUBLIC_KEY_LEN || signature.len() != SIGNATURE_LEN {
        return false;
    }
    let (Ok(encoded_key), Ok(encoded_sig)) = (
        EncodedVerifyingKey::<MlDsa44>::try_from(key),
        EncodedSignature::<MlDsa44>::try_from(signature),
    ) else {
        return false;
    };
    // sigDecode refuses a malformed hint or a z out of range; pkDecode takes any 1312 bytes.
    let Some(sig) = Signature::<MlDsa44>::decode(&encoded_sig) else {
        return false;
    };
    VerifyingKey::<MlDsa44>::decode(&encoded_key).verify_with_context(message, &[], &sig)
}

/// rippled's `verifyDigest` for a Dilithium key (validations and proposals): the 32-byte digest is the
/// ML-DSA message.
pub fn verify_digest(key: &[u8], digest: &[u8; 32], signature: &[u8]) -> bool {
    verify(key, digest, signature)
}

/// 0 = follow the ledger (and `XRPL_FEATURE_QUANTUM`), 1 = forced off, 2 = forced on.
static FORCE: AtomicU8 = AtomicU8::new(0);

/// Force [`quantum_enabled`] for a test or a tool that has no ledger state (`None` = follow the ledger again).
pub fn force_quantum(on: Option<bool>) {
    FORCE.store(
        match on {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Ordering::Relaxed,
    );
}

/// Whether Dilithium keys count now, as rippled's `rules.enabled(featureQuantum)`: `Quantum` is in the
/// Amendments object of the last ledger the native shadow read, or `XRPL_FEATURE_QUANTUM=1` stands in for
/// rippled's `[features] Quantum` (the only way rippled accepts Dilithium keys before it has a validated
/// ledger; without it a fresh node cannot join a network whose validators sign with Dilithium).
pub fn quantum_enabled() -> bool {
    match FORCE.load(Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    static FEATURE: OnceLock<bool> = OnceLock::new();
    if *FEATURE.get_or_init(|| std::env::var("XRPL_FEATURE_QUANTUM").is_ok_and(|v| v == "1")) {
        return true;
    }
    crate::amendment_guard::enabled().is_some_and(|(_, ids)| ids.contains(&QUANTUM_ID))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantum_id_is_sha512_half_of_its_name() {
        assert_eq!(QUANTUM_ID, xrpl_core::crypto::signing::sha512_half(b"Quantum"));
        assert_eq!(crate::amendment_guard::amendment_id("Quantum"), hex::encode_upper(QUANTUM_ID));
    }

    #[test]
    fn wrong_lengths_never_verify_and_never_panic() {
        let key = vec![7u8; PUBLIC_KEY_LEN];
        let sig = vec![0u8; SIGNATURE_LEN];
        assert!(!verify(&key, b"m", &sig));
        assert!(!verify(&key[..33], b"m", &sig));
        assert!(!verify(&key, b"m", &sig[..2419]));
        assert!(!verify(&key, b"m", &[sig.clone(), vec![0]].concat()));
        assert!(!verify(&[], b"m", &[]));
        assert!(!is_dilithium_key(&key[..33]) && is_dilithium_key(&key));
    }
}
