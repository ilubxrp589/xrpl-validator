//! The common preflight checks that rippled 3.5.0's fixCleanup3_5_0 adds to every transaction
//! (`Transactor::preflight1`, Transactor.cpp:284-361 at tag 3.5.0), and [`run_preflight`], the one
//! entry point the apply pipelines run a transaction's preflight through.
//!
//! The engine has no preflight1 of its own. Each transactor's `preflight` / `preflight_in` carries
//! the parts of rippled's head it models (the type's amendment gate, its flag mask) followed by the
//! type's own checks. fixCleanup3_5_0 adds two checks to preflight1 that every type shares:
//! - signing keys, `detail::preflightCheckSigningKeys` (Transactor.cpp:126-171, called at :323):
//!   a weak Ed25519 `SigningPubKey`, or a weak key on any `Signers` entry → temBAD_SIGNATURE
//!   ([`check_signing_keys_350`]);
//! - array elements, `isArrayElementOkay` (STTx.cpp:868-895, called at :348-355): every element of
//!   every array, at any depth, wrapped in the element field its array declares
//!   (`sfields.macro:440-466`) → temMALFORMED ([`array_elements_ok`]).
//!
//! **Order.** rippled's `invokePreflight` (Transactor.h:700-726) runs the type's amendment
//! (temDISABLED) and `checkExtraFeatures` (temDISABLED), then preflight1 — Delegate checks,
//! preflight0's flag mask (temINVALID_FLAG), account, fee, SIGNING KEYS, ticket/AccountTxnID,
//! batch flags, sponsor, ARRAY ELEMENTS — then the type's preflight, preflight2 and
//! `preflightSigValidated`. [`run_preflight`] reproduces that for a transaction failing both a
//! check here and one of its type's: a temDISABLED or temINVALID_FLAG from the type is taken as
//! the head (amendment gate or flag mask) and wins; any other failure of the type's is its own
//! preflight, which runs after preflight1, so the check here wins. Residual: a type that returns
//! temDISABLED or temINVALID_FLAG from its BODY (a flag combination, an amendment-gated field)
//! keeps that code where rippled would answer from preflight1. Both are tem codes, so no ledger
//! can show the difference.
//!
//! **Not here** (each a pre-existing gap, never a tec/tes difference): rippled's ungated
//! `publicKeyType` arms of preflightCheckSigningKeys (a non-key SigningPubKey fails the signature
//! check anyway; final-vs-rc1 A5) and preflight1's other ungated checks the engine never modelled
//! (Delegate, zero account, ticket with AccountTxnID). Sponsor (`preflight1Sponsor`) is unported.
//! Pseudo-transactions do not come here: `Change` has its own invokePreflight (Change.cpp) with no
//! preflight1.

use crate::ledger::amendments;
use crate::ledger::sandbox::Sandbox;
use crate::ledger::transactor::{Transactor, TxFields, TxResult};
use serde_json::Value;

/// A transaction's preflight under the rules of the ledger being built: the transactor's own
/// (`preflight_in`) and, with fixCleanup3_5_0, preflight1's signing-key and array-element checks,
/// in rippled's order (see the module docs). With fixCleanup3_5_0 off this is exactly
/// `transactor.preflight_in(tx, rules)`.
pub fn run_preflight<T: Transactor + ?Sized>(transactor: &T, tx: &TxFields, rules: &Sandbox) -> TxResult {
    let own = transactor.preflight_in(tx, rules);
    if !amendments::fix_cleanup_3_5_0(rules) {
        return own;
    }
    let common = preflight1_350(tx);
    if common.is_success() || ahead_of_preflight1(own) {
        return own;
    }
    common
}

/// The type's results that rippled reaches before preflight1's checks: the amendment gates
/// (temDISABLED, Transactor.h:705-711) and preflight0's flag mask (temINVALID_FLAG,
/// Transactor.cpp:108-113).
fn ahead_of_preflight1(own: TxResult) -> bool {
    matches!(own, TxResult::Disabled | TxResult::InvalidFlag)
}

