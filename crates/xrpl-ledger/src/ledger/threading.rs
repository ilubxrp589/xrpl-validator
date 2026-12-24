//! PreviousTxnID / PreviousTxnLgrSeq stamping — the threading every ledger
//! object carries and the differential harness historically ignored (its
//! compares strip the fields; the fixture metas never carry them inside
//! FinalFields — rippled puts them as SIBLINGS of FinalFields).
//!
//! rippled's rule (ApplyStateTable): a touched item whose final content
//! equals its original is DROPPED from the metadata and never threaded — so
//! only MATERIALLY CHANGED items get stamped with the touching transaction's
//! hash and the current ledger sequence. Created items are stamped too (a
//! fresh object's PreviousTxn* name its creating transaction). 28 of the 30
//! ledger entry types carry the fields (fixPreviousTxnID added them to
//! DirectoryNode and friends — verified live: mainnet dir pages thread);
//! LedgerHashes does not.
//!
//! Verified 2026-08-21 against post-state: offer A6FED001 after #106433073
//! carries PreviousTxnID = 462DE605… (the crossing tx), PreviousTxnLgrSeq =
//! 106433073 — exactly what `stamp_threading` produces.

use std::collections::{HashMap, HashSet};

use super::sandbox::SandboxEntry;
use xrpl_core::types::Hash256;

/// Canonicalise the spelling variance that is NOT a material change:
/// directory/node pointer fields (hex-string vs number) and the threading
/// fields themselves. Mirror of the probe's `canon_ptrs` + PreviousTxn strip.
fn canon_material(v: &mut serde_json::Value) {
    const PTRS: [&str; 7] = [
        "IndexNext",
        "IndexPrevious",
        "OwnerNode",
        "BookNode",
        "HighNode",
        "LowNode",
        "DestinationNode",
    ];
    let Some(obj) = v.as_object_mut() else { return };
    for k in PTRS {
        if let Some(f) = obj.get_mut(k) {
            let n = f
                .as_u64()
                .or_else(|| f.as_str().and_then(|s| u64::from_str_radix(s, 16).ok()));
            if let Some(n) = n {
                *f = serde_json::Value::from(n);
            }
        }
    }
    // Finding 330: rippled's ApplyStateTable skips a modified node only when
    // `*curNode == *origNode` — STObject equality over EVERY field, the
    // threading fields included (ApplyStateTable.cpp:155). A node modified
    // in place keeps its old PreviousTxnID and compares equal when nothing
    // material moved; a page emptied and re-created is a fresh SLE without
    // them, differs, and is threaded — #106739411 780DFE9BF728's owner
    // directory root under a SignerListSet replace. So the threading fields
    // stay in the comparison; only the client-side `index` is dropped.
    obj.remove("index");
    // Finding 258: an amount's VALUE is a number, not a spelling. The
    // decoder and the engine write the same IOU differently once the
    // exponent is large (9999999999999999e80 as a 96-digit string on one
    // side, its scientific form on the other), and a textual compare then
    // called an untouched bridge offer changed and threaded it. Compare
    // every amount by its canonical (mantissa, exponent).
    for (k, f) in obj.iter_mut() {
        canon_value(k, f);
        canon_nested(f);
    }
}

/// A UInt64 field's value is a number, not a spelling: the decoder writes it as 16 upper-case hex digits and the
/// engine keeps the transaction's ("00000000016869A0" against "16869a0"). An OracleSet that moved only its
/// LastUpdateTime then listed an unchanged PriceDataSeries in PreviousFields (mainnet #107645365 AF7743811680 and 84 more, soak
/// #47). The base-ten fields (MPT amounts) are spelled in decimal and left to `canon_amount`. Runs before it: an
/// all-digit hex spelling would otherwise read as a decimal amount.
///
/// Finding 451: only a field that holds a number is read as one, by its type. Bytes, hashes and accounts are spelled in hex, and bytes that happen
/// to be made of digits are no amount: a DID's Data "31" and "0031" are two things, and a DIDSet from the one to the other changes the ledger.
fn canon_value(name: &str, f: &mut serde_json::Value) {
    use super::field_meta::{self, SMD_BASE_TEN};
    const UINT64: u16 = 3;
    const AMOUNT: u16 = 6;
    const NUMBER: u16 = 9;
    let Some(s) = f.as_str() else { return canon_amount(f) };
    match field_meta::by_name(name).map(|m| (m.type_code, m.meta & SMD_BASE_TEN != 0)) {
        Some((UINT64, false)) => {
            if let Ok(n) = u64::from_str_radix(s, 16) {
                *f = serde_json::Value::from(n);
            }
        }
        Some((UINT64 | AMOUNT | NUMBER, _)) => canon_amount(f),
        _ => {}
    }
}

