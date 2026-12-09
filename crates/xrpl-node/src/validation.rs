//! Validation signing — sign and broadcast TMValidation messages.
//!
//! After each ledger close, we sign the agreed-upon ledger hash
//! and broadcast it to peers, announcing "I validate this ledger."

use sha2::{Digest, Sha512};
use xrpl_core::types::Hash256;

use crate::peer::identity::NodeIdentity;

/// XRPL serialization field codes for validation objects.
/// These are type_code << 4 | field_code for common fields.
mod field {
    // STI_UINT32 (type 2)
    pub const LEDGER_SEQUENCE: [u8; 1] = [0x26]; // type=2, field=6
    pub const SIGNING_TIME: [u8; 1] = [0x29];    // type=2, field=9
    pub const FLAGS: [u8; 1] = [0x22];            // type=2, field=2

    // STI_HASH256 (type 5)
    pub const COOKIE: [u8; 1] = [0x3A];          // type=3 (UInt64), field=10
    pub const SERVER_VERSION: [u8; 1] = [0x3B];  // type=3 (UInt64), field=11
    pub const LEDGER_HASH: [u8; 1] = [0x51];           // type=5, field=1
    // sfConsensusHash is UINT256 field 23 (sfields.macro), NOT field 2 — a
    // one-byte 0x52 header would be sfTransactionHash. Field codes above 15
    // take the two-byte form: 0x50 then the code.
    pub const CONSENSUS_HASH: [u8; 2] = [0x50, 0x17];   // type=5, field=23
    pub const VALIDATED_HASH: [u8; 2] = [0x50, 0x19];   // type=5, field=25

    // STI_VL (variable length, type 7)
    pub const SIGNING_PUB_KEY: [u8; 1] = [0x73]; // type=7, field=3
    pub const SIGNATURE: [u8; 1] = [0x76];        // type=7, field=6

    // STI_VECTOR256 (type 19 = 0x13, field 3 = Amendments)
    // Since type >= 16: first byte = (0 << 4) | field, second byte = type
    pub const AMENDMENTS: [u8; 2] = [0x03, 0x13];
}

/// Compute amendment hash from its name string: SHA-512Half(amendment_name).
fn amendment_hash(name: &str) -> Hash256 {
    let mut hasher = Sha512::new();
    hasher.update(name.as_bytes());
    let full = hasher.finalize();
    let mut result = [0u8; 32];
    result.copy_from_slice(&full[..32]);
    Hash256(result)
}

/// Amendments this validator supports — listed in the Amendments field of our
/// validation on flag ledgers. Regenerated from rippled 3.2.0's
/// `include/xrpl/protocol/detail/features.macro` (the `Supported::Yes` set) on
/// 2026-06-15 for the 3.2.0 port: drops amendments 3.2.0 retired into baseline,
/// adds the new 3.2.0 amendments, and excludes `Supported::No` placeholders
/// (MPTokensV2, Batch, PermissionDelegationV1_1, DynamicMPT, fixBatchInnerSigs) that
/// 3.2.0 declares but does not yet implement. Regenerate at each upgrade (PORT-3.2.0.md). Reconciled with the
/// engine on 2026-09-26: a pending amendment gets a yes vote only if the engine is ready for it (READY_PENDING).
pub fn supported_amendments() -> Vec<Hash256> {
    SUPPORTED_AMENDMENT_NAMES.iter().map(|n| amendment_hash(n)).collect()
}

/// The names behind [`supported_amendments`].
pub const SUPPORTED_AMENDMENT_NAMES: &[&str] = &[
        // BatchV1_1: voted yes 2026-09-14 (James) — support for the amendment; the
        // FFI leg that keeps the state-hash matching once it activates is in
        // (docs/superpowers/specs/2026-09-14-batch-support-design.md).
        "BatchV1_1",
        // fixCleanup3_3_0: ported (finding 259); added to the vote 2026-09-14.
        "fixCleanup3_3_0",
        // PermissionDelegationV1_1: voted yes 2026-09-26 (James) — ready: finding 360, devnet campaign 22.
        "PermissionDelegationV1_1",
        // XChainBridge and fixXChainRewardRounding: no yes vote since 2026-09-26 (James) — the XChain
        // transactors are a blind source port with no specimen (see READY_PENDING).
        // SingleAssetVault and LendingProtocol: no yes vote (James, 2026-09-25). Either one switches
        // rippled's `Number` to its 19-digit mantissa for every transaction; the engine models the
        // 16-digit scale only.
        "fixCleanup3_2_0", "fixCleanup3_1_3", "fixDirectoryLimit",
        "fixIncludeKeyletFields", "fixTokenEscrowV1", "fixPriceOracleOrder", "fixMPTDeliveredAmount",
        "fixAMMClawbackRounding", "TokenEscrow", "fixEnforceNFTokenTrustlineV2", "fixAMMv1_3",
        "PermissionedDEX", "fixPayChanCancelAfter", "fixInvalidTxFlags",
        "fixFrozenLPTokenTransfer", "DeepFreeze", "PermissionedDomains", "DynamicNFT",
        "Credentials", "AMMClawback", "fixAMMv1_2", "MPTokensV1",
        "fixNFTokenPageLinks", "fixInnerObjTemplate2", "fixEnforceNFTokenTrustline", "fixReducedOffersV2",
        "NFTokenMintOffer", "fixAMMv1_1", "fixPreviousTxnID",
        "fixEmptyDID", "PriceOracle", "fixAMMOverflowOffer", "fixInnerObjTemplate",
        "fixNFTokenReserve", "fixFillOrKill", "DID", "fixDisallowIncomingV1",
        "AMM", "Clawback", "fixUniversalNumber",
        "XRPFees", "fixRemoveNFTokenAutoTrustLine",
];

