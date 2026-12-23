//! The numbering the engine reads a transaction's bytes with: which transaction type, ledger entry type, field and
//! result each code is (2026-12-09, the switch to the SDK's codec, `docs/post-quantum/codec-switch-2026-12-09.md`).
//!
//! xrpld compiles its numbering into the build (`sfields.macro`, `transactions.macro`, …), so a network's numbering is
//! its build's, whatever its network ID says. This test branch meets three builds:
//!
//! | Build | Numbering | Here |
//! |---|---|---|
//! | rippled 3.5.0 (mainnet, testnet; the build without `pq`) | rippled 3.5.0's `server_definitions` | [`rippled`]: the SDK's develop definitions less the items of `xrplf/quantum` it adds to them ([`QUANTUM_ITEMS`]) |
//! | XRPLF `xrplf/quantum` @683bd971f0 (`pq`, profile `Quantum`) | rippled 3.5.0's and `PQKeySet` 96, `SetManifest` 97, … | the SDK's `Definitions::develop()` |
//! | AlphaNet's code (`pq`, profile `AlphaNet`) | AlphaNet's: `PQKeySet` 242, `SetManifest` 253, … | AlphaNet's own `server_definitions` at xrpld c755b98 (hash `2E6A6538…4065`, vendored; since 2026-12-21; from 2026-12-14 5f17c29's `42FEACC3…AEA7`, which it only adds to), not bound to network 24100 ([`alphanet`]); without `pq`, the SDK's bundled copy (hash `3E5A4A09…8E2B`) |
//!
//! AlphaNet runs a composed build (`3.5.0-alphanet.3+3d9b1ab`: develop and 25 feature branches, one of them
//! `xrplf/alphanet-uov-falcon` @8b755aec22, "AUF"). A private network of AUF alone numbers every item it has as AlphaNet
//! does, but has 241 fewer fields (and 58 fewer transaction types) than AlphaNet; a node on such a network, or on any
//! network whose build numbers otherwise, is given that build's own `server_definitions` answer ([`set`], or
//! `XRPL_DEFINITIONS=<file>`), checked against the hash it carries, so that it knows exactly the fields that build knows.
//!
//! The mempool reads a transaction with [`active`] ([`crate::mempool::validate`]): a field the numbering does not hold
//! is refused as xrpld refuses a field it does not know, and the codec decodes the rest with the same numbering. The
//! ledger engine (`xrpl-ledger`, `canon_for_encode` and the state's objects) keeps the codec's default, the develop
//! definitions, which give every rippled 3.5.0 item its number.

use std::sync::{LazyLock, OnceLock, RwLock};

use serde_json::Value;
#[cfg(not(feature = "pq"))]
use xrpl_core::codec::definitions::ALPHANET_DEFINITIONS_JSON;
use xrpl_core::codec::definitions::{Definitions, DEFINITIONS_JSON};
use xrpl_core::CoreError;

/// The items the SDK's develop definitions add to rippled 3.5.0's (`xrplf/quantum` @683bd971f0; the SDK's
/// `DEFINITIONS_JSON` documentation lists them): its two transactions, two ledger entries, seven fields and six results.
/// Without them the develop definitions are rippled 3.5.0's `server_definitions`: the SDK's released 0.9.1 (crates.io),
/// whose definitions are rippled 3.5.0's alone, holds exactly the rest, item for item (compared 2026-12-09).
pub const QUANTUM_ITEMS: QuantumItems = QuantumItems {
    transaction_types: &["PQKeySet", "SetManifest"],
    ledger_entry_types: &["Manifest", "PQPublicKey"],
    fields: &["PQPublicKeyType", "PQKeyID", "ManifestID", "PQPublicKeyData", "PQPublicKey", "PQKeySignature", "Manifest"],
    results: &[
        "telMANIFEST_FEE_MISMATCH",
        "tefPAST_MANIFEST_SEQ",
        "tefREVOKED_MANIFEST",
        "tefMANIFEST_KEY_IN_USE",
        "terINSUF_RESERVE",
        "terNO_PQ_KEY",
    ],
};