/// Finding 330 (testnet 20863999 0DF65AD75341 under fee mutants): a
/// PermissionedDomainSet re-filing the same credential list rewrote the
/// domain with the transaction's lowercase hex where the decoded pre-image
/// is uppercase — an identical object read as material, was threaded, and
/// diverged on PreviousTxnID/LgrSeq alone. rippled never emits an unchanged
/// node. Hex strings compare case-blind, and arrays/objects are canonicalised
/// all the way down.
fn canon_nested(v: &mut serde_json::Value) {
    match v {
        serde_json::Value::String(s) => {
            if s.len() >= 4 && s.len() % 2 == 0 && s.bytes().all(|b| b.is_ascii_hexdigit()) {
                *s = s.to_ascii_uppercase();
            } else if s.starts_with('r') && (25..=35).contains(&s.len()) {
                // The decoder spells account fields as r-addresses; the
                // engine writes them as hex. Same account, one spelling.
                if let Ok(id) = xrpl_core::address::decode_account_id(s) {
                    *s = hex::encode_upper(id);
                }
            }
        }
        serde_json::Value::Array(a) => {
            for e in a.iter_mut() {
                canon_nested(e);
            }
        }
        serde_json::Value::Object(o) => {
            for (k, f) in o.iter_mut() {
                // Finding 418 (mainnet #107570369 EE825DEED447): the decoder spells a stored PermissionValue as
                // its number, and live JSON names it ("OfferCreate"). A DelegateSet re-filing the same
                // permissions read as material and was threaded. Name and number are one permission.
                if k == "PermissionValue" {
                    if let Some(c) = f.as_str().and_then(|s| xrpl_core::codec::definitions::permission_value_code(s).ok()) {
                        *f = serde_json::Value::from(c);
                    }
                }
                canon_value(k, f);
                canon_nested(f);
            }
        }
        _ => {}
    }
}

/// Rewrite an amount — a drops string or an {currency, issuer, value}
/// object — so that equal values spell the same.
fn canon_amount(f: &mut serde_json::Value) {
    // Textual canonicalisation — no integer parse, so a 96-digit spelling
    // and its scientific twin meet as the same (digits, exponent).
    let canon = |s: &str| -> Option<String> {
        let neg = s.starts_with('-');
        let s = s.trim_start_matches('-');
        let (mant, mut exp): (&str, i64) = match s.find(['e', 'E']) {
            Some(i) => (&s[..i], s[i + 1..].parse().ok()?),
            None => (s, 0),
        };
        let mut digits = String::with_capacity(mant.len());
        for (i, ch) in mant.chars().enumerate() {
            match ch {
                '0'..='9' => digits.push(ch),
                '.' => exp -= (mant.len() - i - 1) as i64,
                _ => return None,
            }
        }
        let trimmed = digits.trim_start_matches('0');
        let tail_zeros = trimmed.len() - trimmed.trim_end_matches('0').len();
        let core = &trimmed[..trimmed.len() - tail_zeros];
        if core.is_empty() {
            return Some("0".into());
        }
        Some(format!("{}{}e{}", if neg { "-" } else { "" }, core, exp + tail_zeros as i64))
    };
    match f {
        serde_json::Value::Object(o) => {
            if let Some(serde_json::Value::String(v)) = o.get("value") {
                if let Some(c) = canon(v) {
                    o.insert("value".into(), serde_json::Value::String(c));
                }
            }
            // A currency is its 160-bit code, not a spelling: the decoder writes a standard code as three
            // letters and the engine writes a line it creates with the code in hex. A line deleted at zero and
            // created again inside one payment then listed its unchanged Balance and limits in PreviousFields
            // (mainnet #108404174 CECC0874D5F7). Only an amount or an issue is read this way: it has no other keys.
            let issue_keys = o.keys().all(|k| matches!(k.as_str(), "currency" | "issuer" | "value"));
            if let (true, Some(serde_json::Value::String(c))) = (issue_keys, o.get("currency")) {
                if c == "1" || (c.len() == 3 && c.is_ascii()) {
                    let code = if c == "XRP" {
                        "0".repeat(40)
                    } else if c == "1" {
                        format!("{c:0>40}")
                    } else {
                        format!("{}{}{}", "0".repeat(24), hex::encode_upper(c.as_bytes()), "0".repeat(10))
                    };
                    o.insert("currency".into(), serde_json::Value::String(code));
                }
            }
        }
        serde_json::Value::String(v) if v.bytes().all(|b| b.is_ascii_digit()) && !v.is_empty() => {
            if let Some(c) = canon(v) {
                *f = serde_json::Value::String(c);
            }
        }
        _ => {}
    }
}

/// Content-equal modulo pointer spelling and existing threading — the writes
/// rippled's ApplyStateTable drops from the meta and does NOT thread.
pub fn semantically_equal(pre: &[u8], post: &[u8]) -> bool {
    let (Ok(mut a), Ok(mut b)) = (
        serde_json::from_slice::<serde_json::Value>(pre),
        serde_json::from_slice::<serde_json::Value>(post),
    ) else {
        return false;
    };
    canon_material(&mut a);
    canon_material(&mut b);
    a == b
}

