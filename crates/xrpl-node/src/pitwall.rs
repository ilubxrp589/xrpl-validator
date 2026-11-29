//! Pitwall fixtures (`fixture-v1`) through our engine, answered in Pitwall's `exec-response-v1` shape.
//!
//! Pitwall (LJ-XRPL/challenger, `tools/xrpl-pitwall`, MIT) is another team's differential tester. Each of its
//! fixtures is one transaction harvested from a validated ledger: the binary pre-state of the keys it touched,
//! the transaction blob, the parent ledger's amendments, fees and close time, the transaction's index, and what
//! rippled produced (result, binary metadata, post-state). An external client is plugged in as a command that
//! reads one fixture on stdin and writes `{"ter","meta_blob","post_state"}` on stdout; `pitwall_eval` is that
//! command for our engine, and `pitwall_run` is our own runner over a directory of fixtures (it does not run
//! any Pitwall code: the fixtures are data, parsed and never executed).
//!
//! The adapter semantics Pitwall's README lists, and where each lands here:
//! 1. the ledger being built closes at `parent_close_time + close_time_resolution`: the base header carries the
//!    parent's close time and the fixture's resolution, which `LedgerHeader::building_close_time` adds (and the
//!    shim's header does the same for libxrpl);
//! 2. the retired amendments ([`RETIRED_341`], `XRPL_RETIRE_*` in rippled 3.4.1's `features.macro`) are
//!    unioned into `enabled_amendments`: devnet's genesis Amendments object leaves them out;
//! 3. the metadata's TransactionIndex is the fixture's `tx_index`;
//! 4. `apply_flags` and `network_id` go to libxrpl as given. Our engine has no open-ledger path, so it reads
//!    neither: every flag Pitwall names (tapRETRY, tapFAIL_HARD) and the NetworkID check only decide tel/ter
//!    results, which never reach a validated ledger;
//! 5. `post_state` answers every key of `expected_post_state`: the object after the transaction in binary
//!    (uppercase hex), or null when it does not exist afterwards.
//!
//! The engine reads its amendments and reserves from the Amendments and FeeSettings objects. A fixture carries
//! them as fields instead, so when its pre-state lacks the objects the native leg seats synthetic ones built
//! from those fields; they are never reported in `post_state` unless a fixture asks for their keys.

use std::collections::{BTreeMap, HashMap};

use serde_json::{json, Map, Value};
use xrpl_core::types::Hash256;
use xrpl_ledger::ledger::header::LedgerHeader;
use xrpl_ledger::ledger::keylet;
use xrpl_ledger::ledger::sandbox::SandboxEntry;
use xrpl_ledger::ledger::state::LedgerState;
use xrpl_ledger::shamap::hash::{sha512_half, sha512_half_prefixed, HASH_PREFIX_TRANSACTION_ID};

use crate::native_apply::{canon_for_encode, hexify_addresses};

pub type Key = [u8; 32];

/// Every `XRPL_RETIRE_FIX` / `XRPL_RETIRE_FEATURE` of rippled 3.4.1's `include/xrpl/protocol/detail/features.macro`
/// (58 entries; a fix's name is `fix` + the macro argument). Their code paths are always on; mainnet's Amendments
/// object still lists them, devnet's genesis object does not.
pub const RETIRED_341: &[&str] = &[
    "fix1201", "fix1368", "fix1373", "fix1512", "fix1513", "fix1515", "fix1523", "fix1528", "fix1543", "fix1571",
    "fix1578", "fix1623", "fix1781", "fixAmendmentMajorityCalc", "fixAMMOverflowOffer", "fixCheckThreading",
    "fixDisallowIncomingV1", "fixInnerObjTemplate", "fixMasterKeyAsRegularKey", "fixNonFungibleTokensV1_2",
    "fixNFTokenRemint", "fixNFTokenReserve", "fixPayChanRecipientOwnerDir", "fixQualityUpperBound",
    "fixReducedOffersV1", "fixRmSmallIncreasedQOffers", "fixSTAmountCanonicalize", "fixTakerDryOfferRemoval",
    "fixTrustLinesToSelf", "fixUniversalNumber", "Checks", "CheckCashMakesTrustLine", "Clawback", "CryptoConditions",
    "CryptoConditionsSuite", "DeletableAccounts", "DepositAuth", "DepositPreauth", "DisallowIncoming", "Escrow",
    "EnforceInvariants", "ExpandedSignerList", "FeeEscalation", "Flow", "FlowCross", "FlowSortStrands",
    "HardenedValidations", "ImmediateOfferKilled", "MultiSign", "MultiSignReserve", "NegativeUNL",
    "NonFungibleTokensV1_1", "PayChan", "RequireFullyCanonicalSig", "SortedDirectories", "TicketBatch", "TickSize",
    "TrustSetAuth",
];

/// An amendment's 256-bit ID: SHA-512Half of its name (rippled `Feature.cpp`), upper hex.
pub fn amendment_id(name: &str) -> String {
    hex::encode_upper(sha512_half(name.as_bytes()).0)
}

