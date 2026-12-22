//! The amendment guard (independence plan, Step 1.1): our own "amendment blocked".
//!
//! The vote side (validation.rs) says yes only to rules the engine has built. The guard watches the other side:
//! what mainnet has actually switched on. After every ledger the native shadow applies, it reads the ledger's
//! Amendments object (keylet 7DB0788C…: `Amendments` = the enabled IDs, `Majorities` = those with majority)
//! and compares it with [`ENGINE_KNOWN`]:
//!   - an enabled amendment on neither `ENGINE_KNOWN` nor [`KNOWN_GAP`] is an ALARM: the engine is applying
//!     ledgers under a rule it has not built (the API, the metrics, and the copilot's page);
//!   - one on `KNOWN_GAP` is a known gap (live, not yet ported): shown, not alarmed;
//!   - an amendment with majority that the engine does not know is a warning: two weeks until it switches on,
//!     and that is the porting deadline.
//!
//! From Step 5 on, [`blocks_own_hash`] also stops m3060 signing a hash it computed itself. Today it only
//! reports.

use std::sync::Mutex;

use serde_json::{json, Value};

/// Every amendment enabled on mainnet at ledger 107,606,611 (2026-10-12; xrpld 3.4.1's `feature` names all
/// 97), plus fixCleanup3_4_0: majority 2026-10-09, activation ~2026-10-23, ported (F338, F420; the
/// unported parts are tem-only checks, Sponsor role signatures, Vault/Loan, OfferStream's corrupt-book
/// throw and the invariants, see xrpl-ledger amendments.rs). Add an amendment here only when its rules are
/// ported, with the commit that ported them.
pub const ENGINE_KNOWN: &[&str] = &[
    "AMM", "AMMClawback", "BatchV1_1", "CheckCashMakesTrustLine", "Checks", "Clawback", "Credentials",
    "CryptoConditions", "DID", "DeepFreeze", "DeletableAccounts", "DepositAuth", "DepositPreauth",
    "DisallowIncoming", "DynamicNFT", "EnforceInvariants", "Escrow", "ExpandedSignerList", "FeeEscalation", "Flow",
    "FlowCross", "FlowSortStrands", "HardenedValidations", "ImmediateOfferKilled", "MPTokensV1", "MultiSign",
    "MultiSignReserve", "NFTokenMintOffer", "NegativeUNL", "NonFungibleTokensV1_1", "PayChan",
    "PermissionDelegationV1_1", "PermissionedDEX", "PermissionedDomains", "PriceOracle", "RequireFullyCanonicalSig",
    "SortedDirectories", "TickSize", "TicketBatch", "TokenEscrow", "TrustSetAuth", "XRPFees", "fix1201", "fix1368",
    "fix1373", "fix1512", "fix1513", "fix1515", "fix1523", "fix1528", "fix1543", "fix1571", "fix1578", "fix1623",
    "fix1781", "fixAMMClawbackRounding", "fixAMMOverflowOffer", "fixAMMv1_1", "fixAMMv1_2", "fixAMMv1_3",
    "fixAmendmentMajorityCalc", "fixBatchV1_2", "fixCheckThreading", "fixCleanup3_1_3", "fixCleanup3_2_0",
    "fixCleanup3_3_0", "fixDirectoryLimit", "fixDisallowIncomingV1", "fixEmptyDID", "fixEnforceNFTokenTrustline",
    "fixEnforceNFTokenTrustlineV2", "fixFillOrKill", "fixFrozenLPTokenTransfer", "fixIncludeKeyletFields",
    "fixInnerObjTemplate", "fixInnerObjTemplate2", "fixInvalidTxFlags", "fixMPTDeliveredAmount",
    "fixMasterKeyAsRegularKey", "fixNFTokenPageLinks", "fixNFTokenRemint", "fixNFTokenReserve",
    "fixNonFungibleTokensV1_2", "fixPayChanCancelAfter", "fixPayChanRecipientOwnerDir", "fixPreviousTxnID",
    "fixPriceOracleOrder", "fixQualityUpperBound", "fixReducedOffersV1", "fixReducedOffersV2",
    "fixRemoveNFTokenAutoTrustLine", "fixRmSmallIncreasedQOffers", "fixSTAmountCanonicalize",
    "fixTakerDryOfferRemoval", "fixTokenEscrowV1", "fixTrustLinesToSelf", "fixUniversalNumber",
    // Not yet enabled on mainnet; ported.
    "fixCleanup3_4_0",
    // fixCleanup3_5_0: majority 2026-12-17, activation ~2026-12-31 20:28 UTC. Every arm of rippled 3.5.0 final was
    // ported in cycle 197 (faffe5e) and checked against libxrpl 3.5.0 with the amendment forced on, plus devnet
    // (3.5.0, enabled) before activation: no arm differs (readiness tracks A and B, 2026-12-19/20).
    "fixCleanup3_5_0",
    // Not yet enabled on mainnet; ported on branch port/vault (the six Vault transactors, the LoanBroker and
    // Loan families, the Number scale and the existing-transaction gates; xrpl-ledger tx/vault.rs,
    // tx/loan_broker.rs, tx/loan.rs). Known to the guard is not a yes vote: `validation` decides that.
    "SingleAssetVault", "LendingProtocol", "LendingProtocolV1_1",
];

