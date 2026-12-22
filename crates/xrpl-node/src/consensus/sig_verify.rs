//! Peer-message signature verification (S1 proposals, S2 validations) — closes SECURITY 7.3/7.4
//! ("proposals/validations accepted without cryptographic validation").
//!
//! Proposal preimage (rippled `RCLCxPeerPos::hash_append` + `checkSign`):
//!   sha512Half('PRP\0' ‖ be32(proposeSeq) ‖ be32(closeTime) ‖ prevLedger[32] ‖ txSetHash[32])
//! `basic_sha512_half_hasher` declares `endian::big`, so `hash_append` byte-reverses every integral
//! — the 'PRP\0' HashPrefix (0x50525000) travels through the same u32 path as the sequence and
//! close time. The signature is ECDSA over the DIGEST; rippled's `verifyDigest` hard-rejects
//! ed25519 ("secp256k1 required for digest signing"). An 0xED key never gets that far: xrpld
//! refuses it on arrival, in a proposal ([`verify_proposal`]) and in a validation
//! ([`verify_validation_blob`]), so both are `Invalid` (until 2026-12-08 an 0xED proposal key was
//! counted `Unsupported`, and an 0xED validation was verified and counted `Valid`).
//!
//! OBSERVE-MODE by default: callers count (and sample-log) failures but still forward the message,
//! so a preimage regression can never silence consensus telemetry. `XRPL_SIG_ENFORCE=1` drops
//! messages that fail verification (rippled's ingest behavior). Flip only after the counters have
//! shown ~0 UNL-peer failures for 24h+.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

use xrpl_core::crypto::signing::sha512_half;

/// 'P','R','P',0 — HashPrefix::proposal, big-endian (matches hash_append of u32 0x50525000).
const HASH_PREFIX_PROPOSAL: [u8; 4] = [0x50, 0x52, 0x50, 0x00];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SigOutcome {
    /// Signature verified against the embedded key.
    Valid,
    /// Malformed key/hash fields, a key that may not sign this message (ed25519, in a proposal or a validation), or
    /// a signature that fails verification.
    Invalid,
    /// Not checked, and not evidence of forgery. With the `pq` feature only: an ML-DSA-44 key before Quantum, a
    /// Falcon-512 key before QuantumFalcon, a UOV validator reference before QuantumUOV (AlphaNet's rules), or a
    /// validator reference that names no key in the manifests we hold (xrpld drops it without a charge).
    Unsupported,
}

pub struct SigCounters {
    pub ok: AtomicU64,
    pub fail: AtomicU64,
    pub unsupported: AtomicU64,
}

impl SigCounters {
    const fn new() -> Self {
        Self {
            ok: AtomicU64::new(0),
            fail: AtomicU64::new(0),
            unsupported: AtomicU64::new(0),
        }
    }

    fn record(&self, outcome: SigOutcome) {
        match outcome {
            SigOutcome::Valid => self.ok.fetch_add(1, Ordering::Relaxed),
            SigOutcome::Invalid => self.fail.fetch_add(1, Ordering::Relaxed),
            SigOutcome::Unsupported => self.unsupported.fetch_add(1, Ordering::Relaxed),
        };
    }

    pub fn snapshot(&self) -> (u64, u64, u64) {
        (
            self.ok.load(Ordering::Relaxed),
            self.fail.load(Ordering::Relaxed),
            self.unsupported.load(Ordering::Relaxed),
        )
    }
}

/// Process-wide proposal-verification counters (exposed on /metrics).
pub static PROPOSAL_SIG: SigCounters = SigCounters::new();
/// Process-wide validation-verification counters (S2 wires these).
pub static VALIDATION_SIG: SigCounters = SigCounters::new();
/// Proposals dropped because their signature failed while `XRPL_SIG_ENFORCE=1` (Step 1.2). Observe mode drops
/// none, so this reads 0 until the switch is on; then it must track `fail`.
pub static PROPOSALS_DROPPED: AtomicU64 = AtomicU64::new(0);
/// Validations that failed their check although their signing key is on the trusted list. The others come from
/// validators we don't count anyway; one here is worth a look.
pub static VALIDATION_FAIL_TRUSTED: AtomicU64 = AtomicU64::new(0);

/// `XRPL_SIG_ENFORCE=1` → callers drop messages that fail verification. Default observe-only.
pub fn enforce() -> bool {
    static ENFORCE: OnceLock<bool> = OnceLock::new();
    *ENFORCE.get_or_init(|| {
        std::env::var("XRPL_SIG_ENFORCE").map(|v| v == "1").unwrap_or(false)
    })
}

/// The exact digest rippled signs a peer proposal over.
pub fn proposal_signing_hash(
    propose_seq: u32,
    close_time: u32,
    prev_ledger: &[u8; 32],
    tx_set_hash: &[u8; 32],
) -> [u8; 32] {
    let mut buf = Vec::with_capacity(4 + 4 + 4 + 32 + 32);
    buf.extend_from_slice(&HASH_PREFIX_PROPOSAL);
    buf.extend_from_slice(&propose_seq.to_be_bytes());
    buf.extend_from_slice(&close_time.to_be_bytes());
    buf.extend_from_slice(prev_ledger);
    buf.extend_from_slice(tx_set_hash);
    sha512_half(&buf)
}

/// The signing key a proposal's `nodepubkey` or a validation's `sfSigningPubKey` names: the key itself, or (feature
/// `pq`) the ML-DSA-44 signing key that a 33-byte validator reference (`0xF2 ‖ SHA-512Half(0xF0 ‖ 0x02 ‖ key)`)
/// names in the manifests we hold ([`crate::pq::resolve_validator_reference`]). None: a reference we cannot
/// resolve. Without the `pq` feature every key names itself, so nothing changes.
///
/// This is xrpld `xrplf/quantum` @683bd971f0: a proposal's reference is resolved first, and every later step uses
/// the key it names (`PeerImp.cpp:1943-1956`); a validation's reference is resolved while the validation is read,
/// and `getSignerPublic()` is the key it names (`STValidation.h:237-253`, `PeerImp.cpp:2544-2548`). No amendment is
/// checked before resolving; the key it names is then an ML-DSA-44 key, which counts only once Quantum is on, as
/// any ML-DSA-44 key. `OnChainManifests` decides only whether a validator *sends* a reference
/// (`OnChainManifests.cpp:61-87`), never whether a receiver resolves one.
///
/// Under AlphaNet's rules ([`crate::pq::Profile::AlphaNet`]) a reference names a UOV key form instead, which is what
/// this returns for it: the key the signature is checked with. xrpld's `getSignerPublic()` stays the 33-byte reference
/// there, the validator's identity (AUF `STValidation.h:256-287`); the engine's tally is keyed by the signing key the
/// manifests we hold give each validator, which for a UOV validator is that key form, so it counts the validator the
/// same. The proposal and validation checks gate the reference on `QuantumUOV` before resolving it.
pub fn signing_key_of(key: &[u8]) -> Option<std::borrow::Cow<'_, [u8]>> {
    #[cfg(feature = "pq")]
    if crate::pq::is_validator_reference(key) {
        return crate::pq::resolve_validator_reference(key).map(std::borrow::Cow::Owned);
    }
    Some(std::borrow::Cow::Borrowed(key))
}

