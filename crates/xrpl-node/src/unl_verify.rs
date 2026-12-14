//! unl_verify — va-06 (roadmap S3): publisher-verified UNL.
//!
//! `unl_fetch` downloads a validator list and, until now, believed it. This
//! module makes the list prove itself, exactly as rippled's ValidatorList
//! does before trusting a fetched blob:
//!
//!   1. the publisher's MASTER key matches the operator's pin
//!      (`XRPL_UNL_PINNED_KEY`, optional — unpinned runs still verify 2-5),
//!   2. the publisher's manifest binds master → ephemeral signing key, with
//!      BOTH signatures checked over `'MAN\0' ‖ fields-minus-both-signatures`
//!      (rippled `Manifest::verify`: addWithoutSigningFields omits
//!      sfSignature and sfMasterSignature; ed25519 signs the raw prefixed
//!      message, secp256k1 its sha512Half digest — the S1/S2 dispatch),
//!   3. the blob signature verifies under that ephemeral key over the raw
//!      base64-decoded blob bytes,
//!   4. the blob has not expired,
//!   5. each validator entry's own manifest verifies and binds the entry's
//!      master key before its signing key is believed (closes unl.rs
//!      SECURITY(7.5) for fetched lists — an unverifiable manifest keeps the
//!      master key trusted but yields no signing key).
//!
//! Sequence monotonicity and last-good persistence live with the fetcher
//! (`unl_fetch::fetch_default_unl_verified`), which owns the IO.

use serde_json::Value;

use crate::consensus::sig_verify::{field_value_len, read_field_header};
use crate::unl_fetch::UnlEntry;
use xrpl_core::crypto::signing::sha512_half;

const HASH_PREFIX_MANIFEST: [u8; 4] = [0x4D, 0x41, 0x4E, 0x00]; // 'MAN\0'

/// Seconds between the Unix and Ripple epochs (2000-01-01).
const RIPPLE_EPOCH: u64 = 946_684_800;

/// A fetched list that survived every check.
#[derive(Debug)]
pub struct VerifiedUnl {
    /// Hex master key of the publisher (upper case).
    pub publisher: String,
    pub sequence: u64,
    /// Ripple-epoch seconds.
    pub expiration: u64,
    pub entries: Vec<UnlEntry>,
    /// Validator entries whose own manifest failed verification (their
    /// signing key was withheld; the master key is still listed).
    pub manifests_rejected: u32,
    /// Feature `pq`: validator entries left out of `entries` because their master key's algorithm waits for an
    /// amendment that is off: a Falcon-512 key before QuantumFalcon, an ML-DSA-44 key before Quantum, and on AlphaNet's
    /// rules a UOV validator reference before QuantumUOV ([`crate::pq::master_key_waits`]). xrpld leaves such a key out
    /// of a list ("Invalid node identity", `parseListEntries`, ValidatorList.cpp:82-110) and out of its trusted keys
    /// (`updateTrusted`, :2275-2292) until the amendment, so its quorum is counted without them; it re-parses the
    /// stored lists in the first round with the amendment (:2182-2187). Here a list verified again later
    /// (`XRPL_UNL_REFRESH=1`) picks them up. (Until 2026-12-08 an ML-DSA-44 master stayed in `entries` before Quantum,
    /// with its signing key withheld.)
    #[cfg(feature = "pq")]
    pub masters_waiting: u32,
    /// Feature `pq`: the listed validators' manifests that verified and name their entry's master key, as received.
    /// xrpld applies a list's manifests to its manifest cache, `Uncapped` (`ValidatorList.cpp:1114-1134` in AUF);
    /// [`crate::manifests`] does the same with these.
    #[cfg(feature = "pq")]
    pub manifests: Vec<Vec<u8>>,
}

/// A manifest STObject split for verification.
pub struct SplitManifest {
    pub master_key: Vec<u8>,
    pub signing_key: Option<Vec<u8>>,
    pub sequence: u32,
    master_sig: Vec<u8>,
    sig: Option<Vec<u8>>,
    /// `'MAN\0' ‖ fields-minus-both-signatures`, original byte order kept.
    preimage: Vec<u8>,
}

