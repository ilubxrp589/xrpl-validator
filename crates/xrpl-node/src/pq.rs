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
//!
//! **Validator references** (`xrplf/quantum` @683bd971f0, commit `10cb0bf`). A validator may write the 33-byte
//! reference `0xF2 ‖ SHA-512Half(0xF0 ‖ 0x02 ‖ its 1312-byte signing key)` in place of that key, in a proposal's
//! `nodepubkey` and a validation's `sfSigningPubKey` ([`validator_reference`]). A receiver resolves it through the
//! manifests it holds ([`resolve_validator_reference`], xrpld's `ManifestCache::getSigningKeyForm`); here those are
//! the manifests of the verified validator list ([`note_validator_list`]). See
//! [`crate::consensus::sig_verify::signing_key_of`] for what each site does with it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{OnceLock, RwLock};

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

// ---- validator references (xrplf/quantum @683bd971f0) ---------------------------------------------------------

/// First byte of a key form, `0xF0 ‖ type ‖ public key` (`PQPublicKey.h:35`).
pub const KEY_FORM_PREFIX: u8 = 0xF0;

/// The key form's type byte for ML-DSA-44 (`ParameterSet::MlDsa44`, `PQPublicKey.h:51-53`). 0x01 belongs to UOV,
/// which this branch does not support.
pub const ML_DSA_44_TYPE: u8 = 0x02;

/// First byte of a validator reference (`PQPublicKey.h:45`).
pub const VALIDATOR_REFERENCE_PREFIX: u8 = 0xF2;

/// A validator reference: `0xF2` and the 32-byte key hash (`PQPublicKey.h:63`).
pub const VALIDATOR_REFERENCE_LEN: usize = 33;

/// Whether `key` is a validator reference: exactly 33 bytes, the first `0xF2` (xrpld `pq::isValidatorReference`,
/// `PQPublicKey.cpp:39-42`). It says nothing about the 32 bytes after it.
pub fn is_validator_reference(key: &[u8]) -> bool {
    key.len() == VALIDATOR_REFERENCE_LEN && key[0] == VALIDATOR_REFERENCE_PREFIX
}

/// The key form of an ML-DSA-44 public key: `0xF0 ‖ 0x02 ‖ the 1312 bytes`, 1314 bytes (xrpld `pq::makeKeyForm`,
/// `PQPublicKey.cpp:78-86`). None for a key that is not 1312 bytes.
pub fn key_form(key: &[u8]) -> Option<Vec<u8>> {
    is_dilithium_key(key).then(|| [&[KEY_FORM_PREFIX, ML_DSA_44_TYPE][..], key].concat())
}

/// The validator reference of a signing key: `0xF2 ‖ SHA-512Half(key form)` (xrpld `validatorReference`,
/// `PublicKey.cpp:243-253`, and `pq::makeValidatorReference`, `PQPublicKey.cpp:99-107`). None for any key that is
/// not ML-DSA-44, as in xrpld: only an ML-DSA-44 signing key has a reference.
pub fn validator_reference(signing_key: &[u8]) -> Option<[u8; VALIDATOR_REFERENCE_LEN]> {
    let hash = xrpl_core::crypto::signing::sha512_half(&key_form(signing_key)?);
    let mut r = [0u8; VALIDATOR_REFERENCE_LEN];
    r[0] = VALIDATOR_REFERENCE_PREFIX;
    r[1..].copy_from_slice(&hash);
    Some(r)
}

/// Reference → ML-DSA-44 signing key, for the manifests we hold: xrpld's `referenceToSigningKey_`
/// (`Manifest.h:480-482`).
fn references() -> &'static RwLock<HashMap<[u8; VALIDATOR_REFERENCE_LEN], Vec<u8>>> {
    static MAP: OnceLock<RwLock<HashMap<[u8; VALIDATOR_REFERENCE_LEN], Vec<u8>>>> = OnceLock::new();
    MAP.get_or_init(|| RwLock::new(HashMap::new()))
}

/// Make the reference map hold exactly the references of `signing_keys`, the current signing keys of the manifests
/// we hold. A key that is not ML-DSA-44 has no reference and is skipped. xrpld adds a manifest's reference when it
/// accepts the manifest and erases the old one when a newer manifest replaces it or revokes the key
/// (`Manifest.cpp:774`, `:804-814`, `:841-858`); our manifests come from one verified list at a time, so the list
/// that loads replaces the map. Returns how many references it holds.
pub fn set_validator_references<K: AsRef<[u8]>>(signing_keys: impl IntoIterator<Item = K>) -> usize {
    let map: HashMap<_, _> = signing_keys
        .into_iter()
        .filter_map(|k| validator_reference(k.as_ref()).map(|r| (r, k.as_ref().to_vec())))
        .collect();
    let n = map.len();
    *references().write().unwrap_or_else(|e| e.into_inner()) = map;
    n
}