/// Enabled on mainnet but not yet ported: shown, not alarmed. Empty since fixBatchV1_2 was ported (cycle 168).
pub const KNOWN_GAP: &[&str] = &[];

/// Amendments xrpld 3.4.1 knows that the engine has not built, named only so a page can say which one it is.
/// `Quantum`, `OnChainManifests` and `WitnessSeparation` are XRPLF's `xrplf/quantum` (683bd971f0, `features.macro:18-20`): the test branch
/// `pq/verify-dilithium` checks Quantum's ML-DSA-44 signatures (feature `pq`), but no ledger rule of the three is
/// built, so switched on they are still an alarm, now named.
/// The last four are new in rippled 3.5.0 as `Supported::No` (features.macro:18-23 at tag 3.5.0): a stock
/// server never votes for them, so only custom builds could bring them to a majority; named for the page only.
const OTHER_NAMES: &[&str] = &[
    "ConfidentialTransfer", "CryptoConditionsSuite", "DynamicMPT", "Sponsor", "XChainBridge", "fixXChainRewardRounding",
    "Quantum", "OnChainManifests", "WitnessSeparation",
    "Cosign", "SmartEscrow", "LendingProtocolV1_2", "ConfidentialMPTKeyRotation",
];

/// An amendment's 256-bit ID: SHA-512Half of its name (rippled `Feature.cpp`).
pub fn amendment_id(name: &str) -> String {
    hex::encode_upper(xrpl_core::crypto::signing::sha512_half(name.as_bytes()))
}

/// Feature `pq` (branch `pq/algorithms`): XRPLF's `QuantumFalcon` and `QuantumUOV` (`xrplf/alphanet-uov-falcon`
/// @8b755aec22, `features.macro:18-19`). The branch checks their Falcon-512 and UOV signatures but builds no ledger rule
/// for either, so switched on each is still an alarm, named. Without `pq` the guard names exactly what it named before.
///
/// Since 2026-12-14 also xrpld 5f17c29's `QuantumMLDSA65`, `QuantumSphincs` and `QuantumShrincs` (`features.macro:172-174`):
/// their signatures are checked, no ledger rule of theirs is built, so each still alarms, named.
///
/// And (Lether L2, 2026-12-14) `ConfidentialTransferLattice` and `ConfidentialMPTKeyRotation` (`features.macro:18`,
/// `:25`): the mempool checks their transactions (`mempool::confidential`), no ledger rule is built. Named here, not
/// in [`OTHER_NAMES`], so the build without `pq` names exactly what it named before; `ConfidentialMPTKeyRotation`
/// is in [`OTHER_NAMES`] since the merge of main on 2026-12-21, because rippled 3.5.0 itself lists it.
#[cfg(feature = "pq")]
const PQ_NAMES: &[&str] = &[
    "QuantumFalcon",
    "QuantumUOV",
    "QuantumMLDSA65",
    "QuantumSphincs",
    "QuantumShrincs",
    "ConfidentialTransferLattice",
];
#[cfg(not(feature = "pq"))]
const PQ_NAMES: &[&str] = &[];