/// A name for an amendment ID where one is known (3.4.1's features plus the 3.5.0 fixes devnet runs), for diagnostics.
pub fn amendment_name(id: &str) -> Option<&'static str> {
    const OTHERS: &[&str] = &[
        "fixCleanup3_5_0", "fixBatchV1_2", "fixCleanup3_4_0", "Sponsor", "BatchV1_1", "LendingProtocolV1_1",
        "ConfidentialTransfer", "fixCleanup3_3_0", "fixCleanup3_2_0", "MPTokensV2", "fixCleanup3_1_3", "LendingProtocol",
        "PermissionDelegationV1_1", "fixDirectoryLimit", "fixIncludeKeyletFields", "DynamicMPT", "fixTokenEscrowV1",
        "fixPriceOracleOrder", "fixMPTDeliveredAmount", "fixAMMClawbackRounding", "TokenEscrow",
        "fixEnforceNFTokenTrustlineV2", "fixAMMv1_3", "PermissionedDEX", "SingleAssetVault", "fixPayChanCancelAfter",
        "fixInvalidTxFlags", "fixFrozenLPTokenTransfer", "DeepFreeze", "PermissionedDomains", "DynamicNFT", "Credentials",
        "AMMClawback", "fixAMMv1_2", "MPTokensV1", "fixNFTokenPageLinks", "fixInnerObjTemplate2",
        "fixEnforceNFTokenTrustline", "fixReducedOffersV2", "NFTokenMintOffer", "fixAMMv1_1", "fixPreviousTxnID",
        "fixXChainRewardRounding", "fixEmptyDID", "PriceOracle", "fixFillOrKill", "DID", "XChainBridge", "AMM", "XRPFees",
        "fixRemoveNFTokenAutoTrustLine", "Batch", "fixCleanup3_6_0", "SponsorV1_1", "LendingProtocolV1_2",
    ];
    RETIRED_341.iter().chain(OTHERS).copied().find(|n| amendment_id(n).eq_ignore_ascii_case(id))
}

/// One `fixture-v1`, parsed. Nothing in it is executed: hex is decoded, numbers are read.
#[derive(Debug, Clone)]
pub struct Fixture {
    pub label: String,
    pub network_id: Option<u32>,
    /// The ledger the transaction is applied in (parent + 1).
    pub ledger_seq: u32,
    pub parent_hash: Key,
    pub parent_close_time: u32,
    pub close_time_resolution: u8,
    pub parent_drops: u64,
    /// `enabled_amendments` as given (upper hex).
    pub enabled_amendments: Vec<String>,
    pub base_fee: u64,
    pub reserve_base: u64,
    pub reserve_inc: u64,
    pub tx_index: u32,
    pub apply_flags: u32,
    pub tx_blob: Vec<u8>,
    pub pre_state: BTreeMap<Key, Vec<u8>>,
    pub expected_ter: String,
    pub expected_meta: Vec<u8>,
    /// `expected_post_state` (key spelled as the fixture spells it → bytes, None = deleted / absent).
    pub expected_post: BTreeMap<String, Option<Vec<u8>>>,
}

fn key32(s: &str) -> Result<Key, String> {
    let b = hex::decode(s).map_err(|e| format!("key {s}: {e}"))?;
    <[u8; 32]>::try_from(b.as_slice()).map_err(|_| format!("key {s}: not 32 bytes"))
}

fn unhex(what: &str, s: &str) -> Result<Vec<u8>, String> {
    hex::decode(s).map_err(|e| format!("{what}: {e}"))
}

impl Fixture {
    pub fn parse(v: &Value) -> Result<Fixture, String> {
        let schema = v["schema"].as_str().ok_or("no schema")?;
        if !schema.starts_with("xrpl-pitwall/fixture/1.") {
            return Err(format!("unsupported schema {schema}"));
        }
        let u = |name: &str| v[name].as_u64().ok_or(format!("{name} missing or not an integer"));
        let s = |name: &str| v[name].as_str().ok_or(format!("{name} missing or not a string"));
        let parent_hash = match s("parent_hash")? {
            "" => [0u8; 32],
            h => key32(h)?,
        };
        let fees = &v["fees"];
        let fee = |name: &str| fees[name].as_u64().ok_or(format!("fees.{name} missing"));
        let mut pre_state = BTreeMap::new();
        for (k, hexv) in v["pre_state"].as_object().ok_or("pre_state missing")? {
            pre_state.insert(key32(k)?, unhex(&format!("pre_state {k}"), hexv.as_str().ok_or("pre_state value not a string")?)?);
        }
        let mut expected_post = BTreeMap::new();
        if let Some(m) = v.get("expected_post_state").and_then(Value::as_object) {
            for (k, hexv) in m {
                key32(k)?;
                let b = match hexv {
                    Value::Null => None,
                    Value::String(h) => Some(unhex(&format!("expected_post_state {k}"), h)?),
                    _ => return Err(format!("expected_post_state {k}: neither hex nor null")),
                };
                expected_post.insert(k.clone(), b);
            }
        }
        let resolution = u("close_time_resolution")?;
        Ok(Fixture {
            label: v["label"].as_str().unwrap_or("").to_string(),
            network_id: v.get("network_id").and_then(Value::as_u64).map(|n| n as u32),
            ledger_seq: u32::try_from(u("ledger_seq")?).map_err(|e| e.to_string())?,
            parent_hash,
            parent_close_time: u32::try_from(u("parent_close_time")?).map_err(|e| e.to_string())?,
            close_time_resolution: u8::try_from(resolution).map_err(|e| e.to_string())?,
            parent_drops: s("parent_drops")?.parse().map_err(|e| format!("parent_drops: {e}"))?,
            enabled_amendments: v["enabled_amendments"]
                .as_array()
                .ok_or("enabled_amendments missing")?
                .iter()
                .map(|a| a.as_str().map(str::to_uppercase).ok_or("amendment not a string".to_string()))
                .collect::<Result<_, _>>()?,
            base_fee: fee("base_drops")?,
            reserve_base: fee("reserve_base_drops")?,
            reserve_inc: fee("reserve_increment_drops")?,
            tx_index: u32::try_from(u("tx_index")?).map_err(|e| e.to_string())?,
            apply_flags: v.get("apply_flags").and_then(Value::as_u64).unwrap_or(0) as u32,
            tx_blob: unhex("tx_blob", s("tx_blob")?)?,
            pre_state,
            expected_ter: s("expected_ter")?.to_string(),
            expected_meta: unhex("expected_meta_blob", s("expected_meta_blob")?)?,
            expected_post,
        })
    }