/// Verify a TMProposeSet's signature (fields exactly as they arrive on the wire).
/// Counts into [`PROPOSAL_SIG`]; returns the outcome so the caller can enforce or observe.
///
/// Only secp256k1 (and, with the `pq` feature, ML-DSA-44 once Quantum is on and Falcon-512 once QuantumFalcon is
/// on) may sign proposals. An Ed25519 `nodepubkey` is `Invalid`: rippled 3.5.0 calls any non-secp256k1 key
/// "Proposal: malformed" and charges the peer (`PeerImp.cpp:2576-2582`); `xrplf/quantum` @683bd971f0 does the same through `proposalKeyAndSignatureValid`, as
/// the key table gives Ed25519 no `ValidatorSigning` role (`PeerImp.cpp:119-124`, `:1958-1965`).
///
/// A `nodepubkey` that is a validator reference (feature `pq`) is verified with the key it names; the signing hash
/// does not include the key (`RCLConsensus.cpp:249-255`). One we cannot resolve is `Unsupported`, never `Invalid`:
/// xrpld drops it without a charge, unverified, as its manifest may not have reached it yet (`PeerImp.cpp:1943-1956`).
pub fn verify_proposal(
    node_pub_key: &[u8],
    signature: &[u8],
    propose_seq: u32,
    close_time: u32,
    prev_ledger: &[u8],
    tx_set_hash: &[u8],
) -> SigOutcome {
    let outcome = verify_proposal_inner(
        node_pub_key,
        signature,
        propose_seq,
        close_time,
        prev_ledger,
        tx_set_hash,
    );
    PROPOSAL_SIG.record(outcome);
    outcome
}

fn verify_proposal_inner(
    node_pub_key: &[u8],
    signature: &[u8],
    propose_seq: u32,
    close_time: u32,
    prev_ledger: &[u8],
    tx_set_hash: &[u8],
) -> SigOutcome {
    #[cfg(feature = "pq")]
    if crate::pq::profile() == crate::pq::Profile::AlphaNet && crate::pq::is_validator_reference(node_pub_key) {
        return uov_proposal(node_pub_key, signature, propose_seq, close_time, prev_ledger, tx_set_hash);
    }
    let Some(node_pub_key) = signing_key_of(node_pub_key) else {
        return SigOutcome::Unsupported; // an unresolved validator reference (feature pq)
    };
    let node_pub_key: &[u8] = &node_pub_key;
    // No Ed25519 branch: an 0xED key falls through to the secp256k1 check below and is `Invalid`, as xrpld calls it
    // malformed and charges the peer (rippled 3.5.0 PeerImp.cpp:2576-2582; xrplf/quantum PeerImp.cpp:1958-1965).
    #[cfg(feature = "pq")]
    if crate::pq::is_dilithium_key(node_pub_key) {
        // rippled RCLCxPeerPos::checkSign → verifyDigest: the 32-byte signing hash is the ML-DSA message.
        // Before Quantum, rippled calls it malformed (PeerImp.cpp:1939-1948): here Unsupported, not a forgery.
        if !crate::pq::quantum_enabled() {
            return SigOutcome::Unsupported;
        }
        let (Ok(prev), Ok(set)) = (
            <&[u8; 32]>::try_from(prev_ledger),
            <&[u8; 32]>::try_from(tx_set_hash),
        ) else {
            return SigOutcome::Invalid;
        };
        let digest = proposal_signing_hash(propose_seq, close_time, prev, set);
        return if crate::pq::verify_digest(node_pub_key, &digest, signature) {
            SigOutcome::Valid
        } else {
            SigOutcome::Invalid
        };
    }
    #[cfg(feature = "pq")]
    if crate::pq::is_falcon_key(node_pub_key) {
        // xrpld (xrplf/alphanet-uov-falcon @8b755aec22): `proposalKeyAndSignatureValid` asks `enabledPublicKeyType(key,
        // validated rules)` (PeerImp.cpp:119-135). Before QuantumFalcon that is none: "Proposal: malformed", the peer
        // charged kFeeInvalidSignature, nothing verified (:1974-1980). Here Unsupported, as an ML-DSA-44 key before
        // Quantum: refused for the current rules, not a forgery.
        if !crate::pq::quantum_falcon_enabled() {
            return SigOutcome::Unsupported;
        }
        // With it: exactly 666 bytes or malformed (:130-131), then `checkSign` → `verifyDigest` → `verifyFalcon` over
        // the 32-byte signing hash (PublicKey.cpp:386-387), for a cluster peer too (PeerImp.cpp:3347-3352).
        let (Ok(prev), Ok(set)) = (
            <&[u8; 32]>::try_from(prev_ledger),
            <&[u8; 32]>::try_from(tx_set_hash),
        ) else {
            return SigOutcome::Invalid;
        };
        let digest = proposal_signing_hash(propose_seq, close_time, prev, set);
        return if crate::pq::falcon_verify_digest(node_pub_key, &digest, signature) {
            SigOutcome::Valid
        } else {
            SigOutcome::Invalid
        };
    }
    #[cfg(feature = "pq")]
    if let Some(algo) = crate::pq::Algo::of(node_pub_key) {
        // xrpld 5f17c29 `proposalKeyAndSignatureValid` (PeerImp.cpp:119-143) switches on `enabledPublicKeyType(key,
        // validated rules)`. ML-DSA-65 has no case under any rules (`default: return false`): "Proposal: malformed",
        // charged (:1982-1987); here Invalid, an account key never signs a proposal. A SHRINCS or SLH-DSA key before its
        // amendment is none, malformed too; here Unsupported, as a Falcon key before QuantumFalcon.
        if algo == crate::pq::Algo::MlDsa65 {
            return SigOutcome::Invalid;
        }
        if !algo.enabled() {
            return SigOutcome::Unsupported;
        }
        // With it: SHRINCS 5777 bytes or 548..=4619, SLH-DSA exactly 7856 (:132-139), then `checkSign` whatever the peer
        // (:3357-3368) → `verifyDigest` over the 32-byte signing hash (RCLCxPeerPos.cpp:43-52; PublicKey.cpp:432-435).
        // The length rules are the verify functions' own.
        let (Ok(prev), Ok(set)) = (
            <&[u8; 32]>::try_from(prev_ledger),
            <&[u8; 32]>::try_from(tx_set_hash),
        ) else {
            return SigOutcome::Invalid;
        };
        let digest = proposal_signing_hash(propose_seq, close_time, prev, set);
        return if crate::pq::algo_verify_digest(node_pub_key, &digest, signature) == Some(true) {
            SigOutcome::Valid
        } else {
            SigOutcome::Invalid
        };
    }
    if !(node_pub_key.len() == 33 && (node_pub_key[0] == 0x02 || node_pub_key[0] == 0x03)) {
        return SigOutcome::Invalid;
    }
    let (Ok(prev), Ok(set)) = (
        <&[u8; 32]>::try_from(prev_ledger),
        <&[u8; 32]>::try_from(tx_set_hash),
    ) else {
        return SigOutcome::Invalid;
    };
    let digest = proposal_signing_hash(propose_seq, close_time, prev, set);
    match xrpl_core::crypto::secp256k1::verify(node_pub_key, &digest, signature) {
        Ok(true) => SigOutcome::Valid,
        _ => SigOutcome::Invalid,
    }
}