/// ed25519 verifies the raw message; secp256k1 verifies its sha512Half
/// digest — rippled's key-type dispatch, shared with S1/S2.
fn verify_key_sig(key: &[u8], msg: &[u8], sig: &[u8]) -> bool {
    if key.len() == 33 && key[0] == 0xED {
        return matches!(xrpl_core::crypto::ed25519::verify(key, msg, sig), Ok(true));
    }
    if key.len() == 33 && (key[0] == 0x02 || key[0] == 0x03) {
        let digest = sha512_half(msg);
        return matches!(xrpl_core::crypto::secp256k1::verify(key, &digest, sig), Ok(true));
    }
    #[cfg(feature = "pq")]
    if crate::pq::is_dilithium_key(key) {
        // rippled Manifest::verify / ValidatorList::verify → verify(): ML-DSA over the raw message ('MAN\0' ‖
        // fields, or the list blob), as Ed25519. Only once Quantum is enabled (ValidatorList.cpp:1130
        // manifestKeysEnabled; before it the manifest or list is Invalid).
        return crate::pq::quantum_enabled() && crate::pq::verify(key, msg, sig);
    }
    #[cfg(feature = "pq")]
    if crate::pq::is_falcon_key(key) {
        // xrpld (xrplf/alphanet-uov-falcon @8b755aec22): Manifest::verify and the list's blob check call `verify`,
        // which runs `verifyFalcon` over the raw message ('MAN\0' ‖ fields, or the list blob), exactly 666 bytes
        // (PublicKey.cpp:456-457). A manifest or publisher manifest with a Falcon key counts only once QuantumFalcon
        // is enabled (`manifestKeysEnabled`, Manifest.cpp:211-232; ValidatorList.cpp:1170-1208).
        return crate::pq::quantum_falcon_enabled() && crate::pq::falcon_verify(key, msg, sig);
    }
    #[cfg(feature = "pq")]
    if crate::pq::is_uov_key_form(key) {
        // xrpld (xrplf/alphanet-uov-falcon @8b755aec22): a manifest holds a UOV key as its 46,593-byte key form, and
        // Manifest::verify and the list's blob check run `pq::verify` with that form over the raw message ('MAN\0' ‖
        // fields, or the list blob), exactly 135 bytes (Manifest.cpp:318-340; ValidatorList.cpp:66-76). A UOV key counts
        // only once QuantumUOV is enabled (`manifestKeysEnabled`, Manifest.cpp:212-237), and only on AlphaNet's rules:
        // `xrplf/quantum` has no UOV.
        return crate::pq::uov_enabled() && crate::pq::uov_verify(key, msg, sig);
    }
    #[cfg(feature = "pq")]
    if let Some(algo) = crate::pq::Algo::of(key) {
        // xrpld 5f17c29: `Manifest::verify` and the list's blob check call `verify` (Manifest.cpp:324-360;
        // ValidatorList.cpp:66-77): SLH-DSA over the raw message, SHRINCS over its SHA-512Half (PublicKey.cpp:611-614).
        // A SHRINCS key counts only once QuantumShrincs is enabled, a SLH-DSA key once QuantumSphincs is
        // (`manifestKeysEnabled`, Manifest.cpp:213-243; ValidatorList.cpp:1228). An ML-DSA-65 key is no manifest key
        // (`manifestKey`, Manifest.cpp:74-86), and so signs no list either.
        return algo != crate::pq::Algo::MlDsa65 && algo.enabled() && crate::pq::algo_verify(key, msg, sig) == Some(true);
    }
    false
}

/// Manifests travel as base64 in several paddings; try the same three
/// engines `unl_fetch::parse_manifest_signing_key` learned to accept.
pub fn decode_b64(s: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(s))
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(s))
        .ok()
}