/// preflight1's fixCleanup3_5_0 checks for the transaction itself, in their order: the signing
/// keys (Transactor.cpp:323, the transaction is not an inner signature object), then the array
/// elements (:348-355). Call only with fixCleanup3_5_0 on.
fn preflight1_350(tx: &TxFields) -> TxResult {
    let keys = check_signing_keys_350(&tx.fields, false);
    if !keys.is_success() {
        return keys;
    }
    if !array_elements_ok(&tx.fields) {
        return TxResult::Malformed;
    }
    TxResult::Success
}

/// A blob field's bytes; `None` when absent or not hex.
fn blob(obj: &Value, field: &str) -> Option<Vec<u8>> {
    hex::decode(obj.get(field)?.as_str()?).ok()
}

/// The fixCleanup3_5_0 arms of rippled `detail::preflightCheckSigningKeys` (Transactor.cpp:126-171)
/// for one signature object — the transaction itself, a `BatchSigner`, a `CounterpartySignature`.
/// temBAD_SIGNATURE when:
/// - `inner_sig_object`, and `SigningPubKey` is present but empty while `Signers` is present
///   (:134-139, c2b95e777): a multi-signed inner signature object omits the key;
/// - `SigningPubKey` is a weak Ed25519 key (:148-152, ae2c8c62c);
/// - a `Signers` entry's non-empty `SigningPubKey` is a weak Ed25519 key (:155-170). An entry is
///   read whatever its wrapper, as rippled's `getFieldArray` does; the wrapper is
///   [`array_elements_ok`]'s business.
///
/// Every arm returns the same code, so their order inside this function cannot show. Call only
/// with fixCleanup3_5_0 on.
pub fn check_signing_keys_350(sig: &Value, inner_sig_object: bool) -> TxResult {
    let spk = blob(sig, "SigningPubKey").unwrap_or_default();
    if inner_sig_object && spk.is_empty() && sig.get("SigningPubKey").is_some() && sig.get("Signers").is_some() {
        return TxResult::BadSignature;
    }
    if is_weak_ed25519_key(&spk) {
        return TxResult::BadSignature;
    }
    for entry in sig.get("Signers").and_then(Value::as_array).into_iter().flatten() {
        let Some(signer) = entry.as_object().and_then(|m| m.values().next()) else { continue };
        if is_weak_ed25519_key(&blob(signer, "SigningPubKey").unwrap_or_default()) {
            return TxResult::BadSignature;
        }
    }
    TxResult::Success
}

/// rippled `kEd25519SmallOrderPoints` (PublicKey.h:288-342): the ten known invalid Ed25519 key
/// encodings, each 0xED followed by the 32-byte little-endian y coordinate (sign bit in the top
/// bit of the last byte).
pub const ED25519_SMALL_ORDER_POINTS: [[u8; 33]; 10] = {
    const fn point(head: [u8; 2], fill: u8, last: u8) -> [u8; 33] {
        let mut p = [fill; 33];
        p[0] = head[0];
        p[1] = head[1];
        p[32] = last;
        p
    }
    const A: [u8; 33] = [
        0xED, 0x26, 0xE8, 0x95, 0x8F, 0xC2, 0xB2, 0x27, 0xB0, 0x45, 0xC3, 0xF4, 0x89, 0xF2, 0xEF, 0x98, 0xF0,
        0xD5, 0xDF, 0xAC, 0x05, 0xD3, 0xC6, 0x33, 0x39, 0xB1, 0x38, 0x02, 0x88, 0x6D, 0x53, 0xFC, 0x05,
    ];
    const B: [u8; 33] = [
        0xED, 0xC7, 0x17, 0x6A, 0x70, 0x3D, 0x4D, 0xD8, 0x4F, 0xBA, 0x3C, 0x0B, 0x76, 0x0D, 0x10, 0x67, 0x0F,
        0x2A, 0x20, 0x53, 0xFA, 0x2C, 0x39, 0xCC, 0xC6, 0x4E, 0xC7, 0xFD, 0x77, 0x92, 0xAC, 0x03, 0x7A,
    ];
    let mut a_signed = A;
    a_signed[32] = 0x85;
    let mut b_signed = B;
    b_signed[32] = 0xFA;
    [
        point([0xED, 0x01], 0x00, 0x00),
        point([0xED, 0x01], 0x00, 0x80),
        point([0xED, 0xEC], 0xFF, 0x7F),
        point([0xED, 0xEC], 0xFF, 0xFF),
        point([0xED, 0x00], 0x00, 0x00),
        point([0xED, 0x00], 0x00, 0x80),
        A,
        B,
        a_signed,
        b_signed,
    ]
};