/// See [`QUANTUM_ITEMS`].
#[derive(Debug)]
pub struct QuantumItems {
    pub transaction_types: &'static [&'static str],
    pub ledger_entry_types: &'static [&'static str],
    pub fields: &'static [&'static str],
    pub results: &'static [&'static str],
}

/// rippled 3.5.0's definitions: the develop ones less [`QUANTUM_ITEMS`].
fn rippled_json() -> Value {
    let mut v: Value = serde_json::from_str(DEFINITIONS_JSON).unwrap_or_default();
    for (section, names) in [
        ("TRANSACTION_TYPES", QUANTUM_ITEMS.transaction_types),
        ("LEDGER_ENTRY_TYPES", QUANTUM_ITEMS.ledger_entry_types),
        ("TRANSACTION_RESULTS", QUANTUM_ITEMS.results),
    ] {
        if let Some(map) = v.get_mut(section).and_then(Value::as_object_mut) {
            for name in names {
                map.remove(*name);
            }
        }
    }
    if let Some(fields) = v.get_mut("FIELDS").and_then(Value::as_array_mut) {
        fields.retain(|f| !f.get(0).and_then(Value::as_str).is_some_and(|n| QUANTUM_ITEMS.fields.contains(&n)));
    }
    v
}

static RIPPLED: LazyLock<Definitions> = LazyLock::new(|| {
    Definitions::from_server_definitions(&rippled_json()).unwrap_or_else(|e| {
        // Cannot happen with the embedded definitions (a test parses them); the develop ones are the nearest.
        tracing::error!("[numbering] rippled 3.5.0's definitions did not parse ({e}); using the develop ones");
        Definitions::develop().clone()
    })
});

/// rippled 3.5.0's numbering (mainnet's): what the engine reads with in the build without `pq`.
pub fn rippled() -> &'static Definitions {
    &RIPPLED
}

/// Feature `pq`: AlphaNet's `server_definitions` answer at xrpld 5f17c29 (AlphaNet's build, read 2026-12-13 and pinned
/// in `docs/post-quantum/lether-2026-12-14.md` §1), vendored. It is the SDK's bundled AlphaNet set plus one field,
/// `ConfidentialAdds` (UInt8 245, an `MPToken` field, in no transaction format), and the formats' `optionality`
/// (`docs/post-quantum/lether-l2-2026-12-14.md` §1). The SDK revision the engine builds with stays a5cd7d7.
#[cfg(feature = "pq")]
pub const ALPHANET_5F17C29_JSON: &str = include_str!("../tests/vectors/server_definitions_alphanet_5f17c29_2026-12-14.json");

/// The hash [`ALPHANET_5F17C29_JSON`] carries (`server_definitions`' `hash`, as xrpld computes it).
#[cfg(feature = "pq")]
pub const ALPHANET_5F17C29_HASH: &str = "42FEACC3E793389C5C866D7F34DB4B4BF6486468591DFA4AC634C9F43E64AEA7";

/// Feature `pq`: AlphaNet's `server_definitions` answer at xrpld c755b98 (AlphaNet's build since about 2026-12-18,
/// read 2026-12-22 02:46Z, `docs/post-quantum/key-moves-2026-12-21.md` §1), vendored as it came. It only adds to
/// [`ALPHANET_5F17C29_JSON`]: the fields `PreviousKeyExpiration` (UInt32 186) and `PreviousPublicKey` (Blob 244), the
/// transactions `QuantumRecover` (198), `PaymentChannelRotate` (199) and `ConfidentialMPTMigrate` (254), and
/// `tefKEY_RETIRED` (-106). The engine's AlphaNet numbering since 2026-12-21.
#[cfg(feature = "pq")]
pub const ALPHANET_C755B98_JSON: &str = include_str!("../tests/vectors/server_definitions_alphanet_c755b98_2026-12-21.json");