/// Split a manifest STObject: keys, sequence, both signatures, and the
/// signing preimage. None = malformed.
pub fn split_manifest(bytes: &[u8]) -> Option<SplitManifest> {
    let mut preimage = Vec::with_capacity(4 + bytes.len());
    preimage.extend_from_slice(&HASH_PREFIX_MANIFEST);
    let mut master_key: Option<Vec<u8>> = None;
    let mut signing_key: Option<Vec<u8>> = None;
    let mut master_sig: Option<Vec<u8>> = None;
    let mut sig: Option<Vec<u8>> = None;
    let mut sequence: Option<u32> = None;

    let mut i = 0;
    while i < bytes.len() {
        let (t, f, hdr) = read_field_header(bytes, i)?;
        let (vlen, pfx) = field_value_len(bytes, i + hdr, t)?;
        let end = i + hdr + pfx + vlen;
        if end > bytes.len() {
            return None;
        }
        let value = &bytes[i + hdr + pfx..end];
        match (t, f) {
            (7, 6) => sig = Some(value.to_vec()),            // sfSignature
            (7, 18) => master_sig = Some(value.to_vec()),    // sfMasterSignature
            _ => {
                preimage.extend_from_slice(&bytes[i..end]);
                match (t, f) {
                    (7, 1) => master_key = Some(value.to_vec()), // sfPublicKey
                    (7, 3) => signing_key = Some(value.to_vec()), // sfSigningPubKey
                    (2, 4) => sequence = <[u8; 4]>::try_from(value).ok().map(u32::from_be_bytes),
                    _ => {}
                }
            }
        }
        i = end;
    }

    Some(SplitManifest {
        master_key: master_key?,
        signing_key,
        sequence: sequence?,
        master_sig: master_sig?,
        sig,
        preimage,
    })
}

/// Verify a manifest's signature chain. A sequence of `u32::MAX` is a master
/// key REVOCATION: the manifest may verify, but it must never yield a
/// signing key.
pub fn verify_manifest(bytes: &[u8]) -> Result<SplitManifest, String> {
    let m = split_manifest(bytes).ok_or("manifest: malformed STObject")?;
    if !verify_key_sig(&m.master_key, &m.preimage, &m.master_sig) {
        return Err("manifest: master signature invalid".into());
    }
    if m.sequence == u32::MAX {
        return Err("manifest: master key revoked (sequence = 2^32-1)".into());
    }
    let sk = m.signing_key.as_deref().ok_or("manifest: no SigningPubKey")?;
    let esig = m.sig.as_deref().ok_or("manifest: no ephemeral Signature")?;
    // Feature pq: a UOV master key signs only for a UOV signing key (`manifestKeysEnabled`: a master held as a key form
    // needs a signing key held as one, xrplf/alphanet-uov-falcon Manifest.cpp:212-237).
    #[cfg(feature = "pq")]
    if crate::pq::is_uov_key_form(&m.master_key) && !crate::pq::is_uov_key_form(sk) {
        return Err("manifest: a UOV master key signs only for a UOV signing key".into());
    }
    if !verify_key_sig(sk, &m.preimage, esig) {
        return Err("manifest: ephemeral signature invalid".into());
    }
    Ok(m)
}

/// A manifest as a manifest cache takes it (feature `pq`): [`verify_manifest`]'s checks, under the same amendments,
/// except that a **revocation** (sequence 2^32-1) is accepted on its master signature alone, and must then carry no
/// signing key and no ephemeral signature (`deserializeManifest`, `Manifest.cpp:163-172` in AUF). xrpld's
/// `ManifestCache::applyManifest` keeps a revocation as the master key's final manifest (`Manifest.cpp:693-703`).
/// Also refused, as `deserializeManifest` refuses them: a `Version` other than 0 (`:133-135`) and a signing key equal
/// to the master key (`:191-193`).
#[cfg(feature = "pq")]
pub fn verify_manifest_or_revocation(bytes: &[u8]) -> Result<SplitManifest, String> {
    let m = split_manifest(bytes).ok_or("manifest: malformed STObject")?;
    let mut i = 0;
    while i < bytes.len() {
        let (t, f, hdr) = read_field_header(bytes, i).ok_or("manifest: malformed STObject")?;
        let (vlen, pfx) = field_value_len(bytes, i + hdr, t).ok_or("manifest: malformed STObject")?;
        if (t, f) == (1, 16) && bytes.get(i + hdr..i + hdr + vlen) != Some(&[0, 0][..]) {
            return Err("manifest: version is not 0".into());
        }
        i += hdr + pfx + vlen;
    }
    if m.sequence != u32::MAX {
        if m.signing_key.as_deref() == Some(m.master_key.as_slice()) {
            return Err("manifest: the signing key is the master key".into());
        }
        return verify_manifest(bytes);
    }
    if m.signing_key.is_some() || m.sig.is_some() {
        return Err("manifest: a revocation names a signing key or carries its signature".into());
    }
    if !verify_key_sig(&m.master_key, &m.preimage, &m.master_sig) {
        return Err("manifest: master signature invalid".into());
    }
    Ok(m)
}