/// A proposal whose `nodepubkey` is a UOV validator reference, by AlphaNet's rules (XRPLF `xrplf/alphanet-uov-falcon`
/// @8b755aec22), in xrpld's order:
/// 1. `proposalKeyAndSignatureValid` (`PeerImp.cpp:118-135`): an `F2` key needs `QuantumUOV` in the validated rules and
///    a signature of exactly 135 bytes, else "Proposal: malformed", the peer charged `kFeeInvalidSignature`, dropped
///    unverified (`:1974-1980`). Before `QuantumUOV`: `Unsupported` (refused for the current rules, not a forgery, as
///    an ML-DSA-44 or Falcon key before its amendment). With it, another length: `Invalid`.
/// 2. The key form of the manifest that names the reference (`validatorKeyForm`, `:1991-2005`, `:2088-2103`); none: dropped
///    without a charge, not relayed: `Unsupported`.
/// 3. `checkSign`: `pq::verify` of that key form over the 32-byte signing hash (`RCLCxPeerPos.cpp:42-52`), for a
///    cluster peer too (`PeerImp.cpp:3346-3352`).
#[cfg(feature = "pq")]
fn uov_proposal(
    reference: &[u8],
    signature: &[u8],
    propose_seq: u32,
    close_time: u32,
    prev_ledger: &[u8],
    tx_set_hash: &[u8],
) -> SigOutcome {
    if !crate::pq::quantum_uov_enabled() {
        return SigOutcome::Unsupported;
    }
    if signature.len() != crate::pq::UOV_SIGNATURE_LEN {
        return SigOutcome::Invalid;
    }
    let (Ok(prev), Ok(set)) = (<&[u8; 32]>::try_from(prev_ledger), <&[u8; 32]>::try_from(tx_set_hash)) else {
        return SigOutcome::Invalid; // "bad hashes", charged (PeerImp.cpp:1982-1987)
    };
    let Some(form) = crate::pq::resolve_validator_reference(reference) else {
        return SigOutcome::Unsupported;
    };
    let digest = proposal_signing_hash(propose_seq, close_time, prev, set);
    if crate::pq::uov_verify_digest(&form, &digest, signature) {
        SigOutcome::Valid
    } else {
        SigOutcome::Invalid
    }
}

// ---------------------------------------------------------------------------
// S2 — validation (STValidation) signature verification
// ---------------------------------------------------------------------------

/// 'V','A','L',0 — HashPrefix::validation.
const HASH_PREFIX_VALIDATION: [u8; 4] = [0x56, 0x41, 0x4C, 0x00];

/// A validation blob split for verification: the embedded key, the signature, and the exact
/// signing preimage ('VAL\0' ‖ blob-with-the-Signature-field-removed, original byte order kept —
/// rippled's `addWithoutSigningFields` omits only sfSignature for validations).
pub struct SplitValidation {
    pub signing_pub_key: Vec<u8>,
    pub signature: Vec<u8>,
    pub signing_preimage: Vec<u8>,
}

/// Walk one canonical field header. Returns (type_code, field_code, bytes_consumed).
pub(crate) fn read_field_header(blob: &[u8], i: usize) -> Option<(u8, u8, usize)> {
    let b0 = *blob.get(i)?;
    let t = b0 >> 4;
    let f = b0 & 0x0F;
    match (t, f) {
        (0, 0) => {
            // both extended: byte1 = type, byte2 = field
            Some((*blob.get(i + 1)?, *blob.get(i + 2)?, 3))
        }
        (0, f) => {
            // extended type: byte1 = type
            Some((*blob.get(i + 1)?, f, 2))
        }
        (t, 0) => {
            // extended field: byte1 = field
            Some((t, *blob.get(i + 1)?, 2))
        }
        (t, f) => Some((t, f, 1)),
    }
}

/// Decode a VL length prefix. Returns (length, prefix_bytes).
pub(crate) fn read_vl_length(blob: &[u8], i: usize) -> Option<(usize, usize)> {
    let b0 = *blob.get(i)? as usize;
    if b0 <= 192 {
        Some((b0, 1))
    } else if b0 <= 240 {
        let b1 = *blob.get(i + 1)? as usize;
        Some((193 + (b0 - 193) * 256 + b1, 2))
    } else if b0 <= 254 {
        let b1 = *blob.get(i + 1)? as usize;
        let b2 = *blob.get(i + 2)? as usize;
        Some((12481 + (b0 - 241) * 65536 + b1 * 256 + b2, 3))
    } else {
        None
    }
}

