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
//!
//! **Falcon-512** (branch `pq/algorithms`; XRPLF `xrplf/alphanet-uov-falcon` @8b755aec22, the branch AlphaNet
//! runs, amendment `QuantumFalcon`). Round-3 Falcon-512 with padded signatures, from the C code xrpld compiles
//! (crate `halcyon-xrpl-falcon`). A key is 897 bytes starting `0x09` and travels in full everywhere: Falcon has no
//! key form, account reference or validator reference. A signature is exactly 666 bytes. The same sites check it,
//! with the same messages as ML-DSA-44 (the 32-byte digest for proposals, validations and the handshake; the raw
//! data for manifests, lists and transactions), once [`quantum_falcon_enabled`]. See the section below.
//!
//! **UOV** (branch `pq/algorithms`; the same AUF branch, amendment `QuantumUOV`). OV-Ip with a compressed public key
//! (pqov `fac2ec1`), from the crate `halcyon-xrpl-uov`: a 46,591-byte key that the ledger carries as a 46,593-byte key
//! form `F0 01 ‖ key`, and 135-byte signatures. A UOV key never travels in a signature: accounts sign by the 21-byte
//! account reference `F1 ‖ key id` (resolved from a `PQPublicKey` entry), validators by the 33-byte validator reference
//! `F2 ‖ SHA-512Half(key form)` (resolved from the manifests we hold), and on AlphaNet's rules that `F2` *is* the
//! validator's identity. UOV exists only in the AlphaNet branch, whose wire numbers differ from develop's, so it comes
//! with a [`Profile`]: which branch's rules and numbers the network runs. See the section at the end.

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
/// `PublicKey.cpp:243-253`, and `pq::makeValidatorReference`, `PQPublicKey.cpp:99-107`). Two keys have one: a
/// 1312-byte ML-DSA-44 key (its key form is `F0 02 ‖ key`, `xrplf/quantum`) and a UOV key form `F0 01 ‖ key`, which is
/// how a manifest holds a UOV key (AUF `PQPublicKey.cpp:450-459`; `Manifest.cpp:71-86`). None for every other key, as in
/// xrpld. The two can never collide: the type byte is inside the hashed form. Which of the two a network's references
/// name is its [`Profile`]'s rule ([`resolve_validator_reference`]).
pub fn validator_reference(signing_key: &[u8]) -> Option<[u8; VALIDATOR_REFERENCE_LEN]> {
    let form = if is_uov_key_form(signing_key) { signing_key.to_vec() } else { key_form(signing_key)? };
    let hash = xrpl_core::crypto::signing::sha512_half(&form);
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

/// The signing key a validator reference names in the manifests we hold, or None: xrpld's
/// `ManifestCache::getSigningKeyForm` (`Manifest.cpp:372-381` at `xrplf/quantum`; AUF `PeerImp.cpp:2088-2103`). It reads
/// only that map, as xrpld reads only its cache when a message arrives (`PeerImp.cpp:1948-1956`, `:2544-2548`).
///
/// What a reference may name is the network's [`Profile`]: under `xrplf/quantum` an ML-DSA-44 key (that branch has no
/// UOV; type `0x01` is reserved), under AlphaNet's rules a UOV key form (AUF's `publicKeyType` calls every 33-byte `F2`
/// value UOV, `PublicKey.cpp:280-282`, and has no ML-DSA-44 key form). A reference of the other algorithm is no reference
/// that network's xrpld holds, so it is unresolved, as there.
pub fn resolve_validator_reference(reference: &[u8]) -> Option<Vec<u8>> {
    let r: [u8; VALIDATOR_REFERENCE_LEN] = reference.try_into().ok()?;
    if r[0] != VALIDATOR_REFERENCE_PREFIX {
        return None;
    }
    let key = references().read().unwrap_or_else(|e| e.into_inner()).get(&r).cloned()?;
    let named = match profile() {
        Profile::Quantum => is_dilithium_key(&key),
        Profile::AlphaNet => is_uov_key_form(&key),
    };
    named.then_some(key)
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

/// The state key of the `PQPublicKey` entry for `key_id`: SHA-512Half(`0x00` ‖ space ‖ key id), the space being the
/// [`Profile`]'s: `0x6B` = 'k' under `xrplf/quantum` (`keylet::pqPublicKey`, `Indexes.cpp:120`, `:605-609`), `0x38` =
/// '8' on AlphaNet (AUF `Indexes.cpp:120`, `:606-609`).
pub fn pq_public_key_keylet(key_id: &[u8; 20]) -> [u8; 32] {
    let mut b = [0u8; 22];
    b[1] = numbers().pq_public_key_space;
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

/// A reader of current ledger state: an entry's bytes (binary STObject) by its 32-byte key. Since 2026-12-09 the
/// mempool's in every build ([`crate::mempool::context::StateReader`]); kept here under its old name.
pub type StateReader = crate::mempool::context::StateReader;

/// Where the mempool reads `PQPublicKey` entries, the fee settings and accounts: `live_viewer` gives it the state the
/// engine holds. Forwards to [`crate::mempool::context::set_state_reader`], which every build has now (the fee floor
/// and the account check read it too).
pub fn set_state_reader(reader: Option<Box<StateReader>>) {
    crate::mempool::context::set_state_reader(reader);
}

/// One read through the reader [`set_state_reader`] installed (None without one).
pub fn read_state(key: &[u8; 32]) -> Option<Vec<u8>> {
    crate::mempool::context::read_state(key)
}

/// The network this node is on (the `SetManifest` envelope's `NetworkID` rule, the AlphaNet profile, and since
/// 2026-12-09 the mempool's `NetworkID` rule in every build). Forwards to [`crate::mempool::context::set_network_id`].
pub fn set_network_id(id: u32) {
    crate::mempool::context::set_network_id(id);
}

/// See [`set_network_id`].
pub fn network_id() -> u32 {
    crate::mempool::context::network_id()
}

// ---- Falcon-512 (xrplf/alphanet-uov-falcon @8b755aec22, amendment QuantumFalcon) ------------------------------
//
// Line numbers below are AUF's (XRPLF/rippled `xrplf/alphanet-uov-falcon` @8b755aec22), the rules AlphaNet runs.

/// A Falcon-512 public key: 897 bytes, the header `0x09` (`0x00` + logn) and `h` (512 coefficients × 14 bits).
pub const FALCON_PUBLIC_KEY_LEN: usize = xrpl_falcon::PUBLIC_KEY_LEN;

/// The first byte of every Falcon-512 public key (`kFalconPublicKeyHeader`).
pub const FALCON_PUBLIC_KEY_HEADER: u8 = xrpl_falcon::PUBLIC_KEY_HEADER;

/// A Falcon-512 signature as xrpld takes it: exactly 666 bytes, the padded form (`0x39` ‖ nonce ‖ `s2` ‖ zeros).
pub const FALCON_SIGNATURE_LEN: usize = xrpl_falcon::SIGNATURE_LEN;

/// The `QuantumFalcon` amendment's ID: SHA-512Half("QuantumFalcon") (`features.macro:18`).
pub const QUANTUM_FALCON_ID: [u8; 32] = [
    0x8D, 0x08, 0x92, 0xBD, 0x66, 0x28, 0x80, 0xDC, 0xB4, 0xAD, 0xA5, 0xA4, 0xB5, 0xD4, 0x2C, 0x8C, 0xB6, 0x77,
    0x3E, 0x9C, 0x2A, 0x88, 0xFB, 0xBE, 0x63, 0xCB, 0xAC, 0x55, 0xB8, 0xCD, 0xA7, 0x2D,
];

/// What the mempool answers for a transaction refused because `QuantumFalcon` is off. xrpld says "Invalid
/// signature." without verifying anything and caches no verdict (`falconGatesSignature`, `apply.cpp:153-157`,
/// `:300-334`); this text names the reason, as [`crate::mempool::pq_tx::BEFORE_QUANTUM`] does for ML-DSA-44.
pub const BEFORE_QUANTUM_FALCON: &str = "Falcon-512 (falcon) key before QuantumFalcon";

/// Whether `key` is a Falcon-512 public key, as xrpld's `publicKeyType` decides it: exactly 897 bytes **and** the
/// first byte `0x09` (`PublicKey.cpp:293-294`). 897 bytes starting with anything else is no key at all.
pub fn is_falcon_key(key: &[u8]) -> bool {
    key.len() == FALCON_PUBLIC_KEY_LEN && key[0] == FALCON_PUBLIC_KEY_HEADER
}

/// xrpld's `verifyFalcon` (`PublicKey.cpp:352-362`): `signature` must be exactly 666 bytes (the padded form; PQClean's
/// own verifier would also take the unpadded compressed form, "a second encoding would let anyone change a
/// transaction's ID"), then PQClean's `crypto_sign_verify` must accept it over `message` as given. False for a key
/// that is not a Falcon-512 key, and for any malformed signature (another header, nonzero padding, a non-canonical
/// `s2`). Never panics.
pub fn falcon_verify(key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    is_falcon_key(key) && xrpl_falcon::verify(key, message, signature)
}

/// xrpld's `verifyDigest` for a Falcon key (validations, proposals, the handshake): the 32 digest bytes are the
/// Falcon message (`PublicKey.cpp:386-387`), which Falcon hashes again with its nonce.
pub fn falcon_verify_digest(key: &[u8], digest: &[u8; 32], signature: &[u8]) -> bool {
    falcon_verify(key, digest, signature)
}

/// 0 = follow the ledger (and `XRPL_FEATURE_QUANTUM_FALCON`), 1 = forced off, 2 = forced on.
static FORCE_FALCON: AtomicU8 = AtomicU8::new(0);

/// Force [`quantum_falcon_enabled`] for a test or a tool that has no ledger state (`None` = follow the ledger).
pub fn force_quantum_falcon(on: Option<bool>) {
    FORCE_FALCON.store(
        match on {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Ordering::Relaxed,
    );
}

/// Whether Falcon keys count now, as xrpld's `rules.enabled(featureQuantumFalcon)` in its validated rules:
/// `QuantumFalcon` is in the Amendments object the native shadow read last, or `XRPL_FEATURE_QUANTUM_FALCON=1` stands
/// in for `[features] QuantumFalcon` (with no validated ledger, xrpld judges by its config's features). It is
/// independent of `Quantum`: neither amendment enables the other's keys (`enabledPublicKeyType`,
/// `PublicKey.cpp:299-308`).
pub fn quantum_falcon_enabled() -> bool {
    match FORCE_FALCON.load(Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    static FEATURE: OnceLock<bool> = OnceLock::new();
    if *FEATURE.get_or_init(|| std::env::var("XRPL_FEATURE_QUANTUM_FALCON").is_ok_and(|v| v == "1")) {
        return true;
    }
    crate::amendment_guard::enabled().is_some_and(|(_, ids)| ids.contains(&QUANTUM_FALCON_ID))
}

/// Whether a key's algorithm waits for an amendment that is off: a Falcon-512 key before `QuantumFalcon`. xrpld's
/// `validatorMasterKeyEnabled(key, …, falconEnabled)` (`PublicKey.cpp:331-340`), for the Falcon case only; an
/// ML-DSA-44 key keeps the rules it had on `pq/verify-dilithium`.
pub fn falcon_key_waits(key: &[u8]) -> bool {
    is_falcon_key(key) && !quantum_falcon_enabled()
}

// ---- UOV and the profiles (xrplf/alphanet-uov-falcon @8b755aec22, amendment QuantumUOV) --------------------------
//
// Line numbers below are AUF's unless they say otherwise.

/// Which XRPLF branch's post-quantum rules and wire numbers a network runs. The two branches give the same names
/// different numbers (`PQKeySet` is transaction 96 in one and 242 in the other), and the same 33-byte `F2` value a
/// different meaning (an ML-DSA-44 shorthand, or a UOV validator's identity), so the engine must know which it is on.
///
/// **How it is chosen** ([`profile`]). The numbers are compiled into the xrpld a network runs, so they belong to its
/// build, not to its network ID; only one network's build is known from its ID:
/// 1. a test or a tool says so: [`force_profile`] (the listener's `--profile`);
/// 2. else `XRPL_PQ_PROFILE=alphanet` (or `quantum`) in the environment, which a node on any other network running
///    AlphaNet's code must set (our private networks use network ID 24199 with either branch);
/// 3. else [`ALPHANET_NETWORK_ID`] (24100, set by [`set_network_id`]) means AlphaNet;
/// 4. else `Quantum`, which is what the engine did before this profile existed, so nothing changes unless one of the
///    three above says otherwise (mainnet and testnet have no post-quantum transaction at all).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    /// XRPLF `xrplf/quantum` @683bd971f0: develop's numbers (`PQKeySet` 96, `SetManifest` 97, entry 0x0092 in space
    /// 'k', `terNO_PQ_KEY` −80); ML-DSA-44 key forms `F0 02` and references; no UOV.
    Quantum,
    /// XRPLF `xrplf/alphanet-uov-falcon` @8b755aec22, which AlphaNet runs: AlphaNet's numbers (`PQKeySet` 242,
    /// `SetManifest` 253, entry 0x0214 in space '8', `terNO_PQ_KEY` −1); UOV key forms `F0 01` and references; ML-DSA-44
    /// only as raw 1312-byte keys; Falcon-512.
    AlphaNet,
}

/// AlphaNet's network ID (its `server_info`, and the SDK's bundled AlphaNet definitions).
pub const ALPHANET_NETWORK_ID: u32 = 24100;

/// 0 = choose as [`profile`] says, 1 = forced `Quantum`, 2 = forced `AlphaNet`.
static FORCE_PROFILE: AtomicU8 = AtomicU8::new(0);

/// Force [`profile`] for a test or a tool (`None` = choose again).
pub fn force_profile(p: Option<Profile>) {
    FORCE_PROFILE.store(
        match p {
            None => 0,
            Some(Profile::Quantum) => 1,
            Some(Profile::AlphaNet) => 2,
        },
        Ordering::Relaxed,
    );
}

/// The network's profile; see [`Profile`] for the order it is chosen in.
pub fn profile() -> Profile {
    match FORCE_PROFILE.load(Ordering::Relaxed) {
        1 => return Profile::Quantum,
        2 => return Profile::AlphaNet,
        _ => {}
    }
    static ENV: OnceLock<Option<Profile>> = OnceLock::new();
    let from_env = *ENV.get_or_init(|| match std::env::var("XRPL_PQ_PROFILE").as_deref() {
        Ok("alphanet") => Some(Profile::AlphaNet),
        Ok("quantum") => Some(Profile::Quantum),
        Ok(other) => {
            tracing::warn!("[pq] XRPL_PQ_PROFILE={other} is neither alphanet nor quantum: ignored");
            None
        }
        Err(_) => None,
    });
    if let Some(p) = from_env {
        return p;
    }
    if network_id() == ALPHANET_NETWORK_ID {
        Profile::AlphaNet
    } else {
        Profile::Quantum
    }
}

/// The wire numbers of a profile that the engine reads (field codes are `(type, field)`).
#[derive(Debug, PartialEq, Eq)]
pub struct Numbers {
    /// `PQKeySet`'s transaction type: 96 / 242 (`transactions.macro:1090`).
    pub pq_key_set: u16,
    /// `SetManifest`'s transaction type: 97 / 253 (`transactions.macro:1106`).
    pub set_manifest: u16,
    /// The `PQPublicKey` ledger entry type: 0x0092 / 0x0214 (`ledger_entries.macro:661`).
    pub pq_public_key_entry: u16,
    /// Its keylet space: 'k' / '8' (`Indexes.cpp:120`).
    pub pq_public_key_space: u8,
    /// `PQPublicKeyType`, UInt8: 23 / 247 (`sfields.macro:33`).
    pub pq_public_key_type: (u8, u8),
    /// `PQPublicKeyData`, VL: 51 / 245 (`sfields.macro:340`).
    pub pq_public_key_data: (u8, u8),
    /// `PQPublicKey` (a `PQKeySet`'s key form), VL: 52 / 246 (`sfields.macro:341`).
    pub pq_public_key: (u8, u8),
    /// `PQKeySignature`, VL, not signed: 53 / 247 (`sfields.macro:342`).
    pub pq_key_signature: (u8, u8),
    /// `PQKeyID`, UInt160, the key a `PQKeySet` deletes: 5 / 254 (`sfields.macro:174`).
    pub pq_key_id: (u8, u8),
    /// `Manifest` (a `SetManifest`'s manifest), STObject: 40 / 240 (`sfields.macro:424`).
    pub manifest: (u8, u8),
    /// The top-level fields that are not signed (`kNotSigning`, `sfields.macro:295-453`): TxnSignature, Signature,
    /// MasterSignature, PQKeySignature, CounterpartySignature, SponsorSignature, Signers, BatchSigners; on AlphaNet's
    /// numbers also PasskeySignature (OBJECT 254, xrpld 5f17c29 `sfields.macro:456`).
    pub not_signing: &'static [(u8, u8)],
    /// `terNO_PQ_KEY`: −80 / −1 (`TER.h:241`).
    pub ter_no_pq_key: i32,
    /// The key-form type byte a `PQPublicKey` entry may hold: 2 (ML-DSA-44) / 1 (UOV OV-Ip, `PQPublicKey.h:80`).
    pub key_form_type: u8,
    /// `terNO_PQ_KEY`'s message (`TER.cpp:237`).
    pub no_pq_key_message: &'static str,
    /// The `Manifest` ledger entry type (`ltMANIFEST`, a validator manifest `SetManifest` stored): 0x004D / 0x021A
    /// (`ledger_entries.macro:643` at `xrplf/quantum` @683bd971f0; `:633` in AUF).
    pub manifest_entry: u16,
    /// Its keylet space (`LedgerNameSpace::Manifest`): 'M' / '&' (`Indexes.cpp:119` in both).
    pub manifest_space: u8,
    /// `ManifestID`, UInt256, the field each copy of a stored manifest names the other copy by: 43 / 239
    /// (`sfields.macro:226` in both).
    pub manifest_id: (u8, u8),
}

/// `xrplf/quantum` @683bd971f0's numbers (develop's).
pub const QUANTUM_NUMBERS: Numbers = Numbers {
    pq_key_set: 96,
    set_manifest: 97,
    pq_public_key_entry: 0x0092,
    pq_public_key_space: b'k',
    pq_public_key_type: (16, 23),
    pq_public_key_data: (7, 51),
    pq_public_key: (7, 52),
    pq_key_signature: (7, 53),
    pq_key_id: (17, 5),
    manifest: (14, 40),
    not_signing: &[(7, 4), (7, 6), (7, 18), (7, 53), (14, 37), (14, 38), (15, 3), (15, 31)],
    ter_no_pq_key: -80,
    key_form_type: ML_DSA_44_TYPE,
    no_pq_key_message: "The key that the signature references is not in the ledger.",
    manifest_entry: 0x004D,
    manifest_space: b'M',
    manifest_id: (5, 43),
};

/// AlphaNet's numbers (AUF; AlphaNet's live `server_definitions` gives the same, `research/rippled-uov-spec.md` H).
pub const ALPHANET_NUMBERS: Numbers = Numbers {
    pq_key_set: 242,
    set_manifest: 253,
    pq_public_key_entry: 0x0214,
    pq_public_key_space: b'8',
    pq_public_key_type: (16, 247),
    pq_public_key_data: (7, 245),
    pq_public_key: (7, 246),
    pq_key_signature: (7, 247),
    pq_key_id: (17, 254),
    manifest: (14, 240),
    not_signing: &[(7, 4), (7, 6), (7, 18), (7, 247), (14, 37), (14, 38), (15, 3), (15, 31), (14, 254)],
    ter_no_pq_key: -1,
    key_form_type: UOV_TYPE,
    no_pq_key_message: "The UOV key that the signature references is not in the ledger.",
    manifest_entry: 0x021A,
    manifest_space: b'&',
    manifest_id: (5, 239),
};

/// The numbers of the current [`profile`].
pub fn numbers() -> &'static Numbers {
    match profile() {
        Profile::Quantum => &QUANTUM_NUMBERS,
        Profile::AlphaNet => &ALPHANET_NUMBERS,
    }
}

/// A UOV OV-Ip public key: 46,591 bytes (`pk_seed` ‖ `P3`; `PQPublicKey.cpp:51-53`).
pub const UOV_PUBLIC_KEY_LEN: usize = xrpl_uov::PUBLIC_KEY_LEN;

/// A UOV key form, how the ledger and manifests carry the key: `F0 01 ‖ key`, 46,593 bytes (`PQPublicKey.h:62-80`).
pub const UOV_KEY_FORM_LEN: usize = xrpl_uov::KEY_FORM_LEN;

/// A UOV signature: exactly 135 bytes, `w` ‖ salt (`kSignatureBytes`, `PQPublicKey.h:101`).
pub const UOV_SIGNATURE_LEN: usize = xrpl_uov::SIGNATURE_LEN;

/// The key-form type byte of UOV OV-Ip (`pq::KeyType::UovIp`, `PQPublicKey.h:80`).
pub const UOV_TYPE: u8 = xrpl_uov::KEY_FORM_TYPE;

/// The `QuantumUOV` amendment's ID: SHA-512Half("QuantumUOV") (`features.macro:19`).
pub const QUANTUM_UOV_ID: [u8; 32] = [
    0xB3, 0x97, 0xC9, 0x6A, 0x6B, 0x1C, 0x48, 0x82, 0x42, 0x78, 0xF0, 0xD8, 0x50, 0xD0, 0xA8, 0xC2, 0x8C, 0xFD,
    0xCF, 0xB0, 0xC6, 0xCB, 0x12, 0x25, 0xE2, 0x9B, 0x28, 0x53, 0x67, 0x4D, 0x54, 0x2C,
];

/// What the mempool answers for a transaction that signs with a UOV account reference before `QuantumUOV`: xrpld's
/// words (`checkValidity`, `apply.cpp:183-186`), refused without verifying anything and no verdict cached.
pub const BEFORE_QUANTUM_UOV: &str = "Transaction signs with a UOV reference before QuantumUOV.";

/// Whether `bytes` is a UOV key form: exactly 46,593 bytes starting `F0 01` (`pq::inlineKeyType`,
/// `PQPublicKey.cpp:373-382`). xrpld's `publicKeyType` does not take it (`PublicKey.cpp:270-296`): a key form is never a
/// signing key in a transaction, a proposal or a validation, only what a reference or a manifest names.
pub fn is_uov_key_form(bytes: &[u8]) -> bool {
    xrpl_uov::public_key_of_key_form(bytes).is_some()
}

/// xrpld's `pq::verify` for a UOV key form (`PQPublicKey.cpp:521-556`): the signature must be exactly 135 bytes, then
/// pqov's `ov_expand_and_verify` over `message` as given (no hashing, no context). False for anything that is not a
/// UOV key form. Never panics.
pub fn uov_verify(form: &[u8], message: &[u8], signature: &[u8]) -> bool {
    xrpl_uov::public_key_of_key_form(form)
        .is_some_and(|key| signature.len() == UOV_SIGNATURE_LEN && xrpl_uov::verify(key, message, signature).unwrap_or(false))
}

/// Proposals and validations: the 32-byte signing hash is the UOV message (`RCLCxPeerPos.cpp:43-52`;
/// `STValidation.cpp:133-141`).
pub fn uov_verify_digest(form: &[u8], digest: &[u8; 32], signature: &[u8]) -> bool {
    uov_verify(form, digest, signature)
}

/// The key id of a UOV key: RIPEMD-160(SHA-256(key form)), all 46,593 bytes with `F0 01` (`pq::calcAccountID`,
/// `PQPublicKey.cpp:414-421`). Unlike an ML-DSA-44 key id ([`key_id`], of the raw key), so it is not the account ID of
/// the raw key; an account reference `F1 ‖ key id` names an account whose address is this id.
pub fn uov_key_id(form: &[u8]) -> [u8; 20] {
    xrpl_core::crypto::signing::public_key_to_account_id(form)
}

/// The name xrpld gives a key a manifest carries: a UOV key form is named by its validator reference, every other key
/// by itself (`manifestKey`, `Manifest.cpp:71-86`; `manifestMasterKey`, `SetManifest.cpp:111-118`). A list names a UOV
/// validator, and a `SetManifest` its account, by that name.
pub fn manifest_key_name(key: &[u8]) -> Vec<u8> {
    match is_uov_key_form(key).then(|| validator_reference(key)).flatten() {
        Some(r) => r.to_vec(),
        None => key.to_vec(),
    }
}

/// 0 = follow the ledger (and `XRPL_FEATURE_QUANTUM_UOV`), 1 = forced off, 2 = forced on.
static FORCE_UOV: AtomicU8 = AtomicU8::new(0);

/// Force [`quantum_uov_enabled`] for a test or a tool that has no ledger state (`None` = follow the ledger).
pub fn force_quantum_uov(on: Option<bool>) {
    FORCE_UOV.store(
        match on {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Ordering::Relaxed,
    );
}

/// Whether `QuantumUOV` is enabled, as xrpld's `pq::isEnabled(rules)` (`PQPublicKey.cpp:322-326`) in its validated
/// rules: in the Amendments object the native shadow read last, or `XRPL_FEATURE_QUANTUM_UOV=1` in place of
/// `[features] QuantumUOV` (with no validated ledger xrpld judges by its config, `LedgerMaster.cpp:1606-1616`), or
/// forced. Independent of `Quantum` and `QuantumFalcon`.
pub fn quantum_uov_enabled() -> bool {
    match FORCE_UOV.load(Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    static FEATURE: OnceLock<bool> = OnceLock::new();
    if *FEATURE.get_or_init(|| std::env::var("XRPL_FEATURE_QUANTUM_UOV").is_ok_and(|v| v == "1")) {
        return true;
    }
    crate::amendment_guard::enabled().is_some_and(|(_, ids)| ids.contains(&QUANTUM_UOV_ID))
}

/// Whether UOV keys count now: the AlphaNet profile (the only branch with UOV) and `QuantumUOV`.
pub fn uov_enabled() -> bool {
    profile() == Profile::AlphaNet && quantum_uov_enabled()
}

/// Whether a key in a transaction's signature object is refused because `Quantum` is off, as the profile's
/// `quantumGatesSignature` decides: `xrplf/quantum` counts a 1312-byte key and both reference forms (its rules-free
/// `publicKeyType` calls them Dilithium, `apply.cpp:227-260`); AUF counts the 1312-byte key only, its references being
/// UOV's (`apply.cpp:263-297`; `PublicKey.cpp:270-296`).
pub fn quantum_gated(key: &[u8]) -> bool {
    match profile() {
        Profile::Quantum => is_dilithium_or_reference(key),
        Profile::AlphaNet => is_dilithium_key(key),
    }
}

/// Whether a validator list's master key waits for an amendment that is off, so the list leaves it out ("Invalid node
/// identity", `parseListEntries`, `ValidatorList.cpp:82-110`, through `validatorMasterKeyEnabled`,
/// `PublicKey.cpp:322-344`): an ML-DSA-44 key before `Quantum`, a Falcon-512 key before `QuantumFalcon`, and on AlphaNet a
/// UOV validator reference before `QuantumUOV`. `xrplf/quantum` leaves an ML-DSA-44 master out the same way
/// (`ValidatorList.cpp:65-81` there).
///
/// Since 2026-12-14 (xrpld 5f17c29, `validatorMasterKeyEnabled`, `PublicKey.cpp:365-380`): a SHRINCS key before
/// `QuantumShrincs` and a SLH-DSA key before `QuantumSphincs` wait too. An ML-DSA-65 key never waits: no rule ever makes
/// it a validator's ([`master_key_never`]).
pub fn master_key_waits(key: &[u8]) -> bool {
    (is_dilithium_key(key) && !quantum_enabled())
        || falcon_key_waits(key)
        || (profile() == Profile::AlphaNet && is_validator_reference(key) && !quantum_uov_enabled())
        || matches!(Algo::of(key), Some(a @ (Algo::SlhDsa | Algo::Shrincs)) if !a.enabled())
}

/// Whether a validator list's master key is one no rule ever accepts, so the list leaves it out under every rule set
/// ("Invalid node identity", `parseListEntries`, xrpld 5f17c29 `ValidatorList.cpp:87-140`): an ML-DSA-65 key, an
/// account key only (`validatorMasterKeyEnabled` falls to the rules-less `enabledPublicKeyType`, which refuses it,
/// `PublicKey.cpp:339-380`).
pub fn master_key_never(key: &[u8]) -> bool {
    Algo::of(key) == Some(Algo::MlDsa65)
}

/// The largest validator manifest a list may carry (`maxListedValidatorManifestBytes`, `Manifest.h:304-338`): 7,616
/// bytes with `Quantum`, 3,278 with `QuantumFalcon` alone, 358 otherwise. "A list carries no manifest with a uov key:
/// a validator's peers relay it" (`Manifest.h:307`): the smallest UOV manifest is 46,841 bytes. Every classic,
/// ML-DSA-44 or Falcon manifest an amendment allows fits its bound.
///
/// Since 2026-12-14 (xrpld 5f17c29, `Manifest.h:386-399`), checked first: 15,928 bytes with `QuantumSphincs`
/// (`kMaxSphincsManifestBytes`, `:326`), else 11,802 with `QuantumShrincs` (`kMaxShrincsManifestBytes`, `:302`).
/// AlphaNet's SHRINCS validators' manifests are 6,511 bytes.
pub fn max_listed_validator_manifest_bytes() -> usize {
    if quantum_sphincs_enabled() {
        return 15_928;
    }
    if quantum_shrincs_enabled() {
        return 11_802;
    }
    match (quantum_enabled(), quantum_falcon_enabled()) {
        (true, _) => 7616,
        (false, true) => 3278,
        (false, false) => 358,
    }
}

/// The largest manifest a peer may send (`TMManifests`) under the validated rules: 96,000 bytes with `QuantumUOV`, 7,616
/// with `Quantum`, else 358, whatever `QuantumFalcon` says (`maxManifestBytes`, AUF `Manifest.cpp:276-282`,
/// `Manifest.h:221, 249, 302`; read by `OverlayImpl::onManifests`, `OverlayImpl.cpp:705-711`). `xrplf/quantum` has the
/// same 7,616 and 358 (`maxManifestBytes(EnabledAlgorithms)`, its `Manifest.h:239-250`).
///
/// xrpld 5f17c29 keeps this bound as it was (`maxManifestBytes`, `Manifest.cpp:293-298`): none of `QuantumMLDSA65`,
/// `QuantumSphincs` and `QuantumShrincs` changes it, so without `QuantumUOV` a SHRINCS or SLH-DSA manifest from a peer is
/// over it (docs/post-quantum/three-algorithms-2026-12-14.md, Q3).
pub fn max_manifest_bytes() -> usize {
    if uov_enabled() {
        96_000
    } else if quantum_enabled() {
        7616
    } else {
        358
    }
}

// ---- ML-DSA-65, SLH-DSA-SHA2-128s and SHRINCS (xrpld 5f17c29, AlphaNet's build since 2026-12-13) ----------------
//
// Line numbers below are those of XRPLF/rippled @5f17c293ab ("X", `3.5.0-alphanet.3+5f17c29`), unless they say
// otherwise. docs/post-quantum/three-algorithms-2026-12-14.md maps every site.

/// An ML-DSA-65 public key: 1952 bytes, no header; `publicKeyType` knows it by its length alone (`PublicKey.cpp:314-315`).
pub const MLDSA65_PUBLIC_KEY_LEN: usize = 1952;
/// An ML-DSA-65 signature: exactly 3309 bytes (pq-crystals `verify_internal` refuses any other length).
pub const MLDSA65_SIGNATURE_LEN: usize = 3309;
/// A SLH-DSA-SHA2-128s public key: 33 bytes, `F5` ‖ the 32-byte FIPS 205 key (`PublicKey.cpp:293-294`).
pub const SLHDSA_PUBLIC_KEY_LEN: usize = 33;
/// The first byte of a SLH-DSA public key (`kSphincsPublicKeyHeader`, `Protocol.h:719`).
pub const SLHDSA_PUBLIC_KEY_HEADER: u8 = 0xF5;
/// A SLH-DSA-SHA2-128s signature: exactly 7856 bytes (`sphincsVerify`, `sphincs_keys.cpp:73-90`).
pub const SLHDSA_SIGNATURE_LEN: usize = 7856;
/// A SHRINCS public key: 49 bytes, `F7` ‖ the 48-byte key (`PublicKey.cpp:311-312`).
pub const SHRINCS_PUBLIC_KEY_LEN: usize = 49;
/// The first byte of a SHRINCS public key (`kShrincsPublicKeyHeader`, `Protocol.h:724`).
pub const SHRINCS_PUBLIC_KEY_HEADER: u8 = 0xF7;
/// The shortest SHRINCS signature xrpld takes: a stateful one (`kShrincsMinSignatureSize`, `PublicKey.h:135`).
pub const SHRINCS_MIN_SIGNATURE_LEN: usize = 548;
/// The longest stateful SHRINCS signature xrpld takes (`kShrincsMaxStatefulSignatureSize`, `PublicKey.h:140`).
pub const SHRINCS_MAX_STATEFUL_SIGNATURE_LEN: usize = 4619;
/// A stateless SHRINCS signature (`kShrincsStatelessSignatureSize`, `PublicKey.h:145`).
pub const SHRINCS_STATELESS_SIGNATURE_LEN: usize = 5777;

/// `QuantumMLDSA65`'s ID: SHA-512Half("QuantumMLDSA65") (`features.macro:172`).
pub const QUANTUM_MLDSA65_ID: [u8; 32] = [
    0x87, 0xF1, 0xA4, 0x98, 0x5B, 0xEF, 0x4F, 0xA7, 0x0A, 0xBF, 0xAE, 0x6D, 0xEA, 0x5C, 0x9A, 0x52, 0x53, 0xEB,
    0xD2, 0x82, 0x0A, 0x07, 0x5C, 0xF4, 0xDA, 0x4D, 0xF9, 0xEF, 0x80, 0xA0, 0xC2, 0x4E,
];
/// `QuantumSphincs`'s ID: SHA-512Half("QuantumSphincs") (`features.macro:173`).
pub const QUANTUM_SPHINCS_ID: [u8; 32] = [
    0x62, 0x04, 0x44, 0x1C, 0x29, 0xCB, 0x39, 0xB9, 0xD3, 0xCE, 0x30, 0xB1, 0xBC, 0xFA, 0xE3, 0x1A, 0xC4, 0xDE,
    0x9E, 0x37, 0xD9, 0x68, 0xC5, 0x04, 0x5F, 0x92, 0xCD, 0x30, 0x07, 0x64, 0x82, 0x23,
];
/// `QuantumShrincs`'s ID: SHA-512Half("QuantumShrincs") (`features.macro:174`).
pub const QUANTUM_SHRINCS_ID: [u8; 32] = [
    0xD9, 0x5A, 0x16, 0x51, 0x16, 0x7E, 0xC3, 0xC3, 0x4C, 0x8B, 0x60, 0x3B, 0x85, 0x0C, 0x71, 0x0B, 0x85, 0xEA,
    0xA8, 0x8F, 0xEF, 0x20, 0x7D, 0x84, 0x05, 0x09, 0x70, 0x64, 0xFE, 0x76, 0x0B, 0x89,
];

/// What the mempool answers for a transaction refused because `QuantumMLDSA65` is off. xrpld says "Invalid signature."
/// without verifying anything and caches no verdict (`mldsa65GatesSignature`, `apply.cpp:168-169`, `:366-370`).
pub const BEFORE_QUANTUM_MLDSA65: &str = "ML-DSA-65 key before QuantumMLDSA65";
/// The same for `QuantumSphincs` (`sphincsGatesSignature`, `apply.cpp:164-165`, `:360-364`).
pub const BEFORE_QUANTUM_SPHINCS: &str = "SLH-DSA-SHA2-128s (sphincs) key before QuantumSphincs";
/// The same for `QuantumShrincs` (`shrincsGatesSignature`, `apply.cpp:160-161`, `:354-358`).
pub const BEFORE_QUANTUM_SHRINCS: &str = "SHRINCS key before QuantumShrincs";

/// One of the three algorithms X added, as its `publicKeyType` names a key (`PublicKey.cpp:280-318`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algo {
    /// `KeyType::MLDSA65`: an account key only. Never a validator's, a manifest's, a publisher's or a node's.
    MlDsa65,
    /// `KeyType::Sphincs`: SLH-DSA-SHA2-128s.
    SlhDsa,
    /// `KeyType::Shrincs`.
    Shrincs,
}

impl Algo {
    /// Which of the three `key` is, if any: exactly 1952 bytes; 33 bytes starting `F5`; 49 bytes starting `F7`.
    pub fn of(key: &[u8]) -> Option<Self> {
        match key.len() {
            MLDSA65_PUBLIC_KEY_LEN => Some(Self::MlDsa65),
            SLHDSA_PUBLIC_KEY_LEN if key[0] == SLHDSA_PUBLIC_KEY_HEADER => Some(Self::SlhDsa),
            SHRINCS_PUBLIC_KEY_LEN if key[0] == SHRINCS_PUBLIC_KEY_HEADER => Some(Self::Shrincs),
            _ => None,
        }
    }

    /// Whether its amendment is enabled now ([`quantum_mldsa65_enabled`] and the others).
    pub fn enabled(self) -> bool {
        match self {
            Self::MlDsa65 => quantum_mldsa65_enabled(),
            Self::SlhDsa => quantum_sphincs_enabled(),
            Self::Shrincs => quantum_shrincs_enabled(),
        }
    }

    /// The mempool's reason for a transaction its gate refuses ([`BEFORE_QUANTUM_MLDSA65`] and the others).
    pub fn before(self) -> &'static str {
        match self {
            Self::MlDsa65 => BEFORE_QUANTUM_MLDSA65,
            Self::SlhDsa => BEFORE_QUANTUM_SPHINCS,
            Self::Shrincs => BEFORE_QUANTUM_SHRINCS,
        }
    }

    /// Its name in the engine's logs and tools.
    pub fn name(self) -> &'static str {
        match self {
            Self::MlDsa65 => "ML-DSA-65",
            Self::SlhDsa => "SLH-DSA-SHA2-128s",
            Self::Shrincs => "SHRINCS",
        }
    }
}

/// Whether `key` is an ML-DSA-65 key (1952 bytes).
pub fn is_mldsa65_key(key: &[u8]) -> bool {
    Algo::of(key) == Some(Algo::MlDsa65)
}

/// Whether `key` is a SLH-DSA-SHA2-128s key (33 bytes, `F5`).
pub fn is_slhdsa_key(key: &[u8]) -> bool {
    Algo::of(key) == Some(Algo::SlhDsa)
}

/// Whether `key` is a SHRINCS key (49 bytes, `F7`).
pub fn is_shrincs_key(key: &[u8]) -> bool {
    Algo::of(key) == Some(Algo::Shrincs)
}

/// The SHRINCS signature lengths xrpld takes: 548 to 4619 bytes (stateful) or exactly 5777 (stateless)
/// (`shrincsVerify`, `shrincs_keys.cpp:75-84`; the proposal check, `PeerImp.cpp:132-137`).
pub fn shrincs_signature_len_ok(len: usize) -> bool {
    (SHRINCS_MIN_SIGNATURE_LEN..=SHRINCS_MAX_STATEFUL_SIGNATURE_LEN).contains(&len) || len == SHRINCS_STATELESS_SIGNATURE_LEN
}

/// xrpld's ML-DSA-65 check (`xrpl_mldsa65_verify(sig, m, pk)`, `PublicKey.cpp:436-437`, `:615-616`): FIPS 204
/// ML-DSA.Verify, pure, empty context, over `message` as given, both for `verify` (the raw data) and `verifyDigest` (the
/// 32-byte digest). False for a key that is not 1952 bytes, a signature that is not exactly 3309 bytes or does not
/// decode, and a signature that does not match. Never panics.
pub fn mldsa65_verify(key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    use ml_dsa::MlDsa65;
    if key.len() != MLDSA65_PUBLIC_KEY_LEN || signature.len() != MLDSA65_SIGNATURE_LEN {
        return false;
    }
    let (Ok(encoded_key), Ok(encoded_sig)) = (
        EncodedVerifyingKey::<MlDsa65>::try_from(key),
        EncodedSignature::<MlDsa65>::try_from(signature),
    ) else {
        return false;
    };
    let Some(sig) = Signature::<MlDsa65>::decode(&encoded_sig) else {
        return false;
    };
    VerifyingKey::<MlDsa65>::decode(&encoded_key).verify_with_context(message, &[], &sig)
}

/// xrpld's `sphincsVerify(pk, m, sig)` (`sphincs_keys.cpp:73-90`): the signature exactly 7856 bytes, then FIPS 205
/// `slh_verify` (pure: M' = `00 00` ‖ M, empty context) with the 32 bytes after the `F5`, over `message` as given. xrpld
/// passes the raw data from `verify` (`PublicKey.cpp:613-614`) and the 32-byte digest from `verifyDigest` (`:434-435`).
/// Never panics.
pub fn slhdsa_verify(key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    use slh_dsa::{Sha2_128s, Signature as SlhSignature, VerifyingKey as SlhVerifyingKey};
    if !is_slhdsa_key(key) || signature.len() != SLHDSA_SIGNATURE_LEN {
        return false;
    }
    let (Ok(vk), Ok(sig)) = (
        SlhVerifyingKey::<Sha2_128s>::try_from(&key[1..]),
        SlhSignature::<Sha2_128s>::try_from(signature),
    ) else {
        return false;
    };
    vk.try_verify_with_context(message, &[], &sig).is_ok()
}

/// xrpld's `detail::shrincsVerify(pk, m, sig)` (`shrincs_keys.cpp:75-84`): the length gate
/// ([`shrincs_signature_len_ok`]), then `shrincs::verify(m, sig, b"", pk[1..])` (`crates/shrincs/src/lib.rs`) over
/// `message` **as given**. This is `verifyDigest`'s check (proposals, validations: `message` is the 32-byte digest,
/// `PublicKey.cpp:432-433`); for data use [`shrincs_verify`]. Never panics.
pub fn shrincs_verify_message(key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    if !is_shrincs_key(key) || !shrincs_signature_len_ok(signature.len()) {
        return false;
    }
    let Ok(pk) = <&[u8; 48]>::try_from(&key[1..]) else {
        return false;
    };
    xrpl_shrincs::verify(message, signature, b"", pk)
}

/// xrpld's `verify(pk, data, sig)` for a SHRINCS key (`PublicKey.cpp:611-612`): `verifyDigest(pk, SHA-512Half(data),
/// sig)`, so the SHRINCS message is the 32-byte SHA-512Half of the data (a transaction's `STX\0` ‖ fields, a manifest's
/// `MAN\0` ‖ fields, a list blob, a claim's `CLM\0` ‖ …).
pub fn shrincs_verify(key: &[u8], data: &[u8], signature: &[u8]) -> bool {
    shrincs_verify_message(key, &xrpl_core::crypto::signing::sha512_half(data), signature)
}

/// xrpld's `verify(pk, data, sig)` for the three (`PublicKey.cpp:611-616`): None when `key` is none of them. No
/// amendment is read: each caller gates as xrpld does at its site.
pub fn algo_verify(key: &[u8], data: &[u8], signature: &[u8]) -> Option<bool> {
    Some(match Algo::of(key)? {
        Algo::MlDsa65 => mldsa65_verify(key, data, signature),
        Algo::SlhDsa => slhdsa_verify(key, data, signature),
        Algo::Shrincs => shrincs_verify(key, data, signature),
    })
}

/// xrpld's `verifyDigest(pk, digest, sig)` for the three (`PublicKey.cpp:432-437`): the 32 digest bytes are the message
/// for each. None when `key` is none of them. No amendment is read.
pub fn algo_verify_digest(key: &[u8], digest: &[u8; 32], signature: &[u8]) -> Option<bool> {
    Some(match Algo::of(key)? {
        Algo::MlDsa65 => mldsa65_verify(key, digest, signature),
        Algo::SlhDsa => slhdsa_verify(key, digest, signature),
        Algo::Shrincs => shrincs_verify_message(key, digest, signature),
    })
}

/// 0 = follow the ledger (and the environment), 1 = forced off, 2 = forced on; one for each amendment.
static FORCE_MLDSA65: AtomicU8 = AtomicU8::new(0);
static FORCE_SPHINCS: AtomicU8 = AtomicU8::new(0);
static FORCE_SHRINCS: AtomicU8 = AtomicU8::new(0);

fn store_force(force: &AtomicU8, on: Option<bool>) {
    force.store(
        match on {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Ordering::Relaxed,
    );
}

/// The amendment's state as [`quantum_falcon_enabled`] reads `QuantumFalcon`'s: a force, else `var=1` in the
/// environment (for `[features]` with no validated ledger), else its ID in the Amendments object the native shadow
/// read last.
fn amendment_state(force: &AtomicU8, feature: &OnceLock<bool>, var: &str, id: &[u8; 32]) -> bool {
    match force.load(Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    if *feature.get_or_init(|| std::env::var(var).is_ok_and(|v| v == "1")) {
        return true;
    }
    crate::amendment_guard::enabled().is_some_and(|(_, ids)| ids.contains(id))
}

/// Tests only: the three switches below are process-wide and the unit tests run on several threads, so every unit test
/// that sets them holds this lock (`pq.rs`, `peer/handshake.rs`, `mempool/preflight.rs`).
#[cfg(test)]
pub(crate) static THREE_SWITCHES_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Force [`quantum_mldsa65_enabled`] for a test or a tool (`None` = follow the ledger again).
pub fn force_quantum_mldsa65(on: Option<bool>) {
    store_force(&FORCE_MLDSA65, on);
}

/// Force [`quantum_sphincs_enabled`] for a test or a tool (`None` = follow the ledger again).
pub fn force_quantum_sphincs(on: Option<bool>) {
    store_force(&FORCE_SPHINCS, on);
}

/// Force [`quantum_shrincs_enabled`] for a test or a tool (`None` = follow the ledger again).
pub fn force_quantum_shrincs(on: Option<bool>) {
    store_force(&FORCE_SHRINCS, on);
}

/// Whether ML-DSA-65 keys count now, as xrpld's `rules.enabled(featureQuantumMLDSA65)` in its validated rules; or
/// `XRPL_FEATURE_QUANTUM_MLDSA65=1`. Independent of every other amendment (`PublicKey.cpp:333-334`).
pub fn quantum_mldsa65_enabled() -> bool {
    static FEATURE: OnceLock<bool> = OnceLock::new();
    amendment_state(&FORCE_MLDSA65, &FEATURE, "XRPL_FEATURE_QUANTUM_MLDSA65", &QUANTUM_MLDSA65_ID)
}

/// Whether SLH-DSA keys count now (`featureQuantumSphincs`, `PublicKey.cpp:331-332`); or
/// `XRPL_FEATURE_QUANTUM_SPHINCS=1`.
pub fn quantum_sphincs_enabled() -> bool {
    static FEATURE: OnceLock<bool> = OnceLock::new();
    amendment_state(&FORCE_SPHINCS, &FEATURE, "XRPL_FEATURE_QUANTUM_SPHINCS", &QUANTUM_SPHINCS_ID)
}

/// Whether SHRINCS keys count now (`featureQuantumShrincs`, `PublicKey.cpp:329-330`); or
/// `XRPL_FEATURE_QUANTUM_SHRINCS=1`.
pub fn quantum_shrincs_enabled() -> bool {
    static FEATURE: OnceLock<bool> = OnceLock::new();
    amendment_state(&FORCE_SHRINCS, &FEATURE, "XRPL_FEATURE_QUANTUM_SHRINCS", &QUANTUM_SHRINCS_ID)
}

/// Whether `key` is one of the three and its amendment is off: what xrpld's `enabledPublicKeyType(key, rules)` refuses
/// of these keys (`PublicKey.cpp:329-334`).
pub fn algo_key_waits(key: &[u8]) -> bool {
    Algo::of(key).is_some_and(|a| !a.enabled())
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

    #[test]
    fn quantum_falcon_id_is_sha512_half_of_its_name() {
        assert_eq!(QUANTUM_FALCON_ID, xrpl_core::crypto::signing::sha512_half(b"QuantumFalcon"));
        assert_eq!(
            hex::encode_upper(QUANTUM_FALCON_ID),
            "8D0892BD662880DCB4ADA5A4B5D42C8CB6773E9C2A88FBBE63CBAC55B8CDA72D"
        );
        assert_eq!(crate::amendment_guard::amendment_id("QuantumFalcon"), hex::encode_upper(QUANTUM_FALCON_ID));
    }

    /// No forcing here (the flag is process-wide and other lib tests read it): only what holds whatever its state.
    #[test]
    fn a_falcon_key_is_897_bytes_starting_09_and_has_no_reference() {
        let (_, pk) = xrpl_falcon::keypair_from_xrpl_seed(&[0x33; 16]).expect("keygen");
        assert_eq!((pk.len(), pk[0]), (FALCON_PUBLIC_KEY_LEN, 0x09));
        assert!(is_falcon_key(&pk));
        let mut other = pk;
        other[0] = 0x0A; // xrpld: 897 bytes starting 0x0A is no key (Falcon.cpp:240-246 of xrplf/falcon)
        assert!(!is_falcon_key(&other));
        assert!(!is_falcon_key(&pk[..896]) && !is_falcon_key(&[pk.to_vec(), vec![0]].concat()));
        // Not an ML-DSA-44 key, not a reference, and no reference of its own (no F0/F1/F2 form for Falcon).
        assert!(!is_dilithium_key(&pk) && !is_dilithium_or_reference(&pk));
        assert_eq!((key_form(&pk), validator_reference(&pk)), (None, None));
        // Wrong lengths never verify and never panic, whatever the flag says.
        let sig = xrpl_falcon::sign(&*xrpl_falcon::keypair_from_xrpl_seed(&[0x33; 16]).unwrap().0, b"m", &[1; 40], &[2; 48])
            .expect("sign");
        assert!(falcon_verify(&pk, b"m", &sig));
        assert!(!falcon_verify(&pk, b"m", &sig[..665]));
        assert!(!falcon_verify(&pk, b"m", &[sig.to_vec(), vec![0]].concat()));
        assert!(!falcon_verify(&other, b"m", &sig));
        assert!(!falcon_verify(&[], b"m", &[]));
        assert!(!verify(&pk, b"m", &sig), "the ML-DSA-44 verifier never takes a Falcon key");
    }

    #[test]
    fn quantum_uov_id_is_sha512_half_of_its_name() {
        assert_eq!(QUANTUM_UOV_ID, xrpl_core::crypto::signing::sha512_half(b"QuantumUOV"));
        assert_eq!(hex::encode_upper(QUANTUM_UOV_ID), "B397C96A6B1C48824278F0D850D0A8C28CFDCFB0C6CB1225E29B2853674D542C");
        assert_eq!(crate::amendment_guard::amendment_id("QuantumUOV"), hex::encode_upper(QUANTUM_UOV_ID));
    }

    /// xrpld's first UOV vector (AUF `src/tests/libxrpl/protocol/UOV.cpp:53-65`): seed → key form, key id, references,
    /// signature. Nothing process-wide is touched (no profile, no map, no amendment), so this runs beside the other
    /// lib tests.
    #[test]
    fn a_uov_key_form_its_key_id_and_its_validator_reference() {
        use sha2::{Digest, Sha256};
        let seed = hex::decode("000102030405060708090A0B0C0D0E0F101112131415161718191A1B1C1D1E1F").unwrap();
        let form = xrpl_uov::key_form(&xrpl_uov::public_key(&seed).unwrap()).unwrap();
        assert_eq!((form.len(), form[0], form[1]), (UOV_KEY_FORM_LEN, 0xF0, UOV_TYPE));
        assert_eq!(hex::encode_upper(Sha256::digest(&form)), "4DCE7B4290E90E8CABC66177870BC0C509864F8476E49474EE548A57A9322234");
        assert!(is_uov_key_form(&form));
        assert_eq!(hex::encode_upper(uov_key_id(&form)), "6CC356BC0F87F99450C66C29043BC4EC314B4CDD");
        let r = validator_reference(&form).expect("a UOV key form has a validator reference");
        assert_eq!(hex::encode_upper(r), "F2F10881923F92FF762D348289F532EEA5EA4E74CA885EFE128E40040BDC100DA7");
        assert_eq!(manifest_key_name(&form), r.to_vec(), "a manifest names a UOV key by its reference");
        // Not key forms: the raw key, another type byte, a byte short, a byte long. None has a reference of its own.
        let mut other = form.clone();
        other[1] = 0x02;
        for not_form in [&form[2..], &other[..], &form[..form.len() - 1], &[form.clone(), vec![0]].concat()[..]] {
            assert!(!is_uov_key_form(not_form) && validator_reference(not_form).is_none());
            assert_eq!(manifest_key_name(not_form), not_form.to_vec());
        }
        // The signature over the 32-byte message, as xrpld's vector gives it; 134 and 136 bytes never verify.
        let message = b"xrpld uov test vector message 0.";
        let sig = hex::decode(concat!(
            "59499B80EE9FBB1E322E5AD748CCF39FC4EF38BE3D636579714029F6A3CB71522BB8699EADABCFC3EE9E",
            "648CDD1FD4B3ED76CDA68C2D7AFDA7A2DDFF51B62DEB549EF4AF2E4252647C15A9E2999C472098D5A5DE",
            "E2E4521368FA2136E7DCA0E9354990E608C1C5C9C0F723D48B98F840BC251F36269DC5A0A1A2A3A4A5A6",
            "A7A8A9AAABACADAEAF"
        ))
        .unwrap();
        assert_eq!(sig.len(), UOV_SIGNATURE_LEN);
        assert!(uov_verify(&form, message, &sig));
        assert!(uov_verify_digest(&form, message, &sig), "a 32-byte message is a digest");
        assert!(!uov_verify(&form, message, &sig[..134]) && !uov_verify(&form, message, &[sig.clone(), vec![0]].concat()));
        assert!(!uov_verify(&form[2..], message, &sig), "the raw key is not a key form");
        assert!(!uov_verify(&form, b"xrpld uov test vector message 1.", &sig));
        // Neither the ML-DSA-44 nor the Falcon verifier takes a UOV key form.
        assert!(!verify(&form, message, &sig) && !falcon_verify(&form, message, &sig));
        assert!(!is_dilithium_key(&form) && !is_falcon_key(&form) && !is_dilithium_or_reference(&form));
    }

    #[test]
    fn the_two_profiles_number_the_same_items_differently() {
        assert_eq!((QUANTUM_NUMBERS.pq_key_set, ALPHANET_NUMBERS.pq_key_set), (96, 242));
        assert_eq!((QUANTUM_NUMBERS.set_manifest, ALPHANET_NUMBERS.set_manifest), (97, 253));
        assert_eq!((QUANTUM_NUMBERS.pq_public_key_entry, ALPHANET_NUMBERS.pq_public_key_entry), (0x0092, 0x0214));
        assert_eq!((QUANTUM_NUMBERS.pq_public_key_space, ALPHANET_NUMBERS.pq_public_key_space), (0x6B, 0x38));
        assert_eq!((QUANTUM_NUMBERS.ter_no_pq_key, ALPHANET_NUMBERS.ter_no_pq_key), (-80, -1));
        assert_eq!((QUANTUM_NUMBERS.key_form_type, ALPHANET_NUMBERS.key_form_type), (0x02, 0x01));
        assert_eq!((QUANTUM_NUMBERS.manifest_entry, ALPHANET_NUMBERS.manifest_entry), (0x004D, 0x021A));
        assert_eq!((QUANTUM_NUMBERS.manifest_space, ALPHANET_NUMBERS.manifest_space), (b'M', b'&'));
        assert_eq!((QUANTUM_NUMBERS.manifest_id, ALPHANET_NUMBERS.manifest_id), ((5, 43), (5, 239)));
        // Each set lists its own PQKeySignature as unsigned, and AlphaNet's also PasskeySignature; nothing else
        // differs.
        let differ: Vec<_> =
            QUANTUM_NUMBERS.not_signing.iter().zip(ALPHANET_NUMBERS.not_signing.iter()).filter(|(a, b)| a != b).collect();
        assert_eq!(differ, vec![(&(7, 53), &(7, 247))]);
        assert_eq!(ALPHANET_NUMBERS.not_signing[QUANTUM_NUMBERS.not_signing.len()..], [(14, 254)]);
    }

    // ---- ML-DSA-65, SLH-DSA-SHA2-128s and SHRINCS (xrpld 5f17c29) ----

    /// Each ID is SHA-512Half of the amendment's name (`features.macro:172-174`), and the guard computes the same.
    #[test]
    fn the_three_amendment_ids() {
        for (name, id) in [
            ("QuantumMLDSA65", QUANTUM_MLDSA65_ID),
            ("QuantumSphincs", QUANTUM_SPHINCS_ID),
            ("QuantumShrincs", QUANTUM_SHRINCS_ID),
        ] {
            assert_eq!(xrpl_core::crypto::signing::sha512_half(name.as_bytes()), id, "{name}");
            assert_eq!(crate::amendment_guard::amendment_id(name), hex::encode_upper(id));
        }
    }

    /// `publicKeyType`'s exact bytes (`PublicKey.cpp:280-318`), and their neighbours, which are none of the three.
    #[test]
    fn the_three_key_types_by_their_bytes() {
        let key = |first: u8, len: usize| {
            let mut k = vec![0x42; len];
            k[0] = first;
            k
        };
        assert_eq!(Algo::of(&key(0x42, 1952)), Some(Algo::MlDsa65));
        assert_eq!(Algo::of(&key(0xF5, 1952)), Some(Algo::MlDsa65), "ML-DSA-65 by its length alone");
        assert_eq!(Algo::of(&key(0xF5, 33)), Some(Algo::SlhDsa));
        assert_eq!(Algo::of(&key(0xF7, 49)), Some(Algo::Shrincs));
        for k in [
            key(0x42, 1951),
            key(0x42, 1953),
            key(0xF7, 33),
            key(0xF2, 33),
            key(0xED, 33),
            key(0x02, 33),
            key(0xF5, 32),
            key(0xF5, 34),
            key(0xF5, 49),
            key(0xF6, 49),
            key(0xF7, 48),
            key(0xF7, 50),
            key(0x09, 897),
            key(0x42, 1312),
        ] {
            assert_eq!(Algo::of(&k), None, "{} bytes starting {:02X}", k.len(), k[0]);
        }
        assert!(Algo::of(&[]).is_none());
        // ML-DSA-44, Falcon-512 and UOV keys are still theirs.
        assert!(is_dilithium_key(&key(0x42, 1312)) && is_falcon_key(&key(0x09, 897)));
    }

    /// The length rules come before any decoding (`shrincs_keys.cpp:75-84`; `sphincs_keys.cpp:73-90`; ML-DSA-65's
    /// `verify_internal`): a wrong length is false whatever the bytes.
    #[test]
    fn the_three_signature_lengths() {
        for (len, ok) in [(547, false), (548, true), (4619, true), (4620, false), (5776, false), (5777, true), (5778, false)] {
            assert_eq!(shrincs_signature_len_ok(len), ok, "{len}");
        }
        let mut slh = vec![0xF5];
        slh.extend_from_slice(&[7; 32]);
        let mut shr = vec![0xF7];
        shr.extend_from_slice(&[7; 48]);
        let ml = vec![7; 1952];
        for n in [0, 3308, 3310] {
            assert!(!mldsa65_verify(&ml, b"m", &vec![0; n]));
        }
        for n in [0, 7855, 7857] {
            assert!(!slhdsa_verify(&slh, b"m", &vec![0; n]));
        }
        for n in [0, 547, 4620, 5776, 5778] {
            assert!(!shrincs_verify(&shr, b"m", &vec![0; n]));
        }
        // A well-sized signature of zeros does not verify either, and nothing panics.
        assert!(!mldsa65_verify(&ml, b"m", &[0; 3309]));
        assert!(!slhdsa_verify(&slh, b"m", &[0; 7856]));
        assert!(!shrincs_verify(&shr, b"m", &[0; 5777]));
        assert!(!shrincs_verify(&shr, b"m", &[0; 548]));
        // The dispatchers name no other key.
        assert_eq!(algo_verify(&[0x02; 33], b"m", &[0; 64]), None);
        assert_eq!(algo_verify_digest(&[0x09; 897], &[0; 32], &[0; 666]), None);
    }

    /// xrpld's own SHRINCS vector (its tests at `a867de5e6`, `PublicKey_test`): the account key's stateful signature at
    /// counter 0 (548 bytes), over SHA-512Half("SHRINCS stateful"), which `verify` takes as data. Public key and
    /// signature only; no seed is carried.
    #[test]
    fn xrplds_stateful_shrincs_vector() {
        let pk = hex::decode(XRPLD_SHRINCS_ACCOUNT_KEY).unwrap();
        let sig = hex::decode(XRPLD_SHRINCS_STATEFUL_SIGNATURE).unwrap();
        assert_eq!((pk.len(), sig.len()), (49, 548));
        assert!(shrincs_verify(&pk, b"SHRINCS stateful", &sig));
        let digest = xrpl_core::crypto::signing::sha512_half(b"SHRINCS stateful");
        assert_eq!(algo_verify_digest(&pk, &digest, &sig), Some(true), "verify = verifyDigest of the SHA-512Half");
        assert!(!shrincs_verify_message(&pk, b"SHRINCS stateful", &sig), "the raw message is not what was signed");
        let mut bad = sig.clone();
        bad[300] ^= 1;
        assert!(!shrincs_verify(&pk, b"SHRINCS stateful", &bad));
        assert!(!shrincs_verify(&pk, b"SHRINCS stateful", &sig[..547]));
        let mut other_header = pk.clone();
        other_header[0] = 0xF6;
        assert!(!shrincs_verify(&other_header, b"SHRINCS stateful", &sig));
    }

    /// The account key of xrpld's SHRINCS test vectors (`rp4sjGtLGKoMGNri5vHmhx93U3hMW7gkAj`), structure `00 1F`.
    const XRPLD_SHRINCS_ACCOUNT_KEY: &str = "F74526AC2F0C2CAEE6FD6CE52E362E8B09ADCB2C1D64112F1A037BBDC3659CAF3C758F54C69FB4F52AC9D82880941A69A2";
    /// Its stateful signature at counter 0 of SHA-512Half("SHRINCS stateful").
    const XRPLD_SHRINCS_STATEFUL_SIGNATURE: &str = "FECAC3326F79F3DB43703C89B7BF0B344E010044BE5B8745F93045034C53C1687FABD6ADC0D4E9BEE7AB6BB4963A9FC079F0F928232ED360970FAA7C8D1F9591DE04EA56182EEB7EAB6CC34969F91F57192473E0FCD6587C664CC4811444046E2CED159425B2A520049D33C30D1A4D0F231041FE523915192E6C91735F24A07C72FF8163D751B6DDA91E4CCEA443EB306B6E8C86A3A19BBB07C78657EAFE52E6B93209EB8183B35D7C85E76587F0F16EE76C49397A36AF3C8764D8F2FE099D77B0C597B1618463028B429D48C951883F28D050CB8F4DE9DCA9D4AE179BE1909A9056CA6CB1172C2B3E379609788A7162571ECDA3F57E6FC50312C483D6D67A118C5D83C16C39F2C1E127B922FCA5C4324FC61271B0FEB6D432D78171C6C53542D0148C2C3FAC0D3F49DDED0B6F10711C1946FFBAEE81C931202DE542E15357E4588710B38F492380A584D66A940F09DE7A22852FCD137E2270EE12B31B456214FE51C72651AB2CC368621C6DB209C5C1494FE05AC4A3C2A5985EEBBAEB4428E1A586963554ADFA1A222286CBA90DF3C564D86A3D48BE007C181DADB18D57309365124387E1B58706B99B7231C064CD1DEF35C3C80368B8FC6A49FEBC7BE324031A2BC89584BB55B5183891BB004953508F4D70A7E7C47199490DB21CBF1B94372697EEB8E32A380269ACA65BF146991A31F692F1215299DFC9382D0B57C2155F19BDA670403568AD5FFAB1D14CE96D12E8046B1EB89B58F3B2EDFE3443E7471F726A0ECF";

    /// Each gate reads its own amendment only.
    #[test]
    fn the_three_gates_are_independent() {
        let _g = THREE_SWITCHES_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut slh = vec![0xF5];
        slh.extend_from_slice(&[7; 32]);
        let mut shr = vec![0xF7];
        shr.extend_from_slice(&[7; 48]);
        let ml = vec![7; 1952];
        let all = |on: Option<bool>| {
            force_quantum_mldsa65(on);
            force_quantum_sphincs(on);
            force_quantum_shrincs(on);
        };
        all(Some(false));
        assert!(algo_key_waits(&ml) && algo_key_waits(&slh) && algo_key_waits(&shr));
        assert!(master_key_waits(&slh) && master_key_waits(&shr) && !master_key_waits(&ml));
        assert!(master_key_never(&ml) && !master_key_never(&slh) && !master_key_never(&shr));
        force_quantum_shrincs(Some(true));
        assert!(!algo_key_waits(&shr) && algo_key_waits(&slh) && algo_key_waits(&ml));
        assert!(!master_key_waits(&shr) && master_key_waits(&slh));
        all(Some(true));
        assert!(!algo_key_waits(&ml) && !algo_key_waits(&slh) && !algo_key_waits(&shr));
        all(None);
    }
}