/// Amendments not yet enabled on mainnet that this engine is ready for — implemented AND verified — with the
/// evidence. An amendment enabled on mainnet is covered by construction (the engine matches mainnet ledger
/// for ledger), so only pending ones are listed. We vote for each of them, and the ops copilot reads the list
/// from `/api/amendments` and warns when an amendment gains majority on mainnet without being here: a
/// missing amendment counts as not ready, so add one only with its evidence. Implemented is not enough:
/// the XChain transactors (tx/xchain.rs) are a blind source port with no specimen, so XChainBridge is not.
pub const READY_PENDING: &[(&str, &str)] = &[
    ("BatchV1_1", "Batch support (2026-09-14 design); devnet campaigns 22 to 25 byte-exact"),
    ("PermissionDelegationV1_1", "finding 360 (tx/delegate.rs); devnet campaign 22"),
];

/// The body of `/api/amendments`: this validator's votes, the pending amendments its engine implements, and the
/// amendment guard's reading of what mainnet has enabled (`amendment_guard`).
pub fn amendments_json() -> serde_json::Value {
    let implemented: Vec<serde_json::Value> = READY_PENDING
        .iter()
        .map(|(name, evidence)| serde_json::json!({"name": name, "hash": amendment_hash(name).to_string(), "evidence": evidence}))
        .collect();
    serde_json::json!({"votes": SUPPORTED_AMENDMENT_NAMES, "pending_only": pending_only_on(), "ready_pending": implemented, "guard": crate::amendment_guard::json()})
}

/// Independence Step 9 (`XRPL_VOTE_PENDING_ONLY=1`): vote only for amendments mainnet has not yet enabled.
pub fn pending_only_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("XRPL_VOTE_PENDING_ONLY").as_deref() == Ok("1"))
}

/// The startup line for `XRPL_VOTE_PENDING_ONLY` (nothing when it is off).
pub fn log_vote_switch() {
    if pending_only_on() {
        eprintln!("[votes] ON — amendment votes only for amendments the ledger's Amendments object does not list as enabled (XRPL_VOTE_PENDING_ONLY=1); the full list until the native shadow has read one");
    }
}