/// Value length for a field of `type_code` starting at `i` (after the header).
/// Returns (value_len, len_prefix_bytes). None = type we can't skip (nested/unknown).
pub(crate) fn field_value_len(blob: &[u8], i: usize, type_code: u8) -> Option<(usize, usize)> {
    match type_code {
        1 => Some((2, 0)),   // UInt16
        2 => Some((4, 0)),   // UInt32
        3 => Some((8, 0)),   // UInt64
        4 => Some((16, 0)),  // Hash128
        5 => Some((32, 0)),  // Hash256
        6 => {
            // Amount: XRP = 8 bytes; IOU (high bit of first byte set) = 48
            let first = *blob.get(i)?;
            Some((if first & 0x80 != 0 { 48 } else { 8 }, 0))
        }
        7 | 8 | 19 => {
            // Blob / AccountID / Vector256 — VL-prefixed
            let (len, pfx) = read_vl_length(blob, i)?;
            Some((len, pfx))
        }
        16 => Some((1, 0)),  // UInt8
        17 => Some((20, 0)), // Hash160
        _ => None,           // STObject/STArray/etc. — never in a validation; treat as unparseable
    }
}

/// Split an incoming STValidation blob into (key, signature, signing preimage).
/// None = malformed / unparseable blob.
pub fn split_validation_blob(blob: &[u8]) -> Option<SplitValidation> {
    let mut preimage = Vec::with_capacity(4 + blob.len());
    preimage.extend_from_slice(&HASH_PREFIX_VALIDATION);
    let mut signing_pub_key: Option<Vec<u8>> = None;
    let mut signature: Option<Vec<u8>> = None;

    let mut i = 0;
    while i < blob.len() {
        let (t, f, hdr) = read_field_header(blob, i)?;
        let (vlen, pfx) = field_value_len(blob, i + hdr, t)?;
        let end = i + hdr + pfx + vlen;
        if end > blob.len() {
            return None;
        }
        let value = &blob[i + hdr + pfx..end];
        if t == 7 && f == 6 {
            // sfSignature — excluded from the signing preimage
            signature = Some(value.to_vec());
        } else {
            preimage.extend_from_slice(&blob[i..end]);
            if t == 7 && f == 3 {
                signing_pub_key = Some(value.to_vec());
            }
        }
        i = end;
    }

    Some(SplitValidation {
        signing_pub_key: signing_pub_key?,
        signature: signature?,
        signing_preimage: preimage,
    })
}

/// Verify an incoming STValidation blob's signature (rippled: `STValidation::isValid` → `verifyDigest` over
/// the signing hash SHA-512Half('VAL\0' ‖ fields)). Only a key that may sign validations counts: secp256k1, and
/// with the `pq` feature ML-DSA-44 once Quantum is on and Falcon-512 once QuantumFalcon is on. Counts into
/// [`VALIDATION_SIG`]; returns the outcome so the caller can enforce or observe.
///
/// An Ed25519 key is `Invalid`, however good its signature: xrpld's key table gives Ed25519 no
/// `ValidatorSigning` role (`key_algorithms.macro:47-56`), so the STValidation constructor throws "Invalid public
/// key in validation" (`STValidation.h:249-250`, the same line as for any other key that may not sign
/// validations) and PeerImp drops the message and charges the peer for invalid data (`PeerImp.cpp:2554-2564`).
/// Until 2026-12-08 the engine verified Ed25519 validations over the raw preimage and counted them `Valid`.
///
/// An `sfSigningPubKey` that is a validator reference (feature `pq`) is verified with the key it names, over the
/// signing hash of the blob as received: the reference stays in the hashed fields ("The object keeps the reference in
/// sfSigningPubKey, so the signing hash covers it", `STValidation.h:93-97`). One we cannot resolve is `Unsupported`,
/// never `Invalid`: xrpld drops it without a charge (`PeerImp.cpp:2554-2561`).
pub fn verify_validation_blob(blob: &[u8]) -> SigOutcome {
    check_validation_blob(blob).outcome
}

/// What [`check_validation_blob`] found: the outcome, and whether the signer was a validator reference that named no
/// key, judged in the same pass (a manifest that arrives a moment later cannot make the two disagree).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValidationCheck {
    pub outcome: SigOutcome,
    /// The `sfSigningPubKey` is a validator reference (`F2`, feature `pq`) that names no key in the manifests held:
    /// xrpld's "no manifest for the validator reference". Always false without `pq`.
    pub unresolved_reference: bool,
}

impl ValidationCheck {
    /// Whether xrpld parses a later byte-identical copy of this validation again instead of dropping it as a
    /// duplicate, so a duplicate filter must not remember this one ([`crate::peer::seen::SeenMessages::parse_again`]):
    /// - `xrplf/quantum` @ab28517 (commit a5c67f8): the suppression is checked before any parse; a validation whose
    ///   `F2` named no key is flagged `HashRouterFlags::UNRESOLVED` (`HashRouter.h:27-28`, `PeerImp.cpp:3343`), a copy
    ///   with that flag is parsed again (`:3239`), and the flag is cleared once it resolves (`:3252`). Every other
    ///   copy is a duplicate, an ML-DSA-44 key before Quantum included (that check comes after the parse, `:3256-3265`).
    /// - AlphaNet (`xrplf/alphanet-uov-falcon` @8b755aec22): the suppression comes after the checks
    ///   (`PeerImp.cpp:2669-2671`), so a validation dropped unchecked (a reference with no manifest, a UOV reference
    ///   before QuantumUOV, a key its amendment does not allow yet: `:2613-2637`) was never suppressed and any copy is
    ///   parsed again. Here: every `Unsupported` one.
    /// - Without `pq` (rippled 3.5.0, mainnet): no key is unresolved, so never.
    pub fn copy_parsed_again(&self) -> bool {
        #[cfg(feature = "pq")]
        {
            if crate::pq::profile() == crate::pq::Profile::AlphaNet {
                return self.outcome == SigOutcome::Unsupported;
            }
            self.unresolved_reference
        }
        #[cfg(not(feature = "pq"))]
        {
            false
        }
    }
}

/// Whether xrpld parses a later byte-identical copy of a proposal with this outcome again. It checks a proposal's key
/// before its suppression: a reference with no manifest is dropped without a charge, and a key the validated rules do
/// not allow is "Proposal: malformed", both before `addSuppressionPeerWithStatus` (`xrplf/quantum` @ab28517
/// `PeerImp.cpp:2611-2636`, the suppression at `:2672-2675`; AlphaNet `PeerImp.cpp:1974-2005`). So every `Unsupported` proposal (feature
/// `pq`) is parsed again; an `Invalid` one fails `checkSign` after the suppression, and a copy is a duplicate.
pub fn proposal_copy_parsed_again(outcome: SigOutcome) -> bool {
    outcome == SigOutcome::Unsupported
}

