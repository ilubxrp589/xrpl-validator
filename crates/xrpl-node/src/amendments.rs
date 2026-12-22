//! Amendment-set helpers for runtime refresh (reaudit 2026-06-10 finding F6/va-07).
//!
//! Pure and non-FFI so they unit-test without libxrpl. The FFI verifier fetches
//! the active mainnet amendment set once at startup; an amendment that reaches
//! 2-week majority and activates *while the validator runs* would be absent from
//! that frozen list, so every tx exercising its behavior diverges → 3 strikes →
//! halt. These helpers drive a flag-ledger refresh of the live set.
//!
//! SCOPING (reaudit §6): refreshing the ID list only rescues amendments whose
//! semantics are already compiled into the linked libxrpl. An amendment introduced
//! *in* a newer rippled needs the rebuild — runtime IDs cannot supply missing
//! engine semantics.

/// XRPL flag ledgers (where amendment voting/activation is tallied) occur every
/// 256 sequences. Refresh the active amendment set on each one.
pub fn is_flag_ledger(seq: u32) -> bool {
    seq != 0 && seq.is_multiple_of(256)
}

/// Difference between the current active amendment set and a freshly fetched one.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AmendmentDelta {
    pub added: Vec<[u8; 32]>,
    pub removed: Vec<[u8; 32]>,
}

impl AmendmentDelta {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }
}

/// Amendments present in `fetched` but not `current` (added) and in `current` but
/// not `fetched` (removed). Order-independent; output preserves input order.
pub fn diff_amendment_sets(current: &[[u8; 32]], fetched: &[[u8; 32]]) -> AmendmentDelta {
    use std::collections::HashSet;
    let cur: HashSet<[u8; 32]> = current.iter().copied().collect();
    let new: HashSet<[u8; 32]> = fetched.iter().copied().collect();
    AmendmentDelta {
        added: fetched.iter().copied().filter(|a| !cur.contains(a)).collect(),
        removed: current.iter().copied().filter(|a| !new.contains(a)).collect(),
    }
}

/// The probes' amendment override: `DX_FORCE_AMENDMENTS=fixCleanup3_5_0[,<name or 64-hex ID>...]`.
///
/// `differential_probe` and `parity_probe` replay a mainnet ledger under the rules mainnet had. To check an
/// amendment that is not enabled there yet (the 3.5.0 port's `fixCleanup3_5_0` arms against libxrpl 3.5.0), the
/// probes add the amendments named here to BOTH legs: to the Amendments object of the native pre-state (our engine
/// reads its rules from it) and to the ID list handed to libxrpl as its `Rules` presets. Probe-only: nothing on the
/// live path reads this variable. An amendment the linked libxrpl does not know (fixCleanup3_5_0 under 3.4.1) is
/// carried in its rules and read by nothing.
pub const FORCE_ENV: &str = "DX_FORCE_AMENDMENTS";

/// `spec` as (name, ID) pairs: comma- or space-separated amendment names (ID = sha512Half(name), as rippled's
/// `features.macro` registers them) or 64-hex IDs (kept as given, upper-cased). Empty items are skipped.
pub fn parse_forced(spec: &str) -> Result<Vec<(String, [u8; 32])>, String> {
    let mut out: Vec<(String, [u8; 32])> = Vec::new();
    for item in spec.split([',', ' ']).map(str::trim).filter(|s| !s.is_empty()) {
        let id = if item.len() == 64 && item.bytes().all(|b| b.is_ascii_hexdigit()) {
            let mut id = [0u8; 32];
            hex::decode_to_slice(item, &mut id).map_err(|e| format!("{item}: {e}"))?;
            id
        } else if item.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            xrpl_ledger::shamap::hash::sha512_half(item.as_bytes()).0
        } else {
            return Err(format!("{FORCE_ENV}: '{item}' is neither an amendment name nor a 64-hex ID"));
        };
        if !out.iter().any(|(_, x)| *x == id) {
            out.push((item.to_string(), id));
        }
    }
    Ok(out)
}

/// The forced amendments from [`FORCE_ENV`] (empty when it is unset or empty). A malformed value is fatal: a probe
/// that silently ran without the override would report the amendment's arms as agreeing with mainnet.
pub fn forced_from_env() -> Vec<(String, [u8; 32])> {
    match std::env::var(FORCE_ENV) {
        Ok(spec) => parse_forced(&spec).unwrap_or_else(|e| panic!("{e}")),
        Err(_) => Vec::new(),
    }
}

/// One line naming the forced set, for the probes' output: `name=ID8 ...`.
pub fn describe_forced(forced: &[(String, [u8; 32])]) -> String {
    forced.iter().map(|(n, id)| format!("{n}={}", &hex::encode_upper(id)[..8])).collect::<Vec<_>>().join(" ")
}

