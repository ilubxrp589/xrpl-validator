//! A listen-only peer for the post-quantum private network (test branch `pq/verify-dilithium`, feature `pq`).
//!
//! Connects to one xrpld through the engine's own peer handshake, answers pings, sends nothing else, and runs
//! every proposal and validation it receives through the engine's own checks (`verify_proposal`,
//! `verify_validation_blob`) for `--secs` seconds, or until `--stop-file` exists. Writes what it saw (`--out`),
//! with each distinct proposal and validation as received, so the offline tests can replay them.
//!   cargo run -p xrpl-node --features pq --example pq_peer_listen -- \
//!     --peer 127.0.0.1:15911 --network-id 24199 --secs 60 --out pq-peer-capture.json
//! Exit 0 only when every ML-DSA-44 proposal and validation verified, each kind came from at least `--want-keys`
//! distinct ML-DSA-44 keys, and a one-byte forgery of each kind was refused. `--want-pq-identity` also requires the
//! peer's own node identity to be ML-DSA-44 (the handshake verified its ML-DSA session signature).
//!
//! Validator references (`F2` ‖ SHA-512Half(`F0 02` ‖ signing key), 33 bytes, xrplf/quantum @683bd971f0): a
//! validator writes one in place of its ML-DSA-44 signing key once its manifest sits in a validated ledger
//! (`OnChainManifests.cpp:61-87`). The engine resolves them through the manifests it holds; this listener holds no
//! validator list and does not keep `TMManifests` gossip, so `--manifests FILE` loads the validators' manifests
//! (hex, one per line), each verified with `unl_verify::verify_manifest`, into the engine's reference map
//! (`pq::set_validator_references`), as `live_viewer` does from a verified list.
//!   --expect-f2 yes   also require references: from `--want-keys` validators, all Valid; a flipped signature byte
//!                     Invalid; a flipped byte inside the reference Unsupported; the same message with that
//!                     validator's manifest left out of the map Unsupported (xrpld drops it without a charge)
//!   --expect-f2 no    require that no reference arrived (a network without OnChainManifests)
//!   --expect-f2 any   (default) count them, require nothing of them
//! The record keeps, per validator, the runs of ledgers it signed with its full key and by reference.
//!
//! Falcon-512 (branch `pq/algorithms`; XRPLF `xrplf/alphanet-uov-falcon` @8b755aec22, amendment QuantumFalcon):
//!   --algo falcon             require Falcon-512 keys (897 bytes, `0x09`) instead of ML-DSA-44 ones
//!   --quantum-falcon on|off   (default on) the engine's QuantumFalcon, as `[features] QuantumFalcon` would set it.
//!                             on: every Falcon proposal and validation Valid, from `--want-keys` keys; a flipped
//!                             signature byte Invalid; the unpadded (compressed) form of a real signature Invalid; the
//!                             same message judged with QuantumFalcon off, and with only Quantum on, Unsupported.
//!                             off: every Falcon proposal and validation Unsupported (xrpld drops them unverified),
//!                             a flipped byte too (refused before any signature is read)
//!   --expect-refused          require the handshake to refuse the peer's Falcon-512 identity (QuantumFalcon off);
//!                             the record is written and the exit is 0 only then
//!   --expect-no-falcon        require that no Falcon proposal or validation arrives (xrpld's validators do not sign
//!                             with a Falcon key before QuantumFalcon)
//!
//! UOV (branch `pq/algorithms`; the same AUF branch, amendment QuantumUOV): a UOV validator signs proposals and
//! validations by its 33-byte reference `F2 ‖ SHA-512Half(F0 01 ‖ key)`, which on AlphaNet's rules is its identity;
//! the key form comes from its manifest (`--manifests`: UOV manifests are 46,841 to 93,474 bytes, and no list carries
//! one), and the engine checks the 135-byte signature over the 32-byte signing hash.
//!   --algo uov                require UOV validator references, resolved through `--manifests`
//!   --profile alphanet|quantum (default alphanet with --algo uov, else quantum) the engine's post-quantum profile
//!                             (`pq::force_profile`): which branch's rules name what an F2 reference is
//!   --quantum-uov on|off      (default on) the engine's QuantumUOV, as `[features] QuantumUOV` would set it.
//!                             on: every UOV proposal and validation Valid, from `--want-keys` validators; a flipped
//!                             signature byte Invalid; a proposal's signature cut to 134 bytes Invalid; a flipped byte
//!                             inside a validation's reference Unsupported; the same message with its validator's
//!                             manifest left out of the map Unsupported (xrpld drops it without a charge); judged with
//!                             QuantumUOV off, or under the quantum profile (where an F2 names an ML-DSA-44 key),
//!                             Unsupported.
//!                             off: every UOV proposal and validation Unsupported (xrpld refuses them before
//!                             QuantumUOV), a flipped byte too
//!   --expect-no-uov           require that no UOV proposal or validation arrives (xrpld's validators do not sign with a
//!                             UOV key before QuantumUOV)
//!
//! SHRINCS (branch `pq/algorithms`, 2026-12-14; xrpld 5f17c29, amendment QuantumShrincs): AlphaNet's validators and its
//! list publisher sign with SHRINCS (49-byte keys, `F7`), stateless signatures of 5,777 bytes over the 32-byte signing
//! hash (`verifyDigest`).
//!   --algo shrincs            require SHRINCS keys, from `--want-keys` validators
//!   --quantum-shrincs on|off  (default on) the engine's QuantumShrincs, as `[features] QuantumShrincs` would set it.
//!                             on: every SHRINCS proposal and validation Valid; a flipped signature byte Invalid; a
//!                             signature one byte short Invalid; the same message judged with QuantumShrincs off
//!                             Unsupported. off: every SHRINCS proposal and validation Unsupported, a flipped byte too.
//!                             Either way **every** SHRINCS message is also judged with the switch the other way, and
//!                             counted per validator under `by_validator_other_way`: one run gives both sets of counts.
//!   --quantum-sphincs on|off, --quantum-mldsa65 on|off   (default on) QuantumSphincs and QuantumMLDSA65 likewise
//!
//! SLH-DSA-SHA2-128s (2026-12-17, GAP B, `docs/post-quantum/validators-mldsa65-slhdsa-2026-12-17.md`; xrpld 5f17c29,
//! amendment QuantumSphincs): validators with `[validator_key_type] sphincs` sign with 33-byte `F5` keys, 7,856-byte
//! signatures over the 32-byte signing hash. Their node identity stays secp256k1.
//!   --algo sphincs            require SLH-DSA keys, from `--want-keys` validators, with the same checks as SHRINCS under
//!                             `--quantum-sphincs` (a flipped signature byte, a signature one byte short, the same
//!                             message judged with QuantumSphincs the other way). Its forgeries are recorded under
//!                             `slhdsa_*`. `--algo ml-dsa-65` is refused: xrpld makes no ML-DSA-65 validator.
//! Every run also records `message_sizes`: the protobuf size of each proposal, validation and manifests message, and of
//! each manifest, by key algorithm (the 6-byte frame header not counted), with how many were over 1,024 bytes.
//!
//! A public network (XRPLF's AlphaNet, network 24100; 2026-12-08). The listener joins it exactly as it joins the private
//! network: one outbound connection, pongs to pings and nothing else (it relays nothing and sends no transaction,
//! proposal, validation or request). It refuses any network but AlphaNet's ID unless the peer is on this machine.
//!   --vl FILE                 the network's validator list as its site serves it (`vl.json`), verified by the engine's
//!                             `unl_verify::verify_vl` under the amendments set here; its validators are the trusted
//!                             ones, and the engine's own tally (`own_validated::Tally`) counts their full validations
//!                             toward the list's quorum. The record holds each ledger the tally saw reach quorum, with
//!                             its hash, so it can be held against the network's own `ledger` answers.
//!   --vl-pin HEX              the publisher's master key the list must carry (default: none, the list's own key is
//!                             recorded)
//!   --on-chain-manifests on|off  the engine's OnChainManifests (default: as the environment says)
//!   --crawl private|public    (default public) what the handshake asks for: `private` keeps this node's address out of
//!                             the peer's public /crawl answer
//!   --reconnects N            (default 0) connect again up to N times if the peer closes the link before the run ends,
//!                             `--reconnect-wait S` seconds apart (default 30)
//!   --keep N                  keep at most N distinct proposals and N distinct validations in the record (default: all)
//! Also recorded: every TMManifests message (each manifest verified, its keys' algorithms and sequence), every
//! validator list message (each blob verified as a list), messages from validators the list does not name, and the
//! count of every other message type.
//!
//! A long soak (AlphaNet, 2026-12-09): hours on one connection, everything streamed while it runs, so it can be checked
//! against the network as it goes. Still listen-only: nothing below sends anything.
//!   --tx-out FILE             every distinct relayed transaction (TMTransaction, TMTransactions), one JSON line each, as
//!                             it arrives: its hash, its bytes, when, and the newest ledger the engine's tally had validated
//!                             then (the state the engine holds at that moment). Repeats are counted, not written
//!   --events-out FILE         one JSON line per event: each connection and its end, each ledger the tally saw reach
//!                             quorum, each distinct validation (ledger, validator, outcome), a second hash for a ledger,
//!                             the first message from a key the list does not name, the first message of each other type,
//!                             every TMManifests and validator list message, a list applied
//!   --progress-out FILE       the counts so far, rewritten every `--progress-every S` seconds (default 60)
//!   --reconnect-max-wait S    the wait before a reconnect doubles after each short-lived connection or failed handshake,
//!                             from `--reconnect-wait` up to this (default: `--reconnect-wait`, no doubling)
//!   --reconnects-per-hour N   at most N reconnects in any hour (default: no limit beyond `--reconnects`)
//!   --apply-lists on|off      (default off) a validator list message from the peer that verifies (the same pinned
//!                             publisher) and carries a higher sequence replaces the trusted validators, as xrpld takes a
//!                             publisher's newer list
//! Distinct proposals and validations are remembered by a 64-bit digest, not their bytes, so memory stays flat.
//!
//! The tally counts a validation from the first copy checked `Valid`, not the first copy heard (2026-12-09, as
//! `live_viewer` since 78c20b75): a validation that came before its validator's manifest is `Unsupported` at first and
//! counted from a later copy. The record lists it once, under its first outcome; `validations_counted_from_a_later_copy`
//! and the `v_later` events say how many were counted that way.
//!   cargo test -p xrpl-node --features pq --example pq_peer_listen

// The record is one `json!` literal, deeper than the macro's default limit since the SHRINCS fields.
#![recursion_limit = "256"]

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use prost::Message as _;
use serde_json::{json, Value};
use tokio_util::codec::Framed;
use xrpl_node::consensus::sig_verify::{
    signing_key_of, split_validation_blob, verify_proposal, verify_validation_blob, SigOutcome,
};
use xrpl_node::consensus_record::parse_validation;
use xrpl_node::own_validated::Tally;
use xrpl_node::peer::{codec::MessageCodec, handshake::outbound_handshake, identity::NodeIdentity, message::PeerMessage, protocol};
use xrpl_node::manifests;
use xrpl_node::pq;
use xrpl_node::unl_verify;
use xrpl_ledger::shamap::wire::NodeId;

/// How a message names its signing key.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Form {
    /// The 1312-byte ML-DSA-44 key, written in full.
    Full,
    /// An 897-byte Falcon-512 key (always written in full: Falcon has no reference form).
    Falcon,
    /// A 33-byte validator reference that the manifests we hold resolve to an ML-DSA-44 key.
    Reference,
    /// A 33-byte validator reference that the manifests we hold resolve to a UOV key form (AlphaNet's rules).
    Uov,
    /// A 33-byte validator reference that they do not resolve.
    Unresolved,
    /// A 49-byte SHRINCS key (`F7`), always written in full.
    Shrincs,
    /// A 33-byte SLH-DSA-SHA2-128s key (`F5`).
    SlhDsa,
    /// A 1952-byte ML-DSA-65 key (never a validator's in xrpld 5f17c29: counted, never Valid).
    MlDsa65,
    /// Any other key (secp256k1, Ed25519, malformed).
    Classic,
}

impl Form {
    fn of(key: &[u8]) -> Self {
        if pq::is_validator_reference(key) {
            match pq::resolve_validator_reference(key) {
                Some(k) if pq::is_uov_key_form(&k) => Form::Uov,
                Some(_) => Form::Reference,
                None => Form::Unresolved,
            }
        } else if pq::is_dilithium_key(key) {
            Form::Full
        } else if pq::is_falcon_key(key) {
            Form::Falcon
        } else if pq::is_shrincs_key(key) {
            Form::Shrincs
        } else if pq::is_slhdsa_key(key) {
            Form::SlhDsa
        } else if pq::is_mldsa65_key(key) {
            Form::MlDsa65
        } else {
            Form::Classic
        }
    }
    fn name(self) -> &'static str {
        match self {
            Form::Full => "full key",
            Form::Falcon => "Falcon-512",
            Form::Reference => "F2 reference",
            Form::Uov => "UOV F2 reference",
            Form::Unresolved => "F2 unresolved",
            Form::Shrincs => "SHRINCS",
            Form::SlhDsa => "SLH-DSA-SHA2-128s",
            Form::MlDsa65 => "ML-DSA-65",
            Form::Classic => "classic",
        }
    }
    fn is_pq(self) -> bool {
        self != Form::Classic
    }
}

/// The label a message is counted under: its form and the first bytes of the key it resolves to (of the
/// reference itself when unresolved), so one validator's full-key and reference messages share the key part.
fn key_label(key: &[u8]) -> (Form, String) {
    let form = Form::of(key);
    let named = match form {
        Form::Reference => pq::resolve_validator_reference(key).unwrap_or_default(),
        // A UOV validator is named by its reference (its key forms all start F0 01).
        Form::Unresolved | Form::Uov | Form::Shrincs | Form::SlhDsa => key.get(1..).unwrap_or_default().to_vec(),
        _ => key.to_vec(),
    };
    let kind = match form {
        Form::Full | Form::Reference => "ML-DSA-44",
        Form::Uov => "UOV",
        Form::Falcon => "Falcon-512",
        Form::Unresolved => "ref",
        Form::Shrincs => "SHRINCS",
        Form::SlhDsa => "SLH-DSA",
        Form::MlDsa65 => "ML-DSA-65",
        Form::Classic => "classic",
    };
    (form, format!("{kind} {}…", hex::encode_upper(&named[..named.len().min(6)])))
}

/// `sig` with one byte flipped in its middle (byte 1000 of an ML-DSA-44 signature, 333 of a Falcon one).
fn flip_middle(sig: &[u8]) -> Vec<u8> {
    let mut bad = sig.to_vec();
    if !bad.is_empty() {
        let at = (bad.len() / 2).min(1000);
        bad[at] ^= 0x01;
    }
    bad
}

/// `blob` (a validation) with one byte flipped in the middle of its signature.
fn flip_validation_signature(blob: &[u8]) -> Vec<u8> {
    let mut bad = blob.to_vec();
    if let Some(sig) = split_validation_blob(blob).map(|s| s.signature).filter(|s| !s.is_empty()) {
        if let Some(at) = blob.windows(sig.len()).position(|w| w == sig.as_slice()) {
            bad[at + (sig.len() / 2).min(1000)] ^= 0x01;
        }
    }
    bad
}