/// [`verify_validation_blob`], with whether the signer was an unresolved validator reference
/// ([`ValidationCheck::copy_parsed_again`] says what a duplicate filter does with it). Counts into [`VALIDATION_SIG`].
pub fn check_validation_blob(blob: &[u8]) -> ValidationCheck {
    let check = verify_validation_inner(blob);
    VALIDATION_SIG.record(check.outcome);
    check
}

fn verify_validation_inner(blob: &[u8]) -> ValidationCheck {
    let unresolved = ValidationCheck { outcome: SigOutcome::Unsupported, unresolved_reference: true };
    let checked = |outcome: SigOutcome| ValidationCheck { outcome, unresolved_reference: false };
    let Some(split) = split_validation_blob(blob) else {
        return checked(SigOutcome::Invalid);
    };
    // A UOV validator reference, by AlphaNet's rules (xrplf/alphanet-uov-falcon @8b755aec22). The STValidation
    // constructor takes an F2 key under any rules and looks up the key form of the manifest that names it
    // (STValidation.h:256-287). PeerImp then drops it before QuantumUOV, charging kFeeInvalidData ("uov reference before
    // featureQuantumUOV", PeerImp.cpp:2616-2622): Unsupported, as an ML-DSA-44 key before Quantum. With no key form it
    // drops it without a charge ("no current manifest for the uov reference", :2624-2631): Unsupported. Otherwise
    // `isValid` → `pq::verify` of the key form over the 32-byte signing hash SHA-512Half('VAL\0' ‖ fields), the reference
    // as written among the hashed fields (STValidation.cpp:133-140).
    #[cfg(feature = "pq")]
    if crate::pq::profile() == crate::pq::Profile::AlphaNet && crate::pq::is_validator_reference(&split.signing_pub_key) {
        if !crate::pq::quantum_uov_enabled() {
            return checked(SigOutcome::Unsupported);
        }
        let Some(form) = crate::pq::resolve_validator_reference(&split.signing_pub_key) else {
            return unresolved;
        };
        let digest = sha512_half(&split.signing_preimage);
        return checked(if crate::pq::uov_verify_digest(&form, &digest, &split.signature) {
            SigOutcome::Valid
        } else {
            SigOutcome::Invalid
        });
    }
    // The preimage keeps the key field as received; only the key the signature is checked with is resolved.
    let Some(key) = signing_key_of(&split.signing_pub_key) else {
        return unresolved; // an unresolved validator reference (feature pq)
    };
    let key: &[u8] = &key;
    // No Ed25519 branch: an 0xED key falls through to the final `Invalid`, as in xrpld (see the doc above).
    if key.len() == 33 && (key[0] == 0x02 || key[0] == 0x03) {
        let digest = sha512_half(&split.signing_preimage);
        return checked(match xrpl_core::crypto::secp256k1::verify(key, &digest, &split.signature) {
            Ok(true) => SigOutcome::Valid,
            _ => SigOutcome::Invalid,
        });
    }
    #[cfg(feature = "pq")]
    if crate::pq::is_dilithium_key(key) {
        // rippled STValidation::isValid → verifyDigest (STValidation.cpp:130): the 32-byte signing hash
        // SHA-512Half('VAL\0' ‖ fields) is the ML-DSA message. Before Quantum, rippled drops it ("Dilithium key
        // before featureQuantum", PeerImp.cpp:2532-2537): here Unsupported, not counted, not a forgery.
        if !crate::pq::quantum_enabled() {
            return checked(SigOutcome::Unsupported);
        }
        let digest = sha512_half(&split.signing_preimage);
        return checked(if crate::pq::verify_digest(key, &digest, &split.signature) {
            SigOutcome::Valid
        } else {
            SigOutcome::Invalid
        });
    }
    #[cfg(feature = "pq")]
    if crate::pq::is_falcon_key(key) {
        // xrpld (xrplf/alphanet-uov-falcon @8b755aec22): the STValidation constructor takes a Falcon key under any rules
        // (STValidation.h:271-273); PeerImp then asks `enabledPublicKeyType(signer, validated rules)` and, before
        // QuantumFalcon, drops the validation unverified, charging kFeeInvalidData under the ML-DSA-44 label
        // ("Dilithium key before featureQuantum", "dilithium validation", PeerImp.cpp:2633-2637). Here Unsupported, as
        // an ML-DSA-44 key before Quantum. With it, `isValid` → `verifyDigest` → `verifyFalcon` over the 32-byte
        // signing hash SHA-512Half('VAL\0' ‖ fields) (PublicKey.cpp:386-387), exactly 666 bytes.
        if !crate::pq::quantum_falcon_enabled() {
            return checked(SigOutcome::Unsupported);
        }
        let digest = sha512_half(&split.signing_preimage);
        return checked(if crate::pq::falcon_verify_digest(key, &digest, &split.signature) {
            SigOutcome::Valid
        } else {
            SigOutcome::Invalid
        });
    }
    #[cfg(feature = "pq")]
    if let Some(algo) = crate::pq::Algo::of(key) {
        // xrpld 5f17c29: the STValidation constructor takes a SHRINCS or SLH-DSA key under any rules and throws for an
        // ML-DSA-65 one, "Invalid public key in validation" (STValidation.h:263-284; PeerImp charges it as an
        // exception): Invalid here. PeerImp drops a SHRINCS or SLH-DSA validation before its amendment, charged
        // (`enabledPublicKeyType(signer, validated rules)`, PeerImp.cpp:2638-2645): Unsupported here, as a Falcon key
        // before QuantumFalcon. With it, `isValid` → `verifyDigest` over the 32-byte signing hash SHA-512Half('VAL\0' ‖
        // fields) (STValidation.cpp:144-150; PublicKey.cpp:432-435).
        if algo == crate::pq::Algo::MlDsa65 {
            return checked(SigOutcome::Invalid);
        }
        if !algo.enabled() {
            return checked(SigOutcome::Unsupported);
        }
        let digest = sha512_half(&split.signing_preimage);
        return checked(if crate::pq::algo_verify_digest(key, &digest, &split.signature) == Some(true) {
            SigOutcome::Valid
        } else {
            SigOutcome::Invalid
        });
    }
    checked(SigOutcome::Invalid)
}