/// The spelling [`semantically_equal`] compares objects in (pointers as numbers, amounts by value, hex in upper
/// case, accounts as hex, permissions by number), applied to one object in place.
pub(crate) fn canon_object(v: &mut serde_json::Value) {
    canon_material(v);
}

/// One field's value in two versions of an object, compared the way [`semantically_equal`] compares whole
/// objects: rippled's `STObject::hasMatchingEntry`, which decides PreviousFields (independence task 2.3).
pub(crate) fn same_field(name: &str, a: &serde_json::Value, b: &serde_json::Value) -> bool {
    let canon = |v: &serde_json::Value| {
        let mut one = serde_json::Map::new();
        one.insert(name.to_string(), v.clone());
        let mut one = serde_json::Value::Object(one);
        canon_material(&mut one);
        one
    };
    canon(a) == canon(b)
}

/// Whether two versions of an object differ in nothing but their threading (PreviousTxnID, PreviousTxnLgrSeq):
/// an object this transaction only re-threaded (independence task 2.3).
pub(crate) fn equal_but_threading(a: &serde_json::Value, b: &serde_json::Value) -> bool {
    let canon = |v: &serde_json::Value| {
        let mut v = v.clone();
        if let Some(o) = v.as_object_mut() {
            o.remove("PreviousTxnID");
            o.remove("PreviousTxnLgrSeq");
        }
        canon_material(&mut v);
        v
    };
    canon(a) == canon(b)
}

/// Stamp `PreviousTxnID`/`PreviousTxnLgrSeq` onto this transaction's
/// materially-changed writes. `pre` looks up the pre-transaction bytes of a
/// key (None for created objects).
pub fn stamp_threading(
    mods: &mut HashMap<Hash256, SandboxEntry>,
    pre: &dyn Fn(&Hash256) -> Option<Vec<u8>>,
    tx_hash_hex: &str,
    ledger_seq: u32,
) {
    stamp_threading_keys(mods, pre, tx_hash_hex, ledger_seq, None)
}

/// `stamp_threading` restricted to a set of keys: with `only` given, every
/// `mods` entry outside it is left exactly as it was — including for the
/// `threadOwners` pass, which then considers only the created/deleted nodes
/// among those keys (the owner roots it threads are still written wherever
/// they live, as rippled does). `None` visits everything, which is
/// `stamp_threading`.
///
/// A `Batch` needs this: rippled applies each inner as its own transaction
/// (`applyBatchTransactions` -> `apply(..., inner, tapBATCH)`), so an object
/// an inner touched is threaded with the INNER's id, not the outer's — see
/// `stamp_batch_threading`.
pub fn stamp_threading_keys(
    mods: &mut HashMap<Hash256, SandboxEntry>,
    pre: &dyn Fn(&Hash256) -> Option<Vec<u8>>,
    tx_hash_hex: &str,
    ledger_seq: u32,
    only: Option<&HashSet<Hash256>>,
) {
    stamp_threading_keys_only(mods, pre, tx_hash_hex, ledger_seq, only);
    let hash_upper = tx_hash_hex.to_uppercase();
    let visit = |k: &Hash256| only.map(|s| s.contains(k)).unwrap_or(true);
    // `threadOwners` (ApplyStateTable.cpp:640-668) for every node this
    // transaction CREATED (its post-image) or DELETED (its pre-image).
    let mut owners: Vec<[u8; 20]> = Vec::new();
    for (k, ent) in mods.iter() {
        if !visit(k) {
            continue;
        }
        match ent {
            SandboxEntry::Created(b) => collect_owners(b, &mut owners),
            SandboxEntry::Deleted => {
                if let Some(pb) = pre(k) {
                    collect_owners(&pb, &mut owners);
                }
            }
            SandboxEntry::Modified(_) => {}
        }
    }
    thread_owner_roots(mods, pre, &hash_upper, ledger_seq, owners);
}

/// The entries that do not keep their last transaction (`ledger_entries.macro`); all but the first are AlphaNet's.
const UNTHREADED: [&str; 6] = ["LedgerHashes", "AMMPosition", "AMMTick", "AMMTickBitmap", "AMMBin", "AMMBinHolding"];