/// A Falcon signature's unpadded (compressed) form: the 666 bytes without their trailing zero padding. PQClean's own
/// verifier takes it; xrpld (and the engine) must not.
fn compressed(sig: &[u8]) -> Vec<u8> {
    sig[..sig.iter().rposition(|&b| b != 0).map_or(0, |i| i + 1)].to_vec()
}

/// Judge `check` again with QuantumUOV forced to `uov_on` and the profile to `profile`, then put both back.
fn judged_uov(uov_on: bool, profile: pq::Profile, uov_was: bool, profile_was: pq::Profile, check: impl FnOnce() -> SigOutcome) -> SigOutcome {
    pq::force_quantum_uov(Some(uov_on));
    pq::force_profile(Some(profile));
    let o = check();
    pq::force_quantum_uov(Some(uov_was));
    pq::force_profile(Some(profile_was));
    o
}

/// Judge `check` again with QuantumShrincs forced to `on`, then put it back to `was`.
fn judged_shrincs(on: bool, was: bool, check: impl FnOnce() -> SigOutcome) -> SigOutcome {
    pq::force_quantum_shrincs(Some(on));
    let o = check();
    pq::force_quantum_shrincs(Some(was));
    o
}

/// The two hash-based families a validator signs with on AlphaNet's rules, each behind its own amendment: SHRINCS
/// (`--algo shrincs`) and SLH-DSA-SHA2-128s (`--algo sphincs`, xrpld's name for it; GAP B,
/// `validators-mldsa65-slhdsa-2026-12-17.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HashFamily {
    form: Form,
    /// The name the record and the checks use.
    name: &'static str,
    amendment: &'static str,
    /// The prefix of the family's forgery keys in the record.
    prefix: &'static str,
}

/// An `--algo` value. ML-DSA-65 is refused: xrpld 5f17c29 makes no validator of it (the GAP B doc, §1).
fn algo_arg(a: &str) -> Result<String, String> {
    match a {
        "ml-dsa" | "falcon" | "uov" | "shrincs" | "sphincs" => Ok(a.to_string()),
        "ml-dsa-65" => Err("--algo ml-dsa-65: an ML-DSA-65 key is an account key, and xrpld makes no validator of it \
                            ([validator_key_type], ValidatorKeys.cpp:30-58; Manifest.cpp:83-84)"
            .to_string()),
        _ => Err(format!("--algo is ml-dsa, falcon, uov, shrincs or sphincs, not {a}")),
    }
}

/// The hash-based family an `--algo` names, if any.
fn hash_family(algo: &str) -> Option<HashFamily> {
    match algo {
        "shrincs" => Some(HashFamily { form: Form::Shrincs, name: "SHRINCS", amendment: "QuantumShrincs", prefix: "shrincs" }),
        "sphincs" => Some(HashFamily { form: Form::SlhDsa, name: "SLH-DSA", amendment: "QuantumSphincs", prefix: "slhdsa" }),
        _ => None,
    }
}

/// Judge `check` again with the family's amendment forced to `on`, then put it back to `was`.
fn judged_family(f: HashFamily, on: bool, was: bool, check: impl FnOnce() -> SigOutcome) -> SigOutcome {
    if f.form == Form::Shrincs {
        return judged_shrincs(on, was, check);
    }
    pq::force_quantum_sphincs(Some(on));
    let o = check();
    pq::force_quantum_sphincs(Some(was));
    o
}

/// The protobuf size of each message kind by key algorithm (the 6-byte frame header not counted): how many, the
/// smallest, the largest, the total, and how many were over 1,024 bytes. XRPLF's performance page checks "the
/// 1,024-byte limit of a proposal message"; xrpld 5f17c29 has no such limit in code (the GAP B doc, §1).
/// One (kind, algorithm)'s sizes: how many, the smallest, the largest, the total, how many over 1,024 bytes.
type SizeRow = (u64, usize, usize, u64, u64);

#[derive(Default)]
struct Sizes(BTreeMap<(String, String), SizeRow>);

impl Sizes {
    fn add(&mut self, kind: &str, algo: &str, bytes: usize) {
        let e = self.0.entry((kind.to_string(), algo.to_string())).or_insert((0, usize::MAX, 0, 0, 0));
        e.0 += 1;
        e.1 = e.1.min(bytes);
        e.2 = e.2.max(bytes);
        e.3 += bytes as u64;
        e.4 += u64::from(bytes > 1024);
    }

    fn to_json(&self) -> Value {
        Value::Array(
            self.0
                .iter()
                .map(|((kind, algo), (n, min, max, sum, over))| {
                    json!({"kind": kind, "algo": algo, "n": n, "min": min, "max": max, "mean": sum / (*n).max(1), "over_1024": over})
                })
                .collect(),
        )
    }
}

/// Judge `check` again with QuantumFalcon forced to `falcon` and Quantum to `quantum`, then put both back.
fn judged_with(falcon: bool, quantum: bool, falcon_was: bool, quantum_was: bool, check: impl FnOnce() -> SigOutcome) -> SigOutcome {
    pq::force_quantum_falcon(Some(falcon));
    pq::force_quantum(Some(quantum));
    let o = check();
    pq::force_quantum_falcon(Some(falcon_was));
    pq::force_quantum(Some(quantum_was));
    o
}

fn outcome(o: SigOutcome) -> &'static str {
    match o {
        SigOutcome::Valid => "Valid",
        SigOutcome::Invalid => "Invalid",
        SigOutcome::Unsupported => "Unsupported",
    }
}

/// A validation's `Flags` and `LedgerSequence`: in canonical field order an STValidation starts with `sfFlags`
/// (`22`, required) and then `sfLedgerSequence` (`26`). (0, 0) for anything else.
fn validation_flags_seq(blob: &[u8]) -> (u32, u32) {
    let u32_at = |at: usize| blob.get(at..at + 4).and_then(|b| <[u8; 4]>::try_from(b).ok()).map(u32::from_be_bytes);
    match (blob.first(), blob.get(5), u32_at(1), u32_at(6)) {
        (Some(0x22), Some(0x26), Some(flags), Some(seq)) => (flags, seq),
        _ => (0, 0),
    }
}

/// One read of the trusted masters' `Manifest` entries in a ledger: its header first (`liBASE`, proven to its hash),
/// then the entries at their keylets (`liAS_NODE`, each node proven to its parent up to the header's state root).
struct LedgerRead {
    seq: u32,
    hash: [u8; 32],
    why: &'static str,
    header: xrpl_node::peer_fetch::LedgerFetch,
    state: Option<xrpl_node::peer_state::KeyedStateFetch>,
    keys: Vec<[u8; 32]>,
    started: tokio::time::Instant,
    requests: u32,
}

/// A validation's `LedgerHash` (Hash256 1), read without checking anything: the fields before it are fixed-size or
/// VL-prefixed (Vector256 `Amendments`).
fn validation_ledger_hash(blob: &[u8]) -> Option<[u8; 32]> {
    let mut i = 0;
    while i < blob.len() {
        let b0 = blob[i];
        let (t, f, h) = match (b0 >> 4, b0 & 0x0F) {
            (0, 0) => (*blob.get(i + 1)?, *blob.get(i + 2)?, 3),
            (0, f) => (*blob.get(i + 1)?, f, 2),
            (t, 0) => (t, *blob.get(i + 1)?, 2),
            (t, f) => (t, f, 1),
        };
        let at = i + h;
        let (len, pfx) = match t {
            1 => (2, 0),
            2 => (4, 0),
            3 => (8, 0),
            4 => (16, 0),
            5 => (32, 0),
            16 => (1, 0),
            17 => (20, 0),
            7 | 8 | 19 => {
                let b = *blob.get(at)? as usize;
                if b <= 192 {
                    (b, 1)
                } else if b <= 240 {
                    (193 + (b - 193) * 256 + *blob.get(at + 1)? as usize, 2)
                } else {
                    (12_481 + (b - 241) * 65_536 + *blob.get(at + 1)? as usize * 256 + *blob.get(at + 2)? as usize, 3)
                }
            }
            _ => return None,
        };
        if (t, f) == (5, 1) {
            return blob.get(at..at + 32)?.try_into().ok();
        }
        i = at + pfx + len;
    }
    None
}

/// Load `--manifests`: hex manifests, one per line. Returns the manifests that verified, and a line per manifest for
/// the log. They go into the engine's manifest cache as locally given ones (`manifests::Source::Local`), as xrpld takes
/// `[validator_token]` and its wallet database.
fn load_manifests(path: &str) -> Result<(Vec<Vec<u8>>, Vec<String>), Box<dyn std::error::Error>> {
    let (mut keys, mut log) = (Vec::new(), Vec::new());
    for line in std::fs::read_to_string(path)?.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let bytes = hex::decode(line)?;
        match xrpl_node::unl_verify::verify_manifest(&bytes) {
            Ok(m) => {
                let signing = m.signing_key.clone().unwrap_or_default();
                // A UOV master is named by its reference (its key form starts F0 01 like every other).
                let master_name = pq::manifest_key_name(&m.master_key);
                log.push(format!(
                    "manifest verified ({} bytes): master {} ({} bytes), sequence {}, signing key {} ({} bytes), reference {}",
                    bytes.len(),
                    hex::encode_upper(&master_name[..master_name.len().min(7)]),
                    m.master_key.len(),
                    m.sequence,
                    hex::encode_upper(&signing[..signing.len().min(6)]),
                    signing.len(),
                    pq::validator_reference(&signing).map_or("none".into(), |r| hex::encode_upper(&r[..7])),
                ));
                keys.push(bytes);
            }
            Err(e) => log.push(format!("manifest REFUSED ({} bytes): {e}", bytes.len())),
        }
    }
    Ok((keys, log))
}

/// The algorithm of a key as a manifest or a message carries it.
fn algo_of(key: &[u8]) -> &'static str {
    match key {
        k if k.len() == 33 && matches!(k[0], 0x02 | 0x03) => "secp256k1",
        k if k.len() == 33 && k[0] == 0xED => "Ed25519",
        k if pq::is_validator_reference(k) => "UOV reference (F2)",
        k if pq::is_dilithium_key(k) => "ML-DSA-44",
        k if pq::is_falcon_key(k) => "Falcon-512",
        k if pq::is_uov_key_form(k) => "UOV key form",
        k if pq::is_shrincs_key(k) => "SHRINCS",
        k if pq::is_slhdsa_key(k) => "SLH-DSA-SHA2-128s",
        k if pq::is_mldsa65_key(k) => "ML-DSA-65",
        _ => "unknown",
    }
}

/// What one manifest from a TMManifests message is: its size, its keys' algorithms, its sequence, and the engine's
/// verdict (`unl_verify::verify_manifest` under the amendments set here).
fn manifest_info(bytes: &[u8], listed: &HashSet<String>) -> Value {
    let split = unl_verify::split_manifest(bytes);
    let verdict = match unl_verify::verify_manifest(bytes) {
        Ok(_) => "verified".to_string(),
        Err(e) => e,
    };
    match split {
        Some(m) => {
            let name = pq::manifest_key_name(&m.master_key);
            json!({
                "bytes": bytes.len(), "sequence": m.sequence,
                "master": format!("{}…", hex::encode_upper(&name[..name.len().min(6)])),
                "master_algo": algo_of(&m.master_key), "listed": listed.contains(&hex::encode_upper(&name)),
                "signing_algo": m.signing_key.as_deref().map(algo_of), "verdict": verdict,
            })
        }
        None => json!({"bytes": bytes.len(), "verdict": verdict}),
    }
}

/// A validator list message's blob checked as a list: the same publisher manifest, blob and signature that `vl.json`
/// serves, verified by `unl_verify::verify_vl`. The message carries them as the site's strings (base64 manifest and
/// blob, hex signature).
fn list_message_info(manifest: &[u8], blob: &[u8], signature: &[u8], pin: Option<&str>) -> Value {
    let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_string();
    let (manifest, blob, signature) = (text(manifest), text(blob), text(signature));
    let publisher = unl_verify::decode_b64(&manifest)
        .and_then(|m| unl_verify::split_manifest(&m))
        .map(|m| hex::encode_upper(pq::manifest_key_name(&m.master_key)))
        .unwrap_or_default();
    let body = json!({"public_key": publisher, "manifest": manifest, "blob": blob, "signature": signature});
    match unl_verify::verify_vl(&body, pin) {
        Ok(v) => json!({"verified": true, "sequence": v.sequence, "validators": v.entries.len(),
                        "publisher": format!("{}…", &publisher[..publisher.len().min(12)])}),
        Err(e) => json!({"verified": false, "error": e}),
    }
}

/// [`list_message_info`], and the list itself when it verified.
fn list_message_verified(manifest: &[u8], blob: &[u8], signature: &[u8], pin: Option<&str>) -> (Value, Option<unl_verify::VerifiedUnl>) {
    let text = |b: &[u8]| String::from_utf8_lossy(b).trim().to_string();
    let info = list_message_info(manifest, blob, signature, pin);
    if info["verified"] != json!(true) {
        return (info, None);
    }
    let (manifest, blob_text, signature) = (text(manifest), text(blob), text(signature));
    let publisher = unl_verify::decode_b64(&manifest)
        .and_then(|m| unl_verify::split_manifest(&m))
        .map(|m| hex::encode_upper(pq::manifest_key_name(&m.master_key)))
        .unwrap_or_default();
    // A version-2 blob may name a later `effective` time: xrpld keeps it pending until then.
    let effective = unl_verify::decode_b64(&blob_text)
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|b| b.get("effective").and_then(Value::as_u64));
    let now_ripple = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs().saturating_sub(946_684_800))
        .unwrap_or(0);
    if effective.is_some_and(|e| e > now_ripple) {
        let mut info = info;
        info["effective_later"] = json!(effective);
        return (info, None);
    }
    let body = json!({"public_key": publisher, "manifest": manifest, "blob": blob_text, "signature": signature});
    (info, unl_verify::verify_vl(&body, pin).ok())
}

/// An append-only JSON-lines file (`--tx-out`, `--events-out`), flushed line by line; nothing when no path is given.
struct Lines(Option<std::io::BufWriter<std::fs::File>>);

impl Lines {
    fn open(path: &str) -> std::io::Result<Self> {
        if path.is_empty() {
            return Ok(Lines(None));
        }
        let f = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Lines(Some(std::io::BufWriter::new(f))))
    }
    fn put(&mut self, v: &Value) {
        if let Some(w) = self.0.as_mut() {
            let _ = writeln!(w, "{v}");
            let _ = w.flush();
        }
    }
}