/// The help line of `xrpl_proposal_sig_unsupported_total`: what `Unsupported` can mean in this build. Without `pq`
/// it is the text it always was.
#[cfg(feature = "pq")]
const PROPOSAL_UNSUPPORTED_HELP: &str = "Proposals not checked: an ML-DSA-44 key before Quantum, a Falcon-512 key before QuantumFalcon, a SHRINCS key before QuantumShrincs, a SLH-DSA key before QuantumSphincs, a UOV validator reference before QuantumUOV, or an unresolved validator reference (feature pq).";
#[cfg(not(feature = "pq"))]
const PROPOSAL_UNSUPPORTED_HELP: &str = "Proposals not checked: an ML-DSA-44 key before Quantum, or an unresolved validator reference (feature pq).";

/// A failed validation, for the log: the signing key and ledger it names (when the blob gets that far) and why it
/// failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidationFailure {
    pub signing_key: Option<Vec<u8>>,
    pub ledger_seq: Option<u32>,
    pub reason: &'static str,
}

/// Describe a validation blob that [`verify_validation_blob`] judged invalid. The fields are read as far as the
/// blob parses, so a blob cut short still names its key and ledger when they come before the break.
pub fn describe_validation_failure(blob: &[u8]) -> ValidationFailure {
    let (mut signing_key, mut ledger_seq) = (None, None);
    let mut i = 0;
    while i < blob.len() {
        let Some((t, f, hdr)) = read_field_header(blob, i) else { break };
        let Some((vlen, pfx)) = field_value_len(blob, i + hdr, t) else { break };
        let Some(value) = blob.get(i + hdr + pfx..i + hdr + pfx + vlen) else { break };
        match (t, f) {
            (2, 6) => ledger_seq = value.try_into().ok().map(u32::from_be_bytes),
            (7, 3) => signing_key = Some(value.to_vec()),
            _ => {}
        }
        i += hdr + pfx + vlen;
    }
    let reason = match split_validation_blob(blob) {
        None => "the blob does not parse",
        Some(s) => {
            let k = &s.signing_pub_key;
            if k.len() == 33 && matches!(k[0], 0xED | 0x02 | 0x03) {
                "the signature does not match"
            } else {
                "the signing key is not a key type we know"
            }
        }
    };
    ValidationFailure { signing_key, ledger_seq, reason }
}