/// The hash [`ALPHANET_C755B98_JSON`] carries.
#[cfg(feature = "pq")]
pub const ALPHANET_C755B98_HASH: &str = "2E6A6538037E37F408722A0553C1A120C6E38DFBB927886E1B99A0D1C1824065";

static ALPHANET: LazyLock<Definitions> = LazyLock::new(|| {
    #[cfg(feature = "pq")]
    let (json, want) = (ALPHANET_C755B98_JSON, Some(ALPHANET_C755B98_HASH));
    #[cfg(not(feature = "pq"))]
    let (json, want): (&str, Option<&str>) = (ALPHANET_DEFINITIONS_JSON, None);
    serde_json::from_str::<Value>(json)
        .map_err(|e| CoreError::CodecError(e.to_string()))
        .and_then(|v| Definitions::from_server_definitions(&v))
        .and_then(|d| match want {
            Some(h) if d.hash() != Some(h) => Err(CoreError::CodecError(format!("hash {:?}, not {h}", d.hash()))),
            _ => Ok(d),
        })
        .unwrap_or_else(|e| {
            tracing::error!("[numbering] AlphaNet's definitions did not parse ({e}); using the SDK's bound copy");
            Definitions::alphanet().clone()
        })
});

/// AlphaNet's numbering for any network that runs AlphaNet's code: AlphaNet's `server_definitions` (with `pq`, xrpld
/// c755b98's, [`ALPHANET_C755B98_JSON`]; without it, as the SDK bundles it), read with
/// `Definitions::from_server_definitions` (hash-checked), so not bound to AlphaNet's network ID 24100 as
/// `Definitions::alphanet()` is (a private network of AlphaNet's code uses its own ID, 24199 in our drills).
pub fn alphanet() -> &'static Definitions {
    &ALPHANET
}

fn forced() -> &'static RwLock<Option<Definitions>> {
    static FORCED: OnceLock<RwLock<Option<Definitions>>> = OnceLock::new();
    FORCED.get_or_init(|| RwLock::new(None))
}

/// Read with `defs` from now on, whatever the build and the profile say (`None`: as they say). For a node or a tool on a
/// network whose build numbers otherwise: give it that build's `server_definitions` ([`from_server_definitions_file`]).
pub fn set(defs: Option<Definitions>) {
    *forced().write().unwrap_or_else(|e| e.into_inner()) = defs;
}

/// A server's `server_definitions` answer read from `path` (the whole JSON-RPC response, its `result`, or the bare
/// definitions), checked against the hash it carries as xrpld computes it.
pub fn from_server_definitions_file(path: &str) -> Result<Definitions, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let v: Value = serde_json::from_str(&text).map_err(|e| format!("{path}: {e}"))?;
    Definitions::from_server_definitions(&v).map_err(|e| format!("{path}: {e}"))
}

/// `XRPL_DEFINITIONS=<file>`: a server's `server_definitions` answer, read once.
fn from_env() -> Option<&'static Definitions> {
    static ENV: OnceLock<Option<Definitions>> = OnceLock::new();
    ENV.get_or_init(|| {
        let path = std::env::var("XRPL_DEFINITIONS").ok().filter(|p| !p.is_empty())?;
        match from_server_definitions_file(&path) {
            Ok(d) => {
                tracing::info!("[numbering] XRPL_DEFINITIONS: {} (hash {:?})", path, d.hash());
                Some(d)
            }
            Err(e) => {
                tracing::error!("[numbering] XRPL_DEFINITIONS not used: {e}");
                None
            }
        }
    })
    .as_ref()
}

/// The numbering in force: one [`set`], else `XRPL_DEFINITIONS`, else the build's (without `pq`: [`rippled`]) or the
/// post-quantum profile's (`Quantum`: the develop definitions; `AlphaNet`: [`alphanet`]).
pub fn active() -> Definitions {
    if let Some(d) = forced().read().unwrap_or_else(|e| e.into_inner()).as_ref() {
        return d.clone();
    }
    if let Some(d) = from_env() {
        return d.clone();
    }
    #[cfg(feature = "pq")]
    {
        match crate::pq::profile() {
            crate::pq::Profile::Quantum => Definitions::develop().clone(),
            crate::pq::Profile::AlphaNet => alphanet().clone(),
        }
    }
    #[cfg(not(feature = "pq"))]
    {
        rippled().clone()
    }
}