/// The manifest a `SetManifest` carries (feature `pq`), checked as xrpld's `checkManifestAuthority` does
/// (`apply.cpp:83-94`): `deserializeManifest` with every compiled algorithm and no amendment read
/// (`Manifest.cpp:66-72`), then `Manifest::verify` (`Manifest.cpp:217-234`). Unlike [`verify_manifest`]:
/// - an ML-DSA-44 key verifies whatever Quantum's state (a SetManifest that needs Quantum is refused at preflight,
///   `temDISABLED`, which the mempool does not run);
/// - a revocation (sequence 2^32-1, no signing key, no ephemeral signature) verifies on its master signature alone.
///
/// The `Domain` format check (`isProperlyFormedTomlDomain`) is not repeated here.
#[cfg(feature = "pq")]
pub fn verify_set_manifest_manifest(bytes: &[u8]) -> Result<SplitManifest, String> {
    let m = split_manifest(bytes).ok_or("manifest: malformed STObject")?;
    // Version (UInt16 16): absent or 0 (Manifest.cpp:111-113). split_manifest has walked the fields already.
    let mut i = 0;
    while i < bytes.len() {
        let (t, f, hdr) = read_field_header(bytes, i).ok_or("manifest: malformed STObject")?;
        let (vlen, pfx) = field_value_len(bytes, i + hdr, t).ok_or("manifest: malformed STObject")?;
        if (t, f) == (1, 16) && bytes[i + hdr..i + hdr + vlen] != [0, 0] {
            return Err("manifest: version is not 0".into());
        }
        i += hdr + pfx + vlen;
    }
    // Keys any compiled algorithm accepts in the role: master ValidatorMaster|PublisherKey, signing
    // ValidatorSigning|PublisherKey, so secp256k1, Ed25519 (PublisherKey) and ML-DSA-44 (key_algorithms.macro:35-68).
    // AlphaNet's branch also compiles Falcon-512 and UOV: `manifestKey` takes a UOV key form and every key
    // `publicKeyType` knows, a Falcon key among them (xrplf/alphanet-uov-falcon Manifest.cpp:71-86, PublicKey.cpp:270-296).
    // xrpld 5f17c29 compiles SLH-DSA and SHRINCS too: `manifestKey` takes either, and refuses an ML-DSA-65 key
    // (Manifest.cpp:74-86).
    let alphanet = crate::pq::profile() == crate::pq::Profile::AlphaNet;
    let known = |k: &[u8]| {
        (k.len() == 33 && matches!(k[0], 0x02 | 0x03 | 0xED))
            || crate::pq::is_dilithium_key(k)
            || (alphanet && (crate::pq::is_falcon_key(k) || crate::pq::is_uov_key_form(k)))
            || (alphanet && matches!(crate::pq::Algo::of(k), Some(crate::pq::Algo::SlhDsa | crate::pq::Algo::Shrincs)))
    };
    if !known(&m.master_key) {
        return Err("manifest: master key of no known type".into());
    }
    if !verify_key_sig_compiled(&m.master_key, &m.preimage, &m.master_sig) {
        return Err("manifest: master signature invalid".into());
    }
    if m.sequence == u32::MAX {
        // A revocation names no signing key and carries no ephemeral signature (Manifest.cpp:140-148).
        return if m.signing_key.is_none() && m.sig.is_none() { Ok(m) } else { Err("manifest: malformed revocation".into()) };
    }
    let sk = m.signing_key.as_deref().ok_or("manifest: no SigningPubKey")?;
    let esig = m.sig.as_deref().ok_or("manifest: no ephemeral Signature")?;
    if !known(sk) || sk == m.master_key.as_slice() {
        return Err("manifest: signing key of no known type, or the master key".into());
    }
    if !verify_key_sig_compiled(sk, &m.preimage, esig) {
        return Err("manifest: ephemeral signature invalid".into());
    }
    Ok(m)
}