/// Extra /metrics lines (appended after `render_prometheus` output).
pub fn metrics_text() -> String {
    let (p_ok, p_fail, p_unsup) = PROPOSAL_SIG.snapshot();
    let (v_ok, v_fail, v_unsup) = VALIDATION_SIG.snapshot();
    let (enforcing, dropped) = (u8::from(enforce()), PROPOSALS_DROPPED.load(Ordering::Relaxed));
    let v_fail_trusted = VALIDATION_FAIL_TRUSTED.load(Ordering::Relaxed);
    format!(
        "# HELP xrpl_proposal_sig_ok_total Peer proposals whose signature verified.\n\
         # TYPE xrpl_proposal_sig_ok_total counter\n\
         xrpl_proposal_sig_ok_total {p_ok}\n\
         # HELP xrpl_proposal_sig_fail_total Peer proposals failing signature verification.\n\
         # TYPE xrpl_proposal_sig_fail_total counter\n\
         xrpl_proposal_sig_fail_total {p_fail}\n\
         # HELP xrpl_proposal_sig_unsupported_total {PROPOSAL_UNSUPPORTED_HELP}\n\
         # TYPE xrpl_proposal_sig_unsupported_total counter\n\
         xrpl_proposal_sig_unsupported_total {p_unsup}\n\
         # HELP xrpl_validation_sig_ok_total Peer validations whose signature verified.\n\
         # TYPE xrpl_validation_sig_ok_total counter\n\
         xrpl_validation_sig_ok_total {v_ok}\n\
         # HELP xrpl_validation_sig_fail_total Peer validations failing signature verification.\n\
         # TYPE xrpl_validation_sig_fail_total counter\n\
         xrpl_validation_sig_fail_total {v_fail}\n\
         # HELP xrpl_validation_sig_fail_trusted_total Failed validations whose signing key is on the trusted list.\n\
         # TYPE xrpl_validation_sig_fail_trusted_total counter\n\
         xrpl_validation_sig_fail_trusted_total {v_fail_trusted}\n\
         # HELP xrpl_validation_sig_unsupported_total Validations with unsupported key types.\n\
         # TYPE xrpl_validation_sig_unsupported_total counter\n\
         xrpl_validation_sig_unsupported_total {v_unsup}\n\
         # HELP xrpl_sig_enforce 1 when XRPL_SIG_ENFORCE=1: proposals whose signature fails are dropped.\n\
         # TYPE xrpl_sig_enforce gauge\n\
         xrpl_sig_enforce {enforcing}\n\
         # HELP xrpl_proposal_sig_dropped_total Peer proposals dropped for a failed signature (enforce mode only).\n\
         # TYPE xrpl_proposal_sig_dropped_total counter\n\
         xrpl_proposal_sig_dropped_total {dropped}\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use xrpl_core::crypto::secp256k1;

    /// Layout self-check: the preimage is exactly 'PRP\0' ‖ be32 ‖ be32 ‖ 32 ‖ 32.
    #[test]
    fn proposal_preimage_layout() {
        let prev = [0xAA_u8; 32];
        let set = [0xBB_u8; 32];
        let got = proposal_signing_hash(0x0102_0304, 0x0506_0708, &prev, &set);

        let mut expect = Vec::new();
        expect.extend_from_slice(&[0x50, 0x52, 0x50, 0x00]);
        expect.extend_from_slice(&[0x01, 0x02, 0x03, 0x04]);
        expect.extend_from_slice(&[0x05, 0x06, 0x07, 0x08]);
        expect.extend_from_slice(&prev);
        expect.extend_from_slice(&set);
        assert_eq!(expect.len(), 76);
        assert_eq!(got, sha512_half(&expect));
    }

    /// Round-trip: a locally-signed proposal verifies; any tampered field fails.
    #[test]
    fn proposal_sign_verify_roundtrip() {
        let seed = [7_u8; 16];
        let (private_key, public_key) =
            secp256k1::derive_keypair(&seed).map(|(s, p)| (s.to_vec(), p)).expect("test keypair");
        assert_eq!(public_key.len(), 33);

        let prev = [0x11_u8; 32];
        let set = [0x22_u8; 32];
        let digest = proposal_signing_hash(42, 800_000_000, &prev, &set);
        let sig = secp256k1::sign(&private_key, &digest).expect("test sign");

        assert_eq!(
            verify_proposal(&public_key, &sig, 42, 800_000_000, &prev, &set),
            SigOutcome::Valid
        );
        // tampered propose_seq
        assert_eq!(
            verify_proposal(&public_key, &sig, 43, 800_000_000, &prev, &set),
            SigOutcome::Invalid
        );
        // tampered tx-set hash
        let set2 = [0x23_u8; 32];
        assert_eq!(
            verify_proposal(&public_key, &sig, 42, 800_000_000, &prev, &set2),
            SigOutcome::Invalid
        );
        // truncated signature
        assert_eq!(
            verify_proposal(&public_key, &sig[..sig.len() - 4], 42, 800_000_000, &prev, &set),
            SigOutcome::Invalid
        );
    }

    /// xrpld refuses a proposal whose `nodepubkey` is an Ed25519 key, however it is signed: "Proposal: malformed",
    /// and the peer is charged `kFeeInvalidSignature`. rippled 3.5.0 (mainnet): `PeerImp.cpp:2576-2582`, any key whose
    /// type is not secp256k1. `xrplf/quantum` @683bd971f0: `PeerImp.cpp:1958-1965`, through
    /// `proposalKeyAndSignatureValid` (`:119-124`), as the key table gives Ed25519 no `ValidatorSigning` role. The same
    /// line refuses any other key that may not sign proposals, which the engine already called `Invalid`. Until
    /// 2026-12-08 this test asserted `Unsupported`.
    #[test]
    fn ed25519_proposal_key_is_invalid_as_xrpld_refuses_it() {
        let (private_key, public_key) =
            xrpl_core::crypto::ed25519::derive_keypair(&[9_u8; 16]).map(|(s, p)| (s.to_vec(), p)).expect("test keypair");
        assert_eq!(public_key[0], 0xED);
        let (prev, set) = ([0x11_u8; 32], [0x22_u8; 32]);
        let digest = proposal_signing_hash(42, 800_000_000, &prev, &set);
        // A genuine Ed25519 signature, over the digest or over the 76-byte preimage: the key is refused either way.
        let over_digest = xrpl_core::crypto::ed25519::sign(&private_key, &digest).expect("sign");
        assert_eq!(verify_proposal(&public_key, &over_digest, 42, 800_000_000, &prev, &set), SigOutcome::Invalid);
        assert_eq!(verify_proposal(&public_key, &[0_u8; 70], 42, 800_000_000, &prev, &set), SigOutcome::Invalid);
        // The same answer as any other 33-byte key that may not sign proposals.
        let mut other = public_key.clone();
        other[0] = 0x04;
        assert_eq!(verify_proposal(&other, &over_digest, 42, 800_000_000, &prev, &set), SigOutcome::Invalid);
    }

    #[test]
    fn malformed_fields_are_invalid() {
        let seed = [8_u8; 16];
        let (_, public_key) = secp256k1::derive_keypair(&seed).map(|(s, p)| (s.to_vec(), p)).expect("test keypair");
        // wrong-length prev ledger
        assert_eq!(
            verify_proposal(&public_key, &[0_u8; 70], 1, 2, &[0_u8; 31], &[0_u8; 32]),
            SigOutcome::Invalid
        );
        // garbage key
        assert_eq!(
            verify_proposal(&[0x04_u8; 12], &[0_u8; 70], 1, 2, &[0_u8; 32], &[0_u8; 32]),
            SigOutcome::Invalid
        );
    }

    /// Build a realistic validation blob in canonical order (mirrors validation.rs's writer,
    /// plus a ConsensusHash and a UInt64 Cookie like real mainnet validations carry).
    fn build_validation_blob(pubkey: &[u8], sign: impl Fn(&[u8]) -> Vec<u8>) -> Vec<u8> {
        let mut unsigned = Vec::new();
        unsigned.extend_from_slice(&[0x22]); // Flags (UInt32 f2)
        unsigned.extend_from_slice(&0x8000_0001_u32.to_be_bytes());
        unsigned.extend_from_slice(&[0x26]); // LedgerSequence (UInt32 f6)
        unsigned.extend_from_slice(&105_368_524_u32.to_be_bytes());
        unsigned.extend_from_slice(&[0x29]); // SigningTime (UInt32 f9)
        unsigned.extend_from_slice(&800_000_123_u32.to_be_bytes());
        unsigned.extend_from_slice(&[0x3A]); // Cookie (UInt64 f10)
        unsigned.extend_from_slice(&0xDEAD_BEEF_u64.to_be_bytes());
        unsigned.extend_from_slice(&[0x51]); // LedgerHash (Hash256 f1)
        unsigned.extend_from_slice(&[0x42_u8; 32]);
        unsigned.extend_from_slice(&[0x50, 0x17]); // ConsensusHash (Hash256 f23; 0x52 would be ParentHash)
        unsigned.extend_from_slice(&[0x43_u8; 32]);
        unsigned.extend_from_slice(&[0x73, 33]); // SigningPubKey (VL f3)
        unsigned.extend_from_slice(pubkey);

        let mut preimage = Vec::new();
        preimage.extend_from_slice(&HASH_PREFIX_VALIDATION);
        preimage.extend_from_slice(&unsigned);
        let sig = sign(&preimage);

        let mut blob = unsigned;
        blob.extend_from_slice(&[0x76, sig.len() as u8]); // Signature (VL f6)
        blob.extend_from_slice(&sig);
        blob
    }

    #[test]
    fn validation_secp_roundtrip_and_tamper() {
        let seed = [3_u8; 16];
        let (private_key, public_key) =
            secp256k1::derive_keypair(&seed).map(|(s, p)| (s.to_vec(), p)).expect("test keypair");
        let blob = build_validation_blob(&public_key, |msg| {
            secp256k1::sign(&private_key, &sha512_half(msg)).expect("sign")
        });
        assert_eq!(verify_validation_blob(&blob), SigOutcome::Valid);

        // tamper the LedgerSequence value (bytes 5..9 hold the Flags value; sequence sits after
        // its 0x26 header) — flip one byte inside the blob body before the signature
        let mut bad = blob.clone();
        bad[7] ^= 0x01;
        assert_eq!(verify_validation_blob(&bad), SigOutcome::Invalid);

        // signature field present but truncated → parse still works, verify fails
        let mut short = blob.clone();
        let cut = short.len() - 2;
        short[cut - 1] = short[cut - 1].wrapping_add(1);
        assert_eq!(verify_validation_blob(&short), SigOutcome::Invalid);
    }

    /// xrpld refuses a validation whose `sfSigningPubKey` is an Ed25519 key, however good its signature: the key
    /// table gives Ed25519 no `ValidatorSigning` role (key_algorithms.macro:47-56), so the STValidation constructor
    /// throws "Invalid public key in validation" (STValidation.h:249-250), on the same line as any other key that may
    /// not sign validations, and PeerImp charges the peer for invalid data (PeerImp.cpp:2554-2564). Until 2026-12-08
    /// this test asserted `Valid`, and the tally counted such a validation from an Ed25519 master key.
    #[test]
    fn validation_ed25519_key_is_invalid_as_xrpld_refuses_it() {
        let seed = [5_u8; 16];
        let (private_key, public_key) =
            xrpl_core::crypto::ed25519::derive_keypair(&seed).map(|(s, p)| (s.to_vec(), p)).expect("test keypair");
        assert_eq!(public_key.len(), 33);
        assert_eq!(public_key[0], 0xED);
        let blob = build_validation_blob(&public_key, |msg| {
            xrpl_core::crypto::ed25519::sign(&private_key, msg).expect("sign")
        });
        // The signature itself is good: the refusal is about the key's role, not a forgery.
        let split = split_validation_blob(&blob).expect("parses");
        assert!(matches!(
            xrpl_core::crypto::ed25519::verify(&public_key, &split.signing_preimage, &split.signature),
            Ok(true)
        ));
        assert_eq!(verify_validation_blob(&blob), SigOutcome::Invalid);

        // The same line refuses any other 33-byte key that cannot sign validations.
        let mut other = public_key.clone();
        other[0] = 0x04;
        let blob4 = build_validation_blob(&other, |_| vec![0x30; 70]);
        assert_eq!(verify_validation_blob(&blob4), SigOutcome::Invalid);

        // An Ed25519 master key that signs its own validation no longer reaches the tally: the live gate
        // (bin/live_viewer.rs) passes only `Valid` validations on.
        let mut t = crate::own_validated::Tally::default();
        t.set_unl(&[(hex::encode(&public_key), None)]);
        if verify_validation_blob(&blob) == SigOutcome::Valid {
            let v = crate::consensus_record::parse_validation(&blob, 0).expect("parses");
            t.vote(&v.signing_key, v.ledger_seq, v.ledger_hash, v.full, 0);
        }
        assert_eq!(t.count(105_368_524, &[0x42; 32]), 0);

        // Proposals: an Ed25519 key is Invalid too (ed25519_proposal_key_is_invalid_as_xrpld_refuses_it).
    }

    #[test]
    fn validation_split_strips_only_signature() {
        let seed = [6_u8; 16];
        let (private_key, public_key) =
            secp256k1::derive_keypair(&seed).map(|(s, p)| (s.to_vec(), p)).expect("test keypair");
        let blob = build_validation_blob(&public_key, |msg| {
            secp256k1::sign(&private_key, &sha512_half(msg)).expect("sign")
        });
        let split = split_validation_blob(&blob).expect("parses");
        assert_eq!(split.signing_pub_key, public_key);
        // preimage = 'VAL\0' + everything except the trailing signature field
        assert_eq!(&split.signing_preimage[..4], &HASH_PREFIX_VALIDATION);
        let sig_field_len = 2 + split.signature.len(); // 0x76 + len byte + sig
        assert_eq!(split.signing_preimage.len(), 4 + blob.len() - sig_field_len);
    }

    #[test]
    fn validation_malformed_blobs_are_invalid() {
        assert_eq!(verify_validation_blob(&[]), SigOutcome::Invalid);
        assert_eq!(verify_validation_blob(&[0x26, 0x00]), SigOutcome::Invalid); // truncated u32
        // no signature field
        assert_eq!(
            verify_validation_blob(&{
                let mut b = vec![0x73, 33];
                b.extend_from_slice(&[0x02; 33]);
                b
            }),
            SigOutcome::Invalid
        );
    }

    #[test]
    fn a_failed_validation_names_its_key_ledger_and_reason() {
        let (private_key, public_key) = secp256k1::derive_keypair(&[7_u8; 16]).expect("test keypair");
        let blob = build_validation_blob(&public_key, |msg| {
            secp256k1::sign(&private_key, &sha512_half(msg)).expect("sign")
        });
        let mut bad = blob.clone();
        bad[7] ^= 0x01; // inside the LedgerSequence value
        let f = describe_validation_failure(&bad);
        assert_eq!(f.signing_key.as_deref(), Some(&public_key[..]));
        assert_eq!(f.ledger_seq, Some(105_368_524 ^ 0x0001_0000));
        assert_eq!(f.reason, "the signature does not match");

        // Cut inside the signature: the key and ledger came first, so they are still named.
        let cut = &blob[..blob.len() - 5];
        let f = describe_validation_failure(cut);
        assert_eq!(f.signing_key.as_deref(), Some(&public_key[..]));
        assert_eq!(f.ledger_seq, Some(105_368_524));
        assert_eq!(f.reason, "the blob does not parse");

        let mut odd = vec![0x73, 33];
        odd.extend_from_slice(&[0x04; 33]);
        odd.extend_from_slice(&[0x76, 2, 0, 0]);
        let f = describe_validation_failure(&odd);
        assert_eq!(f.reason, "the signing key is not a key type we know");
        assert_eq!(f.ledger_seq, None);

        assert_eq!(describe_validation_failure(&[]).signing_key, None);
        assert!(metrics_text().contains("xrpl_validation_sig_fail_trusted_total "));
    }

    #[test]
    fn counters_accumulate() {
        let before = PROPOSAL_SIG.snapshot();
        let mut key = vec![0xED_u8];
        key.extend_from_slice(&[1_u8; 32]);
        verify_proposal(&key, &[], 1, 2, &[0_u8; 32], &[0_u8; 32]);
        let after = PROPOSAL_SIG.snapshot();
        // The counters are process-wide and the other tests run beside this one: at least ours landed. An Ed25519
        // proposal key is a failure (`Invalid`) since 2026-12-08; it was counted as unsupported before.
        assert!(after.1 > before.1, "{before:?} -> {after:?}");
        assert!(metrics_text().contains("xrpl_proposal_sig_unsupported_total"));
    }
}