/// The materially-changed writes among `only` (all of `mods` when None),
/// stamped with this transaction — no `threadOwners`.
fn stamp_threading_keys_only(
    mods: &mut HashMap<Hash256, SandboxEntry>,
    pre: &dyn Fn(&Hash256) -> Option<Vec<u8>>,
    tx_hash_hex: &str,
    ledger_seq: u32,
    only: Option<&HashSet<Hash256>>,
) {
    let hash_upper = tx_hash_hex.to_uppercase();
    let visit = |k: &Hash256| only.map(|s| s.contains(k)).unwrap_or(true);
    for (k, ent) in mods.iter_mut() {
        if !visit(k) {
            continue;
        }
        let modified = matches!(ent, SandboxEntry::Modified(_));
        let bytes = match ent {
            SandboxEntry::Created(b) | SandboxEntry::Modified(b) => b,
            SandboxEntry::Deleted => continue,
        };
        let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(bytes.as_slice()) else {
            continue;
        };
        if v.get("LedgerEntryType").and_then(|t| t.as_str()).is_some_and(|t| UNTHREADED.contains(&t)) {
            continue;
        }
        // A write-back against the pre-image is no change — rippled never
        // threads it. A batch inner's touched set was judged against the state
        // BEFORE that inner (finding 392), so the test is the whole
        // transaction's only; an inner may legitimately restore a pre-image.
        if modified && only.is_none() {
            if let Some(pb) = pre(k) {
                if semantically_equal(&pb, bytes) {
                    continue;
                }
            }
        }
        v["PreviousTxnID"] = serde_json::Value::String(hash_upper.clone());
        v["PreviousTxnLgrSeq"] = serde_json::Value::Number(ledger_seq.into());
        *bytes = serde_json::to_vec(&v).unwrap_or_default();
    }
}

/// `threadOwners` (ApplyStateTable.cpp:640-668): a CREATED or DELETED node
/// also threads the transaction to its owner accounts' roots — both limit
/// issuers for a RippleState, else sfAccount and sfDestination when present,
/// nothing for an AccountRoot. Those roots become the meta's pure-threading
/// ModifiedNodes (the FinalFields==pre refreshes the expected-side filter
/// drops). #106124864 E969E24F: EscrowCreate EB5DF108 threads the escrow
/// DESTINATION's root — an account the transaction itself never writes.
fn collect_owners(image: &[u8], owners: &mut Vec<[u8; 20]>) {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(image) else {
        return;
    };
    owners_of(&v, owners);
}

/// The AccountRoot keys `threadOwners` threads for one created or deleted object (independence task 2.3: the
/// AffectedNodes builder needs them to place an owner rippled re-threaded before reaching it).
pub(crate) fn owner_root_keys(object: &serde_json::Value) -> Vec<Hash256> {
    let mut owners = Vec::new();
    owners_of(object, &mut owners);
    owners.iter().map(super::keylet::account_root_key).collect()
}

fn owners_of(v: &serde_json::Value, owners: &mut Vec<[u8; 20]>) {
    let ty = v.get("LedgerEntryType").and_then(|t| t.as_str()).unwrap_or("");
    match ty {
        "AccountRoot" => {}
        "RippleState" => {
            for side in ["LowLimit", "HighLimit"] {
                if let Some(a) = v
                    .get(side)
                    .and_then(|l| l.get("issuer"))
                    .and_then(|i| i.as_str())
                    .and_then(crate::tx::offer::decode20)
                {
                    owners.push(a);
                }
            }
        }
        _ => {
            for f in ["Account", "Destination"] {
                if let Some(a) = v.get(f).and_then(|x| x.as_str()).and_then(crate::tx::offer::decode20) {
                    owners.push(a);
                }
            }
        }
    }
}

/// Thread `hash_upper` onto each owner's AccountRoot, wherever it lives.
fn thread_owner_roots(
    mods: &mut HashMap<Hash256, SandboxEntry>,
    pre: &dyn Fn(&Hash256) -> Option<Vec<u8>>,
    hash_upper: &str,
    ledger_seq: u32,
    mut owners: Vec<[u8; 20]>,
) {
    owners.sort_unstable();
    owners.dedup();
    for acct in owners {
        let rk = super::keylet::account_root_key(&acct);
        let stamped = |b: &[u8]| -> Option<Vec<u8>> {
            let mut v = serde_json::from_slice::<serde_json::Value>(b).ok()?;
            v["PreviousTxnID"] = serde_json::Value::String(hash_upper.to_string());
            v["PreviousTxnLgrSeq"] = serde_json::Value::Number(ledger_seq.into());
            serde_json::to_vec(&v).ok()
        };
        match mods.get_mut(&rk) {
            Some(SandboxEntry::Deleted) => {} // just deleted — rippled warns and skips
            Some(SandboxEntry::Created(b)) | Some(SandboxEntry::Modified(b)) => {
                // Already written this tx — thread unconditionally (a
                // threadOwners hit is threaded even when the write itself
                // was a content-equal write-back).
                if let Some(nb) = stamped(b) {
                    *b = nb;
                }
            }
            None => {
                if let Some(pb) = pre(&rk) {
                    if let Some(nb) = stamped(&pb) {
                        mods.insert(rk, SandboxEntry::Modified(nb));
                    }
                }
            }
        }
    }
}