fn name_of(id: &str) -> Option<&'static str> {
    ENGINE_KNOWN
        .iter()
        .chain(KNOWN_GAP)
        .chain(OTHER_NAMES)
        .chain(PQ_NAMES)
        .copied()
        .find(|n| amendment_id(n).eq_ignore_ascii_case(id))
}

/// What one ledger's Amendments object says against a known list and a gap list.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GuardReport {
    pub seq: u32,
    pub enabled: usize,
    /// Enabled, on neither list: the alarm. Names where known, else the ID.
    pub unknown_enabled: Vec<String>,
    /// Enabled and on the gap list.
    pub gap_enabled: Vec<String>,
    /// With majority, not known: (name or ID, the majority's close time).
    pub majority_unknown: Vec<(String, u64)>,
}

impl GuardReport {
    pub fn status(&self) -> &'static str {
        if !self.unknown_enabled.is_empty() {
            "alarm"
        } else if !self.gap_enabled.is_empty() {
            "gap"
        } else if !self.majority_unknown.is_empty() {
            "majority"
        } else {
            "ok"
        }
    }
}

/// Judge an Amendments object (engine JSON) against `known` and `gap` (names).
pub fn assess_with(seq: u32, sle: &Value, known: &[&str], gap: &[&str]) -> GuardReport {
    let ids = |names: &[&str]| -> Vec<String> { names.iter().map(|n| amendment_id(n)).collect() };
    let (known, gap) = (ids(known), ids(gap));
    let has = |set: &[String], id: &str| set.iter().any(|k| k.eq_ignore_ascii_case(id));
    let label = |id: &str| name_of(id).map(str::to_string).unwrap_or_else(|| id.to_uppercase());
    let enabled: Vec<&str> = sle["Amendments"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect()).unwrap_or_default();
    let mut r = GuardReport { seq, enabled: enabled.len(), ..Default::default() };
    for id in &enabled {
        if has(&gap, id) {
            r.gap_enabled.push(label(id));
        } else if !has(&known, id) {
            r.unknown_enabled.push(label(id));
        }
    }
    for m in sle["Majorities"].as_array().into_iter().flatten() {
        let m = &m["Majority"];
        let Some(id) = m["Amendment"].as_str() else { continue };
        if !has(&known, id) && !has(&gap, id) {
            r.majority_unknown.push((label(id), m["CloseTime"].as_u64().unwrap_or(0)));
        }
    }
    r
}

pub fn assess(seq: u32, sle: &Value) -> GuardReport {
    assess_with(seq, sle, ENGINE_KNOWN, KNOWN_GAP)
}

/// The IDs an Amendments object lists as enabled (`sfAmendments`), as bytes; malformed entries are skipped.
pub fn enabled_ids(sle: &Value) -> Vec<[u8; 32]> {
    sle["Amendments"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| hex::decode(x.as_str()?).ok()?.try_into().ok())
        .collect()
}

static LAST: Mutex<Option<GuardReport>> = Mutex::new(None);

/// The enabled set of the last Amendments object read, and its ledger.
static ENABLED: Mutex<Option<(u32, Vec<[u8; 32]>)>> = Mutex::new(None);