/// The yes votes left once the enabled amendments are taken out, sorted: rippled
/// `AmendmentTableImpl::doValidation` (AmendmentTable.cpp:813-836) votes for an amendment only when it is
/// supported, voted up and `enabled.count(id) == 0`, then sorts the list. An empty list means no
/// `sfAmendments` field at all (RCLConsensus.cpp:888-893; `build_validation_for_signing` omits an empty one).
pub fn pending_votes(votes: &[Hash256], enabled: &[[u8; 32]]) -> Vec<Hash256> {
    let mut v: Vec<Hash256> = votes.iter().filter(|h| !enabled.contains(&h.0)).copied().collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

/// The amendment votes for a voting ledger. Off (default): [`supported_amendments`], as always. With
/// `XRPL_VOTE_PENDING_ONLY=1`: [`pending_votes`] against the enabled set the amendment guard last read from the
/// validator's own state (the native shadow's mirror, every ledger it applies; `amendment_guard::enabled`). That
/// reading may trail the voting ledger by a few ledgers, which is harmless: amendments are only ever added to
/// the set, so an older set can only keep an extra vote for one just enabled, and rippled's `doVoting` skips
/// votes for enabled amendments. With no reading yet, the full list, as before.
pub fn amendment_votes() -> Vec<Hash256> {
    let all = supported_amendments();
    if !pending_only_on() {
        return all;
    }
    match crate::amendment_guard::enabled() {
        Some((seq, enabled)) => {
            let v = pending_votes(&all, &enabled);
            eprintln!("[votes] pending only: {} of our {} yes votes are for amendments not enabled at #{seq} ({} enabled)", v.len(), all.len(), enabled.len());
            v
        }
        None => {
            eprintln!("[votes] pending only, but no Amendments object read yet — voting the full list ({})", all.len());
            all
        }
    }
}

/// `sfServerVersion`, laid out per rippled `BuildInfo::encodeSoftwareVersion`
/// (BuildInfo.cpp:92): 16-bit implementation identifier in the top bits, then
/// major<<40 | minor<<32 | patch<<24, then `0xC00000` marking a release.
///
/// The identifier is `0x4856` — ASCII "HV", Halcyon Validator — NOT rippled's
/// `0x183B`: this is an independent Rust engine that tracks rippled 3.3.0's
/// protocol surface, and claiming to BE rippled would misrepresent what runs
/// here. Deliberate consequences of a foreign identifier:
///   - `BuildInfo::isNewerVersion` (:171) tests `isXrpldVersion` first, so a
///     non-rippled identifier can never trigger peer upgrade-nag logic — the
///     field is inert on-network.
///   - VHS/explorers appear to decode the semver bits regardless of the
///     identifier (44 mainnet validators display non-rippled versions like
///     "1.0.4"), so this should render as "1.0.0". If a site gates on 0x183B
///     it will show no version for us — an acceptable price for honesty.
///
/// 1.0.0 is the Stage 3 release: state.rocks written from this engine's own
/// mutation overlay, full battery green (2026-08-28).
const SERVER_VERSION_ENCODED: u64 = 0x4856_0000_0000_0000
    | (1u64 << 40)
    | (0u64 << 32)
    | 0xC0_0000;

/// `sfCookie`: one random-ish value per process run (rippled: `valCookie_`,
/// drawn once at startup). Observers use it to distinguish a restart of one
/// validator from two processes sharing a key. Derived, not cryptographic —
/// uniqueness across restarts is all the field is for.
fn process_cookie() -> u64 {
    use std::sync::OnceLock;
    static COOKIE: OnceLock<u64> = OnceLock::new();
    *COOKIE.get_or_init(|| {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64 ^ (d.as_secs() << 32))
            .unwrap_or(0x5EED);
        let mixed = nanos ^ ((std::process::id() as u64) << 17);
        if mixed == 0 { 0x5EED } else { mixed }
    })
}

/// A validation's fields without its signature, split where `sfSignature` (VL,
/// field 6) falls in canonical order: `head` holds the fields that sort before
/// it, `tail` those after it (the Amendments vector, type 19). rippled 3.3.0+
/// drops a peer's validation whose fields are out of canonical order
/// (`STObject::set` with `requireCanonicalOrder`), so the signature must go
/// between the two, not at the end.
struct UnsignedValidation {
    head: Vec<u8>,
    tail: Vec<u8>,
}