/// How ONE `Batch` inner changed one key, in that inner's own ApplyStateTable
/// (`tx::batch::take_inner_touched`). The action decides `threadOwners`:
/// rippled threads owner roots only for the nodes an inner itself INSERTED
/// or ERASED. Finding 394 (campaign 23 4-1): an MPToken inner 1 created and
/// inner 2 then paid into is a MODIFY in inner 2's table, so inner 2 leaves
/// the holder's root alone — the batch-wide mutation map, which still calls
/// the MPToken "created", cannot tell the two apart.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InnerTouch {
    /// Present before and after the inner, content changed.
    Modified(Hash256),
    /// Absent before the inner: its post-inner image.
    Created(Hash256, Vec<u8>),
    /// Present before the inner, gone after it: its pre-inner image.
    Deleted(Hash256, Vec<u8>),
}

impl InnerTouch {
    pub fn key(&self) -> Hash256 {
        match self {
            InnerTouch::Modified(k) | InnerTouch::Created(k, _) | InnerTouch::Deleted(k, _) => *k,
        }
    }
}

/// Thread a `Batch` outer and its inners the way rippled's
/// `ApplyStateTable` ends up doing it: the outer's own application is
/// stamped with the outer's id first (its fee and sequence on its own
/// account root), then each inner re-stamps, in order, exactly the keys it
/// touched with the inner's own transaction id. The LAST toucher wins, which
/// is what a mainnet post-state records.
///
/// `inner_hashes` are the ledger's inner transaction ids in RawTransactions
/// order and `inner_touched` the engine's per-inner touched-key sets
/// (`tx::batch::take_inner_touched`), in the same order. The engine does not
/// hash transactions, so the two must be supplied together; if their lengths
/// disagree the pairing is unknown and this stamps the outer alone rather
/// than attributing a key to the wrong inner.
pub fn stamp_batch_threading(
    mods: &mut HashMap<Hash256, SandboxEntry>,
    pre: &dyn Fn(&Hash256) -> Option<Vec<u8>>,
    outer_hash_hex: &str,
    ledger_seq: u32,
    inner_hashes: &[String],
    inner_touched: &[Vec<InnerTouch>],
) {
    stamp_threading_keys(mods, pre, outer_hash_hex, ledger_seq, None);
    if inner_hashes.len() != inner_touched.len() {
        eprintln!(
            "threading: batch stamp fell back to the outer — {} inner hashes vs {} touched sets",
            inner_hashes.len(),
            inner_touched.len()
        );
        return;
    }
    // Finding 392 (campaign 23 6-2): each inner has its own ApplyStateTable,
    // so a node inner 1 changed and a later inner changed BACK is modified in
    // both tables and threaded by the last — even though the batch as a whole
    // leaves it content-equal to its pre-image and the sandbox elided it. Such
    // a node returns here (its content is the pre-image) to be threaded.
    for touched in inner_touched {
        for t in touched {
            let k = t.key();
            if let std::collections::hash_map::Entry::Vacant(slot) = mods.entry(k) {
                if let Some(pb) = pre(&k) {
                    slot.insert(SandboxEntry::Modified(pb));
                }
            }
        }
    }
    for (hash, touched) in inner_hashes.iter().zip(inner_touched.iter()) {
        if touched.is_empty() {
            continue; // not applied, or applied and rolled back — touched nothing
        }
        // The inner's own writes, then `threadOwners` for exactly the nodes
        // it inserted or erased (finding 394) — not for whatever the batch
        // as a whole created, as the whole-transaction pass would.
        let only: HashSet<Hash256> = touched.iter().map(InnerTouch::key).collect();
        stamp_threading_keys_only(mods, pre, hash, ledger_seq, Some(&only));
        let mut owners: Vec<[u8; 20]> = Vec::new();
        for t in touched {
            match t {
                InnerTouch::Created(_, image) | InnerTouch::Deleted(_, image) => collect_owners(image, &mut owners),
                InnerTouch::Modified(_) => {}
            }
        }
        thread_owner_roots(mods, pre, &hash.to_uppercase(), ledger_seq, owners);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn k(n: u8) -> Hash256 {
        let mut b = [0u8; 32];
        b[31] = n;
        Hash256(b)
    }

    /// An AccountRoot image — the entry type `threadOwners` ignores, so these
    /// tests see the per-key stamping alone.
    fn root(n: u8, balance: u64) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "LedgerEntryType": "AccountRoot",
            "Account": hex::encode([n; 20]),
            "Balance": balance.to_string(),
        }))
        .expect("json")
    }

    /// The pre-transaction image of every key: a different Balance, so no
    /// entry below is a content-equal write-back.
    fn pre(h: &Hash256) -> Option<Vec<u8>> {
        Some(root(h.0[31], 1))
    }

    fn threading_of(mods: &HashMap<Hash256, SandboxEntry>, key: Hash256) -> (String, u64) {
        let bytes = match mods.get(&key) {
            Some(SandboxEntry::Created(b)) | Some(SandboxEntry::Modified(b)) => b,
            _ => panic!("no entry for the key"),
        };
        let v: serde_json::Value = serde_json::from_slice(bytes).expect("json");
        (
            v["PreviousTxnID"].as_str().unwrap_or_default().to_string(),
            v["PreviousTxnLgrSeq"].as_u64().unwrap_or_default(),
        )
    }

    fn three_roots() -> HashMap<Hash256, SandboxEntry> {
        let mut mods = HashMap::new();
        mods.insert(k(1), SandboxEntry::Modified(root(1, 10)));
        mods.insert(k(2), SandboxEntry::Modified(root(2, 20)));
        mods.insert(k(3), SandboxEntry::Modified(root(3, 30)));
        mods
    }

    /// Mainnet #107645365 AF7743811680: an OracleSet that moved only LastUpdateTime. The stored series spells each
    /// AssetPrice as the decoder does, the engine's as the transaction did; the same prices, so no PreviousFields
    /// entry. The base-ten MPT amounts stay decimal: "100" is a hundred, not 0x100.
    #[test]
    fn a_uint64_compares_by_value_not_spelling() {
        let stored = json!([{"PriceData": {"AssetPrice": "00000000016869A0", "BaseAsset": "ADA", "QuoteAsset": "USD", "Scale": 8}}]);
        let engine = json!([{"PriceData": {"AssetPrice": "16869a0", "BaseAsset": "ADA", "QuoteAsset": "USD", "Scale": 8}}]);
        assert!(same_field("PriceDataSeries", &stored, &engine));
        let moved = json!([{"PriceData": {"AssetPrice": "16869a1", "BaseAsset": "ADA", "QuoteAsset": "USD", "Scale": 8}}]);
        assert!(!same_field("PriceDataSeries", &stored, &moved));
        assert!(same_field("OwnerNode", &json!("0000000000000003"), &json!("3")));
    }

    /// Mainnet #108404174 CECC0874D5F7 (and #108404061, #108404072, #108404083): a self-payment sent the whole of
    /// a trust line's balance and took it back from the sender's own offer. The line was deleted at zero and
    /// created again inside the one payment, and the engine writes a new line's currency as its 160-bit code
    /// where the stored line spells it "BRT". Same currency, so the line's amounts did not change: the network's
    /// record carries no PreviousFields for it.
    #[test]
    fn a_currency_code_and_its_iso_spelling_are_the_same_field() {
        let code = "0000000000000000000000004252540000000000";
        let stored = json!({"currency": "BRT", "issuer": "0000000000000000000000000000000000000001", "value": "-9522.9679075003"});
        let engine = json!({"currency": code, "issuer": "0000000000000000000000000000000000000001", "value": "-9522.9679075003"});
        assert!(same_field("Balance", &stored, &engine));
        let other = json!({"currency": "BRL", "issuer": "0000000000000000000000000000000000000001", "value": "-9522.9679075003"});
        assert!(!same_field("Balance", &other, &engine));
        // An issue: XRP is the all-zero code.
        assert!(same_field("Asset", &json!({"currency": "XRP"}), &json!({"currency": "0000000000000000000000000000000000000000"})));
        let line = |cur: &str| {
            serde_json::to_vec(&json!({"LedgerEntryType": "RippleState", "Flags": 2228224, "LowNode": "3", "HighNode": "0",
                "Balance": {"currency": cur, "issuer": "0000000000000000000000000000000000000001", "value": "-9522.9679075003"},
                "LowLimit": {"currency": cur, "issuer": "2C5940CBDC0B44824AF50941FB9B9404F88B3BC3", "value": "0"},
                "HighLimit": {"currency": cur, "issuer": "5F09635750859373DCFBE0F734EEB1D166A3D93F", "value": "0"}}))
            .unwrap()
        };
        assert!(semantically_equal(&line("BRT"), &line(code)));
        assert!(!same_field("OutstandingAmount", &json!("100"), &json!("256")));
    }

    #[test]
    fn stamp_batch_threading_gives_every_key_to_its_last_toucher() {
        let mut mods = three_roots();
        let inner_hashes = ["INNER1".to_string(), "INNER2".to_string()];
        // inner 1 touched B; inner 2 touched C and B again.
        let touched = [
            vec![InnerTouch::Modified(k(2))],
            vec![InnerTouch::Modified(k(3)), InnerTouch::Modified(k(2))],
        ];
        stamp_batch_threading(&mut mods, &pre, "OUTER", 7, &inner_hashes, &touched);
        assert_eq!(threading_of(&mods, k(1)), ("OUTER".into(), 7), "no inner touched A");
        assert_eq!(threading_of(&mods, k(2)), ("INNER2".into(), 7), "the last inner to touch B wins");
        assert_eq!(threading_of(&mods, k(3)), ("INNER2".into(), 7));
    }

    #[test]
    fn stamp_batch_threading_falls_back_to_the_outer_on_a_length_mismatch() {
        let mut mods = three_roots();
        let inner_hashes = ["INNER1".to_string(), "INNER2".to_string()];
        let touched = [vec![InnerTouch::Modified(k(2))]];
        stamp_batch_threading(&mut mods, &pre, "OUTER", 7, &inner_hashes, &touched);
        for n in 1..=3 {
            assert_eq!(threading_of(&mods, k(n)), ("OUTER".into(), 7), "key {n}");
        }
    }

    /// Finding 392 (campaign 23 6-2): a node inner 1 changed and inner 2
    /// changed BACK ends the batch content-equal to its pre-image, so the
    /// sandbox elides it — but each inner runs in its own ApplyStateTable,
    /// where it WAS modified (ApplyStateTable.cpp:150-153, 199), so rippled
    /// threads it with the last inner that touched it.
    #[test]
    fn a_node_restored_by_a_later_inner_is_still_threaded_by_it() {
        let mut mods: HashMap<Hash256, SandboxEntry> = HashMap::new();
        let h1 = "11".repeat(32);
        let h2 = "22".repeat(32);
        let restored = k(9); // net-unchanged: absent from mods
        stamp_batch_threading(&mut mods, &pre, &"AA".repeat(32), 77, &[h1, h2.clone()], &[vec![InnerTouch::Modified(restored)], vec![InnerTouch::Modified(restored)]]);
        let (id, seq) = threading_of(&mods, restored);
        assert_eq!((id.as_str(), seq), (h2.to_uppercase().as_str(), 77), "threaded by the inner that restored it");
    }

    #[test]
    fn stamp_threading_keys_leaves_every_key_outside_the_restriction_alone() {
        let mut mods = three_roots();
        let only: std::collections::HashSet<Hash256> = [k(2)].into_iter().collect();
        stamp_threading_keys(&mut mods, &pre, "INNER1", 7, Some(&only));
        assert_eq!(threading_of(&mods, k(2)), ("INNER1".into(), 7));
        for n in [1u8, 3] {
            let bytes = match mods.get(&k(n)) {
                Some(SandboxEntry::Modified(b)) => b.clone(),
                _ => panic!("no entry"),
            };
            let v: serde_json::Value = serde_json::from_slice(&bytes).expect("json");
            assert!(v.get("PreviousTxnID").is_none(), "key {n} was not in the restriction");
        }
    }

    #[test]
    fn a_restricted_stamp_threads_the_owner_of_a_created_node_outside_the_restriction() {
        // rippled's `threadOwners`: a CREATED node threads its owner's
        // AccountRoot too, even though the inner never wrote that root — so
        // the root must take the INNER's id, not the outer's, although it is
        // not in the inner's touched set.
        let owner = [7u8; 20];
        let offer_key = k(9);
        let root_key = crate::ledger::keylet::account_root_key(&owner);
        let offer = serde_json::to_vec(&json!({
            "LedgerEntryType": "Offer",
            "Account": hex::encode(owner),
            "BookDirectory": "AB".repeat(32),
            "TakerPays": "1000",
            "TakerGets": "2000",
        }))
        .expect("json");
        let mut mods = HashMap::new();
        mods.insert(offer_key, SandboxEntry::Created(offer.clone()));
        mods.insert(root_key, SandboxEntry::Modified(root(7, 10)));

        stamp_batch_threading(&mut mods, &pre, "OUTER", 7, &["INNER1".to_string()], &[vec![InnerTouch::Created(offer_key, offer)]]);

        assert_eq!(threading_of(&mods, offer_key), ("INNER1".into(), 7), "the created node itself");
        assert_eq!(
            threading_of(&mods, root_key),
            ("INNER1".into(), 7),
            "threadOwners reaches the owner root even outside the inner's touched set"
        );
    }

    /// Finding 394 (campaign 23 4-1): an MPToken inner 1 CREATED and inner 2
    /// then paid into is a modify in inner 2's own ApplyStateTable, so only
    /// inner 1's `threadOwners` reaches the holder's root — although the
    /// batch-wide mutation map still calls the MPToken created.
    #[test]
    fn only_the_inner_that_created_a_node_threads_its_owner() {
        let holder = [7u8; 20];
        let token_key = k(9);
        let root_key = crate::ledger::keylet::account_root_key(&holder);
        let token = |amount: &str| {
            serde_json::to_vec(&json!({
                "LedgerEntryType": "MPToken",
                "Account": hex::encode(holder),
                "MPTokenIssuanceID": "00".repeat(24),
                "MPTAmount": amount,
            }))
            .expect("json")
        };
        let mut mods = HashMap::new();
        mods.insert(token_key, SandboxEntry::Created(token("5000")));
        mods.insert(root_key, SandboxEntry::Modified(root(7, 10)));
        let touched = [
            vec![InnerTouch::Created(token_key, token("0")), InnerTouch::Modified(root_key)],
            vec![InnerTouch::Modified(token_key)],
        ];
        stamp_batch_threading(&mut mods, &pre, "OUTER", 7, &["INNER1".to_string(), "INNER2".to_string()], &touched);
        assert_eq!(threading_of(&mods, token_key), ("INNER2".into(), 7), "the token's last writer");
        assert_eq!(
            threading_of(&mods, root_key),
            ("INNER1".into(), 7),
            "the holder's root: the inner that created the token, not the one that paid into it"
        );
    }

    /// The mirror image: a node inner 2 ERASES threads its owners with inner
    /// 2 (its pre-inner image names them), even when inner 2 never wrote the
    /// owner's root itself.
    #[test]
    fn the_inner_that_deletes_a_node_threads_its_owner() {
        let owner = [7u8; 20];
        let offer_key = k(9);
        let root_key = crate::ledger::keylet::account_root_key(&owner);
        let offer = serde_json::to_vec(&json!({
            "LedgerEntryType": "Offer",
            "Account": hex::encode(owner),
            "BookDirectory": "AB".repeat(32),
            "TakerPays": "1000",
            "TakerGets": "2000",
        }))
        .expect("json");
        let mut mods = HashMap::new();
        mods.insert(offer_key, SandboxEntry::Deleted);
        mods.insert(root_key, SandboxEntry::Modified(root(7, 10)));
        let touched = [vec![InnerTouch::Modified(root_key)], vec![InnerTouch::Deleted(offer_key, offer)]];
        stamp_batch_threading(&mut mods, &pre, "OUTER", 7, &["INNER1".to_string(), "INNER2".to_string()], &touched);
        assert_eq!(threading_of(&mods, root_key), ("INNER2".into(), 7));
    }
}