/// The verified validator list loaded (at start, or again with `XRPL_UNL_REFRESH=1`): its manifests' signing keys
/// are the manifests we hold. `unl_verify` gives an entry its signing key only when the manifest verified, so before
/// Quantum an ML-DSA-44 signing key never gets here (as xrpld refuses such a manifest before Quantum,
/// `OverlayImpl.cpp:681-690`, `ValidatorList.cpp:65-81`). Returns how many references the map holds.
pub fn note_validator_list(entries: &[crate::unl_fetch::UnlEntry]) -> usize {
    set_validator_references(entries.iter().filter_map(|e| hex::decode(e.signing_key.as_deref()?).ok()))
}

/// The ML-DSA-44 signing key a validator reference names in the manifests we hold, or None: xrpld's
/// `ManifestCache::getSigningKeyForm` (`Manifest.cpp:372-381`). It reads only that map, as xrpld reads only its cache
/// when a message arrives (`PeerImp.cpp:1948-1956`, `:2544-2548`).
pub fn resolve_validator_reference(reference: &[u8]) -> Option<Vec<u8>> {
    let r: [u8; VALIDATOR_REFERENCE_LEN] = reference.try_into().ok()?;
    if r[0] != VALIDATOR_REFERENCE_PREFIX {
        return None;
    }
    references().read().unwrap_or_else(|e| e.into_inner()).get(&r).cloned()
}

// ---- account references (xrplf/quantum @683bd971f0, commits 63dcffd and 890a770) --------------------------------

/// First byte of an account reference, `0xF1 ‖ key id` (`PQPublicKey.h:40`).
pub const ACCOUNT_REFERENCE_PREFIX: u8 = 0xF1;

/// An account reference: `0xF1` and the 20-byte key id (`PQPublicKey.h:58`).
pub const ACCOUNT_REFERENCE_LEN: usize = 21;

/// A key form: `0xF0 ‖ 0x02 ‖` the 1312-byte key.
pub const KEY_FORM_LEN: usize = 2 + PUBLIC_KEY_LEN;

/// Whether `key` is an account reference: exactly 21 bytes, the first `0xF1` (`PQPublicKey.cpp:33-37`).
pub fn is_account_reference(key: &[u8]) -> bool {
    key.len() == ACCOUNT_REFERENCE_LEN && key[0] == ACCOUNT_REFERENCE_PREFIX
}

/// Whether xrpld's rules-free `publicKeyType` calls `key` Dilithium: a 1312-byte key, or an account or validator
/// reference (`PublicKey.cpp:186-198`). This is what its `quantumGatesSignature` counts (`apply.cpp:232-235`).
pub fn is_dilithium_or_reference(key: &[u8]) -> bool {
    is_dilithium_key(key) || is_account_reference(key) || is_validator_reference(key)
}

/// The key id of an ML-DSA-44 public key: RIPEMD-160(SHA-256(the 1312 bytes)), without the key form's prefix: the
/// account ID of an account whose master key it is (`PQPublicKey.cpp:66-75`).
pub fn key_id(key: &[u8]) -> [u8; 20] {
    xrpl_core::crypto::signing::public_key_to_account_id(key)
}

/// The 1312 bytes of a well-formed ML-DSA-44 key form (`0xF0 ‖ 0x02 ‖ key`), None for anything else
/// (`pq::keyFormParameterSet`, `PQPublicKey.cpp:23-30`).
pub fn raw_key_of_key_form(form: &[u8]) -> Option<&[u8]> {
    (form.len() == KEY_FORM_LEN && form[0] == KEY_FORM_PREFIX && form[1] == ML_DSA_44_TYPE).then(|| &form[2..])
}

/// The state key of the `PQPublicKey` entry for `key_id`: SHA-512Half(`0x00 0x6B` ‖ key id), `0x6B` = 'k'
/// (`keylet::pqPublicKey`, `Indexes.cpp:120`, `:605-609`).
pub fn pq_public_key_keylet(key_id: &[u8; 20]) -> [u8; 32] {
    let mut b = [0u8; 22];
    b[1] = 0x6B;
    b[2..].copy_from_slice(key_id);
    xrpl_core::crypto::signing::sha512_half(&b)
}

/// The `OnChainManifests` amendment's ID: SHA-512Half("OnChainManifests").
pub const ON_CHAIN_MANIFESTS_ID: [u8; 32] = [
    0x68, 0x34, 0x8F, 0x34, 0x51, 0x25, 0x4D, 0x4A, 0xB2, 0x06, 0x60, 0x3B, 0x96, 0x22, 0x41, 0xAD, 0xCF, 0xC1,
    0xB2, 0x2E, 0x94, 0x5B, 0x59, 0xB5, 0x47, 0x4F, 0x5D, 0xFB, 0xE3, 0xA5, 0xDE, 0x7C,
];