/// p = 2^255 − 19, big-endian (PublicKey.cpp:231-235).
const ED25519_P: [u8; 32] = {
    let mut p = [0xFF; 32];
    p[0] = 0x7F;
    p[31] = 0xED;
    p
};

/// rippled `isWeakEd25519Key` (PublicKey.cpp:213-241, ae2c8c62c): a 33-byte 0xED key that is one of
/// the ten [`ED25519_SMALL_ORDER_POINTS`], or whose y coordinate (the sign bit cleared) is not
/// fully reduced, y ≥ 2^255 − 19. False for anything else, secp256k1 keys and blobs of another
/// size included.
pub fn is_weak_ed25519_key(key: &[u8]) -> bool {
    if key.len() != 33 || key[0] != 0xED {
        return false;
    }
    if ED25519_SMALL_ORDER_POINTS.iter().any(|p| p[..] == key[..]) {
        return true;
    }
    let mut y = [0u8; 32];
    for (dst, src) in y.iter_mut().zip(key[1..].iter().rev()) {
        *dst = *src;
    }
    y[0] &= 0x7F;
    y >= ED25519_P
}

/// The element field each `ARRAY_SFIELD` declares (rippled `sfields.macro:440-466`, d7560e2c2): 19
/// arrays. An array declared with `UNTYPED_SFIELD` (Necessary, Sufficient, AffectedNodes) has none
/// (`SField::getElementField` → nullptr) and takes any wrapper.
fn element_field(array: &str) -> Option<&'static str> {
    Some(match array {
        "Signers" => "Signer",
        "SignerEntries" => "SignerEntry",
        "Template" => "TemplateEntry",
        "Memos" => "Memo",
        "NFTokens" => "NFToken",
        "VoteSlots" => "VoteEntry",
        "AdditionalBooks" => "Book",
        "Majorities" => "Majority",
        "DisabledValidators" => "DisabledValidator",
        "XChainClaimAttestations" => "XChainClaimProofSig",
        "XChainCreateAccountAttestations" => "XChainCreateAccountProofSig",
        "PriceDataSeries" => "PriceData",
        "AuthAccounts" => "AuthAccount",
        "AuthorizeCredentials" | "UnauthorizeCredentials" | "AcceptedCredentials" => "Credential",
        "Permissions" => "Permission",
        "RawTransactions" => "RawTransaction",
        "BatchSigners" => "BatchSigner",
        _ => return None,
    })
}

/// rippled's serialized type codes for an inner object and an array.
const STI_OBJECT: u16 = 14;
const STI_ARRAY: u16 = 15;