#[cfg(test)]
mod writeback_tests {
    use super::semantically_equal;

    #[test]
    fn hex_case_and_nested_arrays_are_not_material() {
        let pre = br#"{"LedgerEntryType":"PermissionedDomain","Owner":"08F93A124EDA9FA269D6BD7557873350B7522ABC","PreviousTxnID":"AABBCCDD","PreviousTxnLgrSeq":1,"AcceptedCredentials":[{"Credential":{"Issuer":"08F93A124EDA9FA269D6BD7557873350B7522ABC","CredentialType":"4B5943"}}]}"#;
        let post = br#"{"LedgerEntryType":"PermissionedDomain","Owner":"08f93a124eda9fa269d6bd7557873350b7522abc","PreviousTxnID":"aabbccdd","PreviousTxnLgrSeq":1,"AcceptedCredentials":[{"Credential":{"Issuer":"08f93a124eda9fa269d6bd7557873350b7522abc","CredentialType":"4b5943"}}]}"#;
        assert!(semantically_equal(pre, post));
        // A fresh object without the threading the original carried is a
        // change (rippled's erase-and-recreate of a directory page).
        let fresh = br#"{"LedgerEntryType":"PermissionedDomain","Owner":"08F93A124EDA9FA269D6BD7557873350B7522ABC","AcceptedCredentials":[{"Credential":{"Issuer":"08F93A124EDA9FA269D6BD7557873350B7522ABC","CredentialType":"4B5943"}}]}"#;
        assert!(!semantically_equal(pre, fresh));
        let changed = br#"{"LedgerEntryType":"PermissionedDomain","Owner":"08F93A124EDA9FA269D6BD7557873350B7522ABC","AcceptedCredentials":[{"Credential":{"Issuer":"08F93A124EDA9FA269D6BD7557873350B7522ABC","CredentialType":"4B5944"}}]}"#;
        assert!(!semantically_equal(pre, changed));
    }

    #[test]
    fn a_permission_by_name_and_by_number_is_not_material() {
        // Finding 418: OfferCreate is tx type 7, so its PermissionValue is 8.
        let pre = br#"{"LedgerEntryType":"Delegate","PreviousTxnID":"AA","PreviousTxnLgrSeq":1,"Permissions":[{"Permission":{"PermissionValue":8}},{"Permission":{"PermissionValue":9}}]}"#;
        let named = br#"{"LedgerEntryType":"Delegate","PreviousTxnID":"AA","PreviousTxnLgrSeq":1,"Permissions":[{"Permission":{"PermissionValue":"OfferCreate"}},{"Permission":{"PermissionValue":"OfferCancel"}}]}"#;
        assert!(semantically_equal(pre, named));
        let other = br#"{"LedgerEntryType":"Delegate","PreviousTxnID":"AA","PreviousTxnLgrSeq":1,"Permissions":[{"Permission":{"PermissionValue":"OfferCreate"}},{"Permission":{"PermissionValue":"Payment"}}]}"#;
        assert!(!semantically_equal(pre, other));
    }
}