/// Step 9 (`XRPL_VOTE_PENDING_ONLY=1`, `validation::amendment_votes`): what the validator's own state says
/// mainnet has enabled, as of ledger `seq`. None until the native shadow has read a ledger.
pub fn enabled() -> Option<(u32, Vec<[u8; 32]>)> {
    ENABLED.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Forget every Amendments object read so far, as at start-up: [`enabled`] answers `None` again and the guard has no
/// reading. For tests only, which share this process-wide state: `pq_uov`'s amendment test leaves an empty set behind,
/// and a later test in the same process then read `BatchV1_1` as off (2026-12-14). Nothing else calls it.
#[doc(hidden)]
pub fn forget() {
    *ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = None;
    *LAST.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Record ledger `seq`'s Amendments object (its engine-JSON bytes, None when the state has none). Logs only
/// when the verdict changes, so a reading every ledger costs one small parse.
pub fn observe(seq: u32, sle_json: Option<&[u8]>) {
    let Some(sle) = sle_json.and_then(|b| serde_json::from_slice::<Value>(b).ok()) else { return };
    *ENABLED.lock().unwrap_or_else(|e| e.into_inner()) = Some((seq, enabled_ids(&sle)));
    let r = assess(seq, &sle);
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let changed = last.as_ref().is_none_or(|l| (&l.unknown_enabled, &l.gap_enabled, &l.majority_unknown) != (&r.unknown_enabled, &r.gap_enabled, &r.majority_unknown));
    if changed {
        match r.status() {
            "alarm" => eprintln!("[amendment-guard] ⚠ ALARM #{seq}: enabled on mainnet, not built by the engine: {}", r.unknown_enabled.join(", ")),
            s => eprintln!("[amendment-guard] #{seq}: {s} ({} enabled; gap {:?}; majority, not built {:?})", r.enabled, r.gap_enabled, r.majority_unknown),
        }
    }
    *last = Some(r);
}

/// From Step 5 on: an amendment the engine has not built is switched on, so m3060 must not sign a hash it
/// computed itself. No reading yet also blocks.
pub fn blocks_own_hash() -> bool {
    LAST.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_none_or(|r| !r.unknown_enabled.is_empty() || !r.gap_enabled.is_empty())
}

/// The guard's part of `/api/amendments`.
pub fn json() -> Value {
    match LAST.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        None => json!({"status": "unknown", "detail": "no ledger read yet"}),
        Some(r) => json!({
            "status": r.status(),
            "seq": r.seq,
            "enabled": r.enabled,
            "known": ENGINE_KNOWN.len(),
            "unknown_enabled": r.unknown_enabled,
            "gap_enabled": r.gap_enabled,
            "majority_unknown": r.majority_unknown.iter().map(|(n, t)| json!({"name": n, "majority_close_time": t})).collect::<Vec<_>>(),
        }),
    }
}

/// Extra /metrics lines.
pub fn metrics_text() -> String {
    let g = LAST.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let (seen, alarm, gap, maj, seq) = match &g {
        None => (0, 0, 0, 0, 0),
        Some(r) => (1, r.unknown_enabled.len(), r.gap_enabled.len(), r.majority_unknown.len(), r.seq),
    };
    let mut out = String::new();
    for (name, help, v) in [
        ("xrpl_amendment_guard_read", "1 once the guard has read a ledger's Amendments object.", seen as u64),
        ("xrpl_amendment_guard_unknown_enabled", "Amendments enabled on mainnet that the engine has not built (the alarm).", alarm as u64),
        ("xrpl_amendment_guard_gap_enabled", "Enabled amendments on the known-gap list.", gap as u64),
        ("xrpl_amendment_guard_majority_unknown", "Amendments with majority that the engine has not built.", maj as u64),
        ("xrpl_amendment_guard_seq", "The ledger the guard last read.", u64::from(seq)),
    ] {
        out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} gauge\n{name} {v}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: &str = include_str!("../tests/vectors/amendments_107606611.json");

    fn live() -> Value {
        serde_json::from_str::<Value>(LIVE).unwrap()["node"].clone()
    }

    #[test]
    fn ids_are_the_sha512half_of_the_name() {
        assert_eq!(amendment_id("fixCleanup3_4_0"), "98433DD001A5737F773D74F8CA2A25A065089C73B2E611C760BAF369E4FECA76");
        assert_eq!(amendment_id("fixCleanup3_3_0"), xrpl_ledger::ledger::amendments::FIX_CLEANUP_3_3_0);
        assert_eq!(amendment_id("fixCleanup3_2_0"), xrpl_ledger::ledger::amendments::FIX_CLEANUP_3_2_0);
        assert_eq!(amendment_id("fixCleanup3_4_0"), xrpl_ledger::ledger::amendments::FIX_CLEANUP_3_4_0);
    }

    #[test]
    fn mainnet_today_is_all_known_and_the_coming_one_is_built() {
        let r = assess(107_606_611, &live());
        assert_eq!(r.enabled, 97);
        assert_eq!(r.status(), "ok", "{r:?}");
        assert!(r.majority_unknown.is_empty(), "fixCleanup3_4_0 has majority and is ported: {r:?}");
    }

    /// The vault and lending amendments are ported: switched on (or holding a majority) they are no alarm and
    /// no warning, and the guard's names are the IDs the engine gates on.
    #[test]
    fn the_vault_and_lending_amendments_are_known() {
        use xrpl_ledger::ledger::amendments::{LENDING_PROTOCOL, LENDING_PROTOCOL_V1_1, SINGLE_ASSET_VAULT};
        let ported = [("SingleAssetVault", SINGLE_ASSET_VAULT), ("LendingProtocol", LENDING_PROTOCOL), ("LendingProtocolV1_1", LENDING_PROTOCOL_V1_1)];
        let mut sle = live();
        for (i, (name, id)) in ported.iter().enumerate() {
            assert_eq!(amendment_id(name), *id, "{name}");
            assert!(ENGINE_KNOWN.contains(name), "{name}");
            if i == 0 {
                sle["Majorities"].as_array_mut().unwrap().push(json!({"Majority": {"Amendment": id, "CloseTime": 1}}));
            } else {
                sle["Amendments"].as_array_mut().unwrap().push(json!(id));
            }
        }
        let r = assess(1, &sle);
        assert_eq!((r.enabled, r.status()), (99, "ok"), "{r:?}");
        assert!(r.unknown_enabled.is_empty() && r.majority_unknown.is_empty(), "{r:?}");
    }

    /// fixCleanup3_5_0 (rippled 3.5.0) is built (cycle 197; checked against libxrpl 3.5.0 before its 2026-12-31
    /// activation): with a majority it is no warning, enabled it is no alarm; the guard's name is the ID the engine
    /// gates on. Built is not a vote: it is still not voted for (`validation` decides that).
    #[test]
    fn fixcleanup350_is_built_so_its_majority_and_activation_are_quiet() {
        use xrpl_ledger::ledger::amendments::FIX_CLEANUP_3_5_0;
        assert_eq!(amendment_id("fixCleanup3_5_0"), FIX_CLEANUP_3_5_0);
        assert!(ENGINE_KNOWN.contains(&"fixCleanup3_5_0") && !OTHER_NAMES.contains(&"fixCleanup3_5_0"));
        assert_eq!(name_of(FIX_CLEANUP_3_5_0), Some("fixCleanup3_5_0"));
        let mut sle = live();
        sle["Majorities"].as_array_mut().unwrap().push(json!({"Majority": {"Amendment": FIX_CLEANUP_3_5_0, "CloseTime": 1}}));
        let r = assess(1, &sle);
        assert_eq!(r.status(), "ok", "{r:?}");
        assert!(r.majority_unknown.is_empty(), "{r:?}");
        sle["Majorities"] = json!([]);
        sle["Amendments"].as_array_mut().unwrap().push(json!(FIX_CLEANUP_3_5_0));
        let r = assess(1, &sle);
        assert_eq!((r.enabled, r.status()), (98, "ok"), "{r:?}");   // the fixture's 97 + this one
        assert!(r.unknown_enabled.is_empty(), "{r:?}");
        assert!(!crate::validation::SUPPORTED_AMENDMENT_NAMES.contains(&"fixCleanup3_5_0"));
    }

    /// rippled 3.5.0's four new `Supported::No` amendments (features.macro:18-23) are not built and not voted
    /// for: with a majority they warn and enabled they alarm, like any unbuilt rule, but by name, not by ID.
    #[test]
    fn the_new_unsupported_350_amendments_are_named_not_known() {
        let new = ["Cosign", "SmartEscrow", "LendingProtocolV1_2", "ConfidentialMPTKeyRotation"];
        let mut sle = live();
        for n in new {
            assert!(!ENGINE_KNOWN.contains(&n) && !KNOWN_GAP.contains(&n), "{n}");
            assert!(!crate::validation::SUPPORTED_AMENDMENT_NAMES.contains(&n), "{n}");
            assert_eq!(name_of(&amendment_id(n)), Some(n));
            sle["Majorities"].as_array_mut().unwrap().push(json!({"Majority": {"Amendment": amendment_id(n), "CloseTime": 7}}));
        }
        let r = assess(1, &sle);
        assert_eq!(r.status(), "majority", "{r:?}");
        assert_eq!(r.majority_unknown, new.iter().map(|n| (n.to_string(), 7)).collect::<Vec<_>>());
        sle["Amendments"].as_array_mut().unwrap().push(json!(amendment_id("Cosign")));
        let r = assess(1, &sle);
        assert_eq!((r.status(), r.unknown_enabled.clone()), ("alarm", vec!["Cosign".to_string()]));
    }

    #[test]
    fn an_enabled_amendment_the_engine_has_not_built_raises_the_alarm() {
        // 9 October: fixBatchV1_2 switched on before its source was out. Off the known list, it must alarm.
        let known: Vec<&str> = ENGINE_KNOWN.iter().copied().filter(|n| *n != "fixBatchV1_2").collect();
        let r = assess_with(107_606_611, &live(), &known, &[]);
        assert_eq!(r.unknown_enabled, vec!["fixBatchV1_2".to_string()]);
        assert_eq!(r.status(), "alarm");
        // On the gap list it is shown, not alarmed.
        let r = assess_with(107_606_611, &live(), &known, &["fixBatchV1_2"]);
        assert!(r.unknown_enabled.is_empty());
        assert_eq!((r.gap_enabled.clone(), r.status()), (vec!["fixBatchV1_2".to_string()], "gap"));
    }

    #[test]
    fn a_majority_the_engine_has_not_built_is_a_warning_named_by_its_amendment() {
        let known: Vec<&str> = ENGINE_KNOWN.iter().copied().filter(|n| *n != "fixCleanup3_4_0").collect();
        let r = assess_with(107_606_611, &live(), &known, &[]);
        assert_eq!(r.majority_unknown, vec![("fixCleanup3_4_0".to_string(), 844_853_670)]);
        assert_eq!(r.status(), "majority");
        // An ID no list names is shown as its ID.
        let mut sle = live();
        sle["Amendments"].as_array_mut().unwrap().push(json!("00".repeat(32)));
        let r = assess(1, &sle);
        assert_eq!(r.unknown_enabled, vec!["00".repeat(32)]);
    }

    #[test]
    fn every_rule_we_vote_for_or_gate_on_is_known() {
        for n in crate::validation::SUPPORTED_AMENDMENT_NAMES {
            assert!(ENGINE_KNOWN.contains(n), "we vote yes for {n} but the guard does not know it");
        }
        for (n, _) in crate::validation::READY_PENDING {
            assert!(ENGINE_KNOWN.contains(n), "{n} is ready-pending but not known");
        }
        assert!(KNOWN_GAP.iter().all(|g| !ENGINE_KNOWN.contains(g)), "a gap is by definition not built");
        assert!(OTHER_NAMES.iter().all(|o| !ENGINE_KNOWN.contains(o)));
    }

    /// XRPLF's `xrplf/quantum` (683bd971f0) adds three amendments the engine has not built (features.macro:18-20).
    /// Switched on, each is an alarm that names it; with a majority, a warning that names it.
    #[test]
    fn the_quantum_branch_amendments_alarm_by_name() {
        let new = [
            ("WitnessSeparation", "83902CE3DEB63188704CA216B1B9FE5B1BE8399C472D5B529BA81EF89532BE28"),
            ("OnChainManifests", "68348F3451254D4AB206603B962241ADCFC1B22E945B59B5474F5DFBE3A5DE7C"),
            ("Quantum", "8BDE7A46A94C208C968B694659D99F89D5552A1F89F1879B7315AF2ADB3F390B"),
        ];
        let (mut enabled, mut majority) = (live(), live());
        for (name, id) in new {
            assert_eq!(amendment_id(name), id, "{name}");
            assert!(!ENGINE_KNOWN.contains(&name) && !KNOWN_GAP.contains(&name), "{name} is not built");
            enabled["Amendments"].as_array_mut().unwrap().push(json!(id));
            majority["Majorities"].as_array_mut().unwrap().push(json!({"Majority": {"Amendment": id, "CloseTime": 7}}));
        }
        let names: Vec<String> = new.iter().map(|(n, _)| n.to_string()).collect();
        let r = assess(1, &enabled);
        assert_eq!((r.status(), &r.unknown_enabled), ("alarm", &names), "{r:?}");
        let r = assess(1, &majority);
        assert_eq!(r.status(), "majority", "{r:?}");
        assert_eq!(r.majority_unknown, names.iter().map(|n| (n.clone(), 7)).collect::<Vec<_>>());
    }

    /// Feature `pq`: `QuantumFalcon` (8D0892BD…A72D) is named too, and still alarms: no ledger rule of it is built.
    #[cfg(feature = "pq")]
    #[test]
    fn quantum_falcon_alarms_by_name() {
        let id = "8D0892BD662880DCB4ADA5A4B5D42C8CB6773E9C2A88FBBE63CBAC55B8CDA72D";
        assert_eq!(amendment_id("QuantumFalcon"), id);
        assert!(!ENGINE_KNOWN.contains(&"QuantumFalcon") && !KNOWN_GAP.contains(&"QuantumFalcon"));
        let mut enabled = live();
        enabled["Amendments"].as_array_mut().unwrap().push(json!(id));
        let r = assess(1, &enabled);
        assert_eq!((r.status(), &r.unknown_enabled), ("alarm", &vec!["QuantumFalcon".to_string()]), "{r:?}");
        assert!(enabled_ids(&enabled).contains(&crate::pq::QUANTUM_FALCON_ID));
    }

    /// Feature `pq`: xrpld 5f17c29's three (2026-12-14) are named, and still alarm: no ledger rule of theirs is built.
    #[cfg(feature = "pq")]
    #[test]
    fn the_three_alarm_by_name() {
        for (name, id) in [
            ("QuantumMLDSA65", crate::pq::QUANTUM_MLDSA65_ID),
            ("QuantumSphincs", crate::pq::QUANTUM_SPHINCS_ID),
            ("QuantumShrincs", crate::pq::QUANTUM_SHRINCS_ID),
        ] {
            assert_eq!(amendment_id(name), hex::encode_upper(id));
            assert!(!ENGINE_KNOWN.contains(&name) && !KNOWN_GAP.contains(&name));
            let mut enabled = live();
            enabled["Amendments"].as_array_mut().unwrap().push(json!(hex::encode_upper(id)));
            let r = assess(1, &enabled);
            assert_eq!((r.status(), &r.unknown_enabled), ("alarm", &vec![name.to_string()]), "{r:?}");
            assert!(enabled_ids(&enabled).contains(&id));
        }
    }

    /// Feature `pq`: `QuantumUOV` (B397C96A…542C) is named too, and still alarms: no ledger rule of it is built.
    #[cfg(feature = "pq")]
    #[test]
    fn quantum_uov_alarms_by_name() {
        let id = "B397C96A6B1C48824278F0D850D0A8C28CFDCFB0C6CB1225E29B2853674D542C";
        assert_eq!(amendment_id("QuantumUOV"), id);
        assert!(!ENGINE_KNOWN.contains(&"QuantumUOV") && !KNOWN_GAP.contains(&"QuantumUOV"));
        let mut enabled = live();
        enabled["Amendments"].as_array_mut().unwrap().push(json!(id));
        let r = assess(1, &enabled);
        assert_eq!((r.status(), &r.unknown_enabled), ("alarm", &vec!["QuantumUOV".to_string()]), "{r:?}");
        assert!(enabled_ids(&enabled).contains(&crate::pq::QUANTUM_UOV_ID));
    }

    #[test]
    fn the_enabled_ids_are_read_as_bytes() {
        let ids = enabled_ids(&live());
        assert_eq!(ids.len(), 97);
        assert!(ids.contains(&xrpl_core::crypto::signing::sha512_half(b"fixBatchV1_2")));
        assert!(!ids.contains(&xrpl_core::crypto::signing::sha512_half(b"fixCleanup3_4_0")), "majority, not enabled");
        let mut sle = live();
        sle["Amendments"].as_array_mut().unwrap().push(json!("not hex"));
        assert_eq!(enabled_ids(&sle).len(), 97, "a malformed entry is skipped");
        assert!(enabled_ids(&json!({})).is_empty());
    }

    #[test]
    fn every_metrics_line_starts_at_the_margin() {
        // 2026-10-13: the first build's lines carried the source's indentation (a shell heredoc ate the
        // string continuations), so every line after the first began with spaces.
        let m = metrics_text();
        assert!(m.lines().all(|l| l.starts_with("# ") || l.starts_with("xrpl_amendment_guard_")), "{m}");
        assert_eq!(m.lines().count(), 15);
    }
}