    /// `enabled_amendments` ∪ [`RETIRED_341`], upper hex, sorted, no duplicates (README item 2).
    pub fn effective_amendments(&self) -> Vec<String> {
        let mut all: Vec<String> = self.enabled_amendments.clone();
        all.extend(RETIRED_341.iter().map(|n| amendment_id(n)));
        all.sort();
        all.dedup();
        all
    }

    /// The transaction id: SHA-512Half("TXN\0" ‖ blob), upper hex.
    pub fn tx_hash(&self) -> String {
        hex::encode_upper(sha512_half_prefixed(&HASH_PREFIX_TRANSACTION_ID, &self.tx_blob).0)
    }
}

/// What an adapter answers (`exec-response-v1`).
#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub ter: String,
    pub meta_blob: Vec<u8>,
    pub post_state: BTreeMap<String, Option<Vec<u8>>>,
}

impl Response {
    pub fn to_json(&self) -> Value {
        let post: Map<String, Value> = self
            .post_state
            .iter()
            .map(|(k, v)| (k.clone(), v.as_ref().map_or(Value::Null, |b| json!(hex::encode_upper(b)))))
            .collect();
        json!({"ter": self.ter, "meta_blob": hex::encode_upper(&self.meta_blob), "post_state": post})
    }

    /// Read an adapter's stdout. Strict on shape: `ter` a string, `meta_blob` hex, `post_state` hex-or-null.
    pub fn from_json(v: &Value) -> Result<Response, String> {
        let ter = v["ter"].as_str().ok_or("response: ter missing")?.to_string();
        let meta_blob = unhex("response meta_blob", v["meta_blob"].as_str().ok_or("response: meta_blob missing")?)?;
        let mut post_state = BTreeMap::new();
        if let Some(m) = v.get("post_state").and_then(Value::as_object) {
            for (k, x) in m {
                post_state.insert(
                    k.clone(),
                    match x {
                        Value::Null => None,
                        Value::String(h) => Some(unhex(&format!("response post_state {k}"), h)?),
                        _ => return Err(format!("response post_state {k}: neither hex nor null")),
                    },
                );
            }
        }
        Ok(Response { ter, meta_blob, post_state })
    }
}

/// Diagnostics an evaluation leaves for stderr: never part of the response.
#[derive(Debug, Default, Clone)]
pub struct Diag {
    /// Keys libxrpl read that the pre-state does not hold (a partial pre-state reads them as absent).
    pub misses: Vec<String>,
    /// libxrpl's captured log (tefEXCEPTION and friends).
    pub log: String,
    pub notes: Vec<String>,
}

/// A transaction result that is applied to the ledger and so carries metadata: tes and tec.
pub fn is_applied(ter: &str) -> bool {
    ter.starts_with("tes") || ter.starts_with("tec")
}

/// Binary → engine JSON (hex account IDs), as every loader of the engine's state spells objects.
pub fn engine_json(bytes: &[u8]) -> Result<Value, String> {
    let mut jv = xrpl_core::codec::decode::decode_transaction_binary(bytes).map_err(|e| format!("decode: {e:?}"))?;
    hexify_addresses(&mut jv);
    Ok(jv)
}

/// Engine JSON → binary, through the codec's canonical spelling.
pub fn encode_engine(jv: &Value) -> Result<Vec<u8>, String> {
    let mut c = jv.clone();
    if let Some(o) = c.as_object_mut() {
        o.remove("index");
    }
    canon_for_encode(&mut c);
    xrpl_core::codec::encode::encode_transaction_json(&c, false).map_err(|e| format!("encode: {e:?}"))
}