/// Add the forced IDs to an amendment ID list (libxrpl's rules), skipping any already there. Returns how many
/// were added.
pub fn add_forced(list: &mut Vec<[u8; 32]>, forced: &[(String, [u8; 32])]) -> usize {
    let mut n = 0;
    for (_, id) in forced {
        if !list.contains(id) {
            list.push(*id);
            n += 1;
        }
    }
    n
}

/// The Amendments object (the engine's JSON form: `"Amendments": ["<64-hex>", ...]`) with the forced IDs appended,
/// skipping any already enabled (any case). `None` when the object does not parse or has no Amendments array.
pub fn force_into_amendments_object(obj: &[u8], forced: &[(String, [u8; 32])]) -> Option<Vec<u8>> {
    let mut jv: serde_json::Value = serde_json::from_slice(obj).ok()?;
    let list = jv.get_mut("Amendments")?.as_array_mut()?;
    for (_, id) in forced {
        let h = hex::encode_upper(id);
        if !list.iter().any(|x| x.as_str().is_some_and(|s| s.eq_ignore_ascii_case(&h))) {
            list.push(serde_json::Value::String(h));
        }
    }
    serde_json::to_vec(&jv).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forced_names_hash_to_the_engine_ids() {
        let f = parse_forced("fixCleanup3_5_0, fixCleanup3_4_0").unwrap();
        assert_eq!(hex::encode_upper(f[0].1), xrpl_ledger::ledger::amendments::FIX_CLEANUP_3_5_0);
        assert_eq!(f[0].0, "fixCleanup3_5_0");
        assert_eq!(f.len(), 2);
        // An ID is taken as given; a repeat (by name or by ID) is dropped.
        let id = xrpl_ledger::ledger::amendments::FIX_CLEANUP_3_5_0.to_lowercase();
        let g = parse_forced(&format!("{id} fixCleanup3_5_0")).unwrap();
        assert_eq!(g.len(), 1);
        assert_eq!(hex::encode_upper(g[0].1), xrpl_ledger::ledger::amendments::FIX_CLEANUP_3_5_0);
        assert!(parse_forced("").unwrap().is_empty());
        assert!(parse_forced("fix-Cleanup").is_err());
        assert_eq!(describe_forced(&f[..1]), "fixCleanup3_5_0=7300E101");
    }

    #[test]
    fn forcing_adds_once_to_both_forms() {
        let f = parse_forced("fixCleanup3_5_0").unwrap();
        let mut list = vec![amd(1)];
        assert_eq!(add_forced(&mut list, &f), 1);
        assert_eq!(add_forced(&mut list, &f), 0);
        assert_eq!(list.len(), 2);

        let obj = br#"{"LedgerEntryType":"Amendments","Amendments":["0101010101010101010101010101010101010101010101010101010101010101"],"Flags":0}"#;
        let forced = force_into_amendments_object(obj, &f).unwrap();
        let again = force_into_amendments_object(&forced, &f).unwrap();
        assert_eq!(forced, again, "an amendment already enabled is not added twice");
        let rules = xrpl_ledger::ledger::amendments::LedgerRules::from_object(Some(&forced));
        assert!(rules.enabled(xrpl_ledger::ledger::amendments::FIX_CLEANUP_3_5_0));
        assert!(rules.enabled(&hex::encode_upper(amd(1))));
        assert!(force_into_amendments_object(b"{}", &f).is_none());
    }

    fn amd(n: u8) -> [u8; 32] {
        [n; 32]
    }

    #[test]
    fn flag_ledger_detection() {
        assert!(!is_flag_ledger(0), "ledger 0 is not a flag ledger");
        assert!(!is_flag_ledger(1));
        assert!(!is_flag_ledger(255));
        assert!(is_flag_ledger(256));
        assert!(!is_flag_ledger(257));
        assert!(is_flag_ledger(512));
        assert!(is_flag_ledger(256 * 1000));
    }

    #[test]
    fn identical_sets_have_no_delta() {
        let set = [amd(1), amd(2), amd(3)];
        assert!(diff_amendment_sets(&set, &set).is_empty());
    }

    #[test]
    fn newly_activated_amendment_is_added() {
        let current = [amd(1), amd(2)];
        let fetched = [amd(1), amd(2), amd(3)];
        let d = diff_amendment_sets(&current, &fetched);
        assert_eq!(d.added, vec![amd(3)]);
        assert!(d.removed.is_empty());
    }

    #[test]
    fn dropped_amendment_is_removed() {
        let current = [amd(1), amd(2), amd(3)];
        let fetched = [amd(1), amd(3)];
        let d = diff_amendment_sets(&current, &fetched);
        assert!(d.added.is_empty());
        assert_eq!(d.removed, vec![amd(2)]);
    }

    #[test]
    fn added_and_removed_together_order_independent() {
        let current = [amd(3), amd(1), amd(2)];
        let fetched = [amd(2), amd(4), amd(1)];
        let d = diff_amendment_sets(&current, &fetched);
        assert_eq!(d.added, vec![amd(4)]);
        assert_eq!(d.removed, vec![amd(3)]);
    }
}