/// 0 = follow the ledger (and `XRPL_FEATURE_ON_CHAIN_MANIFESTS`), 1 = forced off, 2 = forced on.
static FORCE_OCM: AtomicU8 = AtomicU8::new(0);

/// Force [`on_chain_manifests_enabled`] for a test or a tool with no ledger state (`None` = follow the ledger).
pub fn force_on_chain_manifests(on: Option<bool>) {
    FORCE_OCM.store(
        match on {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Ordering::Relaxed,
    );
}

/// Whether `OnChainManifests` is enabled, as [`quantum_enabled`] reads `Quantum`: the Amendments object the native
/// shadow read last, or `XRPL_FEATURE_ON_CHAIN_MANIFESTS=1`.
pub fn on_chain_manifests_enabled() -> bool {
    match FORCE_OCM.load(Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    static FEATURE: OnceLock<bool> = OnceLock::new();
    if *FEATURE.get_or_init(|| std::env::var("XRPL_FEATURE_ON_CHAIN_MANIFESTS").is_ok_and(|v| v == "1")) {
        return true;
    }
    crate::amendment_guard::enabled().is_some_and(|(_, ids)| ids.contains(&ON_CHAIN_MANIFESTS_ID))
}

/// A reader of current ledger state: an entry's bytes (binary STObject) by its 32-byte key.
pub type StateReader = dyn Fn(&[u8; 32]) -> Option<Vec<u8>> + Send + Sync;

fn state_reader() -> &'static RwLock<Option<Box<StateReader>>> {
    static READER: OnceLock<RwLock<Option<Box<StateReader>>>> = OnceLock::new();
    READER.get_or_init(|| RwLock::new(None))
}

/// Where the mempool reads `PQPublicKey` entries (and, for a `SetManifest` envelope, the fee settings and the
/// account's sequence): `live_viewer` gives it the state the engine holds. xrpld reads its open ledger
/// (`PeerImp.cpp:3194-3196`); the engine has none, so a key published since the newest ledger it holds is not found
/// yet, and the transaction is held, not refused. `None` (the default) finds nothing.
pub fn set_state_reader(reader: Option<Box<StateReader>>) {
    *state_reader().write().unwrap_or_else(|e| e.into_inner()) = reader;
}

/// One read through the reader [`set_state_reader`] installed (None without one).
pub fn read_state(key: &[u8; 32]) -> Option<Vec<u8>> {
    state_reader().read().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(|r| r(key))
}

static NETWORK_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The network this node is on, for the `SetManifest` envelope's `NetworkID` rule (present only above 1024,
/// `SetManifest.cpp:87-97`). 0 (mainnet) unless set.
pub fn set_network_id(id: u32) {
    NETWORK_ID.store(id, Ordering::Relaxed);
}

/// See [`set_network_id`].
pub fn network_id() -> u32 {
    NETWORK_ID.load(Ordering::Relaxed)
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

    /// xrpld `validator_reference_is_f2_and_sha512_half_of_the_key_form` (src/tests/libxrpl/protocol/PQPublicKey.cpp),
    /// on an arbitrary 1312-byte key: no map is touched, so this runs beside the other unit tests.
    #[test]
    fn validator_reference_is_f2_and_sha512_half_of_the_key_form() {
        let key: Vec<u8> = (0..PUBLIC_KEY_LEN).map(|i| (i * 13 + 5) as u8).collect();
        let form = key_form(&key).expect("a 1312-byte key has a key form");
        assert_eq!((form.len(), form[0], form[1]), (1314, 0xF0, 0x02));
        assert_eq!(&form[2..], &key[..]);
        let r = validator_reference(&key).expect("an ML-DSA-44 key has a reference");
        assert_eq!(r[0], 0xF2);
        assert_eq!(r[1..], xrpl_core::crypto::signing::sha512_half(&form));
        assert!(is_validator_reference(&r));
        // Only a 33-byte value starting 0xF2 is a reference; only a 1312-byte key has one.
        let mut f1 = r.to_vec();
        f1[0] = 0xF1;
        assert!(!is_validator_reference(&f1) && !is_validator_reference(&r[..32]) && !is_validator_reference(&[r.to_vec(), vec![0]].concat()));
        let mut secp = vec![0x02];
        secp.extend([9u8; 32]);
        assert_eq!((key_form(&secp), validator_reference(&secp)), (None, None));
        assert_eq!(validator_reference(&key[..1311]), None);
        // Resolving never answers for something that is not a reference, whatever the map holds.
        assert_eq!(resolve_validator_reference(&key), None);
        assert_eq!(resolve_validator_reference(&f1), None);
    }
}