/// The base the engine applies on: the PARENT ledger's header (sequence, close time, total coins) with the
/// resolution of the ledger being built, and the fixture's objects in engine JSON. Amendments / FeeSettings come
/// from the fixture's fields when the pre-state does not hold the objects (see the module notes).
pub fn native_state(f: &Fixture, diag: &mut Diag) -> Result<LedgerState, String> {
    let header = LedgerHeader {
        sequence: f.ledger_seq.checked_sub(1).ok_or("ledger_seq 0")?,
        total_coins: f.parent_drops,
        parent_hash: Hash256(f.parent_hash),
        transaction_hash: Hash256([0; 32]),
        account_hash: Hash256([0; 32]),
        // The grandparent's close time is not in a fixture, and nothing applying a transaction reads it.
        parent_close_time: 0,
        close_time: f.parent_close_time,
        close_time_resolution: f.close_time_resolution,
        close_flags: 0,
    };
    let mut state = LedgerState::new_unverified(header);
    for (k, bytes) in &f.pre_state {
        let jv = engine_json(bytes).map_err(|e| format!("pre_state {}: {e}", hex::encode_upper(k)))?;
        state.state_map.insert(Hash256(*k), serde_json::to_vec(&jv).unwrap()).map_err(|e| format!("{e:?}"))?;
    }
    let amend_key = keylet::amendments_key();
    if f.pre_state.contains_key(&amend_key.0) {
        diag.notes.push("pre_state holds the Amendments object: used as is (retired amendments not unioned)".into());
    } else {
        let obj = json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": f.effective_amendments()});
        state.state_map.insert(amend_key, serde_json::to_vec(&obj).unwrap()).map_err(|e| format!("{e:?}"))?;
    }
    let fee_key = keylet::fee_settings_key();
    if f.pre_state.contains_key(&fee_key.0) {
        diag.notes.push("pre_state holds the FeeSettings object: used as is".into());
    } else {
        let obj = json!({
            "LedgerEntryType": "FeeSettings", "Flags": 0,
            "BaseFeeDrops": f.base_fee.to_string(),
            "ReserveBaseDrops": f.reserve_base.to_string(),
            "ReserveIncrementDrops": f.reserve_inc.to_string(),
        });
        state.state_map.insert(fee_key, serde_json::to_vec(&obj).unwrap()).map_err(|e| format!("{e:?}"))?;
    }
    Ok(state)
}

/// The post-state answer: every key of `expected_post_state`, from `after` (the keys the transaction wrote:
/// Some = its object, None = deleted) or else the pre-state as it was.
pub fn post_state_answer(
    f: &Fixture,
    after: &HashMap<Key, Option<Vec<u8>>>,
) -> BTreeMap<String, Option<Vec<u8>>> {
    f.expected_post
        .keys()
        .map(|k| {
            let key = key32(k).expect("checked at parse");
            let v = match after.get(&key) {
                Some(v) => v.clone(),
                None => f.pre_state.get(&key).cloned(),
            };
            (k.clone(), v)
        })
        .collect()
}

/// Run the fixture through our NATIVE engine, as the live validator's native shadow applies one transaction:
/// `native_apply_one_changes` for the result and the metadata's inputs, the shadow's threading stamps for the
/// state it commits, `meta_check` for the binary metadata.
pub fn eval_native(f: &Fixture) -> Result<(Response, Diag), String> {
    let mut diag = Diag::default();
    let state = native_state(f, &mut diag)?;
    let tx_json = xrpl_core::codec::decode::decode_transaction_binary(&f.tx_blob).map_err(|e| format!("tx_blob decode: {e:?}"))?;
    let txf = crate::native_apply::build_txfields(&tx_json).ok_or("build_txfields refused the transaction")?;
    let tx_hash = f.tx_hash();
    // (No read-miss list on this leg: the sandbox's read log notes only reads the base answers.)
    let tc = crate::native_apply::native_apply_one_changes(&state, &txf, &tx_hash, f.ledger_seq);
    let ter = tc.result.clone();
    if !is_applied(&ter) {
        return Ok((Response { ter, meta_blob: Vec::new(), post_state: post_state_answer(f, &HashMap::new()) }, diag));
    }
    let meta = crate::meta_check::our_meta(&tc, u64::from(f.tx_index));
    let meta_blob = crate::meta_check::encode(&meta)?;
    // The state the shadow commits (native_shadow.rs `settle`): the unstamped writes, threaded per transaction
    // (a Batch per inner).
    let mut mods = tc.mods.clone();
    let pre = |k: &Hash256| state.state_map.lookup(k).map(|b| b.to_vec());
    if txf.tx_type == "Batch" {
        let ids = crate::native_apply::batch_inner_ids(&txf.fields);
        let mut touched = xrpl_ledger::tx::batch::take_inner_touched();
        if touched.len() < ids.len() {
            touched.resize(ids.len(), Vec::new());
        }
        xrpl_ledger::ledger::threading::stamp_batch_threading(&mut mods, &pre, &tx_hash, f.ledger_seq, &ids, &touched);
    } else {
        xrpl_ledger::ledger::threading::stamp_threading(&mut mods, &pre, &tx_hash, f.ledger_seq);
    }
    let mut after: HashMap<Key, Option<Vec<u8>>> = HashMap::new();
    for (k, e) in &mods {
        let v = match e {
            SandboxEntry::Created(b) | SandboxEntry::Modified(b) => {
                let jv: Value = serde_json::from_slice(b).map_err(|e| format!("engine object {}: {e}", hex::encode_upper(k.0)))?;
                Some(encode_engine(&jv).map_err(|e| format!("post {}: {e}", hex::encode_upper(k.0)))?)
            }
            SandboxEntry::Deleted => None,
        };
        after.insert(k.0, v);
    }
    // The aux scratch key and the synthetic singletons are not objects of the fixture.
    after.remove(&xrpl_ledger::ledger::sandbox::AUX_KEY.0);
    Ok((Response { ter, meta_blob, post_state: post_state_answer(f, &after) }, diag))
}