/// [`verify_key_sig`] with every compiled algorithm and no amendment read (feature `pq`): ML-DSA-44, and on AlphaNet's
/// rules Falcon-512 and UOV too (`Manifest::verify`, xrplf/alphanet-uov-falcon Manifest.cpp:308-345).
#[cfg(feature = "pq")]
fn verify_key_sig_compiled(key: &[u8], msg: &[u8], sig: &[u8]) -> bool {
    if crate::pq::is_dilithium_key(key) {
        return crate::pq::verify(key, msg, sig);
    }
    if crate::pq::profile() == crate::pq::Profile::AlphaNet {
        if crate::pq::is_falcon_key(key) {
            return crate::pq::falcon_verify(key, msg, sig);
        }
        if crate::pq::is_uov_key_form(key) {
            return crate::pq::uov_verify(key, msg, sig);
        }
        // xrpld 5f17c29: SLH-DSA and SHRINCS with no amendment read (`checkManifestAuthority`, apply.cpp:102-112).
        if matches!(crate::pq::Algo::of(key), Some(crate::pq::Algo::SlhDsa | crate::pq::Algo::Shrincs)) {
            return crate::pq::algo_verify(key, msg, sig) == Some(true);
        }
    }
    verify_key_sig(key, msg, sig)
}

/// A validator manifest a list carries. Feature `pq`: first held to `maxListedValidatorManifestBytes` (7,616 bytes with
/// Quantum, 3,278 with QuantumFalcon alone, 358 otherwise), as xrpld parses it (`parseListEntries`,
/// xrplf/alphanet-uov-falcon ValidatorList.cpp:113-125; `Manifest.h:304-338`), so a UOV validator's manifest (46,841
/// bytes or more) is never taken from a list: "a validator's peers relay it". Every manifest any amendment lets a
/// list carry fits its bound, so nothing else changes.
fn listed_manifest(bytes: &[u8]) -> Result<SplitManifest, String> {
    #[cfg(feature = "pq")]
    if bytes.len() > crate::pq::max_listed_validator_manifest_bytes() {
        return Err(format!("manifest: {} bytes, over the bound of a manifest a list carries", bytes.len()));
    }
    verify_manifest(bytes)
}

/// The name a list gives a validator whose manifest has master key `key`: a UOV master by its 33-byte reference
/// (feature `pq`), any other by itself.
fn listed_master_name(key: &[u8]) -> Vec<u8> {
    #[cfg(feature = "pq")]
    return crate::pq::manifest_key_name(key);
    #[cfg(not(feature = "pq"))]
    key.to_vec()
}

/// Verify one fetched validator-list document end to end (checks 1-5 above).
/// `pinned_master_hex` = the operator's pin, one publisher master key or several
/// separated by commas (vl.ripple.com and unl.xrplf.org sign with different
/// keys); None still verifies everything except the pin itself.
pub fn verify_vl(body: &Value, pinned_master_hex: Option<&str>) -> Result<VerifiedUnl, String> {
    let now_ripple = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().saturating_sub(RIPPLE_EPOCH))
        .unwrap_or(0);
    verify_vl_at(body, pinned_master_hex, now_ripple)
}