/// Milliseconds since the Unix epoch, for lining events up with the network's own clock.
fn unix_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// A 64-bit digest of a message, to remember which ones were seen without keeping their bytes.
fn digest(bytes: &[u8]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

/// Whether this copy of a validation (digest `d`, checked with outcome `o`) is the one the engine's tally counts: the
/// first copy checked `Valid`, whichever copy that is. The record lists a validation the first time its bytes arrive;
/// the tally must not, since that copy may have been `Unsupported` (its validator reference named no key yet) while a
/// later copy, after the manifest, resolves. Until 2026-12-09 the listener voted only for the first copy, so such a
/// validation was never counted: the gap `live_viewer` closed in 78c20b75 (`SeenMessages`; xrplf/quantum a5c67f8,
/// `HashRouterFlags::UNRESOLVED`). Unlike `live_viewer`, this listener checks every copy, so it needs no hand-back:
/// only a second set of the validations already counted. Each vote is counted once, so a copy after that is not.
fn counts_in_tally(counted: &mut HashSet<u64>, d: u64, o: SigOutcome) -> bool {
    o == SigOutcome::Valid && counted.insert(d)
}

/// The wait before the next reconnect: `base` doubled for each failure in a row, at most `max`, and no sooner than
/// `per_hour` reconnects in the last hour allow.
fn reconnect_delay(base: u64, max: u64, fails: u32, recent: &VecDeque<tokio::time::Instant>, per_hour: usize) -> Duration {
    let backoff = base.saturating_mul(1u64 << fails.min(16)).min(max.max(base));
    let now = tokio::time::Instant::now();
    let hour = Duration::from_secs(3600);
    let in_hour: Vec<&tokio::time::Instant> = recent.iter().filter(|t| now.duration_since(**t) < hour).collect();
    let cap = if per_hour > 0 && in_hour.len() >= per_hour {
        // The oldest of the last `per_hour` reconnects must leave the hour first.
        in_hour.get(in_hour.len() - per_hour).map_or(Duration::ZERO, |t| hour.saturating_sub(now.duration_since(**t)))
    } else {
        Duration::ZERO
    };
    Duration::from_secs(backoff).max(cap)
}

/// Sleep `d`, waking every 5 s to look for the stop file. False when the stop file ended the wait.
async fn wait_or_stop(d: Duration, stop_file: &str) -> bool {
    let until = tokio::time::Instant::now() + d;
    while tokio::time::Instant::now() < until {
        if !stop_file.is_empty() && std::path::Path::new(stop_file).exists() {
            return false;
        }
        tokio::time::sleep((until - tokio::time::Instant::now()).min(Duration::from_secs(5))).await;
    }
    true
}

/// Whether `peer` (host:port) is on this machine.
fn is_local(peer: &str) -> bool {
    let host = peer.rsplit_once(':').map_or(peer, |(h, _)| h).trim_matches(|c| c == '[' || c == ']');
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let arg = |k: &str, d: &str| -> String {
        args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned().unwrap_or_else(|| d.to_string())
    };
    let peer = arg("--peer", "127.0.0.1:15911");
    let network_id: u32 = arg("--network-id", "24199").parse()?;
    let secs: u64 = arg("--secs", "60").parse()?;
    let out = arg("--out", "pq-peer-capture.json");
    let want_keys: usize = arg("--want-keys", "3").parse()?;
    // --want-pq-identity: also require the peer's own node identity (its Public-Key) to be ML-DSA-44.
    let want_pq_identity = args.iter().any(|a| a == "--want-pq-identity");
    let expect_f2 = arg("--expect-f2", "any");
    if !["yes", "no", "any"].contains(&expect_f2.as_str()) {
        return Err(format!("--expect-f2 is yes, no or any, not {expect_f2}").into());
    }
    let manifests_path = arg("--manifests", "");
    let stop_file = arg("--stop-file", "");
    let algo = algo_arg(&arg("--algo", "ml-dsa"))?;
    let falcon = algo == "falcon";
    let uov = algo == "uov";
    // SHRINCS or SLH-DSA: the hash-based family the validators sign with (`family`).
    let family = hash_family(&algo);
    let shrincs = family.is_some();
    let expect_refused = args.iter().any(|a| a == "--expect-refused");
    let expect_no_falcon = args.iter().any(|a| a == "--expect-no-falcon");
    let expect_no_uov = args.iter().any(|a| a == "--expect-no-uov");
    // The post-quantum profile (which branch's rules and numbers): AlphaNet's for UOV, the only branch that has it.
    let profile = match arg("--profile", if uov || shrincs { "alphanet" } else { "quantum" }).as_str() {
        "alphanet" => pq::Profile::AlphaNet,
        "quantum" => pq::Profile::Quantum,
        other => return Err(format!("--profile is alphanet or quantum, not {other}").into()),
    };
    pq::force_profile(Some(profile));

    // This listener holds no ledger, so it cannot read Quantum from an Amendments object. Like rippled's
    // `[features] Quantum` (or XRPL_FEATURE_QUANTUM=1 here), it is told Quantum is on.
    // `--quantum off` shows the other side: before Quantum the handshake refuses an ML-DSA-44 peer identity.
    let quantum_on = arg("--quantum", "on") != "off";
    pq::force_quantum(Some(quantum_on));
    // The same for QuantumFalcon (`[features] QuantumFalcon`): `--quantum-falcon off` shows the engine before it.
    let falcon_on = arg("--quantum-falcon", "on") != "off";
    pq::force_quantum_falcon(Some(falcon_on));
    // And QuantumUOV (`[features] QuantumUOV`). The manifests below are verified with it as set: a UOV manifest
    // verifies only with it, as xrpld takes none before it.
    let uov_on = arg("--quantum-uov", "on") != "off";
    pq::force_quantum_uov(Some(uov_on));
    // And the three of xrpld 5f17c29 (`[features] QuantumShrincs`, `QuantumSphincs`, `QuantumMLDSA65`).
    let shrincs_on = arg("--quantum-shrincs", "on") != "off";
    pq::force_quantum_shrincs(Some(shrincs_on));
    let sphincs_on = arg("--quantum-sphincs", "on") != "off";
    pq::force_quantum_sphincs(Some(sphincs_on));
    let mldsa65_on = arg("--quantum-mldsa65", "on") != "off";
    pq::force_quantum_mldsa65(Some(mldsa65_on));
    // The family's own amendment, as set above: what its messages are judged under.
    let fam_on = match family {
        Some(f) if f.form == Form::SlhDsa => sphincs_on,
        _ => shrincs_on,
    };
    // OnChainManifests, only when told (AlphaNet has it enabled).
    match arg("--on-chain-manifests", "").as_str() {
        "on" => pq::force_on_chain_manifests(Some(true)),
        "off" => pq::force_on_chain_manifests(Some(false)),
        _ => {}
    }
    pq::set_network_id(network_id);

    // Only AlphaNet among public networks; anything else must be on this machine.
    if !is_local(&peer) && network_id != pq::ALPHANET_NETWORK_ID {
        return Err(format!("--peer {peer} is not on this machine: this listener joins only AlphaNet (network {}) or a local network", pq::ALPHANET_NETWORK_ID).into());
    }
    let crawl_private = arg("--crawl", "public") == "private";
    xrpl_node::peer::handshake::set_crawl_private(crawl_private);
    let reconnects: u32 = arg("--reconnects", "0").parse()?;
    let reconnect_wait: u64 = arg("--reconnect-wait", "30").parse()?;
    let keep: usize = arg("--keep", &usize::MAX.to_string()).parse()?;
    // The long soak's streams and its reconnect policy (see the header).
    let mut txs = Lines::open(&arg("--tx-out", ""))?;
    let mut events = Lines::open(&arg("--events-out", ""))?;
    let progress_out = arg("--progress-out", "");
    let progress_every: u64 = arg("--progress-every", "60").parse()?;
    let reconnect_max_wait: u64 = arg("--reconnect-max-wait", &reconnect_wait.to_string()).parse()?;
    let reconnects_per_hour: usize = arg("--reconnects-per-hour", "0").parse()?;
    let apply_lists = arg("--apply-lists", "off") == "on";

    // The validator list (--vl): verified, then its validators are the trusted ones for the tally.
    let vl_path = arg("--vl", "");
    let vl_pin = arg("--vl-pin", "");
    let unl = if vl_path.is_empty() {
        None
    } else {
        let body: Value = serde_json::from_str(&std::fs::read_to_string(&vl_path)?)?;
        let v = unl_verify::verify_vl(&body, (!vl_pin.is_empty()).then_some(vl_pin.as_str()))
            .map_err(|e| format!("the validator list {vl_path} did not verify: {e}"))?;
        println!(
            "validator list verified: publisher {}… ({}), sequence {}, {} validators, {} manifests refused, expiration {}",
            &v.publisher[..12.min(v.publisher.len())],
            hex::decode(&v.publisher).map_or("?", |k| algo_of(&k)),
            v.sequence,
            v.entries.len(),
            v.manifests_rejected,
            v.expiration
        );
        Some(v)
    };
    let mut tally = Tally::default();
    // Signing key (and master) → the validator's label: the first bytes of its master key.
    let mut validator_of: HashMap<Vec<u8>, String> = HashMap::new();
    let mut listed: HashSet<String> = HashSet::new();
    // The trusted masters, by name (a UOV master by its F2): the list's, or `--trusted FILE` (hex names, one per
    // line, as xrpld's `[validators]`).
    let mut trusted_masters: Vec<Vec<u8>> = Vec::new();
    if let Some(v) = &unl {
        tally.set_unl(&v.entries.iter().map(|e| (e.public_key.clone(), e.signing_key.clone())).collect::<Vec<_>>());
        // The list's manifests go into the engine's manifest cache, Uncapped, and its masters are the trusted ones.
        manifests::note_list(v);
        for e in &v.entries {
            let label = format!("{}…", &e.public_key[..12.min(e.public_key.len())]);
            listed.insert(e.public_key.to_uppercase());
            if let Ok(m) = hex::decode(&e.public_key) {
                validator_of.insert(m.clone(), label.clone());
                trusted_masters.push(m);
            }
            if let Some(s) = e.signing_key.as_deref().and_then(|s| hex::decode(s).ok()) {
                validator_of.insert(s, label.clone());
            }
        }
    }
    let trusted_path = arg("--trusted", "");
    if !trusted_path.is_empty() {
        for line in std::fs::read_to_string(&trusted_path)?.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
            let m = hex::decode(line)?;
            let label = format!("{}…", &line[..12.min(line.len())].to_uppercase());
            listed.insert(line.to_uppercase());
            validator_of.insert(m.clone(), label);
            trusted_masters.push(m);
        }
        tally.set_unl(&trusted_masters.iter().map(|m| (hex::encode_upper(m), None)).collect::<Vec<_>>());
        manifests::set_trusted(trusted_masters.clone());
    }
    let trusting = !trusted_masters.is_empty();
    let mut master_label: HashMap<Vec<u8>, String> =
        trusted_masters.iter().map(|m| (m.clone(), format!("{}…", &hex::encode_upper(m)[..12.min(m.len() * 2)]))).collect();
    if trusting {
        println!("the tally: {} trusted validators, quorum {}", tally.unl_size(), tally.quorum());
    }
    // Manifests learned on the way (catch-up 2's item 5): from peers (`--gossip on|off`, default on: xrpld's
    // `[manifest_gossip]`) and from the ledger (`--ledger-manifests on`, a local network only: the listener asks the peer
    // for the ledger's header and for the trusted masters' Manifest entries, each node proven back to a ledger its own
    // tally validated, or before any is validated, xrplf/uov's read below quorum, `--bootstrap-after S`).
    let gossip_on = arg("--gossip", "on") != "off";
    let ledger_manifests = arg("--ledger-manifests", "off") == "on";
    if ledger_manifests && !is_local(&peer) {
        return Err("--ledger-manifests asks the peer for ledger data: a local network only (the listener sends nothing else to a public one)".into());
    }
    let bootstrap_after: u64 = arg("--bootstrap-after", "60").parse()?;
    let ledger_every: u32 = arg("--ledger-read-every", "4").parse()?;
    let expect_source = arg("--expect-source", "");

    // The manifests we hold (verified with Quantum as set above: an ML-DSA-44 manifest verifies only with it).
    let (given_manifests, manifest_log) =
        if manifests_path.is_empty() { (Vec::new(), Vec::new()) } else { load_manifests(&manifests_path)? };
    manifests::update(|c| {
        for m in &given_manifests {
            c.apply(m, manifests::Cap::Uncapped, manifests::Source::Local);
        }
    });
    let held = manifests::publish();
    // The references the manifests we hold give: every current signing key in the engine's manifest cache.
    let signing_keys = || manifests::with(manifests::ManifestCache::current_signing_keys);
    for l in &manifest_log {
        println!("{l}");
    }
    if !manifests_path.is_empty() {
        println!("validator references held: {held} (from {} manifests in {manifests_path})", manifest_log.len());
    }

    // The node identity builds rustls configs: pick the process-wide provider first, as the engine does.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let identity = NodeIdentity::generate()?;
    let started = tokio::time::Instant::now();
    let deadline = started + Duration::from_secs(secs);
    let mut counts: BTreeMap<(&'static str, Form, String, &'static str), u64> = BTreeMap::new();
    let mut other: BTreeMap<&'static str, u64> = BTreeMap::new();
    let (mut proposals, mut validations) = (Vec::new(), Vec::new());
    let mut seen: HashSet<u64> = HashSet::new();
    // The validations the tally has counted (`counts_in_tally`), and how many of them were counted from a copy that
    // came after the first (the first `Unsupported`: its reference resolved only later).
    let mut counted: HashSet<u64> = HashSet::new();
    let mut counted_from_later_copy = 0u64;
    let (mut forged_proposal, mut forged_validation) = (None, None);
    // For references: a flipped signature byte, a flipped byte inside the reference (validations), and the
    // message checked again with this validator's manifest left out of the map.
    let (mut forged_ref_proposal, mut forged_ref_validation, mut flipped_ref_byte) = (None, None, None);
    let (mut missing_manifest_proposal, mut missing_manifest_validation) = (None, None);
    // Falcon-512: a flipped signature byte, the compressed form, and the same message before QuantumFalcon (and with
    // only Quantum on).
    let (mut forged_falcon_proposal, mut forged_falcon_validation, mut compressed_falcon_proposal) = (None, None, None);
    let (mut falcon_off_proposal, mut falcon_off_validation) = (None, None);
    let (mut quantum_only_proposal, mut quantum_only_validation) = (None, None);
    // UOV: a flipped signature byte, a signature cut to 134 bytes, a flipped reference byte, the manifest left out,
    // QuantumUOV off, the quantum profile.
    let (mut forged_uov_proposal, mut forged_uov_validation, mut short_uov_proposal) = (None, None, None);
    let (mut uov_ref_byte_flipped, mut uov_missing_proposal, mut uov_missing_validation) = (None, None, None);
    let (mut uov_off_proposal, mut uov_off_validation) = (None, None);
    let (mut uov_quantum_profile_proposal, mut uov_quantum_profile_validation) = (None, None);
    // SHRINCS: a flipped signature byte, a signature one byte short, and the same message with QuantumShrincs the other
    // way; every SHRINCS message is also counted, per validator, as judged the other way.
    let (mut forged_shrincs_proposal, mut forged_shrincs_validation, mut short_shrincs_proposal) = (None, None, None);
    let (mut shrincs_other_proposal, mut shrincs_other_validation) = (None, None);
    let mut by_validator_other_way: BTreeMap<(String, &'static str, &'static str), u64> = BTreeMap::new();
    // The size of every proposal, validation and manifests message, and of each manifest, by key algorithm.
    let mut sizes = Sizes::default();
    // (resolved key label) -> (ledger seq, form) of each distinct full validation.
    let mut timeline: BTreeMap<String, BTreeMap<u32, Form>> = BTreeMap::new();
    let mut stopped_by_file = false;
    // The list's validators: (validator, kind, outcome) → count; messages from keys the list does not name.
    let mut by_validator: BTreeMap<(String, &'static str, &'static str), u64> = BTreeMap::new();
    let mut untrusted: BTreeMap<(String, &'static str, String, &'static str), u64> = BTreeMap::new();
    // The tally: (ledger, hash) → the most trusted full validations counted; the ledgers that reached quorum.
    let mut ledger_counts: BTreeMap<(u32, [u8; 32]), usize> = BTreeMap::new();
    let mut reached: BTreeMap<u32, ([u8; 32], usize, u64)> = BTreeMap::new();
    let (mut manifest_messages, mut manifests_seen) = (0u64, Vec::new());
    let mut list_messages = Vec::new();
    let mut connections = Vec::new();
    let mut peer_identity = Vec::new();
    let mut attempt = 0u32;
    // Distinct proposals and validations received (the record may keep fewer, `--keep`).
    let mut distinct = (0u64, 0u64);
    // Learning manifests: when each trusted validator's messages first resolved; an unresolved reference seen since the
    // last ledger read; the newest ledger any validation named; the ledger reads and the gossip, as recorded.
    let mut first_resolved: BTreeMap<String, u64> = BTreeMap::new();
    let mut unresolved_since_read = false;
    let mut newest_named: Option<(u32, [u8; 32])> = None;
    let mut newest_validated: Option<(u32, [u8; 32], u64)> = None;
    let mut ledger_reads: Vec<Value> = Vec::new();
    let mut gossip_reports: Vec<Value> = Vec::new();
    let mut read_seqs: HashSet<u32> = HashSet::new();
    let mut read_hashes: HashSet<[u8; 32]> = HashSet::new();
    let mut last_read_seq = 0u32;
    let mut read_job: Option<LedgerRead> = None;
    // keylet → the distinct entries read there (ledger, bytes), for the record and the test vectors.
    let mut ledger_entries: BTreeMap<String, Vec<(u32, String)>> = BTreeMap::new();
    // The long soak: transactions seen (hash → times received), the reconnects of the last hour and the failures in a
    // row, the progress clock, the list in force (its sequence and publisher) and the lists applied since.
    let mut tx_seen: HashMap<[u8; 32], u32> = HashMap::new();
    let mut recent_reconnects: VecDeque<tokio::time::Instant> = VecDeque::new();
    let mut fails = 0u32;
    let mut next_progress = started + Duration::from_secs(progress_every);
    let mut list_seq = unl.as_ref().map_or(0, |v| v.sequence);
    let list_publisher = unl.as_ref().map(|v| v.publisher.clone());
    let mut lists_applied: Vec<Value> = Vec::new();
    let mut second_hashes: Vec<Value> = Vec::new();
    if let Some(v) = &unl {
        events.put(&json!({"k": "list", "at_ms": 0, "unix_ms": unix_ms(), "source": "--vl", "sequence": v.sequence,
            "validators": v.entries.len(), "publisher": format!("{}…", &v.publisher[..12.min(v.publisher.len())])}));
    }

    'connect: loop {
        let hs = match outbound_handshake(&peer, &identity, network_id).await {
            Ok(hs) => hs,
            Err(e) if !expect_refused && !e.to_string().contains("before QuantumFalcon") => {
                let why = e.to_string();
                println!("connection {} to {peer} failed: {why}", attempt + 1);
                connections.push(json!({"attempt": attempt + 1, "error": why, "at_secs": started.elapsed().as_secs()}));
                events.put(&json!({"k": "handshake_failed", "attempt": attempt + 1, "at_ms": started.elapsed().as_millis() as u64, "unix_ms": unix_ms(), "error": why}));
                fails += 1;
                let wait = reconnect_delay(reconnect_wait, reconnect_max_wait, fails - 1, &recent_reconnects, reconnects_per_hour);
                if attempt < reconnects && tokio::time::Instant::now() + wait < deadline {
                    attempt += 1;
                    println!("connecting again in {} s ({attempt} of {reconnects})", wait.as_secs());
                    if !wait_or_stop(wait, &stop_file).await {
                        stopped_by_file = true;
                        break 'connect;
                    }
                    recent_reconnects.push_back(tokio::time::Instant::now());
                    continue 'connect;
                }
                if peer_identity.is_empty() {
                    return Err(e.into());
                }
                break 'connect;
            }
            Err(e) => {
                // Written down either way: with --expect-refused this is the result the run wants.
                let refused = e.to_string();
                let ok = expect_refused && refused.contains("before QuantumFalcon");
                println!("the engine's handshake refused {peer}: {refused}");
                println!("  {} the peer's Falcon-512 identity refused before QuantumFalcon, as xrpld refuses it", if ok { "ok  " } else { "FAIL" });
                let record = json!({
                    "what": "the engine's own handshake with XRPLF's xrpld (xrplf/alphanet-uov-falcon @8b755aec22) on the private network",
                    "peer": peer, "network_id": network_id, "algo": algo,
                    "quantum": quantum_on, "quantum_falcon": falcon_on,
                    "handshake_refused": refused, "expect_refused": expect_refused,
                    "failed_checks": u8::from(!ok),
                });
                std::fs::write(&out, serde_json::to_string_pretty(&record)?)?;
                println!("{}: handshake refused → {out}", if ok { "PASS" } else { "FAIL" });
                std::process::exit(i32::from(!ok));
            }
        };
        if expect_refused {
            println!("FAIL: the handshake was expected to refuse the peer's identity, and it connected");
            std::process::exit(1);
        }
        peer_identity = hs.peer_public_key.clone();
        let connected_at = started.elapsed().as_secs();
        println!(
            "connected to {peer} (network {network_id}) through the engine's handshake{}; the peer's identity is {} ({} bytes)",
            if attempt > 0 { format!(" (connection {})", attempt + 1) } else { String::new() },
            key_label(&peer_identity).1,
            peer_identity.len()
        );
        events.put(&json!({"k": "connect", "attempt": attempt + 1, "at_ms": started.elapsed().as_millis() as u64, "unix_ms": unix_ms(),
            "peer_identity": key_label(&peer_identity).1, "peer_identity_bytes": peer_identity.len()}));
        let connected_instant = tokio::time::Instant::now();
        let mut framed = Framed::new(hs.stream, MessageCodec);
        framed.read_buffer_mut().extend_from_slice(&hs.remaining_bytes);
        let mut ended = "the run's time was up";

        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            // The counts so far (`--progress-out`), written whole and then renamed into place.
            if !progress_out.is_empty() && now >= next_progress {
                next_progress = now + Duration::from_secs(progress_every);
                let snapshot = json!({
                    "at_ms": started.elapsed().as_millis() as u64, "unix_ms": unix_ms(),
                    "connection": attempt + 1, "connected_secs": connected_instant.elapsed().as_secs(),
                    "connections": connections, "list_sequence": list_seq, "lists_applied": lists_applied,
                    "distinct_proposals": distinct.0, "distinct_validations": distinct.1,
                    "validations_counted": counted.len(), "validations_counted_from_a_later_copy": counted_from_later_copy,
                    "by_validator": by_validator.iter().map(|((v, k, o), n)| json!({"validator": v, "kind": k, "outcome": o, "n": n})).collect::<Vec<_>>(),
                    "untrusted": untrusted.iter().map(|((key, k, a, o), n)| json!({"key": key, "kind": k, "algo": a, "outcome": o, "n": n})).collect::<Vec<_>>(),
                    "counts": counts.iter().map(|((k, f, key, o), n)| json!({"kind": k, "form": f.name(), "key": key, "outcome": o, "n": n})).collect::<Vec<_>>(),
                    "reached_quorum": reached.len(), "newest_validated": newest_validated.map(|(s, h, _)| json!({"ledger_index": s, "ledger_hash": hex::encode_upper(h)})),
                    "second_hashes": second_hashes.len(),
                    "transactions_distinct": tx_seen.len(), "transactions_received": tx_seen.values().map(|n| u64::from(*n)).sum::<u64>(),
                    "manifest_messages": manifest_messages, "manifests_received": manifests_seen.len(), "list_messages": list_messages.len(),
                    "other_messages": other,
                });
                let tmp = format!("{progress_out}.tmp");
                if std::fs::write(&tmp, serde_json::to_string_pretty(&snapshot)?).is_ok() {
                    let _ = std::fs::rename(&tmp, &progress_out);
                }
            }
            if !stop_file.is_empty() && std::path::Path::new(&stop_file).exists() {
                stopped_by_file = true;
                ended = "the stop file";
                break;
            }
            // A ledger read of the trusted masters' Manifest entries (`--ledger-manifests on`): for a reference no held
            // manifest names, the newest ledger the tally validated, once per ledger (AUF ManifestLookup::keyFromLedger);
            // every `--ledger-read-every` validated ledgers in any case (the round-start read, NetworkOPs.cpp:2434-2446);
            // and with no validated ledger for `--bootstrap-after` seconds (none yet, or the last one that old), the newest
            // ledger any validation names, which is not validated, once a ledger (xrplf/uov @1166ef1520
            // LedgerMaster::readManifestsBelowQuorum, LedgerMaster.cpp:969-989).
            if read_job.as_ref().is_some_and(|j| j.started.elapsed() > Duration::from_secs(20)) {
                let job = read_job.take().expect("a job");
                println!("[{} s] ledger {} ({}): no answer in 20 s, given up", started.elapsed().as_secs(), job.seq, job.why);
                ledger_reads.push(json!({"ledger_index": job.seq, "why": job.why, "error": "no answer in 20 s"}));
                read_hashes.insert(job.hash);
            }
            if ledger_manifests && read_job.is_none() && !trusted_masters.is_empty() {
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let pick = match newest_validated {
                    Some((vs, vh, _)) if vs > last_read_seq && unresolved_since_read => Some((vs, vh, "an unresolved reference (ManifestLookup)")),
                    Some((vs, vh, _)) if vs >= last_read_seq.saturating_add(ledger_every) => Some((vs, vh, "every few validated ledgers (round start)")),
                    _ => None,
                }
                .or_else(|| {
                    let stale = newest_validated.map_or(elapsed_ms, |(_, _, at)| elapsed_ms.saturating_sub(at));
                    match newest_named {
                        // xrplf/uov reads below quorum whenever the last validated ledger is old enough, unresolved
                        // references or not: a revocation that leaves the tally short is found only this way.
                        Some((ns, nh)) if stale >= bootstrap_after * 1000 && !read_hashes.contains(&nh) && ns > last_read_seq => {
                            Some((ns, nh, "below quorum, no recent validated ledger (xrplf/uov readManifestsBelowQuorum)"))
                        }
                        _ => None,
                    }
                });
                if let Some((seq, hash, why)) = pick {
                    let keys: Vec<[u8; 32]> = trusted_masters.iter().map(|m| manifests::keylet(m)).collect();
                    let mut header = xrpl_node::peer_fetch::LedgerFetch::new(hash);
                    let req = header.base_request();
                    framed.send(PeerMessage::GetLedger(req)).await?;
                    read_job = Some(LedgerRead { seq, hash, why, header, state: None, keys, started: tokio::time::Instant::now(), requests: 1 });
                }
            }
            let tick = (now + Duration::from_secs(1)).min(deadline);
            let next = match tokio::time::timeout_at(tick, framed.next()).await {
                Ok(n) => n,
                Err(_) => continue,
            };
            let Some(frame) = next else {
                println!("the peer closed the connection after {} s", started.elapsed().as_secs());
                ended = "the peer closed the connection";
                break;
            };
            let msg = match frame {
                Ok(m) => m,
                Err(e) => {
                    println!("the connection failed after {} s: {e}", started.elapsed().as_secs());
                    ended = "a read or decode error";
                    break;
                }
            };
            let now_ms = started.elapsed().as_millis() as u64;
            let mut newer_list: Option<unl_verify::VerifiedUnl> = None;
            match &msg {
                PeerMessage::Ping(p) if p.r#type == protocol::tm_ping::PingType::PtPing as i32 => {
                    framed
                        .send(PeerMessage::Ping(protocol::TmPing {
                            r#type: protocol::tm_ping::PingType::PtPong as i32,
                            seq: p.seq,
                            ping_time: p.ping_time,
                            net_time: None,
                        }))
                        .await?;
                }
                PeerMessage::ProposeSet(p) => {
                    let check = |key: &[u8], sig: &[u8]| {
                        verify_proposal(key, sig, p.propose_seq, p.close_time, &p.previousledger, &p.current_tx_hash)
                    };
                    let o = check(&p.node_pub_key, &p.signature);
                    let (form, label) = key_label(&p.node_pub_key);
                    sizes.add("proposal", algo_of(&p.node_pub_key), p.encoded_len());
                    if trusting {
                        let resolved = signing_key_of(&p.node_pub_key).map_or_else(|| p.node_pub_key.clone(), |k| k.into_owned());
                        let who = manifests::master_of(&resolved).and_then(|m| master_label.get(&m).cloned()).or_else(|| validator_of.get(&resolved).cloned());
                        match who {
                            Some(v) => {
                                first_resolved.entry(v.clone()).or_insert(now_ms);
                                if let Some(fam) = family.filter(|f| f.form == form) {
                                    let other = judged_family(fam, !fam_on, fam_on, || check(&p.node_pub_key, &p.signature));
                                    *by_validator_other_way.entry((v.clone(), "proposal", outcome(other))).or_default() += 1;
                                }
                                *by_validator.entry((v, "proposal", outcome(o))).or_default() += 1
                            }
                            None => {
                                let k = (label.clone(), "proposal", algo_of(&p.node_pub_key).to_string(), outcome(o));
                                if !untrusted.contains_key(&k) {
                                    events.put(&json!({"k": "untrusted", "at_ms": now_ms, "unix_ms": unix_ms(), "kind": "proposal", "key": label,
                                        "algo": algo_of(&p.node_pub_key), "key_bytes": p.node_pub_key.len(), "outcome": outcome(o)}));
                                }
                                *untrusted.entry(k).or_default() += 1
                            }
                        }
                    }
                    if form == Form::Unresolved {
                        unresolved_since_read = true;
                    }
                    *counts.entry(("proposal", form, label, outcome(o))).or_default() += 1;
                    if o == SigOutcome::Valid && form == Form::Full && forged_proposal.is_none() {
                        forged_proposal = Some(check(&p.node_pub_key, &flip_middle(&p.signature)));
                    }
                    if form == Form::Falcon && forged_falcon_proposal.is_none() {
                        // QuantumFalcon on: the forgery must be Invalid; off: Unsupported like the message itself.
                        forged_falcon_proposal = Some(check(&p.node_pub_key, &flip_middle(&p.signature)));
                        compressed_falcon_proposal = Some(check(&p.node_pub_key, &compressed(&p.signature)));
                        falcon_off_proposal =
                            Some(judged_with(false, false, falcon_on, quantum_on, || check(&p.node_pub_key, &p.signature)));
                        quantum_only_proposal =
                            Some(judged_with(false, true, falcon_on, quantum_on, || check(&p.node_pub_key, &p.signature)));
                    }
                    if let Some(fam) = family.filter(|f| f.form == form && forged_shrincs_proposal.is_none()) {
                        forged_shrincs_proposal = Some(check(&p.node_pub_key, &flip_middle(&p.signature)));
                        short_shrincs_proposal = Some(check(&p.node_pub_key, &p.signature[..p.signature.len().saturating_sub(1)]));
                        shrincs_other_proposal = Some(judged_family(fam, !fam_on, fam_on, || check(&p.node_pub_key, &p.signature)));
                    }
                    if uov && form == Form::Uov && forged_uov_proposal.is_none() {
                        // QuantumUOV on: the forgery must be Invalid; off: Unsupported like the message itself.
                        forged_uov_proposal = Some(check(&p.node_pub_key, &flip_middle(&p.signature)));
                        short_uov_proposal = Some(check(&p.node_pub_key, &p.signature[..p.signature.len().saturating_sub(1)]));
                        uov_off_proposal = Some(judged_uov(false, profile, uov_on, profile, || check(&p.node_pub_key, &p.signature)));
                        uov_quantum_profile_proposal =
                            Some(judged_uov(uov_on, pq::Profile::Quantum, uov_on, profile, || check(&p.node_pub_key, &p.signature)));
                        let resolved = signing_key_of(&p.node_pub_key).map(|k| k.into_owned()).unwrap_or_default();
                        pq::set_validator_references(signing_keys().iter().filter(|k| pq::manifest_key_name(k) != pq::manifest_key_name(&resolved)));
                        uov_missing_proposal = Some(check(&p.node_pub_key, &p.signature));
                        manifests::publish();
                    }
                    if o == SigOutcome::Valid && form == Form::Reference && forged_ref_proposal.is_none() {
                        forged_ref_proposal = Some(check(&p.node_pub_key, &flip_middle(&p.signature)));
                        let resolved = signing_key_of(&p.node_pub_key).map(|k| k.into_owned()).unwrap_or_default();
                        pq::set_validator_references(signing_keys().iter().filter(|k| pq::manifest_key_name(k) != pq::manifest_key_name(&resolved)));
                        missing_manifest_proposal = Some(check(&p.node_pub_key, &p.signature));
                        manifests::publish();
                    }
                    if seen.insert(digest(&p.signature)) {
                        distinct.0 += 1;
                        if proposals.len() < keep {
                            proposals.push(json!({
                                "node_pub_key": hex::encode_upper(&p.node_pub_key),
                                "signature": hex::encode_upper(&p.signature),
                                "propose_seq": p.propose_seq,
                                "close_time": p.close_time,
                                "previous_ledger": hex::encode_upper(&p.previousledger),
                                "tx_set_hash": hex::encode_upper(&p.current_tx_hash),
                                "form": form.name(),
                                "outcome": outcome(o),
                            }));
                        }
                    }
                }
                PeerMessage::Validation(v) => {
                    let o = verify_validation_blob(&v.validation);
                    let key = split_validation_blob(&v.validation).map(|s| s.signing_pub_key).unwrap_or_default();
                    sizes.add("validation", algo_of(&key), v.encoded_len());
                    let (form, label) = key_label(&key);
                    let mut validator_name = None;
                    if trusting {
                        let resolved = signing_key_of(&key).map_or_else(|| key.clone(), |k| k.into_owned());
                        let who = manifests::master_of(&resolved).and_then(|m| master_label.get(&m).cloned()).or_else(|| validator_of.get(&resolved).cloned());
                        validator_name = who.clone();
                        match who {
                            Some(name) => {
                                first_resolved.entry(name.clone()).or_insert(now_ms);
                                if let Some(fam) = family.filter(|f| f.form == form) {
                                    let other = judged_family(fam, !fam_on, fam_on, || verify_validation_blob(&v.validation));
                                    *by_validator_other_way.entry((name.clone(), "validation", outcome(other))).or_default() += 1;
                                }
                                *by_validator.entry((name, "validation", outcome(o))).or_default() += 1
                            }
                            None => {
                                let k = (label.clone(), "validation", algo_of(&key).to_string(), outcome(o));
                                if !untrusted.contains_key(&k) {
                                    events.put(&json!({"k": "untrusted", "at_ms": now_ms, "unix_ms": unix_ms(), "kind": "validation", "key": label,
                                        "algo": algo_of(&key), "key_bytes": key.len(), "outcome": outcome(o)}));
                                }
                                *untrusted.entry(k).or_default() += 1
                            }
                        }
                    }
                    if form == Form::Unresolved {
                        unresolved_since_read = true;
                    }
                    // The newest ledger any validation names (its hash, unverified): what xrplf/uov reads below quorum.
                    let (vflags, vseq) = validation_flags_seq(&v.validation);
                    if vflags & 1 == 1 && vseq >= newest_named.map_or(0, |(s, _)| s) {
                        if let Some(h) = validation_ledger_hash(&v.validation) {
                            newest_named = Some((vseq, h));
                        }
                    }
                    *counts.entry(("validation", form, label.clone(), outcome(o))).or_default() += 1;
                    if o == SigOutcome::Valid && form == Form::Full && forged_validation.is_none() {
                        forged_validation = Some(verify_validation_blob(&flip_validation_signature(&v.validation)));
                    }
                    if form == Form::Falcon && forged_falcon_validation.is_none() {
                        forged_falcon_validation = Some(verify_validation_blob(&flip_validation_signature(&v.validation)));
                        falcon_off_validation =
                            Some(judged_with(false, false, falcon_on, quantum_on, || verify_validation_blob(&v.validation)));
                        quantum_only_validation =
                            Some(judged_with(false, true, falcon_on, quantum_on, || verify_validation_blob(&v.validation)));
                    }
                    if let Some(fam) = family.filter(|f| f.form == form && forged_shrincs_validation.is_none()) {
                        forged_shrincs_validation = Some(verify_validation_blob(&flip_validation_signature(&v.validation)));
                        shrincs_other_validation = Some(judged_family(fam, !fam_on, fam_on, || verify_validation_blob(&v.validation)));
                    }
                    if uov && form == Form::Uov && forged_uov_validation.is_none() {
                        forged_uov_validation = Some(verify_validation_blob(&flip_validation_signature(&v.validation)));
                        if let Some(at) = v.validation.windows(key.len()).position(|w| w == key.as_slice()) {
                            let mut bad = v.validation.clone();
                            bad[at + 5] ^= 0x01;
                            uov_ref_byte_flipped = Some(verify_validation_blob(&bad));
                        }
                        uov_off_validation = Some(judged_uov(false, profile, uov_on, profile, || verify_validation_blob(&v.validation)));
                        uov_quantum_profile_validation =
                            Some(judged_uov(uov_on, pq::Profile::Quantum, uov_on, profile, || verify_validation_blob(&v.validation)));
                        let resolved = signing_key_of(&key).map(|k| k.into_owned()).unwrap_or_default();
                        pq::set_validator_references(signing_keys().iter().filter(|k| pq::manifest_key_name(k) != pq::manifest_key_name(&resolved)));
                        uov_missing_validation = Some(verify_validation_blob(&v.validation));
                        manifests::publish();
                    }
                    if o == SigOutcome::Valid && form == Form::Reference && forged_ref_validation.is_none() {
                        forged_ref_validation = Some(verify_validation_blob(&flip_validation_signature(&v.validation)));
                        if let Some(at) = v.validation.windows(key.len()).position(|w| w == key.as_slice()) {
                            let mut bad = v.validation.clone();
                            bad[at + 5] ^= 0x01;
                            flipped_ref_byte = Some(verify_validation_blob(&bad));
                        }
                        let resolved = signing_key_of(&key).map(|k| k.into_owned()).unwrap_or_default();
                        pq::set_validator_references(signing_keys().iter().filter(|k| pq::manifest_key_name(k) != pq::manifest_key_name(&resolved)));
                        missing_manifest_validation = Some(verify_validation_blob(&v.validation));
                        manifests::publish();
                    }
                    let d = digest(&v.validation);
                    let first = seen.insert(d);
                    if first {
                        distinct.1 += 1;
                        let (flags, seq) = validation_flags_seq(&v.validation);
                        events.put(&json!({"k": "v", "s": seq, "w": validator_name.as_deref().unwrap_or(label.as_str()), "full": flags & 1 == 1,
                            "h": validation_ledger_hash(&v.validation).map(|h| hex::encode_upper(&h[..8])), "o": outcome(o), "t": now_ms}));
                        // Full validations only (vfFullValidation, 0x00000001): partial ones never count toward quorum.
                        if form.is_pq() && flags & 1 == 1 {
                            timeline.entry(label.clone()).or_default().insert(seq, form);
                        }
                        if validations.len() < keep {
                            validations.push(json!({"data": hex::encode_upper(&v.validation), "ledger_seq": seq, "form": form.name(), "outcome": outcome(o)}));
                        }
                    }
                    {
                        // The engine's own tally: a Valid full validation from a trusted validator counts for its
                        // ledger, from the first copy checked Valid (not the first copy heard: `counts_in_tally`).
                        if trusting && counts_in_tally(&mut counted, d, o) {
                            if !first {
                                counted_from_later_copy += 1;
                                let (_, seq) = validation_flags_seq(&v.validation);
                                events.put(&json!({"k": "v_later", "s": seq, "w": validator_name.as_deref().unwrap_or(label.as_str()), "t": now_ms}));
                            }
                            if let Some(val) = parse_validation(&v.validation, now_ms) {
                                tally.vote(&val.signing_key, val.ledger_seq, val.ledger_hash, val.full, now_ms);
                                let n = tally.count(val.ledger_seq, &val.ledger_hash);
                                // A second hash for a ledger the tally already holds votes for (a fork, or a validator on
                                // another chain): recorded as it happens.
                                if !ledger_counts.contains_key(&(val.ledger_seq, val.ledger_hash))
                                    && ledger_counts.range((val.ledger_seq, [0u8; 32])..=(val.ledger_seq, [0xFFu8; 32])).next().is_some()
                                {
                                    let e = json!({"k": "second_hash", "at_ms": now_ms, "unix_ms": unix_ms(), "ledger_index": val.ledger_seq,
                                        "ledger_hash": hex::encode_upper(val.ledger_hash), "validator": validator_name});
                                    events.put(&e);
                                    second_hashes.push(e);
                                }
                                let c = ledger_counts.entry((val.ledger_seq, val.ledger_hash)).or_default();
                                *c = (*c).max(n);
                                if tally.quorum() > 0 && n >= tally.quorum() && !reached.contains_key(&val.ledger_seq) {
                                    reached.insert(val.ledger_seq, (val.ledger_hash, n, now_ms));
                                    events.put(&json!({"k": "q", "s": val.ledger_seq, "h": hex::encode_upper(val.ledger_hash), "n": n,
                                        "quorum": tally.quorum(), "t": now_ms, "u": unix_ms()}));
                                    if newest_validated.is_none_or(|(s, _, _)| val.ledger_seq > s) {
                                        newest_validated = Some((val.ledger_seq, val.ledger_hash, now_ms));
                                    }
                                }
                            }
                        }
                    }
                }
                PeerMessage::Manifests(m) => {
                    manifest_messages += 1;
                    sizes.add("manifests message", "-", m.encoded_len());
                    for one in &m.list {
                        manifests_seen.push(manifest_info(&one.stobject, &listed));
                    }
                    // Kept as xrpld keeps a peer's manifests (OverlayImpl::onManifests); nothing is relayed.
                    let list: Vec<Vec<u8>> = m.list.iter().map(|x| x.stobject.clone()).collect();
                    let trusted_set: HashSet<Vec<u8>> = trusted_masters.iter().cloned().collect();
                    let r = manifests::update(|c| c.apply_gossip(&list, &trusted_set, gossip_on));
                    if r.accepted > 0 || r.dropped {
                        println!(
                            "[{} s] TMManifests: {} received, {} accepted{} {:?}",
                            now_ms / 1000,
                            r.received,
                            r.accepted,
                            if r.dropped { ", all dropped (gossip off)" } else { "" },
                            r.results
                        );
                    }
                    gossip_reports.push(json!({"at_ms": now_ms, "received": r.received, "accepted": r.accepted, "dropped": r.dropped,
                        "refused_unread": r.refused_unread, "skipped_untrusted": r.skipped_untrusted, "results": r.results}));
                    // What the message held, by key algorithms, sequence, listed or not, and the engine's verdict.
                    let mut kinds: BTreeMap<String, u64> = BTreeMap::new();
                    for one in &m.list {
                        let i = manifest_info(&one.stobject, &listed);
                        let m_algo = format!("{}/{}", i["master_algo"].as_str().unwrap_or("?"), i["signing_algo"].as_str().unwrap_or("none"));
                        sizes.add("manifest", &m_algo, one.stobject.len());
                        let k = format!("{}/{} seq {} {} {}", i["master_algo"].as_str().unwrap_or("?"), i["signing_algo"].as_str().unwrap_or("none"),
                            i["sequence"], if i["listed"] == json!(true) { "listed" } else { "unlisted" }, i["verdict"].as_str().unwrap_or("?"));
                        *kinds.entry(k).or_default() += 1;
                    }
                    events.put(&json!({"k": "manifests", "at_ms": now_ms, "unix_ms": unix_ms(), "received": r.received, "accepted": r.accepted, "kinds": kinds}));
                }
                PeerMessage::LedgerData(d) => {
                    *other.entry(msg.name()).or_default() += 1;
                    let mut done = None;
                    if let Some(job) = read_job.as_mut().filter(|j| d.ledger_hash == j.hash) {
                        if job.state.is_none() {
                            match job.header.on_data(d) {
                                xrpl_node::peer_fetch::Step::BadHeader(e) => done = Some(Err(format!("bad header: {e}"))),
                                xrpl_node::peer_fetch::Step::PeerError(e) => done = Some(Err(format!("the peer answered error {e}"))),
                                _ => {}
                            }
                            if let Some(h) = job.header.header() {
                                if h.sequence != job.seq {
                                    done = Some(Err(format!("the header is ledger {}, not {}", h.sequence, job.seq)));
                                } else {
                                    let mut st = xrpl_node::peer_state::KeyedStateFetch::new(h.account_hash.0, &job.keys);
                                    if let Some(req) = st.next_request(&job.hash) {
                                        job.requests += 1;
                                        framed.send(PeerMessage::GetLedger(req)).await?;
                                    }
                                    job.state = Some(st);
                                }
                            }
                        } else if d.r#type == protocol::TmLedgerInfoType::LiAsNode as i32 {
                            let st = job.state.as_mut().expect("state");
                            st.offer(d.nodes.iter().filter_map(|n| Some((NodeId::from_raw(n.nodeid.as_deref()?)?, n.nodedata.clone()))));
                            if st.is_done() {
                                done = Some(Ok(()));
                            } else if let Some(req) = st.next_request(&job.hash) {
                                job.requests += 1;
                                framed.send(PeerMessage::GetLedger(req)).await?;
                            }
                        }
                    }
                    if let Some(result) = done {
                        let job = read_job.take().expect("a job");
                        last_read_seq = last_read_seq.max(job.seq);
                        read_seqs.insert(job.seq);
                        read_hashes.insert(job.hash);
                        unresolved_since_read = false;
                        let mut rec = json!({"ledger_index": job.seq, "ledger_hash": hex::encode_upper(job.hash), "why": job.why,
                            "requests": job.requests, "took_ms": job.started.elapsed().as_millis() as u64, "at_ms": now_ms});
                        match result.and_then(|_| job.state.and_then(|s| s.into_result()).ok_or_else(|| "incomplete".to_string())) {
                            Ok(found) => {
                                for (k, v) in &found {
                                    if let Some(v) = v {
                                        let seen = ledger_entries.entry(hex::encode_upper(k)).or_insert_with(Vec::new);
                                        let hx = hex::encode_upper(v);
                                        if !seen.iter().any(|(_, d)| *d == hx) {
                                            seen.push((job.seq, hx));
                                        }
                                    }
                                }
                                let reader = |k: &[u8; 32]| found.get(k).cloned().flatten();
                                let rep = manifests::update(|c| c.apply_ledger(&reader, &trusted_masters, job.seq));
                                println!(
                                    "[{} s] ledger {} ({}): {} Manifest entries of {} trusted masters, {} applied {:?}, {} not newer, {} refused {:?}",
                                    now_ms / 1000, job.seq, job.why, rep.found, rep.read, rep.accepted.len(), rep.accepted, rep.not_newer, rep.refused.len(), rep.refused
                                );
                                rec["found"] = json!(rep.found);
                                rec["applied"] = json!(rep.accepted);
                                rec["not_newer"] = json!(rep.not_newer);
                                rec["refused"] = json!(rep.refused);
                            }
                            Err(e) => {
                                println!("[{} s] ledger {} ({}): the read failed: {e}", now_ms / 1000, job.seq, job.why);
                                rec["error"] = json!(e);
                            }
                        }
                        ledger_reads.push(rec);
                    }
                }
                PeerMessage::ValidatorListCollection(c) => {
                    let pin = (!vl_pin.is_empty()).then_some(vl_pin.as_str());
                    for b in &c.blobs {
                        let manifest = b.manifest.as_deref().unwrap_or(&c.manifest);
                        let (mut info, verified) = list_message_verified(manifest, &b.blob, &b.signature, pin);
                        info["message"] = json!("ValidatorListCollection");
                        info["version"] = json!(c.version);
                        events.put(&json!({"k": "list_message", "at_ms": now_ms, "unix_ms": unix_ms(), "info": info}));
                        list_messages.push(info);
                        if let Some(v) = verified.filter(|v| v.sequence > newer_list.as_ref().map_or(list_seq, |n| n.sequence)) {
                            newer_list = Some(v);
                        }
                    }
                    *other.entry(msg.name()).or_default() += 1;
                }
                PeerMessage::ValidatorList(l) => {
                    let pin = (!vl_pin.is_empty()).then_some(vl_pin.as_str());
                    let (mut info, verified) = list_message_verified(&l.manifest, &l.blob, &l.signature, pin);
                    info["message"] = json!("ValidatorList");
                    info["version"] = json!(l.version);
                    events.put(&json!({"k": "list_message", "at_ms": now_ms, "unix_ms": unix_ms(), "info": info}));
                    list_messages.push(info);
                    if let Some(v) = verified.filter(|v| v.sequence > list_seq) {
                        newer_list = Some(v);
                    }
                    *other.entry(msg.name()).or_default() += 1;
                }
                // Relayed transactions: each distinct one written as it arrives, with the newest ledger the engine's
                // tally had validated then (what the mempool check is held against later). Nothing is relayed.
                PeerMessage::Transaction(_) | PeerMessage::Transactions(_) => {
                    let list: &[protocol::TmTransaction] = match &msg {
                        PeerMessage::Transaction(t) => std::slice::from_ref(t),
                        PeerMessage::Transactions(ts) => &ts.transactions,
                        _ => &[],
                    };
                    for t in list {
                        let hash = xrpl_node::mempool::validate::transaction_hash(&t.raw_transaction).0;
                        let times = tx_seen.entry(hash).or_insert(0);
                        *times += 1;
                        if *times == 1 {
                            txs.put(&json!({"n": tx_seen.len(), "at_ms": now_ms, "unix_ms": unix_ms(), "hash": hex::encode_upper(hash),
                                "status": t.status, "deferred": t.deferred, "receive_timestamp": t.receive_timestamp,
                                "validated_seq": newest_validated.map(|(s, _, _)| s), "named_seq": newest_named.map(|(s, _)| s),
                                "bytes": t.raw_transaction.len(), "blob": hex::encode_upper(&t.raw_transaction)}));
                        }
                    }
                    if !other.contains_key(msg.name()) {
                        events.put(&json!({"k": "msg_type", "at_ms": now_ms, "unix_ms": unix_ms(), "name": msg.name()}));
                    }
                    *other.entry(msg.name()).or_default() += 1;
                }
                m => {
                    if !other.contains_key(m.name()) {
                        events.put(&json!({"k": "msg_type", "at_ms": now_ms, "unix_ms": unix_ms(), "name": m.name()}));
                    }
                    *other.entry(m.name()).or_default() += 1
                }
            }
            // A newer list from the same publisher (`--apply-lists on`): its validators become the trusted ones, as
            // xrpld applies a publisher's list with a higher sequence; the tally keeps the votes it holds.
            if let Some(v) = newer_list.take() {
                let same_publisher = list_publisher.as_deref().is_none_or(|p| p.eq_ignore_ascii_case(&v.publisher));
                let mut e = json!({"k": "list_newer", "at_ms": now_ms, "unix_ms": unix_ms(), "sequence": v.sequence, "was": list_seq,
                    "validators": v.entries.len(), "same_publisher": same_publisher, "applied": apply_lists && same_publisher});
                if apply_lists && same_publisher && trusting {
                    tally.set_unl(&v.entries.iter().map(|e| (e.public_key.clone(), e.signing_key.clone())).collect::<Vec<_>>());
                    manifests::note_list(&v);
                    let before: HashSet<String> = listed.clone();
                    listed.clear();
                    trusted_masters.clear();
                    for en in &v.entries {
                        let label = format!("{}…", &en.public_key[..12.min(en.public_key.len())]);
                        listed.insert(en.public_key.to_uppercase());
                        if let Ok(m) = hex::decode(&en.public_key) {
                            validator_of.insert(m.clone(), label.clone());
                            master_label.insert(m.clone(), label.clone());
                            trusted_masters.push(m);
                        }
                        if let Some(s) = en.signing_key.as_deref().and_then(|s| hex::decode(s).ok()) {
                            validator_of.insert(s, label.clone());
                        }
                    }
                    e["added"] = json!(listed.difference(&before).map(|k| format!("{}…", &k[..12.min(k.len())])).collect::<Vec<_>>());
                    e["removed"] = json!(before.difference(&listed).map(|k| format!("{}…", &k[..12.min(k.len())])).collect::<Vec<_>>());
                    e["quorum"] = json!(tally.quorum());
                    list_seq = v.sequence;
                    println!("[{} s] validator list sequence {} applied: {} validators, quorum {}", now_ms / 1000, v.sequence, v.entries.len(), tally.quorum());
                }
                events.put(&e);
                lists_applied.push(e);
            }
        }
        let lasted = connected_instant.elapsed();
        connections.push(json!({"attempt": attempt + 1, "connected_at_secs": connected_at,
                                "ended_at_secs": started.elapsed().as_secs(), "ended": ended}));
        events.put(&json!({"k": "disconnect", "attempt": attempt + 1, "at_ms": started.elapsed().as_millis() as u64, "unix_ms": unix_ms(),
            "lasted_secs": lasted.as_secs(), "ended": ended}));
        if ended != "the peer closed the connection" && ended != "a read or decode error" {
            break 'connect;
        }
        // A connection that held for ten minutes resets the backoff; a short one doubles it.
        fails = if lasted >= Duration::from_secs(600) { 0 } else { fails + 1 };
        let wait = reconnect_delay(reconnect_wait, reconnect_max_wait, fails.saturating_sub(1), &recent_reconnects, reconnects_per_hour);
        if attempt >= reconnects || tokio::time::Instant::now() + wait >= deadline {
            break 'connect;
        }
        attempt += 1;
        println!("connecting again in {} s ({attempt} of {reconnects})", wait.as_secs());
        if !wait_or_stop(wait, &stop_file).await {
            stopped_by_file = true;
            break 'connect;
        }
        recent_reconnects.push_back(tokio::time::Instant::now());
    }

    let ran = started.elapsed().as_secs();
    println!("\nwhat arrived in {ran} s{}, as the engine judged it:", if stopped_by_file { " (stopped by the stop file)" } else { "" });
    for ((kind, form, key, o), n) in &counts {
        println!("  {kind:<10} {:<13} {key:<24} {o:<11} {n}", form.name());
    }
    println!("  other messages: {other:?}");

    // Per validator: runs of consecutive ledgers signed in one form.
    let mut runs_json = Vec::new();
    println!("  full validations by ledger, per validator (form: first-last):");
    for (label, by_seq) in &timeline {
        let mut runs: Vec<(Form, u32, u32)> = Vec::new();
        for (&seq, &form) in by_seq {
            match runs.last_mut() {
                Some((f, _, last)) if *f == form => *last = seq,
                _ => runs.push((form, seq, seq)),
            }
        }
        let text: Vec<String> = runs.iter().map(|(f, a, b)| format!("{}: {a}-{b}", f.name())).collect();
        println!("    {label:<24} {}", text.join(", "));
        runs_json.push(json!({"key": label, "runs": runs.iter().map(|(f, a, b)| json!({"form": f.name(), "first": a, "last": b})).collect::<Vec<_>>()}));
    }

    let keys_with = |kind: &str, forms: &[Form], want: &str| -> usize {
        counts
            .keys()
            .filter(|(k, f, _, o)| *k == kind && forms.contains(f) && *o == want)
            .map(|(_, _, key, _)| key)
            .collect::<HashSet<_>>()
            .len()
    };
    let validators_with = |kind: &str, forms: &[Form]| keys_with(kind, forms, "Valid");
    let seen_form = |form: Form| counts.keys().any(|(_, f, _, _)| *f == form);
    let n_ref = counts.iter().filter(|((_, f, _, _), _)| matches!(f, Form::Reference | Form::Unresolved)).map(|(_, n)| n).sum::<u64>();
    let mut checks = Vec::new();
    // UOV references: every message by an F2 key, resolved or not.
    let is_uov_form = |f: &Form| matches!(f, Form::Uov | Form::Unresolved);
    if uov && expect_no_uov {
        let n_uov = counts.iter().filter(|((_, f, _, _), _)| is_uov_form(f)).map(|(_, n)| n).sum::<u64>();
        let classic = counts.iter().filter(|((_, f, _, _), _)| *f == Form::Classic).map(|(_, n)| n).sum::<u64>();
        checks.push((n_uov == 0, format!("no UOV proposal or validation arrived ({n_uov} did; {classic} classic messages did)")));
    } else if uov {
        let n_uov = counts.iter().filter(|((_, f, _, _), _)| is_uov_form(f)).map(|(_, n)| n).sum::<u64>();
        let want = if uov_on { "Valid" } else { "Unsupported" };
        let forged_want = if uov_on { SigOutcome::Invalid } else { SigOutcome::Unsupported };
        let not_want = counts.iter().filter(|((_, f, _, o), _)| is_uov_form(f) && *o != want).map(|(_, n)| n).sum::<u64>();
        let unresolved = counts.iter().filter(|((_, f, _, _), _)| *f == Form::Unresolved).map(|(_, n)| n).sum::<u64>();
        let forms: &[Form] = &[Form::Uov, Form::Unresolved];
        let (p, v) = (keys_with("proposal", forms, want), keys_with("validation", forms, want));
        // No manifest file: the manifests must be learned (gossip, the ledger). A message whose reference no manifest
        // held yet names is dropped uncharged by xrpld and Unsupported here; every message resolved on arrival must be
        // Valid, and nothing Invalid.
        let learning = manifests_path.is_empty() && uov_on;
        if learning {
            let resolved_not_valid = counts.iter().filter(|((_, f, _, o), _)| *f == Form::Uov && *o != "Valid").map(|(_, n)| n).sum::<u64>();
            let n_resolved = counts.iter().filter(|((_, f, _, _), _)| *f == Form::Uov).map(|(_, n)| n).sum::<u64>();
            let invalid = counts.iter().filter(|((_, f, _, o), _)| is_uov_form(f) && *o == "Invalid").map(|(_, n)| n).sum::<u64>();
            checks.push((n_resolved > 0 && resolved_not_valid == 0, format!("every UOV proposal and validation whose reference resolved is Valid ({n_resolved} resolved, {resolved_not_valid} were not; {unresolved} arrived before their manifest, Unsupported as xrpld drops them)")));
            checks.push((invalid == 0, format!("no UOV message Invalid ({invalid})")));
        } else {
            checks.push((n_uov > 0 && not_want == 0, format!("every UOV proposal and validation {want} ({n_uov} arrived, {not_want} were not)")));
        }
        checks.push((p >= want_keys, format!("proposals from {p} UOV validators, {want} (want {want_keys})")));
        checks.push((v >= want_keys, format!("validations from {v} UOV validators, {want} (want {want_keys})")));
        if uov_on && !learning {
            checks.push((unresolved == 0, format!("every reference resolved through the manifests we hold ({unresolved} did not)")));
        }
        checks.push((forged_uov_proposal == Some(forged_want), format!("a UOV proposal with one signature byte flipped: {forged_uov_proposal:?}")));
        checks.push((forged_uov_validation == Some(forged_want), format!("a UOV validation with one signature byte flipped: {forged_uov_validation:?}")));
        checks.push((short_uov_proposal == Some(forged_want), format!("a UOV proposal with its signature cut to 134 bytes: {short_uov_proposal:?}")));
        checks.push((uov_ref_byte_flipped == Some(SigOutcome::Unsupported), format!("a UOV validation with one byte of its reference flipped (names no manifest we hold): {uov_ref_byte_flipped:?}")));
        checks.push((uov_missing_proposal == Some(SigOutcome::Unsupported), format!("a UOV proposal with its validator's manifest left out: {uov_missing_proposal:?}")));
        checks.push((uov_missing_validation == Some(SigOutcome::Unsupported), format!("a UOV validation with its validator's manifest left out: {uov_missing_validation:?}")));
        checks.push((uov_off_proposal == Some(SigOutcome::Unsupported), format!("the same UOV proposal judged with QuantumUOV off: {uov_off_proposal:?}")));
        checks.push((uov_off_validation == Some(SigOutcome::Unsupported), format!("the same UOV validation judged with QuantumUOV off: {uov_off_validation:?}")));
        checks.push((uov_quantum_profile_proposal == Some(SigOutcome::Unsupported), format!("the same UOV proposal under the quantum profile (an F2 names an ML-DSA-44 key there): {uov_quantum_profile_proposal:?}")));
        checks.push((uov_quantum_profile_validation == Some(SigOutcome::Unsupported), format!("the same UOV validation under the quantum profile: {uov_quantum_profile_validation:?}")));
        // A UOV key is never a node identity (no base58 form): the peer's is classic.
        checks.push((peer_identity.len() == 33, format!("the peer's own identity is a 33-byte classic key ({})", key_label(&peer_identity).1)));
    } else if let Some(fam) = family {
        let (fam_name, fam_amend) = (fam.name, fam.amendment);
        let n_shrincs = counts.iter().filter(|((_, f, _, _), _)| *f == fam.form).map(|(_, n)| n).sum::<u64>();
        let want = if fam_on { "Valid" } else { "Unsupported" };
        let forged_want = if fam_on { SigOutcome::Invalid } else { SigOutcome::Unsupported };
        let other_want = if fam_on { SigOutcome::Unsupported } else { SigOutcome::Valid };
        let not_want = counts.iter().filter(|((_, f, _, o), _)| *f == fam.form && *o != want).map(|(_, n)| n).sum::<u64>();
        let invalid = counts.iter().filter(|((_, f, _, o), _)| f.is_pq() && *o == "Invalid").map(|(_, n)| n).sum::<u64>();
        let (p, v) = (keys_with("proposal", &[fam.form], want), keys_with("validation", &[fam.form], want));
        checks.push((n_shrincs > 0 && not_want == 0, format!("every {fam_name} proposal and validation {want} ({n_shrincs} arrived, {not_want} were not)")));
        checks.push((invalid == 0, format!("no post-quantum proposal or validation Invalid on genuine traffic ({invalid})")));
        checks.push((p >= want_keys, format!("proposals from {p} {fam_name} keys, {want} (want {want_keys})")));
        checks.push((v >= want_keys, format!("validations from {v} {fam_name} keys, {want} (want {want_keys})")));
        checks.push((forged_shrincs_proposal == Some(forged_want), format!("a {fam_name} proposal with one signature byte flipped: {forged_shrincs_proposal:?}")));
        checks.push((forged_shrincs_validation == Some(forged_want), format!("a {fam_name} validation with one signature byte flipped: {forged_shrincs_validation:?}")));
        checks.push((short_shrincs_proposal == Some(forged_want), format!("a {fam_name} proposal with its signature one byte short: {short_shrincs_proposal:?}")));
        checks.push((shrincs_other_proposal == Some(other_want), format!("the same {fam_name} proposal with {fam_amend} {}: {shrincs_other_proposal:?}", if fam_on { "off" } else { "on" })));
        checks.push((shrincs_other_validation == Some(other_want), format!("the same {fam_name} validation with {fam_amend} {}: {shrincs_other_validation:?}", if fam_on { "off" } else { "on" })));
        if trusting {
            let other_not: u64 = by_validator_other_way.iter().filter(|((_, _, o), _)| *o != outcome(other_want)).map(|(_, n)| n).sum();
            let other_n: u64 = by_validator_other_way.values().sum();
            checks.push((other_n > 0 && other_not == 0, format!("every trusted {fam_name} message judged with {fam_amend} {}: {} ({other_n} judged, {other_not} were not)", if fam_on { "off" } else { "on" }, outcome(other_want))));
        }
        // A SHRINCS or SLH-DSA key is never a node identity: xrpld 5f17c29 takes secp256k1, ML-DSA-44 and, with QuantumFalcon,
        // Falcon-512 (Handshake.cpp:295-303). AlphaNet's hub is Falcon-512. (Until 2026-12-14 this check wanted a
        // 33-byte key, a wrong expectation: the first run's peer was Falcon-512 and the check failed on that alone.)
        let node_type = peer_identity.len() == 33 || pq::is_dilithium_key(&peer_identity) || pq::is_falcon_key(&peer_identity);
        checks.push((
            node_type && Form::of(&peer_identity) != fam.form,
            format!("the peer's own identity is a node key type xrpld takes (secp256k1, ML-DSA-44, Falcon-512), not {fam_name} ({})", key_label(&peer_identity).1),
        ));
    } else if falcon && expect_no_falcon {
        let n_falcon = counts.iter().filter(|((_, f, _, _), _)| *f == Form::Falcon).map(|(_, n)| n).sum::<u64>();
        let classic = counts.iter().filter(|((_, f, _, _), _)| *f == Form::Classic).map(|(_, n)| n).sum::<u64>();
        checks.push((n_falcon == 0, format!("no Falcon-512 proposal or validation arrived ({n_falcon} did; {classic} classic messages did)")));
    } else if falcon {
        let n_falcon = counts.iter().filter(|((_, f, _, _), _)| *f == Form::Falcon).map(|(_, n)| n).sum::<u64>();
        let want = if falcon_on { "Valid" } else { "Unsupported" };
        let off_want = if falcon_on { SigOutcome::Invalid } else { SigOutcome::Unsupported };
        let not_want = counts.iter().filter(|((_, f, _, o), _)| *f == Form::Falcon && *o != want).map(|(_, n)| n).sum::<u64>();
        let (p, v) = (keys_with("proposal", &[Form::Falcon], want), keys_with("validation", &[Form::Falcon], want));
        checks.push((n_falcon > 0 && not_want == 0, format!("every Falcon-512 proposal and validation {want} ({n_falcon} arrived, {not_want} were not)")));
        checks.push((p >= want_keys, format!("proposals from {p} Falcon-512 keys, {want} (want {want_keys})")));
        checks.push((v >= want_keys, format!("validations from {v} Falcon-512 keys, {want} (want {want_keys})")));
        checks.push((forged_falcon_proposal == Some(off_want), format!("a Falcon proposal with one signature byte flipped: {forged_falcon_proposal:?}")));
        checks.push((forged_falcon_validation == Some(off_want), format!("a Falcon validation with one signature byte flipped: {forged_falcon_validation:?}")));
        checks.push((compressed_falcon_proposal == Some(off_want), format!("a Falcon proposal with its signature's unpadded (compressed) form: {compressed_falcon_proposal:?}")));
        checks.push((falcon_off_proposal == Some(SigOutcome::Unsupported), format!("the same Falcon proposal judged with QuantumFalcon off: {falcon_off_proposal:?}")));
        checks.push((falcon_off_validation == Some(SigOutcome::Unsupported), format!("the same Falcon validation judged with QuantumFalcon off: {falcon_off_validation:?}")));
        checks.push((quantum_only_proposal == Some(SigOutcome::Unsupported), format!("the same Falcon proposal with only Quantum (ML-DSA-44) on: {quantum_only_proposal:?}")));
        checks.push((quantum_only_validation == Some(SigOutcome::Unsupported), format!("the same Falcon validation with only Quantum (ML-DSA-44) on: {quantum_only_validation:?}")));
    } else {
        let bad_pq = counts.iter().filter(|((_, f, _, o), _)| f.is_pq() && *o != "Valid").map(|(_, n)| n).sum::<u64>();
        let pq_forms = [Form::Full, Form::Reference];
        checks.push((bad_pq == 0, format!("every ML-DSA-44 proposal and validation verified, full key or reference ({bad_pq} did not)")));
        checks.push((validators_with("proposal", &pq_forms) >= want_keys, format!("proposals from {} ML-DSA-44 keys (want {want_keys})", validators_with("proposal", &pq_forms))));
        checks.push((validators_with("validation", &pq_forms) >= want_keys, format!("validations from {} ML-DSA-44 keys (want {want_keys})", validators_with("validation", &pq_forms))));
    }
    if !falcon && !uov && !shrincs && (expect_f2 != "yes" || seen_form(Form::Full)) {
        checks.push((forged_proposal == Some(SigOutcome::Invalid), format!("a full-key proposal with one signature byte flipped: {forged_proposal:?}")));
        checks.push((forged_validation == Some(SigOutcome::Invalid), format!("a full-key validation with one signature byte flipped: {forged_validation:?}")));
    }
    match expect_f2.as_str() {
        "yes" => {
            let (p, v) = (validators_with("proposal", &[Form::Reference]), validators_with("validation", &[Form::Reference]));
            checks.push((p >= want_keys, format!("proposals by reference from {p} validators, Valid (want {want_keys})")));
            checks.push((v >= want_keys, format!("validations by reference from {v} validators, Valid (want {want_keys})")));
            checks.push((forged_ref_proposal == Some(SigOutcome::Invalid), format!("a proposal by reference with one signature byte flipped: {forged_ref_proposal:?}")));
            checks.push((forged_ref_validation == Some(SigOutcome::Invalid), format!("a validation by reference with one signature byte flipped: {forged_ref_validation:?}")));
            checks.push((flipped_ref_byte == Some(SigOutcome::Unsupported), format!("a validation with one byte of its reference flipped (names no manifest we hold): {flipped_ref_byte:?}")));
            checks.push((missing_manifest_proposal == Some(SigOutcome::Unsupported), format!("a proposal by reference with its validator's manifest left out: {missing_manifest_proposal:?}")));
            checks.push((missing_manifest_validation == Some(SigOutcome::Unsupported), format!("a validation by reference with its validator's manifest left out: {missing_manifest_validation:?}")));
        }
        "no" => checks.push((n_ref == 0, format!("no proposal or validation by reference ({n_ref} arrived)"))),
        _ => {}
    }
    if want_pq_identity && falcon {
        checks.push((
            pq::is_falcon_key(&peer_identity),
            format!("the peer's own identity is Falcon-512, and its session signature verified ({})", key_label(&peer_identity).1),
        ));
    } else if want_pq_identity {
        checks.push((
            pq::is_dilithium_key(&peer_identity),
            format!("the peer's own identity is ML-DSA-44, and its session signature verified ({})", key_label(&peer_identity).1),
        ));
    }
    // The list's validators and the engine's tally (--vl).
    let mut tally_json = Value::Null;
    if trusting {
        let n_trusted = trusted_masters.len();
        let learning = uov && manifests_path.is_empty() && uov_on;
        println!("  by validator (the {n_trusted} trusted):");
        for ((name, kind, o), n) in &by_validator {
            println!("    {name:<16} {kind:<10} {o:<11} {n}");
        }
        if let Some(fam) = family {
            println!("  by validator, judged with {} {}:", fam.amendment, if fam_on { "off" } else { "on" });
            for ((name, kind, o), n) in &by_validator_other_way {
                println!("    {name:<16} {kind:<10} {o:<11} {n}");
            }
        }
        println!("  from keys the list does not name: {}", if untrusted.is_empty() { "none".to_string() } else { format!("{untrusted:?}") });
        let full_by_ledger: BTreeMap<u32, usize> =
            ledger_counts.iter().fold(BTreeMap::new(), |mut m, ((s, _), n)| {
                let e = m.entry(*s).or_insert(0);
                *e = (*e).max(*n);
                m
            });
        let (first, last) = (full_by_ledger.keys().next().copied(), full_by_ledger.keys().next_back().copied());
        // The first and the last ledger can be cut by the run's edges; judge the ones between.
        let inner: Vec<u32> = full_by_ledger.keys().copied().filter(|s| Some(*s) != first && Some(*s) != last).collect();
        let inner_reached = inner.iter().filter(|s| reached.contains_key(s)).count();
        let every_one = inner.iter().filter(|s| full_by_ledger[s] == n_trusted).count();
        let validators_valid = by_validator.keys().filter(|(_, k, o)| *k == "validation" && *o == "Valid").map(|(n, _, _)| n).collect::<HashSet<_>>().len();
        let not_valid: u64 = by_validator.iter().filter(|((_, _, o), _)| *o != "Valid").map(|(_, n)| n).sum();
        println!(
            "  the tally (quorum {}): {} ledgers with trusted full validations ({first:?}-{last:?}), {} reached quorum; of the {} between the edges {} did, {} with all {} validators",
            tally.quorum(), full_by_ledger.len(), reached.len(), inner.len(), inner_reached, every_one, n_trusted
        );
        checks.push((not_valid == 0 && !by_validator.is_empty(), format!("every proposal and validation from the trusted validators Valid ({not_valid} were not)")));
        checks.push((validators_valid == n_trusted, format!("Valid validations from {validators_valid} of the {n_trusted} trusted validators")));
        if !learning {
            checks.push((!inner.is_empty() && inner_reached == inner.len(), format!("the tally reached quorum on every ledger between the run's edges ({inner_reached} of {})", inner.len())));
        }
        tally_json = json!({
            "unl": n_trusted, "quorum": tally.quorum(),
            "list": unl.as_ref().map(|v| json!({"publisher": v.publisher, "sequence": v.sequence, "expiration": v.expiration, "manifests_rejected": v.manifests_rejected})),
            "ledgers_with_trusted_validations": full_by_ledger.len(), "reached_quorum": reached.len(),
            "between_edges": inner.len(), "between_edges_reached": inner_reached, "between_edges_with_every_validator": every_one,
            "validated": reached.iter().map(|(s, (h, n, ms))| json!({"ledger_index": s, "ledger_hash": hex::encode_upper(h), "count_at_quorum": n, "count": ledger_counts.get(&(*s, *h)).copied().unwrap_or(*n), "at_ms": ms})).collect::<Vec<_>>(),
            "short": full_by_ledger.iter().filter(|(s, _)| !reached.contains_key(s)).map(|(s, n)| json!({"ledger_index": s, "most_counted": n})).collect::<Vec<_>>(),
            "other_hashes": ledger_counts.iter().filter(|((s, h), _)| reached.get(s).is_some_and(|(rh, _, _)| rh != h)).map(|((s, h), n)| json!({"ledger_index": s, "ledger_hash": hex::encode_upper(h), "count": n})).collect::<Vec<_>>(),
        });
    }
    if manifest_messages > 0 {
        println!("  TMManifests: {manifest_messages} messages, {} manifests", manifests_seen.len());
    }
    // The manifests the engine holds for the trusted masters at the end, and where each came from.
    let held_json: Vec<Value> = manifests::with(|c| {
        trusted_masters
            .iter()
            .map(|m| match c.held(m) {
                Some(h) => json!({"master": master_label.get(m), "sequence": h.sequence, "revoked": h.revoked(), "source": h.source.name(),
                    "signing": h.signing_key.as_deref().map(|k| format!("{}…", hex::encode_upper(&pq::manifest_key_name(k)[..7]))),
                    "bytes": h.serialized.len()}),
                None => json!({"master": master_label.get(m), "held": false}),
            })
            .collect()
    });
    if trusting && (ledger_manifests || manifests_path.is_empty()) {
        println!("  the manifests held for the trusted validators:");
        for h in &held_json {
            println!("    {h}");
        }
        println!("  ledger reads: {}; first resolved (ms): {first_resolved:?}", ledger_reads.len());
        if !expect_source.is_empty() {
            let from: Vec<&str> = held_json.iter().filter_map(|h| h["source"].as_str()).collect();
            let all = from.len() == trusted_masters.len() && from.iter().all(|s| *s == expect_source);
            checks.push((all, format!("every trusted validator's manifest held, from {expect_source} ({from:?})")));
        }
        if uov && manifests_path.is_empty() && uov_on {
            let all_resolved = first_resolved.len() == trusted_masters.len();
            let t_all = first_resolved.values().max().copied().unwrap_or(u64::MAX);
            let after: Vec<u32> = ledger_counts.keys().map(|(s, _)| *s).filter(|s| reached.get(s).is_some_and(|(_, _, at)| *at > t_all)).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
            checks.push((all_resolved, format!("every trusted validator resolved ({} of {}), the last at {} ms", first_resolved.len(), trusted_masters.len(), if all_resolved { t_all.to_string() } else { "-".into() })));
            checks.push((after.len() >= 3, format!("the tally reached quorum on {} ledgers after every validator resolved", after.len())));
        }
    }
    if !list_messages.is_empty() {
        println!("  validator list messages: {}", list_messages.len());
    }
    println!("  message sizes (protobuf bytes, no frame header):");
    for r in sizes.to_json().as_array().into_iter().flatten() {
        println!("    {:<18} {:<36} n {:>6}  min {:>7}  max {:>7}  mean {:>7}  over 1,024 {:>6}", r["kind"].as_str().unwrap_or(""),
            r["algo"].as_str().unwrap_or(""), r["n"], r["min"], r["max"], r["mean"], r["over_1024"]);
    }
    let mut failed = 0;
    for (ok, what) in &checks {
        println!("  {} {what}", if *ok { "ok  " } else { "FAIL" });
        failed += usize::from(!ok);
    }
    let opt = |o: Option<SigOutcome>| o.map(outcome);
    let entries_json: Vec<Value> = ledger_entries
        .iter()
        .map(|(k, v)| json!({"index": k, "copies": v.iter().map(|(s, d)| json!({"ledger_index": s, "data": d})).collect::<Vec<_>>()}))
        .collect();
    let learning_json = json!({"gossip": gossip_on, "ledger_manifests": ledger_manifests,
        "trusted": trusted_masters.iter().map(hex::encode_upper).collect::<Vec<_>>(), "held": held_json,
        "first_resolved_ms": first_resolved, "gossip_reports": gossip_reports, "ledger_reads": ledger_reads, "ledger_entries": entries_json});
    let what_family = family.map(|f| {
        format!("{} proposals and validations received by the engine's own peer code from XRPLF's xrpld (5f17c29) on the private network", f.name)
    });
    let mut record = json!({
        "what": if !is_local(&peer) {
            "proposals and validations received, listen-only, by the engine's own peer code from XRPLF's public AlphaNet (network 24100)"
        } else if let Some(w) = &what_family {
            w.as_str()
        } else if uov {
            "UOV proposals and validations (by 33-byte validator references) received by the engine's own peer code from XRPLF's xrpld (xrplf/alphanet-uov-falcon @8b755aec22) on the private network"
        } else if falcon {
            "Falcon-512 proposals and validations received by the engine's own peer code from XRPLF's xrpld (xrplf/alphanet-uov-falcon @8b755aec22) on the private network"
        } else {
            "ML-DSA-44 proposals and validations received by the engine's own peer code from XRPLF's xrpld (xrplf/quantum @683bd971f0) on the private network, full keys and 33-byte validator references (F2)"
        },
        "peer": peer, "network_id": network_id, "secs": secs, "ran_secs": ran, "stopped_by_file": stopped_by_file,
        "expect_f2": expect_f2, "algo": algo, "quantum": quantum_on, "quantum_falcon": falcon_on,
        "quantum_uov": uov_on, "profile": format!("{profile:?}"),
        "quantum_shrincs": shrincs_on, "quantum_sphincs": sphincs_on, "quantum_mldsa65": mldsa65_on,
        "peer_identity": hex::encode_upper(&peer_identity),
        "manifests": manifest_log, "references_held": held,
        "counts": counts.iter().map(|((k, f, key, o), n)| json!({"kind": k, "form": f.name(), "key": key, "outcome": o, "n": n})).collect::<Vec<_>>(),
        "forgeries": {
            "full_key_proposal_signature_flipped": opt(forged_proposal),
            "full_key_validation_signature_flipped": opt(forged_validation),
            "reference_proposal_signature_flipped": opt(forged_ref_proposal),
            "reference_validation_signature_flipped": opt(forged_ref_validation),
            "reference_validation_reference_byte_flipped": opt(flipped_ref_byte),
            "reference_proposal_manifest_missing": opt(missing_manifest_proposal),
            "reference_validation_manifest_missing": opt(missing_manifest_validation),
            "falcon_proposal_signature_flipped": opt(forged_falcon_proposal),
            "falcon_validation_signature_flipped": opt(forged_falcon_validation),
            "falcon_proposal_compressed_form": opt(compressed_falcon_proposal),
            "falcon_proposal_quantum_falcon_off": opt(falcon_off_proposal),
            "falcon_validation_quantum_falcon_off": opt(falcon_off_validation),
            "falcon_proposal_only_quantum_on": opt(quantum_only_proposal),
            "falcon_validation_only_quantum_on": opt(quantum_only_validation),
            "uov_proposal_signature_flipped": opt(forged_uov_proposal),
            "uov_validation_signature_flipped": opt(forged_uov_validation),
            "uov_proposal_signature_134_bytes": opt(short_uov_proposal),
            "uov_validation_reference_byte_flipped": opt(uov_ref_byte_flipped),
            "uov_proposal_manifest_missing": opt(uov_missing_proposal),
            "uov_validation_manifest_missing": opt(uov_missing_validation),
            "uov_proposal_quantum_uov_off": opt(uov_off_proposal),
            "uov_validation_quantum_uov_off": opt(uov_off_validation),
            "uov_proposal_quantum_profile": opt(uov_quantum_profile_proposal),
            "uov_validation_quantum_profile": opt(uov_quantum_profile_validation),
        },
        "validator_runs": runs_json,
        "connections": connections, "crawl_private": crawl_private,
        "distinct_proposals": distinct.0, "distinct_validations": distinct.1,
        "validations_counted": counted.len(), "validations_counted_from_a_later_copy": counted_from_later_copy,
        "by_validator": by_validator.iter().map(|((v, k, o), n)| json!({"validator": v, "kind": k, "outcome": o, "n": n})).collect::<Vec<_>>(),
        "by_validator_other_way": by_validator_other_way.iter().map(|((v, k, o), n)| json!({"validator": v, "kind": k, "outcome": o, "n": n})).collect::<Vec<_>>(),
        "untrusted": untrusted.iter().map(|((key, k, a, o), n)| json!({"key": key, "kind": k, "algo": a, "outcome": o, "n": n})).collect::<Vec<_>>(),
        "tally": tally_json,
        "manifest_messages": manifest_messages, "manifests_received": manifests_seen,
        "list_messages": list_messages,
        "learning": learning_json,
        "lists_applied": lists_applied, "second_hashes": second_hashes,
        "transactions": {"distinct": tx_seen.len(), "received": tx_seen.values().map(|n| u64::from(*n)).sum::<u64>(),
                         "repeated": tx_seen.values().filter(|n| **n > 1).count()},
        "other_messages": other,
        "checks": checks.iter().map(|(ok, what)| json!({"ok": ok, "what": what})).collect::<Vec<_>>(),
        "proposals": proposals, "validations": validations, "failed_checks": failed,
    });
    // The hash-based family's forgeries, under its own prefix (SHRINCS's keys as before, and for every other algo).
    let fk = family.or_else(|| hash_family("shrincs")).expect("the SHRINCS family");
    let amend = format!("quantum_{}", fk.amendment.trim_start_matches("Quantum").to_lowercase());
    let p = fk.prefix;
    for (k, v) in [
        (format!("{p}_proposal_signature_flipped"), forged_shrincs_proposal),
        (format!("{p}_validation_signature_flipped"), forged_shrincs_validation),
        (format!("{p}_proposal_signature_one_byte_short"), short_shrincs_proposal),
        (format!("{p}_proposal_{amend}_other_way"), shrincs_other_proposal),
        (format!("{p}_validation_{amend}_other_way"), shrincs_other_validation),
    ] {
        record["forgeries"][k] = json!(opt(v));
    }
    record["message_sizes"] = sizes.to_json();
    std::fs::write(&out, serde_json::to_string_pretty(&record)?)?;
    println!(
        "{}: {} distinct proposals, {} distinct validations ({} and {} kept) → {out}",
        if failed == 0 { "PASS" } else { "FAIL" },
        distinct.0,
        distinct.1,
        record["proposals"].as_array().map_or(0, Vec::len),
        record["validations"].as_array().map_or(0, Vec::len)
    );
    std::process::exit(i32::from(failed != 0));
}