/// Set the TransactionIndex of a binary TransactionMetaData. sfTransactionIndex (UInt32, nth 28: field id 0x20 0x1C)
/// sorts first in canonical order, so it is the blob's first field.
pub fn set_meta_tx_index(meta: &mut [u8], tx_index: u32) -> Result<(), String> {
    if meta.len() < 6 || meta[0] != 0x20 || meta[1] != 0x1C {
        return Err("metadata does not start with TransactionIndex".into());
    }
    meta[2..6].copy_from_slice(&tx_index.to_be_bytes());
    Ok(())
}

#[cfg(feature = "ffi")]
mod libxrpl {
    use super::*;
    use std::cell::RefCell;
    use std::collections::BTreeSet;
    use xrpl_ffi::{MutationKind, SleProvider};

    /// The fixture's pre-state as libxrpl sees it, byte for byte; records the keys read and absent.
    struct FixtureProvider<'a> {
        pre: &'a BTreeMap<Key, Vec<u8>>,
        misses: RefCell<BTreeSet<Key>>,
    }

    impl SleProvider for FixtureProvider<'_> {
        fn read(&self, key: &Key) -> Option<&[u8]> {
            let hit = self.pre.get(key).map(Vec::as_slice);
            if hit.is_none() {
                self.misses.borrow_mut().insert(*key);
            }
            hit
        }
        fn succ(&self, key: &Key, last: Option<&Key>) -> Option<Key> {
            use std::ops::Bound::{Excluded, Unbounded};
            let (k, _) = self.pre.range((Excluded(*key), Unbounded)).next()?;
            last.is_none_or(|l| k < l).then_some(*k)
        }
    }

    /// The same fixture through libxrpl (rippled 3.4.1, the shim): `apply` on a closed-ledger view of the
    /// pre-state, the fixture's amendments (plus the retired ones) as its Rules, its fees and flags as given.
    /// The metadata is the shim's own, from the transaction record OpenView::apply hands its collector
    /// (only with the `ffi-meta` feature: the stock shim does not export it), its TransactionIndex set to
    /// `tx_index` (a fresh view numbers its first transaction 0).
    pub fn eval_libxrpl(f: &Fixture) -> Result<(Response, Diag), String> {
        let mut diag = Diag::default();
        let amendments: Vec<Key> = f.effective_amendments().iter().map(|h| key32(h)).collect::<Result<_, _>>()?;
        let info = xrpl_ffi::LedgerInfo {
            seq: f.ledger_seq,
            parent_close_time: f.parent_close_time,
            close_time_resolution: u32::from(f.close_time_resolution),
            total_drops: f.parent_drops,
            parent_hash: f.parent_hash,
            base_fee_drops: f.base_fee,
            reserve_drops: f.reserve_base,
            increment_drops: f.reserve_inc,
        };
        let provider = FixtureProvider { pre: &f.pre_state, misses: RefCell::new(BTreeSet::new()) };
        let network_id = f.network_id.unwrap_or(0);
        #[cfg(feature = "ffi-meta")]
        let (out, txs) =
            xrpl_ffi::apply_with_tx_records(&f.tx_blob, &amendments, &info, &provider, f.apply_flags, network_id)
                .ok_or("the shim returned no result")?;
        #[cfg(not(feature = "ffi-meta"))]
        let (out, txs): (xrpl_ffi::ApplyOutcome, Vec<([u8; 32], Vec<u8>, Vec<u8>)>) = (
            xrpl_ffi::apply_with_mutations(&f.tx_blob, &amendments, &info, &provider, f.apply_flags, network_id)
                .ok_or("the shim returned no result")?,
            Vec::new(),
        );
        diag.misses = provider.misses.into_inner().iter().map(hex::encode_upper).collect();
        diag.log = out.last_fatal.clone();
        let ter = out.ter_name.clone();
        let want = key32(&f.tx_hash())?;
        let meta_blob = if !is_applied(&ter) {
            Vec::new()
        } else if let Some((_, _, m)) = txs.iter().find(|(h, _, _)| *h == want) {
            let mut m = m.clone();
            set_meta_tx_index(&mut m, f.tx_index)?;
            m
        } else {
            diag.notes.push(if cfg!(feature = "ffi-meta") {
                format!("libxrpl filed no record for {}", f.tx_hash())
            } else {
                "built without ffi-meta: the stock shim exports no metadata, meta_blob left empty".into()
            });
            Vec::new()
        };
        let mut after: HashMap<Key, Option<Vec<u8>>> = HashMap::new();
        if is_applied(&ter) {
            for m in &out.mutations {
                after.insert(m.key, if m.kind == MutationKind::Deleted { None } else { Some(m.data.clone()) });
            }
        }
        Ok((Response { ter, meta_blob, post_state: post_state_answer(f, &after) }, diag))
    }
}

#[cfg(feature = "ffi")]
pub use libxrpl::eval_libxrpl;

// ---------------------------------------------------------------------------------------------------------------
// Comparing an answer with the fixture's expectations (our runner; Pitwall's own verify is not used).
// ---------------------------------------------------------------------------------------------------------------

/// How one answer compares with a fixture.
#[derive(Debug, Clone, Default)]
pub struct Verdict {
    pub ter_ok: bool,
    pub meta_ok: bool,
    /// (keys equal, keys asked)
    pub post: (usize, usize),
    /// One line per difference: the metadata's fields, then each post-state key's.
    pub details: Vec<String>,
}

impl Verdict {
    pub fn post_ok(&self) -> bool {
        self.post.0 == self.post.1
    }
    pub fn all_ok(&self) -> bool {
        self.ter_ok && self.meta_ok && self.post_ok()
    }
}