/// Whether the numbering in force holds the field `(type, field)`: whether xrpld of that build can read it.
pub fn knows_field(defs: &Definitions, t: u8, f: u8) -> bool {
    defs.field_by_id(u16::from(t), u16::from(f)).is_some()
}

/// A transaction or ledger object decoded with `defs` as a server of that build reads it: whatever its `NetworkID`.
///
/// The codec refuses to read a transaction whose `NetworkID` names a network of another numbering (AlphaNet's 24100
/// under any numbering but AlphaNet's: `CoreError::WrongDefinitions`), a guard for the SDK's users against writing
/// with the wrong numbers. xrpld has no such guard: it reads the bytes with its own numbering and refuses another
/// network's transaction later, in `preflight0` (`telWRONG_NETWORK`, or `telNETWORK_ID_MAKES_TX_NON_CANONICAL` on a
/// network at or below 1024), which the mempool does too. So when the codec says so, the top-level `NetworkID` is set
/// aside, the rest decoded with the same numbering, and the `NetworkID` put back: the same JSON the codec would give.
pub fn decode(defs: &Definitions, bytes: &[u8]) -> Result<Value, CoreError> {
    match defs.decode(bytes) {
        Err(CoreError::WrongDefinitions(why)) => {
            let fields = crate::mempool::stobject::fields(bytes).ok_or_else(|| CoreError::WrongDefinitions(why.clone()))?;
            let Some(nid) = fields.iter().find(|x| (x.t, x.f) == (2, 1)) else { return Err(CoreError::WrongDefinitions(why)) };
            let id = <[u8; 4]>::try_from(nid.value).map(u32::from_be_bytes).map_err(|_| CoreError::WrongDefinitions(why))?;
            let rest: Vec<u8> = fields.iter().filter(|x| (x.t, x.f) != (2, 1)).flat_map(|x| x.raw.iter().copied()).collect();
            let mut v = defs.decode(&rest)?;
            if let Some(o) = v.as_object_mut() {
                o.insert("NetworkID".into(), Value::from(id));
            }
            Ok(v)
        }
        // A contract's parameters are of two types the codec does not know; what they hold is read from the bytes
        // (`own_rules/contracts.rs`).
        #[cfg(feature = "pq")]
        Err(e) => match crate::mempool::stobject::without_data(bytes) {
            Some(rest) => defs.decode(&rest),
            None => Err(e),
        },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// rippled 3.5.0's numbering: the develop one less exactly the items `xrplf/quantum` adds (2 transactions, 2
    /// entries, 7 fields, 6 results); every other item keeps its number.
    #[test]
    fn rippled_is_develop_less_the_quantum_items() {
        let develop: Value = serde_json::from_str(DEFINITIONS_JSON).unwrap();
        let rippled = rippled_json();
        for (section, names) in [
            ("TRANSACTION_TYPES", QUANTUM_ITEMS.transaction_types),
            ("LEDGER_ENTRY_TYPES", QUANTUM_ITEMS.ledger_entry_types),
            ("TRANSACTION_RESULTS", QUANTUM_ITEMS.results),
        ] {
            let (d, r) = (develop[section].as_object().unwrap(), rippled[section].as_object().unwrap());
            assert_eq!(d.len(), r.len() + names.len(), "{section}");
            for n in names {
                assert!(d.contains_key(*n) && !r.contains_key(*n), "{section} {n}");
            }
            for (k, v) in r {
                assert_eq!(d.get(k), Some(v), "{section} {k} keeps its number");
            }
        }
        let (d, r) = (develop["FIELDS"].as_array().unwrap(), rippled["FIELDS"].as_array().unwrap());
        assert_eq!(d.len(), r.len() + QUANTUM_ITEMS.fields.len());
        let defs = super::rippled();
        assert_eq!(defs.profile(), None, "no post-quantum transaction");
        for name in QUANTUM_ITEMS.fields {
            assert!(defs.field(name).is_none(), "{name}");
            assert!(Definitions::develop().field(name).is_some(), "{name} is in develop");
        }
        assert!(defs.transaction_type_code("PQKeySet").is_err());
        // rippled 3.5.0's own new fields are there: IssuerEncryptionKey (Blob 35), SubscriptionDate (UInt32 75).
        assert_eq!(defs.field_by_id(7, 35).map(|f| f.name.as_str()), Some("IssuerEncryptionKey"));
        assert_eq!(defs.field_by_id(2, 75).map(|f| f.name.as_str()), Some("SubscriptionDate"));
        // The post-quantum fields' codes are no field: (7, 52) PQPublicKey, (7, 53) PQKeySignature.
        assert!(defs.field_by_id(7, 52).is_none() && defs.field_by_id(7, 53).is_none());
    }

    /// AlphaNet's numbering, unbound: its post-quantum items at AlphaNet's numbers, hash-checked, any network ID.
    #[test]
    fn alphanet_is_alphanets_server_definitions_for_any_network() {
        let a = super::alphanet();
        #[cfg(feature = "pq")]
        assert_eq!(a.hash(), Some("2E6A6538037E37F408722A0553C1A120C6E38DFBB927886E1B99A0D1C1824065"));
        #[cfg(not(feature = "pq"))]
        assert_eq!(a.hash(), Some(xrpl_core::codec::definitions::ALPHANET_DEFINITIONS_HASH));
        // With `pq`, xrpld 5f17c29's one more field: ConfidentialAdds (UInt8 245); without it the SDK's set lacks it.
        // And c755b98's: PreviousKeyExpiration (UInt32 186), PreviousPublicKey (Blob 244).
        assert_eq!(a.field_by_id(16, 245).is_some(), cfg!(feature = "pq"));
        assert_eq!(a.field_by_id(2, 186).is_some() && a.field_by_id(7, 244).is_some(), cfg!(feature = "pq"));
        assert_eq!(a.network_id(), None);
        assert_eq!(a.transaction_type_code("PQKeySet").unwrap(), 242);
        assert_eq!(a.field_by_id(7, 246).map(|f| f.name.as_str()), Some("PQPublicKey"));
        assert_eq!(a.field_by_id(7, 35).map(|f| f.name.as_str()), Some("IssuerEncryptionKey"));
        // A private network of AlphaNet's code (24199): encodes with AlphaNet's numbers.
        let tx = serde_json::json!({"TransactionType": "PQKeySet", "Account": "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
            "PQKeyID": "AB".repeat(20), "Fee": "10", "Sequence": 1, "NetworkID": 24199});
        assert_eq!(a.encode(&tx).unwrap()[..3], [0x12, 0x00, 0xF2]);
        assert!(Definitions::alphanet().encode(&tx).is_err(), "the SDK's bound copy wants 24100");
    }

    /// A transaction of AlphaNet's network read with another numbering: the codec's guard refuses it, a server reads
    /// it (and refuses it later, for its network): [`decode`] gives the codec's JSON with the NetworkID.
    #[test]
    fn another_networks_transaction_is_read_as_a_server_reads_it() {
        let tx = serde_json::json!({"TransactionType": "AccountSet", "Account": "rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh",
            "Fee": "10", "Sequence": 1, "NetworkID": 24100, "SigningPubKey": ""});
        let blob = super::alphanet().encode(&tx).unwrap();
        for defs in [super::rippled(), Definitions::develop()] {
            assert!(matches!(defs.decode(&blob), Err(CoreError::WrongDefinitions(_))), "the codec's guard");
            assert_eq!(decode(defs, &blob).unwrap(), tx);
        }
        assert_eq!(decode(super::alphanet(), &blob).unwrap(), tx);
    }
}