#[cfg(test)]
mod tests {
    //! The tally's counting rule on real data: the UOV private network's 30 validations (three UOV validators, ten
    //! ledgers) and its three manifests as the validators' `SetManifest` envelopes carried them
    //! (`tests/vectors/pq_uov_2026-12-08.json`, `pq_manifests_2026-12-08.json`, the data `tests/pq_unresolved.rs`
    //! uses), each validation heard before its manifest and again after it, as from a second peer.
    use super::*;

    fn load(name: &str) -> Value {
        let p = format!("{}/tests/vectors/{name}", env!("CARGO_MANIFEST_DIR"));
        serde_json::from_str(&std::fs::read_to_string(p).expect("vectors")).expect("json")
    }

    fn hx(v: &Value) -> Vec<u8> {
        hex::decode(v.as_str().expect("a hex string")).expect("hex")
    }

    /// The listener's handling of one copy: the record's first sighting, the check, and the tally's vote.
    struct Listener {
        seen: HashSet<u64>,
        counted: HashSet<u64>,
        tally: Tally,
        listed: usize,
        votes: usize,
        later: usize,
        old_rule_votes: usize,
    }

    impl Listener {
        fn hear(&mut self, blob: &[u8]) -> SigOutcome {
            let o = verify_validation_blob(blob);
            let d = digest(blob);
            let first = self.seen.insert(d);
            self.listed += usize::from(first);
            // The rule until 2026-12-09: a vote only for the first copy, whatever its outcome.
            self.old_rule_votes += usize::from(first && o == SigOutcome::Valid);
            if counts_in_tally(&mut self.counted, d, o) {
                let v = parse_validation(blob, 0).expect("a valid validation parses");
                self.tally.vote(&v.signing_key, v.ledger_seq, v.ledger_hash, v.full, 0);
                self.votes += 1;
                self.later += usize::from(!first);
            }
            o
        }
    }