/// Build the serialized validation object (without signature) for signing.
/// `voting` is the cadence switch (see `sign_validation`): ServerVersion and
/// the Amendments vote are emitted only when it is set. `None` if the signing
/// key is too long to serialize.
#[allow(clippy::too_many_arguments)] // one field per parameter; the caller is `sign_validation` alone
fn build_validation_for_signing(
    ledger_seq: u32,
    ledger_hash: &[u8; 32],
    validated_hash: Option<&[u8; 32]>,
    signing_time: u32,
    signing_pub_key: &[u8],
    flags: u32,
    voting: bool,
    amendments: Option<&[Hash256]>,
) -> Option<UnsignedValidation> {
    let mut buf = Vec::with_capacity(128);

    // Fields must be in canonical order (sorted by type_code, then field_code)
    // Type 2 (UINT32): Flags(2), LedgerSequence(6), SigningTime(9)
    buf.extend_from_slice(&field::FLAGS);
    buf.extend_from_slice(&flags.to_be_bytes());

    buf.extend_from_slice(&field::LEDGER_SEQUENCE);
    buf.extend_from_slice(&ledger_seq.to_be_bytes());

    buf.extend_from_slice(&field::SIGNING_TIME);
    buf.extend_from_slice(&signing_time.to_be_bytes());

    // Type 3 (UINT64): Cookie(10) on EVERY validation, ServerVersion(11) only
    // on the VOTING ledger — rippled RCLConsensus.cpp `validate()`:
    //     v.setFieldU64(sfCookie, valCookie_);
    //     // Report our server version every flag ledger:
    //     if (ledger.ledger->isVotingLedger())
    //         v.setFieldU64(sfServerVersion, BuildInfo::getEncodedVersion());
    // `isVotingLedger()` is the ledger directly PRECEDING a flag ledger
    // (seq % 256 == 255, Ledger.cpp). Until 2026-09-02 we attached
    // ServerVersion to every validation; observers classify those as
    // off-cadence and discard the version signal.
    buf.extend_from_slice(&field::COOKIE);
    buf.extend_from_slice(&process_cookie().to_be_bytes());

    if voting {
        buf.extend_from_slice(&field::SERVER_VERSION);
        buf.extend_from_slice(&SERVER_VERSION_ENCODED.to_be_bytes());
    }

    // Type 5 (HASH256): LedgerHash(1), ValidatedHash(25) — rippled attests
    // to the hash of the last fully validated ledger on every validation
    // ("This may be the hash of the ledger we are validating here, and
    // that's fine"). ConsensusHash(23) is the consensus tx SET id, which
    // this node does not track separately from the ledger's tx tree.
    buf.extend_from_slice(&field::LEDGER_HASH);
    buf.extend_from_slice(ledger_hash);
    if let Some(vh) = validated_hash {
        buf.extend_from_slice(&field::VALIDATED_HASH);
        buf.extend_from_slice(vh);
    }

    // Type 7 (VL): SigningPubKey(3) — length-prefixed
    buf.extend_from_slice(&field::SIGNING_PUB_KEY);
    let spk_len = signing_pub_key.len();
    if spk_len > 192 {
        eprintln!("[validation] signing pub key too long ({spk_len} bytes, max 192)");
        return None;
    }
    buf.push(spk_len as u8);
    buf.extend_from_slice(signing_pub_key);

    // Type 7 (VL) Signature(6) sorts here; `sign_validation` inserts it.

    // Type 19 (VECTOR256): Amendments(3) — only on the VOTING ledger
    // (seq % 256 == 255), the same ledger that carries the fee vote in
    // rippled; the flag ledger itself (seq % 256 == 0) tallies them.
    let mut tail = Vec::new();
    if let (true, Some(amends)) = (voting, amendments) {
        if !amends.is_empty() {
            tail.extend_from_slice(&field::AMENDMENTS);
            // VL length: total bytes = num_amendments * 32
            let total_bytes = amends.len() * 32;
            encode_vl_length(&mut tail, total_bytes);
            for h in amends {
                tail.extend_from_slice(&h.0);
            }
        }
    }

    Some(UnsignedValidation { head: buf, tail })
}

/// Encode a VL (variable length) prefix into the buffer.
fn encode_vl_length(buf: &mut Vec<u8>, len: usize) {
    if len <= 192 {
        buf.push(len as u8);
    } else if len <= 12480 {
        let adjusted = len - 193;
        buf.push((adjusted / 256 + 193) as u8);
        buf.push((adjusted % 256) as u8);
    } else {
        let adjusted = len - 12481;
        buf.push(241);
        buf.push((adjusted / 65536) as u8);
        buf.push(((adjusted / 256) % 256) as u8);
    }
}

/// Sign a validation for the given ledger.
/// Returns the full serialized validation (including signature) ready for TMValidation.
/// If `amendments` is Some, includes amendment votes (for flag ledgers).
pub fn sign_validation(
    identity: &NodeIdentity,
    ledger_seq: u32,
    ledger_hash: &[u8; 32],
    amendments: Option<&[Hash256]>,
) -> Vec<u8> {
    // Signing time: seconds since Ripple epoch (2000-01-01)
    // Ripple epoch = 946684800 Unix seconds
    let now_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let signing_time: u32 = now_unix
        .checked_sub(946684800)
        .unwrap_or(0)
        .try_into()
        .unwrap_or(u32::MAX);

    // Flags: kVfFullValidation — we fully validated this ledger.
    //
    //     include/xrpl/protocol/STValidation.h:19 (3.2.x):
    //     constexpr std::uint32_t kVfFullValidation = 0x00000001;
    //
    // This was 0x80000000 until 2026-08-17. That value is tfFullyCanonicalSig
    // (a TRANSACTION flag, TxFlags.h:60); STValidation::isFull() tests bit 0,
    // so every validation we emitted read as PARTIAL on VHS/explorers.
    // ⚠ The fix was first applied on m3060's ~/xrpl-330-prod only (deployed
    // 2026-08-26); this backport makes .39 canonical again so a future rsync
    // of this file cannot regress it. Verified live: VHS partial:false.
    let flags: u32 = 0x00000001;

    let pub_key = identity.public_key();

    // Cadence is decided HERE from the sequence, not by the caller: the
    // voting ledger directly precedes a flag ledger (rippled
    // `Ledger::isVotingLedger` = isFlagLedger(seq + 1)).
    let voting = crate::consensus::amendment_vote::is_voting_ledger(ledger_seq);
    if amendments.is_some() && !voting {
        eprintln!("[validation] amendment votes offered on non-voting ledger #{ledger_seq} — dropped (they belong on seq % 256 == 255)");
    }

    // Build the validation object without signature
    let Some(unsigned) = build_validation_for_signing(
        ledger_seq, ledger_hash, Some(ledger_hash), signing_time, pub_key, flags, voting, amendments,
    ) else {
        return Vec::new();
    };

    // Hash for signing: SHA512Half(VAL\0 || every field but the signature, in canonical order)
    let prefix: [u8; 4] = [0x56, 0x41, 0x4C, 0x00]; // "VAL\0"
    let mut hasher = Sha512::new();
    hasher.update(&prefix);
    hasher.update(&unsigned.head);
    hasher.update(&unsigned.tail);
    let full_hash = hasher.finalize();
    let sign_hash: [u8; 32] = full_hash[..32]
        .try_into()
        .expect("SHA-512 output is always 64 bytes, first 32 always converts");

    // Sign with our Secp256k1 key
    let signature = match identity.sign(&sign_hash) {
        Ok(sig) => sig,
        Err(e) => {
            eprintln!("[validation] Signing failed: {e}");
            return Vec::new();
        }
    };

    // Build the full validation: the signature takes its canonical place,
    // after the head and before the tail
    let mut full = unsigned.head;
    full.extend_from_slice(&field::SIGNATURE);
    // VL length encoding for signature (typically 72 bytes)
    let sig_len = signature.len();
    if sig_len < 192 {
        full.push(sig_len as u8);
    } else {
        // Multi-byte length (shouldn't happen for signatures)
        full.push(((sig_len - 193) / 256 + 193) as u8);
        full.push(((sig_len - 193) % 256) as u8);
    }
    full.extend_from_slice(&signature);
    full.extend_from_slice(&unsigned.tail);

    full
}