/// [`verify_vl`] at a given time (seconds since the Ripple epoch), for the expiry check.
pub fn verify_vl_at(body: &Value, pinned_master_hex: Option<&str>, now_ripple: u64) -> Result<VerifiedUnl, String> {
    let publisher = body
        .get("public_key")
        .and_then(|v| v.as_str())
        .ok_or("vl: no public_key")?
        .to_uppercase();
    if let Some(pin) = pinned_master_hex {
        if !pin.split(',').map(str::trim).any(|p| p.eq_ignore_ascii_case(&publisher)) {
            return Err(format!(
                "vl: publisher {} does not match pinned key {}",
                &publisher[..12.min(publisher.len())],
                &pin[..12.min(pin.len())]
            ));
        }
    }

    let manifest_b64 = body.get("manifest").and_then(|v| v.as_str()).ok_or("vl: no manifest")?;
    let manifest_bytes = decode_b64(manifest_b64).ok_or("vl: manifest base64")?;
    let m = verify_manifest(&manifest_bytes).map_err(|e| format!("vl publisher {e}"))?;
    // A UOV publisher is named by its 33-byte reference (feature pq; `manifestKey`, xrplf/alphanet-uov-falcon
    // Manifest.cpp:71-86): its manifest carries the key form. Before QuantumUOV its manifest does not verify above, so
    // the list is refused; AUF keeps such a list unapplied until QuantumUOV ("Kept", ValidatorList.cpp:1168-1203), and
    // the engine verifies the list again on its next fetch.
    #[cfg(feature = "pq")]
    let master_name = crate::pq::manifest_key_name(&m.master_key);
    #[cfg(not(feature = "pq"))]
    let master_name = m.master_key.clone();
    if hex::encode_upper(&master_name) != publisher {
        return Err("vl: manifest master key is not the publisher key".into());
    }

    let blob_b64 = body.get("blob").and_then(|v| v.as_str()).ok_or("vl: no blob")?;
    let blob_bytes = decode_b64(blob_b64).ok_or("vl: blob base64")?;
    let sig_hex = body.get("signature").and_then(|v| v.as_str()).ok_or("vl: no signature")?;
    let sig = hex::decode(sig_hex).map_err(|_| "vl: signature hex")?;
    let signing_key = m.signing_key.as_deref().ok_or("vl: publisher manifest has no signing key")?;
    if !verify_key_sig(signing_key, &blob_bytes, &sig) {
        return Err("vl: blob signature invalid".into());
    }

    let blob: Value = serde_json::from_slice(&blob_bytes).map_err(|e| format!("vl: blob JSON: {e}"))?;
    let sequence = blob.get("sequence").and_then(|v| v.as_u64()).ok_or("vl: blob has no sequence")?;
    let expiration = blob.get("expiration").and_then(|v| v.as_u64()).unwrap_or(0);
    if expiration != 0 && expiration <= now_ripple {
        return Err(format!("vl: list expired (expiration {expiration} <= now {now_ripple})"));
    }

    let validators = blob
        .get("validators")
        .and_then(|v| v.as_array())
        .ok_or("vl: no validators array")?;
    let mut entries = Vec::with_capacity(validators.len());
    let mut manifests_rejected = 0u32;
    #[cfg(feature = "pq")]
    let mut masters_waiting = 0u32;
    #[cfg(feature = "pq")]
    let mut manifests = Vec::new();
    for v in validators {
        let Some(master_hex) = v.get("validation_public_key").and_then(|k| k.as_str()) else {
            continue;
        };
        let master_hex = master_hex.to_uppercase();
        // Feature pq: a master key whose algorithm waits for an amendment that is off is left out, entry and manifest
        // alike (see `VerifiedUnl::masters_waiting`): an ML-DSA-44 key before Quantum, a Falcon-512 key before
        // QuantumFalcon, and on AlphaNet's rules a UOV validator reference before QuantumUOV.
        #[cfg(feature = "pq")]
        if hex::decode(&master_hex).is_ok_and(|k| crate::pq::master_key_waits(&k)) {
            masters_waiting += 1;
            continue;
        }
        // xrpld 5f17c29: an ML-DSA-65 master is left out under every rule set ("Invalid node identity",
        // `parseListEntries`, ValidatorList.cpp:87-140), its manifest with it (no manifest names an ML-DSA-65 key).
        #[cfg(feature = "pq")]
        if hex::decode(&master_hex).is_ok_and(|k| crate::pq::master_key_never(&k)) {
            manifests_rejected += 1;
            continue;
        }
        let signing = v
            .get("manifest")
            .and_then(|s| s.as_str())
            .and_then(decode_b64)
            .and_then(|b| match listed_manifest(&b) {
                Ok(vm) if hex::encode_upper(listed_master_name(&vm.master_key)) == master_hex => {
                    #[cfg(feature = "pq")]
                    manifests.push(b.clone());
                    vm.signing_key.map(|k| hex::encode_upper(&k))
                }
                _ => {
                    manifests_rejected += 1;
                    None
                }
            });
        entries.push(UnlEntry { public_key: master_hex, signing_key: signing });
    }

    Ok(VerifiedUnl {
        publisher,
        sequence,
        expiration,
        entries,
        manifests_rejected,
        #[cfg(feature = "pq")]
        masters_waiting,
        #[cfg(feature = "pq")]
        manifests,
    })
}