    #[test]
    fn a_validation_before_its_manifest_is_counted_from_a_later_copy() {
        let m = load("pq_manifests_2026-12-08.json");
        let u = load("pq_uov_2026-12-08.json");
        let n = &u["privnet"];
        let masters: Vec<Vec<u8>> = m["validators"].as_array().unwrap().iter().map(|v| hx(&v["master_name"])).collect();
        let validations: Vec<Vec<u8>> = n["validations"].as_array().unwrap().iter().map(|v| hx(&v["data"])).collect();
        let ledgers: Vec<(u32, [u8; 32])> = n["validated_ledgers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| (l["ledger_index"].as_u64().unwrap() as u32, hx(&l["ledger_hash"]).try_into().unwrap()))
            .collect();
        let gossiped: Vec<Vec<u8>> = n["validators"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| {
                // The SetManifest envelope's Manifest object (E0 F0 … E1): the manifest's own bytes.
                let env = hx(&v["set_manifest"]["tx_blob"]);
                let start = env.windows(2).position(|w| w == [0xE0, 0xF0]).expect("an sfManifest") + 2;
                env[start..env.len() - 1].to_vec()
            })
            .collect();
        assert_eq!((validations.len(), ledgers.len(), gossiped.len()), (30, 10, 3));

        // AlphaNet's rules as the UOV private network had them; its three validators trusted, nothing learned yet.
        pq::force_profile(Some(pq::Profile::AlphaNet));
        pq::force_quantum_uov(Some(true));
        pq::force_on_chain_manifests(Some(true));
        manifests::reset();
        manifests::set_trusted(masters.clone());
        let mut tally = Tally::default();
        tally.set_unl(&masters.iter().map(|k| (hex::encode_upper(k), None)).collect::<Vec<_>>());
        let mut l = Listener {
            seen: HashSet::new(),
            counted: HashSet::new(),
            tally,
            listed: 0,
            votes: 0,
            later: 0,
            old_rule_votes: 0,
        };

        // Each validation before its manifest: its reference names no key yet.
        for v in &validations {
            assert_eq!(l.hear(v), SigOutcome::Unsupported);
        }
        assert_eq!((l.listed, l.votes), (30, 0));
        // The manifests, by gossip; then the same validations again, as a second peer's copies.
        assert_eq!(manifests::on_gossip(&gossiped).accepted, 3);
        for v in &validations {
            assert_eq!(l.hear(v), SigOutcome::Valid, "a later copy resolves");
        }
        assert_eq!((l.listed, l.votes, l.later), (30, 30, 30), "listed once, each counted from its later copy");
        assert_eq!(ledgers.iter().filter(|(s, h)| l.tally.count(*s, h) == 3).count(), 10, "all three validators on all ten ledgers");
        // A third copy: listed and counted already.
        for v in &validations {
            assert_eq!(l.hear(v), SigOutcome::Valid);
        }
        assert_eq!((l.listed, l.votes), (30, 30), "a copy after the vote is not counted again");
        assert_eq!(l.old_rule_votes, 0, "the rule until 2026-12-09 counts none of them");

        pq::force_on_chain_manifests(None);
        pq::force_quantum_uov(None);
        pq::force_profile(None);
        manifests::reset();
    }

    #[test]
    fn sphincs_is_slh_dsa_and_ml_dsa_65_is_refused() {
        assert_eq!(algo_arg("sphincs"), Ok("sphincs".to_string()));
        assert_eq!(algo_arg("shrincs"), Ok("shrincs".to_string()));
        let e = algo_arg("ml-dsa-65").expect_err("no ML-DSA-65 validator");
        assert!(e.contains("ML-DSA-65") && e.contains("account key"), "{e}");
        assert!(algo_arg("slh-dsa").is_err());
        let s = hash_family("sphincs").expect("a family");
        assert_eq!((s.form, s.name, s.amendment, s.prefix), (Form::SlhDsa, "SLH-DSA", "QuantumSphincs", "slhdsa"));
        let h = hash_family("shrincs").expect("a family");
        assert_eq!((h.form, h.name, h.amendment, h.prefix), (Form::Shrincs, "SHRINCS", "QuantumShrincs", "shrincs"));
        assert_eq!(hash_family("falcon"), None);
    }

    #[test]
    fn judged_family_turns_its_own_amendment_the_other_way_and_back() {
        let s = hash_family("sphincs").expect("a family");
        pq::force_quantum_sphincs(Some(true));
        pq::force_quantum_shrincs(Some(true));
        let seen = || if pq::quantum_sphincs_enabled() { SigOutcome::Valid } else { SigOutcome::Unsupported };
        assert_eq!(judged_family(s, false, true, seen), SigOutcome::Unsupported);
        assert!(pq::quantum_sphincs_enabled(), "put back");
        assert!(pq::quantum_shrincs_enabled(), "the other family untouched");
        pq::force_quantum_sphincs(None);
        pq::force_quantum_shrincs(None);
    }

    #[test]
    fn sizes_count_each_kind_and_those_over_1024_bytes() {
        let mut s = Sizes::default();
        s.add("proposal", "SLH-DSA-SHA2-128s", 7950);
        s.add("proposal", "SLH-DSA-SHA2-128s", 7952);
        s.add("proposal", "SLH-DSA-SHA2-128s", 1000);
        s.add("validation", "SLH-DSA-SHA2-128s", 8100);
        s.add("proposal", "secp256k1", 1024);
        let j = s.to_json();
        let rows = j.as_array().expect("rows");
        assert_eq!(rows.len(), 3);
        let p = rows.iter().find(|r| r["kind"] == "proposal" && r["algo"] == "SLH-DSA-SHA2-128s").expect("proposals");
        assert_eq!((p["n"].as_u64(), p["min"].as_u64(), p["max"].as_u64()), (Some(3), Some(1000), Some(7952)));
        assert_eq!((p["mean"].as_u64(), p["over_1024"].as_u64()), (Some(5634), Some(2)));
        let c = rows.iter().find(|r| r["algo"] == "secp256k1").expect("classic");
        assert_eq!(c["over_1024"].as_u64(), Some(0), "1,024 itself is not over");
        let v = rows.iter().find(|r| r["kind"] == "validation").expect("validations");
        assert_eq!((v["n"].as_u64(), v["over_1024"].as_u64()), (Some(1), Some(1)));
    }

    #[test]
    fn only_a_valid_copy_votes_and_only_once() {
        let mut counted = HashSet::new();
        assert!(!counts_in_tally(&mut counted, 7, SigOutcome::Unsupported));
        assert!(!counts_in_tally(&mut counted, 7, SigOutcome::Invalid));
        assert!(counts_in_tally(&mut counted, 7, SigOutcome::Valid));
        assert!(!counts_in_tally(&mut counted, 7, SigOutcome::Valid));
        assert!(counts_in_tally(&mut counted, 8, SigOutcome::Valid));
    }
}