/// Build a validator manifest — maps master key to signing key + declares domain.
/// Uses the same key for both master and signing (sequence=1).
///
/// Manifest format (XRPL serialized object, canonical field order):
/// - Sequence (UINT32, type=2 field=4 → 0x24)
/// - PublicKey / master key (VL, type=7 field=1 → 0x71)
/// - SigningPubKey / ephemeral key (VL, type=7 field=3 → 0x73)
/// - Domain (VL, type=7 field=7 → 0x77) — ASCII domain for verification
/// - Signature from signing key (VL, type=7 field=6 → 0x76)
/// - MasterSignature from master key (VL, type=7 field=18 → 0x70 0x12)
pub fn build_manifest(identity: &NodeIdentity) -> Vec<u8> {
    let master_key = identity.master_public_key(); // Ed25519 (33 bytes, 0xED prefix)
    let signing_key = identity.public_key();        // Secp256k1 (33 bytes, 0x02/0x03 prefix)
    let domain = std::env::var("XRPL_DOMAIN").unwrap_or_else(|_| "halcyon-names.io".to_string());

    // Build unsigned manifest (fields in canonical order by type then field)
    let mut unsigned = Vec::with_capacity(256);

    // Sequence = 1 (UINT32, type=2 field=4 → 0x24)
    unsigned.push(0x24);
    unsigned.extend_from_slice(&1u32.to_be_bytes());

    // PublicKey = Ed25519 master key (VL, type=7 field=1 → 0x71)
    unsigned.push(0x71);
    unsigned.push(master_key.len() as u8);
    unsigned.extend_from_slice(master_key);

    // SigningPubKey = Secp256k1 ephemeral key (VL, type=7 field=3 → 0x73)
    unsigned.push(0x73);
    unsigned.push(signing_key.len() as u8);
    unsigned.extend_from_slice(signing_key);

    // Domain (VL, type=7 field=7 → 0x77) — raw ASCII bytes
    if !domain.is_empty() {
        let domain_bytes = domain.as_bytes();
        unsigned.push(0x77);
        encode_vl_length(&mut unsigned, domain_bytes.len());
        unsigned.extend_from_slice(domain_bytes);
    }

    // Signing data: prefix || unsigned_manifest
    let prefix: [u8; 4] = [0x4D, 0x41, 0x4E, 0x00]; // "MAN\0"
    let mut sign_data = Vec::with_capacity(4 + unsigned.len());
    sign_data.extend_from_slice(&prefix);
    sign_data.extend_from_slice(&unsigned);

    // Secp256k1 signs SHA512Half(data) — pre-hash required
    let mut hasher = Sha512::new();
    hasher.update(&sign_data);
    let full_hash = hasher.finalize();
    let sign_hash: [u8; 32] = full_hash[..32]
        .try_into()
        .expect("SHA-512 output is always 64 bytes, first 32 always converts");

    // Signature from SIGNING key (Secp256k1) — signs the HASH
    let signing_sig = match identity.sign(&sign_hash) {
        Ok(sig) => sig,
        Err(e) => {
            eprintln!("[manifest] Signing key signature failed: {e}");
            return Vec::new();
        }
    };

    // MasterSignature from MASTER key (Ed25519) — signs RAW data (Ed25519 hashes internally)
    let master_sig = match identity.master_sign(&sign_data) {
        Ok(sig) => sig,
        Err(e) => {
            eprintln!("[manifest] Master key signature failed: {e}");
            return Vec::new();
        }
    };

    // Build full manifest with both signatures
    let mut manifest = unsigned;

    // Signature (VL, type=7 field=6 → 0x76) — from signing/ephemeral key
    manifest.push(0x76);
    encode_vl_length(&mut manifest, signing_sig.len());
    manifest.extend_from_slice(&signing_sig);

    // MasterSignature (VL, type=7 field=18 → 0x70 0x12) — from master key
    manifest.push(0x70);
    manifest.push(0x12);
    encode_vl_length(&mut manifest, master_sig.len());
    manifest.extend_from_slice(&master_sig);

    eprintln!("[manifest] Master key: {}", hex::encode(master_key));
    eprintln!("[manifest] Signing key: {}", hex::encode(signing_key));
    eprintln!("[manifest] Domain: {domain}");
    eprintln!("[manifest] Built manifest ({} bytes)", manifest.len());
    manifest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_validation_produces_bytes() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let identity = NodeIdentity::generate().unwrap();
        let ledger_hash = [0xAB; 32];

        let validation = sign_validation(&identity, 100, &ledger_hash, None);

        // Should be non-empty
        assert!(validation.len() > 50);

        // Should contain the ledger hash
        assert!(validation.windows(32).any(|w| w == &ledger_hash));

        // Should contain the public key
        let pk = identity.public_key();
        assert!(validation.windows(pk.len()).any(|w| w == pk));
    }

    #[test]
    fn sign_validation_with_amendments() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let identity = NodeIdentity::generate().unwrap();
        let ledger_hash = [0xAB; 32];

        // 255 is the VOTING ledger (the one before flag ledger 256); votes
        // offered on 256 itself are dropped (see the cadence test below).
        let amendments = supported_amendments();
        let validation = sign_validation(&identity, 255, &ledger_hash, Some(&amendments));

        // Should be larger than without amendments
        let plain = sign_validation(&identity, 255, &ledger_hash, None);
        assert!(validation.len() > plain.len());

        // Should contain the Amendments field code [0x03, 0x13]
        assert!(validation.windows(2).any(|w| w == [0x03, 0x13]));
    }

    #[test]
    fn amendment_hash_deterministic() {
        let h1 = amendment_hash("MultiSign");
        let h2 = amendment_hash("MultiSign");
        assert_eq!(h1, h2);

        let h3 = amendment_hash("PayChan");
        assert_ne!(h1, h3);
    }

    /// Decode the (type, field) headers of a serialized validation in order —
    /// a substring search would false-positive on header-looking bytes inside
    /// a random public key or signature.
    fn fields_of(bytes: &[u8]) -> Vec<(u8, u8)> {
        field_spans(bytes).into_iter().map(|(id, _)| id).collect()
    }

    /// Each field's (type, field) header with the byte range it occupies, header included.
    fn field_spans(bytes: &[u8]) -> Vec<((u8, u8), std::ops::Range<usize>)> {
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            let start = i;
            let b = bytes[i];
            i += 1;
            let mut ty = b >> 4;
            let mut fld = b & 0x0F;
            if ty == 0 {
                ty = bytes[i];
                i += 1;
            }
            if fld == 0 {
                fld = bytes[i];
                i += 1;
            }
            let size = match ty {
                2 => 4,
                3 => 8,
                5 => 32,
                7 | 19 => {
                    // VL length: 1 byte ≤ 192, 2 bytes ≤ 12480, else 3 bytes
                    let b1 = bytes[i] as usize;
                    i += 1;
                    if b1 <= 192 {
                        b1
                    } else if b1 <= 240 {
                        let b2 = bytes[i] as usize;
                        i += 1;
                        193 + (b1 - 193) * 256 + b2
                    } else {
                        let b2 = bytes[i] as usize;
                        let b3 = bytes[i + 1] as usize;
                        i += 2;
                        12481 + (b1 - 241) * 65536 + b2 * 256 + b3
                    }
                }
                t => panic!("unexpected field type {t} at {i}"),
            };
            i += size;
            out.push(((ty, fld), start..i));
        }
        out
    }

    /// rippled's sort key for a field: `SField::fieldCode`, type in the high half.
    fn field_code((ty, fld): (u8, u8)) -> u32 {
        (ty as u32) << 16 | fld as u32
    }

    /// rippled 3.3.0+ reads a peer's validation with `requireCanonicalOrder`
    /// (`PeerImp::onMessage(TMValidation)` → `STObject::set`): each field's code must exceed
    /// the one before it, or the validation is dropped ("Fields in object are not in
    /// canonical order") and the sender charged for invalid data. The signature used to be
    /// appended after the Amendments vector (type 19), so every voting-ledger validation broke
    /// the order and never reached the network: 41 of 41 voting ledgers were missing at the
    /// reference node on 2026-09-24/25.
    #[test]
    fn every_validation_is_serialized_in_canonical_field_order() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let identity = NodeIdentity::generate().unwrap();
        let hash = [0x33u8; 32];
        let amends = supported_amendments();
        // An ordinary ledger, the voting ledger (seq % 256 == 255), the flag ledger.
        for seq in [106664651u32, 106664703, 106664704] {
            let v = sign_validation(&identity, seq, &hash, Some(&amends));
            let codes: Vec<u32> = fields_of(&v).into_iter().map(field_code).collect();
            assert!(codes.windows(2).all(|w| w[0] < w[1]), "#{seq}: field codes out of order: {codes:?}");
        }
    }

    /// rippled checks the signature against SHA512Half("VAL\0" || every field but the
    /// signature, in canonical order) — `STObject::getSigningHash`, `omitSigningFields`.
    #[test]
    fn the_signature_covers_the_canonical_fields_without_it() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let identity = NodeIdentity::generate().unwrap();
        let hash = [0x44u8; 32];
        let amends = supported_amendments();
        for seq in [106664651u32, 106664703] {
            let v = sign_validation(&identity, seq, &hash, Some(&amends));
            let mut spans = field_spans(&v);
            let sig = spans.iter().position(|(id, _)| *id == (7, 6)).expect("a Signature field");
            let (_, sig_span) = spans.remove(sig);
            spans.sort_by_key(|(id, _)| field_code(*id));
            let mut hasher = Sha512::new();
            hasher.update(b"VAL\0");
            for (_, span) in &spans {
                hasher.update(&v[span.clone()]);
            }
            let digest: [u8; 32] = hasher.finalize()[..32].try_into().expect("32 bytes");
            let sig_bytes = &v[sig_span][2..]; // header 0x76, one length byte (DER ≤ 72 bytes)
            assert!(identity.verify(&digest, sig_bytes).unwrap(), "#{seq}: signature does not cover the canonical fields");
        }
    }

    fn has_field(bytes: &[u8], hdr: &[u8]) -> bool {
        let (ty, fld) = match hdr {
            [h] => (h >> 4, h & 0x0F),
            [h, code] if h >> 4 == 0 => (*code, h & 0x0F),
            [h, code] => (h >> 4, *code),
            _ => unreachable!(),
        };
        fields_of(bytes).contains(&(ty, fld))
    }

    #[test]
    fn server_version_and_amendments_only_on_the_voting_ledger() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let identity = NodeIdentity::generate().unwrap();
        let hash = [0x11u8; 32];
        let amends = supported_amendments();
        // 106664651 % 256 == 203: an ordinary ledger — no version, no votes,
        // even if a caller offers amendments.
        let plain = sign_validation(&identity, 106664651, &hash, Some(&amends));
        assert!(has_field(&plain, &field::COOKIE), "Cookie is on every validation");
        assert!(!has_field(&plain, &field::SERVER_VERSION), "ServerVersion must not ride an ordinary ledger");
        assert!(!has_field(&plain, &field::AMENDMENTS), "Amendments must not ride an ordinary ledger");
        // The flag ledger itself (seq % 256 == 0) is NOT the voting ledger.
        let flag = sign_validation(&identity, 106664704, &hash, Some(&amends));
        assert!(!has_field(&flag, &field::SERVER_VERSION));
        assert!(!has_field(&flag, &field::AMENDMENTS));
        // The ledger before it (seq % 256 == 255) carries both.
        let voting = sign_validation(&identity, 106664703, &hash, Some(&amends));
        assert!(has_field(&voting, &field::SERVER_VERSION), "ServerVersion belongs on the voting ledger");
        assert!(has_field(&voting, &field::AMENDMENTS), "Amendments belong on the voting ledger");
        assert!(has_field(&voting, &field::VALIDATED_HASH));
    }

    #[test]
    fn validated_hash_follows_ledger_hash_in_canonical_order() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let identity = NodeIdentity::generate().unwrap();
        let hash = [0x22u8; 32];
        let v = sign_validation(&identity, 100, &hash, None);
        let f = fields_of(&v);
        let lh = f.iter().position(|x| *x == (5, 1)).unwrap();
        let vh = f.iter().position(|x| *x == (5, 25)).unwrap();
        assert!(lh < vh, "LedgerHash(1) precedes ValidatedHash(25)");
        assert_eq!(f.iter().filter(|x| x.0 == 5).count(), 2, "exactly LedgerHash and ValidatedHash");
    }

    /// No yes vote for SingleAssetVault or LendingProtocol (James, 2026-09-25): either amendment
    /// switches rippled's `Number` to its 19-digit mantissa for every transaction
    /// (`Rules.cpp` `setCurrentTransactionRules`), and the engine models the 16-digit scale only.
    #[test]
    fn the_api_names_the_pending_amendments_the_engine_implements() {
        let json = amendments_json();
        let implemented = json["ready_pending"].as_array().expect("ready_pending");
        let entry = |name: &str| implemented.iter().find(|a| a["name"] == name).cloned();
        // hashes as mainnet's `feature` RPC lists them
        assert_eq!(entry("BatchV1_1").expect("BatchV1_1")["hash"], "9F287AED3CDB50A7BD1ACEC24296A30C9B5230CCD136219317AC790E3B884377");
        assert_eq!(entry("PermissionDelegationV1_1").expect("PermissionDelegationV1_1")["hash"], "0F48FF561C709540328F31F1C97FD512ACC8B4E42138A161CB0E21ECA292540B");
        for name in ["SingleAssetVault", "LendingProtocol", "fixCleanup3_4_0"] {
            assert!(entry(name).is_none(), "{name} is not implemented");
        }
        // Implemented (tx/batch.rs, rippled 3.4.1) but no longer pending: ON on
        // mainnet by #107540484 (2026-10-09), and this list holds pending ones.
        assert!(entry("fixBatchV1_2").is_none(), "fixBatchV1_2 is enabled on mainnet, not pending");
        assert!(json["votes"].as_array().expect("votes").iter().any(|v| v == "BatchV1_1"));
    }

    /// 2026-09-26 (James): vote for exactly the pending amendments the engine is ready for. The vote list
    /// came from rippled 3.2.0's supported set: it voted for XChainBridge and fixXChainRewardRounding,
    /// which the engine has not verified, and not for PermissionDelegationV1_1, which it has (finding 360).
    #[test]
    fn we_vote_for_the_pending_amendments_the_engine_is_ready_for_and_no_others() {
        for (name, _) in READY_PENDING {
            assert!(SUPPORTED_AMENDMENT_NAMES.contains(name), "{name} is ready and must be voted for");
        }
        // pending on mainnet on 2026-09-26 and not ready in this engine
        for name in [
            "XChainBridge", "fixXChainRewardRounding", "fixBatchV1_2", "fixCleanup3_4_0", "DynamicMPT",
            "SingleAssetVault", "LendingProtocol", "LendingProtocolV1_1", "Sponsor", "ConfidentialTransfer",
        ] {
            assert!(!SUPPORTED_AMENDMENT_NAMES.contains(&name), "{name} is not ready and must not be voted for");
        }
    }

    /// Step 9: against mainnet's Amendments object at #107,606,611 (2026-10-12), every amendment we vote yes
    /// for is already enabled, so a pending-only validation carries no `sfAmendments` at all.
    #[test]
    fn pending_only_votes_drop_what_mainnet_has_enabled() {
        let sle: serde_json::Value =
            serde_json::from_str::<serde_json::Value>(include_str!("../tests/vectors/amendments_107606611.json")).unwrap()["node"].clone();
        let enabled = crate::amendment_guard::enabled_ids(&sle);
        let all = supported_amendments();
        assert_eq!(pending_votes(&all, &enabled), Vec::<Hash256>::new(), "every yes vote is enabled on mainnet");
        // Take two out of the enabled set: those two are voted for again, sorted, nothing else.
        let (a, b) = (amendment_hash("fixCleanup3_3_0"), amendment_hash("BatchV1_1"));
        let fewer: Vec<[u8; 32]> = enabled.iter().copied().filter(|e| *e != a.0 && *e != b.0).collect();
        let mut want = vec![a, b];
        want.sort_by(|x, y| x.0.cmp(&y.0));
        assert_eq!(pending_votes(&all, &fewer), want);
        // Nothing enabled: the full list, in rippled's sorted order.
        let p = pending_votes(&all, &[]);
        assert_eq!(p.len(), all.len());
        assert!(p.windows(2).all(|w| w[0].0 < w[1].0));
    }

    #[test]
    fn an_empty_vote_list_puts_no_amendments_field_on_the_voting_ledger() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let identity = NodeIdentity::generate().unwrap();
        let voting = sign_validation(&identity, 106664703, &[0x11u8; 32], Some(&[]));
        assert!(has_field(&voting, &field::SERVER_VERSION));
        assert!(!has_field(&voting, &field::AMENDMENTS));
    }

    #[test]
    fn no_yes_vote_for_the_amendments_that_widen_number() {
        let votes = supported_amendments();
        for name in ["SingleAssetVault", "LendingProtocol"] {
            assert!(!votes.contains(&amendment_hash(name)), "{name} must not be voted for");
        }
    }
}