/// Sequence gate for a publisher's successive lists: accept an equal or
/// newer sequence, refuse a regression (replayed old list).
pub fn sequence_acceptable(last_good: Option<u64>, new: u64) -> bool {
    match last_good {
        Some(last) => new >= last,
        None => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VL: &str = include_str!("../tests/vectors/vl_ripple_2026-08-31.json");

    fn body() -> Value {
        serde_json::from_str(VL).expect("vector parses")
    }

    /// The captured live vl.ripple.com document is the oracle: rippled-side
    /// signatures over real keys. (Its expiration is 2027; when it passes,
    /// recapture a fresh vector rather than loosening the check.)
    #[test]
    fn live_vector_verifies_end_to_end() {
        let v = verify_vl(&body(), None).expect("live vl verifies");
        assert_eq!(v.sequence, 85);
        assert_eq!(v.entries.len(), 35);
        assert_eq!(v.manifests_rejected, 0, "every published validator manifest verifies");
        assert!(v.entries.iter().all(|e| e.signing_key.is_some()));
        assert!(v.publisher.starts_with("ED2677ABFFD1B33AC6FB"));
    }

    #[test]
    fn pin_mismatch_fails() {
        let err = verify_vl(&body(), Some("ED00000000000000000000000000000000000000000000000000000000000000FF"))
            .unwrap_err();
        assert!(err.contains("pinned"), "{err}");
    }

    #[test]
    fn pin_match_passes() {
        let publisher = body()["public_key"].as_str().unwrap().to_lowercase();
        verify_vl(&body(), Some(&publisher)).expect("case-insensitive pin accepts");
    }

    #[test]
    fn tampered_blob_fails() {
        use base64::Engine;
        let mut b = body();
        let blob_b64 = b["blob"].as_str().unwrap();
        let mut blob = decode_b64(blob_b64).unwrap();
        // Flip one byte inside the signed region.
        let mid = blob.len() / 2;
        blob[mid] ^= 0x01;
        b["blob"] = Value::String(base64::engine::general_purpose::STANDARD.encode(&blob));
        let err = verify_vl(&b, None).unwrap_err();
        assert!(err.contains("blob signature"), "{err}");
    }

    #[test]
    fn tampered_manifest_fails() {
        use base64::Engine;
        let mut b = body();
        let mut m = decode_b64(b["manifest"].as_str().unwrap()).unwrap();
        let mid = m.len() / 2;
        m[mid] ^= 0x01;
        b["manifest"] = Value::String(base64::engine::general_purpose::STANDARD.encode(&m));
        assert!(verify_vl(&b, None).is_err());
    }

    #[test]
    fn publisher_manifest_splits() {
        let m = decode_b64(body()["manifest"].as_str().unwrap()).unwrap();
        let s = split_manifest(&m).expect("splits");
        assert_eq!(s.master_key.len(), 33);
        assert_eq!(s.master_key[0], 0xED);
        assert!(s.signing_key.is_some());
        assert!(s.sequence > 0 && s.sequence != u32::MAX);
    }

    #[test]
    fn an_expired_list_fails() {
        let exp = verify_vl(&body(), None).unwrap().expiration;
        verify_vl_at(&body(), None, exp - 1).expect("one second before its expiration it verifies");
        let err = verify_vl_at(&body(), None, exp).unwrap_err();
        assert!(err.contains("expired"), "{err}");
    }

    #[test]
    fn a_pin_may_name_both_publishers() {
        let ripple = body()["public_key"].as_str().unwrap().to_string();
        let xrplf = "ED42AEC58B701EEBB77356FFFEC26F83C1F0407263530F068C7C73D392C7E06FD1";
        verify_vl(&body(), Some(&format!("{xrplf}, {ripple}"))).expect("either pinned publisher verifies");
        assert!(verify_vl(&body(), Some(xrplf)).unwrap_err().contains("pinned"));
    }

    #[test]
    fn sequence_gate() {
        assert!(sequence_acceptable(None, 1));
        assert!(sequence_acceptable(Some(85), 85));
        assert!(sequence_acceptable(Some(85), 86));
        assert!(!sequence_acceptable(Some(85), 84));
    }
}