/// rippled `isArrayElementOkay(st)` (STTx.cpp:868-895): every array of `obj`, at any depth, holds
/// only elements wrapped in the element field the array declares ([`element_field`]). The walk
/// follows the serialized types: it descends into STObject fields and into every array element
/// (declared or not), and skips everything else — amounts, issues, path sets and `Vector256`s
/// are JSON objects or arrays but no STObject or STArray. A key that names no field (`hash`,
/// `metaData` beside a transaction's own fields) is not part of the object.
pub fn array_elements_ok(obj: &Value) -> bool {
    let Some(map) = obj.as_object() else { return true };
    for (name, value) in map {
        let Some(def) = xrpl_core::codec::lookup_field_def(name) else { continue };
        match def.type_code {
            STI_OBJECT => {
                if !array_elements_ok(value) {
                    return false;
                }
            }
            STI_ARRAY => {
                let element = element_field(name);
                for entry in value.as_array().into_iter().flatten() {
                    // An element is one field: `{"<wrapper>": {…}}` (STArray "Non-object in
                    // array" refuses anything else at parse).
                    for (wrapper, inner) in entry.as_object().into_iter().flatten() {
                        if element.is_some_and(|e| e != wrapper) {
                            return false;
                        }
                        if !array_elements_ok(inner) {
                            return false;
                        }
                    }
                }
            }
            _ => {}
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::amendments::FIX_CLEANUP_3_5_0;
    use crate::ledger::header::LedgerHeader;
    use crate::ledger::keylet;
    use crate::ledger::state::LedgerState;
    use serde_json::json;
    use xrpl_core::types::Hash256;

    fn hex33(k: &[u8; 33]) -> String {
        hex::encode_upper(k)
    }

    /// A genuine Ed25519 public key (the XRPL documentation's ed25519 test vector) and a
    /// secp256k1 one.
    const GOOD_ED: &str = "ED9434799226374926EDA3B54B1B461B4ABF7237962EAE18528FEA67595397FA32";
    const GOOD_SECP: &str = "030FBA552C9626B1DECA8CFAD9F2121DCA55C1066928210397EDCF4F625F6E272C";

    /// The ten encodings of PublicKey.h:291-342, byte for byte, each weak.
    #[test]
    fn the_ten_small_order_encodings_are_rippleds_and_each_is_weak() {
        let spelled = [
            "ED0100000000000000000000000000000000000000000000000000000000000000",
            "ED0100000000000000000000000000000000000000000000000000000000000080",
            "EDECFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF7F",
            "EDECFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF",
            "ED0000000000000000000000000000000000000000000000000000000000000000",
            "ED0000000000000000000000000000000000000000000000000000000000000080",
            "ED26E8958FC2B227B045C3F489F2EF98F0D5DFAC05D3C63339B13802886D53FC05",
            "EDC7176A703D4DD84FBA3C0B760D10670F2A2053FA2C39CCC64EC7FD7792AC037A",
            "ED26E8958FC2B227B045C3F489F2EF98F0D5DFAC05D3C63339B13802886D53FC85",
            "EDC7176A703D4DD84FBA3C0B760D10670F2A2053FA2C39CCC64EC7FD7792AC03FA",
        ];
        for (i, (point, want)) in ED25519_SMALL_ORDER_POINTS.iter().zip(spelled).enumerate() {
            assert_eq!(hex33(point), want, "entry {i}");
            assert!(is_weak_ed25519_key(point), "entry {i} is weak");
        }
        // No two entries alike.
        for i in 0..10 {
            for j in i + 1..10 {
                assert_ne!(ED25519_SMALL_ORDER_POINTS[i], ED25519_SMALL_ORDER_POINTS[j]);
            }
        }
    }

    /// y ≥ p = 2^255 − 19 (PublicKey.cpp:225-240), the sign bit cleared first.
    #[test]
    fn an_unreduced_y_is_weak_and_the_sign_bit_does_not_count() {
        // y little-endian: v as bytes 1..33 of the key.
        let key = |y_be: [u8; 32], sign: bool| {
            let mut k = [0u8; 33];
            k[0] = 0xED;
            for (i, b) in y_be.iter().rev().enumerate() {
                k[1 + i] = *b;
            }
            if sign {
                k[32] |= 0x80;
            }
            k
        };
        let mut p = ED25519_P;
        // y = p, p + 1, …, 2^255 − 1: weak, with or without the sign bit.
        for add in 0..19u8 {
            let mut y = p;
            y[31] = 0xED + add;
            for sign in [false, true] {
                assert!(is_weak_ed25519_key(&key(y, sign)), "y = p + {add}, sign {sign}");
            }
        }
        // y = p − 1 is one of the listed points (-1); p − 2 is reduced and not listed.
        p[31] = 0xEC;
        assert!(is_weak_ed25519_key(&key(p, false)));
        p[31] = 0xEB;
        assert!(!is_weak_ed25519_key(&key(p, false)), "p − 2 is reduced");
        assert!(!is_weak_ed25519_key(&key(p, true)), "p − 2 with the sign bit is reduced");
        // y = 2 (small, not a listed point).
        let mut two = [0u8; 32];
        two[31] = 2;
        assert!(!is_weak_ed25519_key(&key(two, false)));
    }

    /// `isWeakEd25519Key` is false for anything that is not a 33-byte 0xED blob.
    #[test]
    fn only_33_byte_ed25519_blobs_can_be_weak() {
        assert!(!is_weak_ed25519_key(&hex::decode(GOOD_ED).unwrap()));
        assert!(!is_weak_ed25519_key(&hex::decode(GOOD_SECP).unwrap()));
        assert!(!is_weak_ed25519_key(&[]));
        let identity = ED25519_SMALL_ORDER_POINTS[0];
        assert!(!is_weak_ed25519_key(&identity[..32]), "32 bytes");
        let mut longer = identity.to_vec();
        longer.push(0);
        assert!(!is_weak_ed25519_key(&longer), "34 bytes");
        let mut secp_prefixed = identity;
        secp_prefixed[0] = 0x02;
        assert!(!is_weak_ed25519_key(&secp_prefixed), "a 0x02 prefix is secp256k1");
    }

    #[test]
    fn signing_keys_weak_top_level_or_signer_entry() {
        let weak = hex33(&ED25519_SMALL_ORDER_POINTS[6]);
        assert_eq!(check_signing_keys_350(&json!({"SigningPubKey": GOOD_ED}), false), TxResult::Success);
        assert_eq!(check_signing_keys_350(&json!({"SigningPubKey": weak}), false), TxResult::BadSignature);
        let signers = |k: &str| {
            json!({"SigningPubKey": "", "Signers": [
                {"Signer": {"Account": "00", "SigningPubKey": GOOD_SECP, "TxnSignature": "00"}},
                {"Signer": {"Account": "01", "SigningPubKey": k, "TxnSignature": "00"}},
            ]})
        };
        assert_eq!(check_signing_keys_350(&signers(GOOD_ED), false), TxResult::Success);
        assert_eq!(check_signing_keys_350(&signers(&weak), false), TxResult::BadSignature);
        // An empty signer key is skipped (Transactor.cpp:158-159).
        assert_eq!(check_signing_keys_350(&signers(""), false), TxResult::Success);
        // The entry is read whatever its wrapper.
        let wrapped = json!({"Signers": [{"Memo": {"SigningPubKey": weak}}]});
        assert_eq!(check_signing_keys_350(&wrapped, false), TxResult::BadSignature);
    }

    /// c2b95e777 (Transactor.cpp:134-139): an inner signature object with SigningPubKey present
    /// and empty AND Signers. Not for the transaction itself; not when the key is absent.
    #[test]
    fn an_inner_signature_object_may_not_carry_an_empty_key_beside_signers() {
        let signers = json!([{"Signer": {"Account": "00", "SigningPubKey": GOOD_SECP, "TxnSignature": "00"}}]);
        let empty_and_signers = json!({"Account": "00", "SigningPubKey": "", "Signers": signers});
        let absent_and_signers = json!({"Account": "00", "Signers": signers});
        let empty_alone = json!({"Account": "00", "SigningPubKey": ""});
        assert_eq!(check_signing_keys_350(&empty_and_signers, true), TxResult::BadSignature);
        assert_eq!(check_signing_keys_350(&empty_and_signers, false), TxResult::Success, "outer tx");
        assert_eq!(check_signing_keys_350(&absent_and_signers, true), TxResult::Success);
        assert_eq!(check_signing_keys_350(&empty_alone, true), TxResult::Success);
    }

    #[test]
    fn array_elements_must_carry_the_declared_wrapper_at_any_depth() {
        let memo = json!({"MemoData": "AB"});
        assert!(array_elements_ok(&json!({"Memos": [{"Memo": memo}]})));
        assert!(!array_elements_ok(&json!({"Memos": [{"Memo": memo}, {"Signer": memo}]})));
        // Each of the 19 declared arrays refuses a foreign wrapper; the right one passes.
        for (array, element) in [
            ("Signers", "Signer"), ("SignerEntries", "SignerEntry"), ("Template", "TemplateEntry"),
            ("Memos", "Memo"), ("NFTokens", "NFToken"), ("VoteSlots", "VoteEntry"),
            ("AdditionalBooks", "Book"), ("Majorities", "Majority"),
            ("DisabledValidators", "DisabledValidator"), ("XChainClaimAttestations", "XChainClaimProofSig"),
            ("XChainCreateAccountAttestations", "XChainCreateAccountProofSig"),
            ("PriceDataSeries", "PriceData"), ("AuthAccounts", "AuthAccount"),
            ("AuthorizeCredentials", "Credential"), ("UnauthorizeCredentials", "Credential"),
            ("AcceptedCredentials", "Credential"), ("Permissions", "Permission"),
            ("RawTransactions", "RawTransaction"), ("BatchSigners", "BatchSigner"),
        ] {
            assert!(array_elements_ok(&json!({array: [{element: {}}]})), "{array}");
            let foreign = if element == "Memo" { "Signer" } else { "Memo" };
            assert!(!array_elements_ok(&json!({array: [{foreign: {}}]})), "{array} with {foreign}");
        }
        // An untyped array takes any wrapper but is still walked.
        assert!(array_elements_ok(&json!({"AffectedNodes": [{"ModifiedNode": {}}, {"Memo": {}}]})));
        assert!(!array_elements_ok(&json!({"Necessary": [{"Memo": {"Memos": [{"Signer": {}}]}}]})));
        // Recursion: a BatchSigner's Signers, an inner transaction's Memos, an STObject field.
        let batch = |signer_wrapper: &str, memo_wrapper: &str| {
            json!({
                "RawTransactions": [{"RawTransaction": {"TransactionType": "Payment", "Memos": [{memo_wrapper: memo}]}}],
                "BatchSigners": [{"BatchSigner": {"Account": "00", "Signers": [{signer_wrapper: {}}]}}],
            })
        };
        assert!(array_elements_ok(&batch("Signer", "Memo")));
        assert!(!array_elements_ok(&batch("SignerEntry", "Memo")));
        assert!(!array_elements_ok(&batch("Signer", "Signer")));
        assert!(!array_elements_ok(&json!({"CounterpartySignature": {"Signers": [{"Memo": {}}]}})));
        // Not STArrays: a path set, a Vector256, keys that are no field.
        assert!(array_elements_ok(&json!({
            "Paths": [[{"currency": "USD"}]], "NFTokenOffers": ["00"],
            "metaData": {"AffectedNodes": [{"Memo": {"Memos": [{"Signer": {}}]}}]},
        })));
    }

    // ---- the hook ----

    struct Fixed(TxResult);
    impl Transactor for Fixed {
        fn preflight(&self, _tx: &TxFields) -> TxResult {
            self.0
        }
        fn preclaim(&self, _tx: &TxFields, _sb: &Sandbox) -> TxResult {
            TxResult::Success
        }
        fn do_apply(&self, _tx: &TxFields, _sb: &mut Sandbox) -> TxResult {
            TxResult::Success
        }
    }

    fn rules(fix: bool) -> LedgerState {
        let mut st = LedgerState::new_unverified(LedgerHeader {
            sequence: 100,
            total_coins: 100_000_000_000_000_000,
            parent_hash: Hash256([0; 32]),
            transaction_hash: Hash256([0; 32]),
            account_hash: Hash256([0; 32]),
            parent_close_time: 0,
            close_time: 10,
            close_time_resolution: 10,
            close_flags: 0,
        });
        let ids: Vec<&str> = if fix { vec![FIX_CLEANUP_3_5_0] } else { vec![] };
        let am = json!({"LedgerEntryType": "Amendments", "Flags": 0, "Amendments": ids});
        st.state_map.insert(keylet::amendments_key(), serde_json::to_vec(&am).unwrap()).unwrap();
        st
    }

    fn tx(fields: Value) -> TxFields {
        TxFields {
            account: [1; 20],
            tx_type: "AccountSet".into(),
            fee: 12,
            sequence: 1,
            ticket_seq: None,
            last_ledger_seq: None,
            fields,
            inner_batch: false,
        }
    }

    #[test]
    fn the_hook_is_the_transactors_own_preflight_without_the_amendment() {
        let weak = hex33(&ED25519_SMALL_ORDER_POINTS[0]);
        let bad = tx(json!({"SigningPubKey": weak, "Memos": [{"Signer": {}}]}));
        let off = rules(false);
        for own in [TxResult::Success, TxResult::Malformed, TxResult::Disabled] {
            assert_eq!(run_preflight(&Fixed(own), &bad, &Sandbox::new(&off)), own);
        }
    }

    /// rippled's order: the type's amendment gate and flag mask, then preflight1's signing keys,
    /// then its array elements, then the type's own preflight.
    #[test]
    fn the_hook_runs_preflight1s_checks_in_rippleds_order() {
        let on = rules(true);
        let sb = Sandbox::new(&on);
        let weak = hex33(&ED25519_SMALL_ORDER_POINTS[3]);
        let weak_key = tx(json!({"SigningPubKey": weak}));
        let weak_signer = tx(json!({"SigningPubKey": "", "Signers": [{"Signer": {"Account": "00", "SigningPubKey": weak, "TxnSignature": "00"}}]}));
        let bad_array = tx(json!({"SigningPubKey": GOOD_ED, "Memos": [{"Signer": {}}]}));
        let both = tx(json!({"SigningPubKey": weak, "Memos": [{"Signer": {}}]}));
        let clean = tx(json!({"SigningPubKey": GOOD_ED, "Memos": [{"Memo": {}}]}));

        assert_eq!(run_preflight(&Fixed(TxResult::Success), &weak_key, &sb), TxResult::BadSignature);
        assert_eq!(run_preflight(&Fixed(TxResult::Success), &weak_signer, &sb), TxResult::BadSignature);
        assert_eq!(run_preflight(&Fixed(TxResult::Success), &bad_array, &sb), TxResult::Malformed);
        // Signing keys come before array elements (Transactor.cpp:323 vs :348).
        assert_eq!(run_preflight(&Fixed(TxResult::Success), &both, &sb), TxResult::BadSignature);
        // The head wins over preflight1's checks.
        for head in [TxResult::Disabled, TxResult::InvalidFlag] {
            assert_eq!(run_preflight(&Fixed(head), &both, &sb), head);
            assert_eq!(run_preflight(&Fixed(head), &bad_array, &sb), head);
        }
        // preflight1's checks win over the type's own preflight.
        for body in [TxResult::Malformed, TxResult::BadAmount, TxResult::BadSigner, TxResult::InvalidTx] {
            assert_eq!(run_preflight(&Fixed(body), &weak_key, &sb), TxResult::BadSignature, "{body:?}");
            assert_eq!(run_preflight(&Fixed(body), &bad_array, &sb), TxResult::Malformed, "{body:?}");
        }
        // A clean transaction gets its own result.
        for own in [TxResult::Success, TxResult::BadAmount, TxResult::Disabled] {
            assert_eq!(run_preflight(&Fixed(own), &clean, &sb), own);
        }
        // The transaction itself is not an inner signature object: an empty key beside Signers is
        // ordinary multi-signing.
        let multisig = tx(json!({"SigningPubKey": "", "Signers": [{"Signer": {"Account": "00", "SigningPubKey": GOOD_SECP, "TxnSignature": "00"}}]}));
        assert_eq!(run_preflight(&Fixed(TxResult::Success), &multisig, &sb), TxResult::Success);
    }
}