pub fn judge(f: &Fixture, r: &Response) -> Verdict {
    let mut v = Verdict { ter_ok: r.ter == f.expected_ter, meta_ok: r.meta_blob == f.expected_meta, ..Default::default() };
    if !v.ter_ok {
        v.details.push(format!("TER ours={} expected={}", r.ter, f.expected_ter));
    }
    if !v.meta_ok {
        v.details.extend(meta_diff(&r.meta_blob, &f.expected_meta).into_iter().map(|d| format!("meta: {d}")));
    }
    let mut equal = 0;
    for (k, want) in &f.expected_post {
        match r.post_state.get(k) {
            None => v.details.push(format!("post {}: not answered", short(k))),
            Some(got) if got == want => equal += 1,
            Some(got) => match (got, want) {
                (Some(g), Some(w)) => {
                    let ty = decoded(w)["LedgerEntryType"].as_str().unwrap_or("?").to_string();
                    for d in object_diff(&decoded(g), &decoded(w)) {
                        v.details.push(format!("post {} {ty}: {d}", short(k)));
                    }
                    if object_diff(&decoded(g), &decoded(w)).is_empty() {
                        v.details.push(format!("post {} {ty}: same JSON, different bytes", short(k)));
                    }
                }
                (None, Some(w)) => v.details.push(format!("post {} {}: ours absent, expected present", short(k), decoded(w)["LedgerEntryType"].as_str().unwrap_or("?"))),
                (Some(g), None) => v.details.push(format!("post {} {}: ours present, expected deleted", short(k), decoded(g)["LedgerEntryType"].as_str().unwrap_or("?"))),
                (None, None) => unreachable!(),
            },
        }
    }
    v.post = (equal, f.expected_post.len());
    v
}

fn short(k: &str) -> &str {
    &k[..12.min(k.len())]
}

fn decoded(b: &[u8]) -> Value {
    xrpl_core::codec::decode::decode_transaction_binary(b).unwrap_or(Value::Null)
}

/// Field-by-field differences of two JSON objects (`ours` vs `theirs`), nested objects compared whole.
pub fn object_diff(ours: &Value, theirs: &Value) -> Vec<String> {
    let (Some(o), Some(t)) = (ours.as_object(), theirs.as_object()) else {
        return if ours == theirs { vec![] } else { vec![format!("ours={ours} theirs={theirs}")] };
    };
    let mut names: Vec<&String> = o.keys().chain(t.keys()).collect();
    names.sort();
    names.dedup();
    let show = |v: Option<&Value>| v.map_or_else(|| "(absent)".to_string(), Value::to_string);
    names
        .into_iter()
        .filter(|n| o.get(*n) != t.get(*n))
        .map(|n| format!("{n} ours={} theirs={}", show(o.get(n)), show(t.get(n))))
        .collect()
}

/// Every difference between two binary metadata blobs, decoded: the top-level fields, then each AffectedNode
/// (missing, extra, another kind, each section's fields, its node-level threading), and the node order.
pub fn meta_diff(ours: &[u8], theirs: &[u8]) -> Vec<String> {
    if ours == theirs {
        return vec![];
    }
    if ours.is_empty() {
        return vec!["ours empty (not applied), expected a record".into()];
    }
    let dec = |b: &[u8]| xrpl_core::codec::decode::decode_transaction_binary(b);
    // TransactionResult decodes as its number: name it.
    let named = |mut m: Value| {
        if let Some(n) = m["TransactionResult"].as_u64() {
            if let Some(name) = crate::meta_check::result_name(n) {
                m["TransactionResult"] = json!(name);
            }
        }
        m
    };
    let (o, t) = match (dec(ours), dec(theirs)) {
        (Ok(o), Ok(t)) => (named(o), named(t)),
        (Err(e), _) => return vec![format!("ours does not decode: {e:?}")],
        (_, Err(e)) => return vec![format!("expected does not decode: {e:?}")],
    };
    let mut out = Vec::new();
    let (oo, to) = (o.as_object().cloned().unwrap_or_default(), t.as_object().cloned().unwrap_or_default());
    let mut top: Vec<&String> = oo.keys().chain(to.keys()).filter(|k| *k != "AffectedNodes").collect();
    top.sort();
    top.dedup();
    for f in top {
        if oo.get(f) != to.get(f) {
            out.push(format!("{f} ours={} theirs={}", oo.get(f).unwrap_or(&Value::Null), to.get(f).unwrap_or(&Value::Null)));
        }
    }
    let nodes = |m: &Value| -> Vec<(String, String, Value)> {
        m["AffectedNodes"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|n| {
                let (kind, body) = n.as_object()?.iter().next()?;
                Some((body["LedgerIndex"].as_str().unwrap_or("").to_uppercase(), kind.clone(), body.clone()))
            })
            .collect()
    };
    let (on, tn) = (nodes(&o), nodes(&t));
    let om: BTreeMap<&str, (&str, &Value)> = on.iter().map(|(k, kind, b)| (k.as_str(), (kind.as_str(), b))).collect();
    let tm: BTreeMap<&str, (&str, &Value)> = tn.iter().map(|(k, kind, b)| (k.as_str(), (kind.as_str(), b))).collect();
    for (k, (tk, tb)) in &tm {
        let ty = tb["LedgerEntryType"].as_str().unwrap_or("?");
        let sk = short(k);
        let Some((ok, ob)) = om.get(k) else {
            out.push(format!("{tk} {ty} {sk} missing from ours"));
            continue;
        };
        if ok != tk {
            out.push(format!("{ty} {sk}: ours {ok}, expected {tk}"));
            continue;
        }
        for sec in ["NewFields", "PreviousFields", "FinalFields"] {
            match (ob.get(sec), tb.get(sec)) {
                (a, b) if a == b => {}
                (Some(a), Some(b)) => {
                    for d in object_diff(a, b) {
                        out.push(format!("{tk} {ty} {sk} {sec}.{d}"));
                    }
                }
                (a, b) => out.push(format!(
                    "{tk} {ty} {sk} {sec}: ours {} expected {}",
                    a.map_or("absent".into(), Value::to_string),
                    b.map_or("absent".into(), Value::to_string)
                )),
            }
        }
        for f in ["PreviousTxnID", "PreviousTxnLgrSeq", "LedgerEntryType"] {
            if ob.get(f) != tb.get(f) {
                out.push(format!("{tk} {ty} {sk} {f} ours={} theirs={}", ob.get(f).unwrap_or(&Value::Null), tb.get(f).unwrap_or(&Value::Null)));
            }
        }
    }
    for (k, (ok, ob)) in &om {
        if !tm.contains_key(k) {
            out.push(format!("{ok} {} {} extra in ours: {}", ob["LedgerEntryType"].as_str().unwrap_or("?"), short(k), ob));
        }
    }
    let order = |v: &[(String, String, Value)]| v.iter().map(|x| x.0.clone()).collect::<Vec<_>>();
    if out.is_empty() && order(&on) != order(&tn) {
        out.push("same nodes, different order".into());
    }
    if out.is_empty() {
        out.push("same JSON, different bytes (field encoding or order)".into());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALICE: &str = "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh";

    fn account_root(balance: u64, seq: u32) -> Vec<u8> {
        let jv = json!({
            "LedgerEntryType": "AccountRoot", "Account": ALICE, "Balance": balance.to_string(), "Flags": 0,
            "OwnerCount": 0, "Sequence": seq,
            "PreviousTxnID": "1111111111111111111111111111111111111111111111111111111111111111", "PreviousTxnLgrSeq": 5,
        });
        xrpl_core::codec::encode::encode_transaction_json(&jv, false).unwrap()
    }

    fn alice_key() -> Key {
        let id = crate::native_apply::decode_address(ALICE).unwrap();
        keylet::account_root_key(&id).0
    }

    /// An AccountSet setting a Domain, unsigned: the native engine does not check signatures.
    fn fixture(expected: Option<&Response>) -> Value {
        let tx = json!({"TransactionType": "AccountSet", "Account": ALICE, "Fee": "12", "Sequence": 7, "Flags": 0,
            "Domain": "6578616D706C652E636F6D", "SigningPubKey": ""});
        let blob = xrpl_core::codec::encode::encode_transaction_json(&tx, false).unwrap();
        let k = hex::encode_upper(alice_key());
        let other = "AB".repeat(32);
        let mut post = Map::new();
        post.insert(k.clone(), json!(null));
        post.insert(other.clone(), json!(null));
        if let Some(r) = expected {
            for (pk, pv) in &r.post_state {
                post.insert(pk.clone(), pv.as_ref().map_or(Value::Null, |b| json!(hex::encode_upper(b))));
            }
        }
        json!({
            "schema": "xrpl-pitwall/fixture/1.0.0", "label": "unit/AccountSet", "network_id": null,
            "ledger_seq": 1000, "parent_hash": "", "parent_close_time": 800000000, "close_time_resolution": 10,
            "parent_drops": "99999999999999999", "enabled_amendments": [],
            "fees": {"base_drops": 10, "reserve_base_drops": 1000000, "reserve_increment_drops": 200000, "reference_fee_units": 10},
            "tx_index": 4, "tx_blob": hex::encode_upper(&blob),
            "pre_state": {k: hex::encode_upper(account_root(50_000_000, 7))},
            "expected_ter": expected.map_or("tesSUCCESS".to_string(), |r| r.ter.clone()),
            "expected_meta_blob": expected.map_or(String::new(), |r| hex::encode_upper(&r.meta_blob)),
            "expected_post_state": post,
        })
    }

    #[test]
    fn retired_list_is_3_4_1s_58() {
        assert_eq!(RETIRED_341.len(), 58);
        // SortedDirectories' ID, as mainnet's Amendments object lists it.
        assert_eq!(amendment_id("SortedDirectories"), "CC5ABAE4F3EC92E94A59B1908C2BE82D2228B6485C00AFF8F22DF930D89C194E");
    }

    #[test]
    fn the_response_round_trips_through_its_json() {
        let r = Response {
            ter: "tecFROZEN".into(),
            meta_blob: vec![0x20, 0x1C, 0, 0, 0, 1],
            post_state: [("AA".repeat(32), Some(vec![1, 2, 0xAB])), ("BB".repeat(32), None)].into_iter().collect(),
        };
        let j = r.to_json();
        assert_eq!(j["meta_blob"], "201C00000001");
        assert_eq!(j["post_state"]["BB".repeat(32)], Value::Null);
        assert_eq!(j["post_state"]["AA".repeat(32)], "0102AB");
        assert_eq!(Response::from_json(&j).unwrap(), r);
    }

    /// The adapter's own round trip: an answer, fed back as a fixture's expectations, judges as equal on every
    /// count; the answer has TransactionIndex = tx_index, the transaction's fee and sequence in the post-state,
    /// and an untouched, absent key answered null.
    #[test]
    fn a_native_answer_fed_back_as_expectations_judges_equal() {
        let f = Fixture::parse(&fixture(None)).unwrap();
        let (r, _diag) = eval_native(&f).unwrap();
        assert_eq!(r.ter, "tesSUCCESS");
        assert_eq!(&r.meta_blob[..6], &[0x20, 0x1C, 0, 0, 0, 4]);
        let k = hex::encode_upper(alice_key());
        let post = decoded(r.post_state[&k].as_ref().unwrap());
        assert_eq!(post["Balance"], "49999988");
        assert_eq!(post["Sequence"], 8);
        assert_eq!(post["Domain"], "6578616D706C652E636F6D");
        assert_eq!(post["PreviousTxnID"], f.tx_hash());
        assert_eq!(post["PreviousTxnLgrSeq"], 1000);
        assert_eq!(r.post_state[&"AB".repeat(32)], None);
        let meta = decoded(&r.meta_blob);
        assert_eq!(meta["TransactionResult"], 0); // the codec reads the UInt8 as its number
        assert_eq!(meta["AffectedNodes"].as_array().unwrap().len(), 1);

        let back = Fixture::parse(&fixture(Some(&r))).unwrap();
        let v = judge(&back, &Response::from_json(&r.to_json()).unwrap());
        assert!(v.all_ok(), "{:?}", v.details);
        assert_eq!(v.post, (2, 2));

        // ... and a changed expectation is reported field by field.
        let mut wrong = r.clone();
        let mut m = decoded(&wrong.meta_blob);
        m["AffectedNodes"][0]["ModifiedNode"]["FinalFields"]["Balance"] = json!("1");
        wrong.meta_blob = xrpl_core::codec::encode::encode_transaction_json(&m, false).unwrap();
        let d = judge(&back, &wrong).details;
        assert!(d.iter().any(|l| l.contains("FinalFields.Balance ours=\"1\" theirs=\"49999988\"")), "{d:?}");
    }

    #[test]
    fn retired_amendments_are_unioned_and_seated() {
        let f = Fixture::parse(&fixture(None)).unwrap();
        let eff = f.effective_amendments();
        assert_eq!(eff.len(), 58);
        let state = native_state(&f, &mut Diag::default()).unwrap();
        let sb = xrpl_ledger::ledger::sandbox::Sandbox::new(&state);
        assert!(xrpl_ledger::ledger::amendments::enabled(&sb, &amendment_id("fix1781")));
        assert!(!xrpl_ledger::ledger::amendments::enabled(&sb, &amendment_id("AMM")));
        assert_eq!(xrpl_ledger::ledger::fees::reserve_base(&sb), 1_000_000);
        // The ledger being built closes at parent close + resolution (README item 1).
        assert_eq!(state.header.building_close_time(), 800_000_010);
    }

    #[test]
    fn a_not_applied_result_has_no_record_and_leaves_the_state() {
        let mut fx = fixture(None);
        // Sequence 9 against an account at 7: terPRE_SEQ, a retry, never in a ledger.
        let tx = json!({"TransactionType": "AccountSet", "Account": ALICE, "Fee": "12", "Sequence": 9, "Flags": 0, "SigningPubKey": ""});
        fx["tx_blob"] = json!(hex::encode_upper(xrpl_core::codec::encode::encode_transaction_json(&tx, false).unwrap()));
        let f = Fixture::parse(&fx).unwrap();
        let (r, _) = eval_native(&f).unwrap();
        assert_eq!(r.ter, "terPRE_SEQ");
        assert!(r.meta_blob.is_empty());
        assert_eq!(r.post_state[&hex::encode_upper(alice_key())], Some(account_root(50_000_000, 7)));
    }

    /// `PITWALL_FIXTURES=<dir>`: every fixture there through the native engine must match on all three counts
    /// (the 18 of LJ-XRPL/challenger 0598cfab did on 2026-11-29). Skipped when unset: the fixtures are not vendored.
    #[test]
    fn pitwall_fixtures_from_env_match_natively() {
        let Ok(dir) = std::env::var("PITWALL_FIXTURES") else { return };
        let mut paths: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")).collect();
        paths.sort();
        assert!(!paths.is_empty(), "no fixtures in {dir}");
        let mut bad = Vec::new();
        for p in &paths {
            let f = Fixture::parse(&serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()).unwrap();
            let (r, _) = eval_native(&f).unwrap();
            let v = judge(&f, &r);
            if !v.all_ok() {
                bad.push(format!("{}: {:?}", p.display(), v.details));
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");
    }

    #[test]
    fn the_transaction_index_is_the_first_field() {
        let mut m = vec![0x20, 0x1C, 0, 0, 0, 0, 0x03, 0x10];
        set_meta_tx_index(&mut m, 0x0102_0304).unwrap();
        assert_eq!(m, vec![0x20, 0x1C, 1, 2, 3, 4, 0x03, 0x10]);
        assert!(set_meta_tx_index(&mut [0x11, 0x00], 1).is_err());
    }
}
