//! The part of xrpld's ingress and `preflight` that decides whether a transaction is refused, read from its bytes:
//! what xrpld refuses when it builds the transaction (a subset of the template), `checkValidity`'s first rule (an inner
//! `Batch` transaction alone) and its local checks (`passesLocalChecks`), then `preflight` in `invokePreflight`'s order
//! (`Transactor.h:687-714`): the type's amendment, `checkExtraFeatures`, `preflight1` (with `preflight0`), the type's
//! own `preflight`, and `preflightSigValidated`.
//!
//! Citations are `file:line` in XRPLF `xrplf/alphanet-uov-falcon` @8b755aec22 ("AUF"); rippled 3.5.0 has the same rules
//! for every classic check here (`Transactor.cpp`, `apply.cpp`, `STTx.cpp`, `Batch.cpp`, `PaymentChannelClaim.cpp`
//! compared: the differences are the post-quantum gates and Batch's `SetManifest` rule).
//!
//! **What is not run** (each refusal it would add is left to xrpld, so the mempool may call such a transaction `Valid`
//! where xrpld refuses it; it never refuses one xrpld accepts): the full SOTemplate of each type (required and allowed
//! fields; only the role-signature fields' placement is checked here); the per-type `preflight` of every type but
//! `PaymentChannelClaim`, `Batch`, `SetRegularKey` (and, with `pq`, `PQKeySet`, `SetManifest`, and on AlphaNet's
//! profile the confidential and ballot types, the Firewall's own and `DelegateSet`); the flag masks of the types that
//! define their own (all but `Batch` and `PaymentChannelClaim`, and with `pq` on AlphaNet's profile `BallotCreate` and
//! `FirewallLimitSet`; every other type gets the universal mask); `preflightUniversal` (`fixCleanup3_2_0`'s amount
//! check); whether a `Delegate` may stand on the type (but on AlphaNet's profile); the MPT-amount local check; the
//! `Sponsor` fields (the engine's codec cannot decode them, so such a transaction never gets here).

use super::context::{amendment_enabled, network_id};
use super::sign::{TT_BATCH, TT_LOAN_SET};
use super::stobject::{account20, be_u16, be_u32, get, inner, is_native, xrp_drops, Field};
use super::ter;

/// A refusal: final (`Invalid`) or for now (`Held`, the `tel` and `ter` codes).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    Invalid(String),
    Held(String),
}

fn invalid(token: &str) -> Refusal {
    Refusal::Invalid(ter::reason(token))
}

fn invalid_because(token: &str, detail: &str) -> Refusal {
    Refusal::Invalid(ter::reason_with(token, detail))
}

pub(crate) const TF_FULLY_CANONICAL_SIG: u32 = 0x8000_0000;
pub(crate) const TF_INNER_BATCH_TXN: u32 = 0x4000_0000;
/// `tfUniversalMask = ~(tfFullyCanonicalSig | tfInnerBatchTxn)` (`TxFlags.h:43-46`).
const TF_UNIVERSAL_MASK: u32 = !(TF_FULLY_CANONICAL_SIG | TF_INNER_BATCH_TXN);
// Batch (`TxFlags.h:197-202`): exactly one mode; the outer Batch may not carry tfInnerBatchTxn.
const TF_ALL_OR_NOTHING: u32 = 0x0001_0000;
const TF_ONLY_ONE: u32 = 0x0002_0000;
const TF_UNTIL_FAILURE: u32 = 0x0004_0000;
const TF_INDEPENDENT: u32 = 0x0008_0000;
const TF_BATCH_MASK: u32 = !(TF_FULLY_CANONICAL_SIG | TF_INNER_BATCH_TXN | 0x000F_0000) | TF_INNER_BATCH_TXN;
// PaymentChannelClaim (`TxFlags.h:125-128`).
const TF_RENEW: u32 = 0x0001_0000;
const TF_CLOSE: u32 = 0x0002_0000;
const TF_PAYCHAN_CLAIM_MASK: u32 = !(TF_FULLY_CANONICAL_SIG | TF_INNER_BATCH_TXN | TF_RENEW | TF_CLOSE);

const TT_SET_REGULAR_KEY: u16 = 5;
const TT_PAYCHAN_CLAIM: u16 = 15;

pub(crate) fn flags(top: &[Field<'_>]) -> u32 {
    get(top, 2, 2).and_then(|f| be_u32(f.value)).unwrap_or(0)
}

pub(crate) fn tx_type(top: &[Field<'_>]) -> Option<u16> {
    get(top, 1, 2).and_then(|f| be_u16(f.value))
}

// ---- the transaction types: their amendment, and which define their own flag mask ---------------------------------

/// What the type's amendment is (`transactions.macro`, `.amendment`), per branch: `Ok(None)` for a type no amendment
/// gates, `Err(())` for a type number the branch does not have (xrpld cannot build it: "Invalid transaction type",
/// `STTx.cpp:57-69`). Classic types are the same in rippled 3.5.0, `xrplf/quantum` and AUF except AMM (35-40), whose
/// `featureAMM` 3.5.0 still names and the two post-quantum branches retired, and XChainBridge (41-48), which only 3.5.0
/// has (and does not enable on mainnet). The post-quantum types are the profile's ([`crate::pq::Numbers`]).
pub(crate) fn type_feature(tt: u16) -> Result<Option<&'static str>, ()> {
    #[cfg(feature = "pq")]
    {
        let n = crate::pq::numbers();
        if tt == n.pq_key_set {
            return Ok(Some(match crate::pq::profile() {
                crate::pq::Profile::Quantum => "Quantum",
                crate::pq::Profile::AlphaNet => "QuantumUOV",
            }));
        }
        if tt == n.set_manifest {
            return Ok(Some("OnChainManifests"));
        }
        // xrpld 5f17c29 `transactions.macro:1391-1395`: PasskeyListSet, 201, under Passkey (AlphaNet's profile).
        if tt == super::passkey::TT_PASSKEY_LIST_SET && super::passkey::applies() {
            return Ok(Some("Passkey"));
        }
        // xrpld 5f17c29 `transactions.macro:1555-1604`: the ballot types, 214-217, under ConfidentialVoting (AlphaNet's
        // profile; `docs/post-quantum/ballots-2026-12-17.md`).
        if super::confidential::is_ballot(tt) && super::confidential::applies() {
            return Ok(Some("ConfidentialVoting"));
        }
        // AlphaNet `c755b98` (`docs/post-quantum/key-moves-2026-12-21.md`): QuantumRecover 198 under QuantumSunset,
        // PaymentChannelRotate 199 under its own, ConfidentialMPTMigrate 254 under ConfidentialMPTMigration.
        if let Some(feature) = super::key_moves::type_feature(tt) {
            return Ok(Some(feature));
        }
        if tt == super::confidential::TT_MIGRATE && super::confidential::applies() {
            return Ok(Some("ConfidentialMPTMigration"));
        }
        // The rest of AlphaNet's own types (`alphanet_types.rs`), whose rules the engine does not have.
        if let Some(feature) = super::alphanet_types::type_feature(tt) {
            return Ok(Some(feature));
        }
    }
    let post_quantum_branch = cfg!(feature = "pq");
    Ok(match tt {
        0..=5 | 7 | 8 | 10 | 12..=21 | 25..=30 | 100..=102 => None,
        31 => Some("AMMClawback"),
        35..=40 => (!post_quantum_branch).then_some("AMM"),
        41..=48 if !post_quantum_branch => Some("XChainBridge"),
        49 | 50 => Some("DID"),
        51 | 52 => Some("PriceOracle"),
        53 => Some("fixNFTokenPageLinks"),
        54..=57 => Some("MPTokensV1"),
        58..=60 => Some("Credentials"),
        61 => Some("DynamicNFT"),
        62 | 63 => Some("PermissionedDomains"),
        64 => Some("PermissionDelegationV1_1"),
        65..=70 => Some("SingleAssetVault"),
        71 => Some("BatchV1_1"),
        74..=78 | 80..=82 | 84 => Some("LendingProtocol"),
        85..=89 => Some("ConfidentialTransfer"),
        90 | 91 => Some("Sponsor"),
        92 | 93 => Some("ConfidentialMPTKeyRotation"),
        94 | 95 => Some("Cosign"),
        _ => return Err(()),
    })
}

/// Whether the type takes the universal flag mask: its transactor does not define `getFlagsMask` (in AUF and in
/// `xrplf/quantum` alike, the 26 that do are listed here by number). Of those 26, only Batch and PaymentChannelClaim
/// are checked; the others are not checked at all.
pub(crate) fn universal_mask(tt: u16) -> bool {
    !matches!(
        tt,
        0 | 3 | 7 | 12 | 15 | 20 | 25 | 27 | 31 | 36 | 37 | 54 | 56 | 57 | 58 | 59 | 60 | 65 | 71 | 74 | 80 | 82 | 84 | 90 | 91 | 93
    )
}

// ---- deserialization and checkValidity ---------------------------------------------------------------------------

/// The part of the transaction template xrpld enforces when it builds the transaction (`STObject::applyTemplate`,
/// `STTx.cpp:71-94`) that the signature checks depend on: `CounterpartySignature` belongs to `LoanSet` only (3.5.0), and
/// `RawTransactions` and `BatchSigners` to `Batch` only (`transactions.macro:773-774`, `:869`); a `Batch` has
/// `RawTransactions`, at most 8 of them, none itself a `Batch` (`buildBatchTxns`, `STTx.cpp:839-877`). xrpld throws:
/// "invalidTransaction" at submit. With `pq`, on AlphaNet's profile, also where a `PasskeySignature` may stand and
/// what it holds, and a `PasskeyListSet`'s `Passkeys` ([`super::passkey::structure`]), and the confidential types'
/// templates ([`super::confidential::structure`]).
pub(crate) fn structure(top: &[Field<'_>], tt: u16) -> Result<(), String> {
    #[cfg(feature = "pq")]
    super::passkey::structure(top, tt)?;
    // With `pq`, on AlphaNet's profile: `ConfidentialAdds` belongs to no transaction, and the confidential types'
    // templates (xrpld 5f17c29, `confidential::structure`).
    #[cfg(feature = "pq")]
    super::confidential::structure(top, tt)?;
    // On AlphaNet's profile eight types more take it, two of which require it (`alphanet_types.rs`).
    #[cfg(feature = "pq")]
    super::alphanet_types::structure(top, tt)?;
    #[cfg(feature = "pq")]
    let takes_one = super::alphanet_types::takes_counterparty(tt);
    #[cfg(not(feature = "pq"))]
    let takes_one = tt == TT_LOAN_SET;
    if get(top, 14, 37).is_some() && !takes_one {
        return Err("invalidTransaction: CounterpartySignature is not a field of this transaction type".into());
    }
    if tt != TT_BATCH {
        if get(top, 15, 30).is_some() || get(top, 15, 31).is_some() {
            return Err("invalidTransaction: RawTransactions and BatchSigners belong to a Batch".into());
        }
        return Ok(());
    }
    let raw = get(top, 15, 30).ok_or("invalidTransaction: a Batch has RawTransactions")?;
    let members = inner(raw).ok_or("invalidTransaction: unreadable RawTransactions")?;
    if members.len() > 8 {
        return Err("Batch has too many inner transactions.".into());
    }
    for m in &members {
        let f = inner(m).ok_or("invalidTransaction: unreadable inner transaction")?;
        if tx_type(&f) == Some(TT_BATCH) {
            return Err("Batch inner transaction cannot be a Batch.".into());
        }
        if tx_type(&f).is_none() || get(&f, 8, 1).is_none() {
            return Err("invalidTransaction: an inner transaction without TransactionType or Account".into());
        }
    }
    Ok(())
}

/// `checkValidity`'s first rule (`apply.cpp:127-135`, the same in 3.5.0): an inner `Batch` transaction is never valid
/// on its own; xrpld marks it bad, whatever the amendments.
pub(crate) const INNER_ALONE: &str = "Batch inner transactions are never considered validly signed.";

pub(crate) fn is_inner_batch_txn(top: &[Field<'_>]) -> bool {
    flags(top) & TF_INNER_BATCH_TXN != 0
}

/// The characters RFC 3986 allows in a URL, which MemoType and MemoFormat may hold (`isMemoOkay`, `STTx.cpp:985-997`).
fn url_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || b"-._~:/?#[]@!$&'()*+,;=%".contains(&c)
}

/// `passesLocalChecks` (`STTx.cpp:1092-1120`): the memos (at most 1,024 bytes serialized, only Memo objects of only
/// MemoType, MemoData and MemoFormat, the type and format URL characters), no empty account field, no pseudo
/// transaction, and a Batch's inner transactions the same. Not checked: an MPT amount in a field that takes none.
/// xrpld answers "fails local checks" and marks the transaction bad (`apply.cpp:240-246`).
pub(crate) fn local_checks(top: &[Field<'_>]) -> Result<(), String> {
    if let Some(memos) = get(top, 15, 9) {
        // `memos.add(s)`: each member with its header and end marker, without the array's own header and end.
        if memos.value.len() > 1024 {
            return Err("The memo exceeds the maximum allowed size.".into());
        }
        for memo in inner(memos).unwrap_or_default() {
            if (memo.t, memo.f) != (14, 10) {
                return Err("A memo array may contain only Memo objects.".into());
            }
            for e in inner(&memo).unwrap_or_default() {
                if e.t != 7 || !(12..=14).contains(&e.f) {
                    return Err("A memo may contain only MemoType, MemoData or MemoFormat fields.".into());
                }
                if e.f != 13 && !e.value.iter().all(|c| url_char(*c)) {
                    return Err(
                        "The MemoType and MemoFormat fields may only contain characters that are allowed in URLs under RFC 3986."
                            .into(),
                    );
                }
            }
        }
    }
    if top.iter().any(|f| f.t == 8 && f.value.is_empty()) {
        return Err("An account field is invalid.".into());
    }
    if matches!(tx_type(top), Some(100..=102)) {
        return Err("Cannot submit pseudo transactions.".into());
    }
    // With `pq`, on AlphaNet's profile, for its own types: an MPT in a field that takes none (`invalidMPTAmountInTx`).
    #[cfg(feature = "pq")]
    if super::own_rules::mpt_where_none_may_be(top) {
        return Err("Amount can not be MPT.".into());
    }
    if tx_type(top) == Some(TT_BATCH) {
        if let Some(raw) = get(top, 15, 30) {
            for m in inner(raw).unwrap_or_default() {
                local_checks(&inner(&m).unwrap_or_default())?;
            }
        }
    }
    Ok(())
}

// ---- preflight ---------------------------------------------------------------------------------------------------

/// `invokePreflight<T>` (`Transactor.h:687-714`) for a transaction of type `tt` (an inner Batch transaction when
/// `inner`), up to and including `preflightSigValidated`, for the checks this module has. The type's own preflight for
/// `PQKeySet` and `SetManifest` is `pq_tx`'s; `type_preflight` lets it hook in.
pub(crate) fn preflight(
    top: &[Field<'_>],
    tt: u16,
    inner: bool,
    type_preflight: &dyn Fn(&[Field<'_>], u16) -> Result<(), Refusal>,
) -> Result<(), Refusal> {
    // The type's amendment (`.amendment` in transactions.macro, through Permission::getTxFeature).
    match type_feature(tt) {
        Err(()) => return Err(Refusal::Invalid(format!("invalidTransaction: Invalid transaction type {tt}"))),
        Ok(Some(feature)) if amendment_enabled(feature) == Some(false) => return Err(invalid("temDISABLED")),
        Ok(_) => {}
    }
    // checkExtraFeatures: PaymentChannelClaim's CredentialIDs need Credentials (`PaymentChannelClaim.cpp:30-34`).
    if tt == TT_PAYCHAN_CLAIM && get(top, 19, 5).is_some() && amendment_enabled("Credentials") == Some(false) {
        return Err(invalid("temDISABLED"));
    }
    // With `pq`, on AlphaNet's profile: the confidential types' own (xrpld 5f17c29; `confidential::extra_features`).
    #[cfg(feature = "pq")]
    super::confidential::extra_features(top, tt)?;
    #[cfg(feature = "pq")]
    super::alphanet_types::extra_features(top, tt)?;
    preflight1(top, tt, inner)?;
    #[cfg(feature = "pq")]
    super::alphanet_types::preflight(top, tt)?;
    match tt {
        TT_PAYCHAN_CLAIM => paychan_claim(top)?,
        TT_BATCH => batch(top, type_preflight)?,
        TT_LOAN_SET => {
            // `LoanSet.cpp:164-169`: the CounterpartySignature's key (`preflightCheckSigningKey`), with `pq` its
            // Passkey gates. (The temBAD_SIGNER checks before it, `:139-162`, are not run here.)
            #[cfg(feature = "pq")]
            if let Some(c) = get(top, 14, 37).and_then(super::stobject::inner) {
                super::passkey::check_passkey(&c)?;
            }
            type_preflight(top, tt)?
        }
        TT_SET_REGULAR_KEY => {
            // `SetRegularKey.cpp:37-47`.
            if get(top, 8, 8).is_some() && get(top, 8, 8).map(|f| f.value) == get(top, 8, 1).map(|f| f.value) {
                return Err(invalid("temBAD_REGKEY"));
            }
        }
        _ => {
            // With `pq`, on AlphaNet's profile: the confidential types' preflight, with and without the lattice rules
            // (xrpld 5f17c29; `confidential::preflight`, `docs/post-quantum/lether-l2-2026-12-14.md` §3); AlphaNet
            // `c755b98`'s key moves (`key_moves::preflight`).
            #[cfg(feature = "pq")]
            super::confidential::preflight(top, tt)?;
            #[cfg(feature = "pq")]
            super::key_moves::preflight(top, tt)?;
            // With `pq`: an escrow's condition and fulfillment (`escrow_key.rs`).
            #[cfg(feature = "pq")]
            super::escrow_key::preflight(top, tt)?;
            type_preflight(top, tt)?
        }
    }
    key_fields(top, tt)?;
    // preflight2: the signature (checked already at ingress; never for an inner transaction). Then
    // preflightSigValidated.
    if tt == TT_BATCH {
        batch_signers_match(top)?;
    }
    Ok(())
}

/// `preflight1` with `preflight0` (`Transactor.cpp:68-117`, `:235-300`).
fn preflight1(top: &[Field<'_>], tt: u16, inner: bool) -> Result<(), Refusal> {
    // Delegate (`:237-254`): PermissionDelegationV1_1, not the account itself, and with `pq` on AlphaNet's profile only on
    // a type that may be delegated, or a part of it (`authority/delegate.rs`).
    if let Some(d) = get(top, 8, 12) {
        if amendment_enabled("PermissionDelegationV1_1") == Some(false) {
            return Err(invalid("temDISABLED"));
        }
        if Some(d.value) == get(top, 8, 1).map(|f| f.value) {
            return Err(invalid("temBAD_SIGNER"));
        }
        #[cfg(feature = "pq")]
        if super::alphanet_types::applies() && !super::authority::delegate::may_stand_on(tt) {
            return Err(invalid("temINVALID"));
        }
    }
    // preflight0: the NetworkID rule for this node's network (`:77-99`), then the flags.
    let node = network_id();
    let tx_network = get(top, 2, 1).and_then(|f| be_u32(f.value));
    if node <= 1024 {
        if tx_network.is_some() {
            return Err(Refusal::Held(ter::reason("telNETWORK_ID_MAKES_TX_NON_CANONICAL")));
        }
    } else {
        match tx_network {
            None => return Err(Refusal::Held(ter::reason("telREQUIRES_NETWORK_ID"))),
            Some(n) if n != node => return Err(Refusal::Held(ter::reason("telWRONG_NETWORK"))),
            Some(_) => {}
        }
    }
    let fl = flags(top);
    let mask = match tt {
        TT_BATCH => Some(TF_BATCH_MASK),
        TT_PAYCHAN_CLAIM => Some(TF_PAYCHAN_CLAIM_MASK),
        // With `pq`, on AlphaNet's profile: BallotCreate's own (`V/BallotCreate.cpp:51-54`); the other ballot types take
        // the universal mask.
        #[cfg(feature = "pq")]
        super::confidential::TT_BALLOT_CREATE if super::confidential::applies() => Some(super::confidential::TF_BALLOT_CREATE_MASK),
        #[cfg(feature = "pq")]
        _ if super::alphanet_types::own_flags(tt).is_some() => {
            super::alphanet_types::own_flags(tt).map(|own| TF_UNIVERSAL_MASK & !own)
        }
        _ if universal_mask(tt) => Some(TF_UNIVERSAL_MASK),
        _ => None,
    };
    if mask.is_some_and(|m| fl & m != 0) {
        return Err(invalid("temINVALID_FLAG"));
    }
    // The account, the fee.
    if get(top, 8, 1).is_some_and(|f| f.value.iter().all(|b| *b == 0)) {
        return Err(invalid("temBAD_SRC_ACCOUNT"));
    }
    match get(top, 6, 8) {
        // Not XRP, negative, or above 100 billion XRP (`isLegalAmount`).
        Some(f) if !is_native(f.value) || xrp_drops(f.value).map_or(true, |d| d > 100_000_000_000_000_000) => {
            return Err(invalid("temBAD_FEE"));
        }
        _ => {}
    }
    // With `pq`, on AlphaNet's profile: the Passkey gates of the transaction's own signature and of its
    // SponsorSignature (xrpld 5f17c29 `Transactor.cpp:367-375`, `preflightCheckSigningKey` and
    // `preflightCheckPasskey`).
    #[cfg(feature = "pq")]
    {
        super::passkey::check_passkey(top)?;
        if let Some(sponsor) = get(top, 14, 38).and_then(super::stobject::inner) {
            super::passkey::check_passkey(&sponsor)?;
        }
        // AlphaNet `c755b98`: QuantumSunset's tefKEY_RETIRED, over every signing object (`key_moves::preflight1`).
        super::key_moves::preflight1(top)?;
    }
    // A Ticket and AccountTxnID together (`:283-284`).
    let seq = get(top, 2, 4).and_then(|f| be_u32(f.value)).unwrap_or(0);
    if seq == 0 && get(top, 2, 41).is_some() && get(top, 5, 9).is_some() {
        return Err(invalid("temINVALID"));
    }
    // The inner flag: only with BatchV1_1, and exactly on an inner transaction (`:286-294`).
    if fl & TF_INNER_BATCH_TXN != 0 && amendment_enabled("BatchV1_1") == Some(false) {
        return Err(invalid("temINVALID_FLAG"));
    }
    if (fl & TF_INNER_BATCH_TXN != 0) != inner {
        return Err(invalid("temINVALID_INNER_BATCH"));
    }
    Ok(())
}

/// The key types a channel claim may name (`enabledPublicKeyType`, `PublicKey.cpp:300-308`): secp256k1 and Ed25519;
/// with `pq`, an ML-DSA-44 key under Quantum and a Falcon-512 key under QuantumFalcon (never UOV), and on AlphaNet's
/// profile P-256 under Passkey. Verified over the raw data (`verify`; secp256k1 over its SHA-512Half, P-256 over its
/// SHA-256 as strict low-S DER).
pub(crate) fn claim_key_verifies(key: &[u8], data: &[u8], sig: &[u8]) -> Option<bool> {
    if key.len() == 33 && matches!(key[0], 0x02 | 0x03 | 0xED) {
        return Some(super::sign::verify_classic(key, data, sig) == super::sign::KeyCheck::Good);
    }
    #[cfg(feature = "pq")]
    {
        if crate::pq::is_falcon_key(key) {
            return crate::pq::quantum_falcon_enabled().then(|| crate::pq::falcon_verify(key, data, sig));
        }
        if crate::pq::is_dilithium_key(key) {
            return crate::pq::quantum_enabled().then(|| crate::pq::verify(key, data, sig));
        }
        // xrpld 5f17c29 (PaymentChannelClaim.cpp:102-109): ML-DSA-65, SLH-DSA and SHRINCS keys under their own
        // amendments (else temMALFORMED), `verify` over `CLM\0` ‖ channel ‖ amount: SHRINCS over its SHA-512Half.
        if let Some(algo) = crate::pq::Algo::of(key) {
            return algo.enabled().then(|| crate::pq::algo_verify(key, data, sig) == Some(true));
        }
        // xrpld 5f17c29 `verify`, `PublicKey.cpp:594-606`.
        if super::passkey::is_p256_key(key) {
            return Some(super::passkey::verify_p256(key, data, sig));
        }
    }
    let _ = (data, sig);
    None
}

const TT_ACCOUNT_SET: u16 = 3;
const TT_PAYCHAN_CREATE: u16 = 13;

/// The engine's reason when a channel's `PublicKey` is of a type the rules do not enable.
pub const CHANNEL_KEY_NOT_ENABLED: &str = "the channel's PublicKey is of a key type these rules do not enable";
/// The engine's reason when a `MessageKey` is of a type the rules do not enable.
pub const MESSAGE_KEY_NOT_ENABLED: &str = "the MessageKey is of a key type these rules do not enable";

/// Whether the rules enable `key`'s type, as xrpld's `enabledPublicKeyType(key, rules)` decides it (open question Q4,
/// `docs/post-quantum/three-algorithms-2026-12-14.md` §10). xrpld 5f17c29 (`PublicKey.cpp:279-336`): secp256k1 (33
/// bytes, `02`/`03`) and Ed25519 (33 bytes, `ED`) always; ML-DSA-44 (1312 bytes) under Quantum; Falcon-512 (897 bytes,
/// `09`) under QuantumFalcon; SHRINCS (49 bytes, `F7`), SLH-DSA (33 bytes, `F5`) and ML-DSA-65 (1952 bytes) under their
/// own amendments; P-256 (65 bytes, `F6`) under Passkey; a UOV reference never (the function returns nullopt for
/// `KeyType::UOV` under every rule set), a UOV key form never (`publicKeyType` has no case for it), anything else
/// never. `xrplf/quantum` @683bd971f0, the quantum profile, holds the same fields to `publicKeyType(key, rules)`,
/// whose algorithm table has three rows (`key_algorithms.macro:35-68`, `PublicKey.cpp:201-207`,
/// `KeyAlgorithm.cpp:45-52`): secp256k1, Ed25519, ML-DSA-44 under Quantum. Without feature `pq`, mainline xrpld's
/// rule (`develop` b099b259f, `PublicKey.cpp:208-219`): secp256k1 and Ed25519 only; mainline has no Passkey. Passkey
/// follows the mempool's rule for any amendment: unknown rules refuse nothing.
pub(crate) fn key_type_enabled(key: &[u8]) -> bool {
    if key.len() == 33 && matches!(key[0], 0x02 | 0x03 | 0xED) {
        return true;
    }
    #[cfg(feature = "pq")]
    {
        use crate::pq;
        if pq::profile() == pq::Profile::Quantum {
            return pq::is_dilithium_key(key) && pq::quantum_enabled();
        }
        if pq::is_dilithium_key(key) {
            return pq::quantum_enabled();
        }
        if pq::is_falcon_key(key) {
            return pq::quantum_falcon_enabled();
        }
        if let Some(algo) = pq::Algo::of(key) {
            return algo.enabled();
        }
        if super::passkey::is_p256_key(key) {
            return amendment_enabled("Passkey") != Some(false);
        }
    }
    false
}

/// The two transaction fields besides a claim's `PublicKey` that xrpld holds to `enabledPublicKeyType` (5f17c29): a
/// `PaymentChannelCreate`'s `PublicKey` (`temMALFORMED`, `PaymentChannelCreate.cpp:96-97`) and a non-empty
/// `AccountSet` `MessageKey` (`telBAD_PUBLIC_KEY`, `AccountSet.cpp:143-150`; an empty one clears the key and is not
/// read). Until 2026-12-14 the engine checked only the three algorithms of 5f17c29 here (with feature `pq`), so it
/// took, for example, a Falcon-512 channel key before QuantumFalcon, which xrpld refuses. An inner Batch transaction
/// runs it too, with its preflight.
fn key_fields(top: &[Field<'_>], tt: u16) -> Result<(), Refusal> {
    if tt == TT_PAYCHAN_CREATE && get(top, 7, 1).is_some_and(|f| !key_type_enabled(f.value)) {
        return Err(invalid_because("temMALFORMED", CHANNEL_KEY_NOT_ENABLED));
    }
    if tt == TT_ACCOUNT_SET && get(top, 7, 2).is_some_and(|f| !f.value.is_empty() && !key_type_enabled(f.value)) {
        // A `tel` code: local, not final (the amendment may come), so held, as `ter.rs` maps every `tel`.
        return Err(Refusal::Held(ter::reason_with("telBAD_PUBLIC_KEY", MESSAGE_KEY_NOT_ENABLED)));
    }
    Ok(())
}

/// `PaymentChannelClaim::preflight` (`PaymentChannelClaim.cpp:42-89`).
fn paychan_claim(top: &[Field<'_>]) -> Result<(), Refusal> {
    let channel = get(top, 5, 22).map(|f| f.value);
    if amendment_enabled("fixCleanup3_2_0") == Some(true) && channel.is_some_and(|c| c.iter().all(|b| *b == 0)) {
        return Err(invalid("temMALFORMED"));
    }
    // A positive XRP amount, or temBAD_AMOUNT.
    let positive = |f: &Field<'_>| xrp_drops(f.value).filter(|d| *d > 0);
    let bal = match get(top, 6, 2) {
        Some(f) => Some(positive(f).ok_or_else(|| invalid("temBAD_AMOUNT"))?),
        None => None,
    };
    let amt = match get(top, 6, 1) {
        Some(f) => Some(positive(f).ok_or_else(|| invalid("temBAD_AMOUNT"))?),
        None => None,
    };
    if let (Some(b), Some(a)) = (bal, amt) {
        if b > a {
            return Err(invalid("temBAD_AMOUNT"));
        }
    }
    if flags(top) & TF_CLOSE != 0 && flags(top) & TF_RENEW != 0 {
        return Err(invalid("temMALFORMED"));
    }
    if let Some(sig) = get(top, 7, 6) {
        let (Some(pk), Some(req)) = (get(top, 7, 1), bal) else { return Err(invalid("temMALFORMED")) };
        let auth = amt.unwrap_or(req);
        if req > auth {
            return Err(invalid("temBAD_AMOUNT"));
        }
        // `serializePayChanAuthorization`: `CLM\0` ‖ channel ‖ the authorized drops (UInt64).
        let mut msg = b"CLM\0".to_vec();
        msg.extend_from_slice(channel.unwrap_or(&[0; 32]));
        msg.extend_from_slice(&auth.to_be_bytes());
        // `PaymentChannelClaim.cpp:102-103`: the key's type first, then the signature.
        if !key_type_enabled(pk.value) {
            return Err(invalid("temMALFORMED"));
        }
        // Every type the rules enable is verified (P-256 since 2026-12-14, `docs/post-quantum/passkey-2026-12-14.md`).
        if claim_key_verifies(pk.value, &msg, sig.value) != Some(true) {
            return Err(invalid_because("temBAD_SIGNATURE", "the claim signature does not verify"));
        }
    }
    // credentials::checkFields (`CredentialHelpers.cpp:132-165`): 1 to 8 IDs, none zero (fixCleanup3_4_0), no repeat.
    if let Some(c) = get(top, 19, 5) {
        let ids: Vec<&[u8]> = c.value.chunks(32).collect();
        let zero = amendment_enabled("fixCleanup3_4_0") == Some(true) && ids.iter().any(|i| i.iter().all(|b| *b == 0));
        let repeat = ids.iter().enumerate().any(|(i, a)| ids[..i].contains(a));
        if ids.is_empty() || ids.len() > 8 || c.value.len() % 32 != 0 || zero || repeat {
            return Err(invalid("temMALFORMED"));
        }
    }
    Ok(())
}

/// The types of a vault's manager, which a Batch never holds (`kManagedVaultTxTypes`).
#[cfg(feature = "pq")]
fn a_vault_managers(tt: u16) -> bool {
    matches!(tt, 244..=249)
}

/// The inner types a Batch may not hold before LendingProtocolV1_2 (`kDisabledTxTypes`, `Batch.h:66-82`): the vault
/// and lending types.
fn disabled_inner(tt: u16) -> bool {
    matches!(tt, 65..=70 | 74..=78 | 80..=82 | 84)
}

/// `Batch::preflight` (`Batch.cpp:225-447`).
fn batch(top: &[Field<'_>], type_preflight: &dyn Fn(&[Field<'_>], u16) -> Result<(), Refusal>) -> Result<(), Refusal> {
    let fl = flags(top);
    if (fl & (TF_ALL_OR_NOTHING | TF_ONLY_ONE | TF_UNTIL_FAILURE | TF_INDEPENDENT)).count_ones() != 1 {
        return Err(invalid("temINVALID_FLAG"));
    }
    let raw = get(top, 15, 30).and_then(inner).unwrap_or_default();
    if raw.len() <= 1 {
        return Err(invalid("temARRAY_EMPTY"));
    }
    if get(top, 15, 31).and_then(inner).is_some_and(|s| s.len() > 24) {
        return Err(invalid("temARRAY_TOO_LARGE"));
    }
    // With `pq`, on AlphaNet's profile: each BatchSigner's Passkey gates (xrpld 5f17c29 `Batch.cpp:270-277`).
    #[cfg(feature = "pq")]
    for signer in get(top, 15, 31).and_then(inner).unwrap_or_default() {
        super::passkey::check_passkey(&inner(&signer).unwrap_or_default())?;
    }
    // An inner transaction's signature fields (`:282-310`).
    let signature_fields = |sig: &[Field<'_>]| -> Result<(), Refusal> {
        if get(sig, 7, 4).is_some() {
            return Err(invalid("temBAD_SIGNATURE"));
        }
        if get(sig, 15, 3).is_some() {
            return Err(invalid("temBAD_SIGNER"));
        }
        if get(sig, 7, 3).is_some_and(|k| !k.value.is_empty()) {
            return Err(invalid("temBAD_REGKEY"));
        }
        Ok(())
    };
    let ids = super::sign::inner_ids(top).unwrap_or_default();
    let mut seen_ids: Vec<[u8; 32]> = Vec::new();
    let mut seen_seq: Vec<([u8; 20], u32)> = Vec::new();
    for (m, id) in raw.iter().zip(ids.iter()) {
        if amendment_enabled("fixBatchV1_2") == Some(true) && (m.t, m.f) != (14, 34) {
            return Err(invalid("temMALFORMED"));
        }
        if seen_ids.contains(id) {
            return Err(invalid("temREDUNDANT"));
        }
        seen_ids.push(*id);
        let stx = inner(m).unwrap_or_default();
        let itt = tx_type(&stx).unwrap_or(u16::MAX);
        if amendment_enabled("LendingProtocolV1_2") != Some(true) && disabled_inner(itt) {
            return Err(invalid("temINVALID_INNER_BATCH"));
        }
        #[cfg(feature = "pq")]
        if crate::pq::profile() == crate::pq::Profile::AlphaNet && a_vault_managers(itt) {
            return Err(invalid("temINVALID_INNER_BATCH"));
        }
        #[cfg(feature = "pq")]
        if itt == crate::pq::numbers().set_manifest && crate::pq::on_chain_manifests_enabled() {
            return Err(invalid("temINVALID_INNER_BATCH"));
        }
        if flags(&stx) & TF_INNER_BATCH_TXN == 0 {
            return Err(invalid("temINVALID_FLAG"));
        }
        signature_fields(&stx)?;
        for role in [(14, 37), (14, 38)] {
            if let Some(o) = get(&stx, role.0, role.1) {
                signature_fields(&inner(o).unwrap_or_default())?;
            }
        }
        match get(&stx, 6, 8) {
            Some(f) if f.value == [0x40, 0, 0, 0, 0, 0, 0, 0] => {}
            _ => return Err(invalid("temBAD_FEE")),
        }
        if preflight(&stx, itt, true, type_preflight).is_err() {
            return Err(invalid("temINVALID_INNER_BATCH"));
        }
        let seq = get(&stx, 2, 4).and_then(|f| be_u32(f.value)).unwrap_or(0);
        let ticket = get(&stx, 2, 41).and_then(|f| be_u32(f.value));
        if (ticket.is_some() && seq != 0) || (ticket.is_none() && seq == 0) {
            return Err(invalid("temSEQ_AND_TICKET"));
        }
        if fl & (TF_ALL_OR_NOTHING | TF_UNTIL_FAILURE) != 0 {
            let account = get(&stx, 8, 1).and_then(|f| account20(f.value)).unwrap_or_default();
            let key = (account, if seq != 0 { seq } else { ticket.unwrap_or(0) });
            if seen_seq.contains(&key) {
                return Err(invalid("temREDUNDANT"));
            }
            seen_seq.push(key);
        }
    }
    Ok(())
}

/// `Batch::preflightSigValidated` (`Batch.cpp:449-537`): the batch signers are exactly the accounts other than the
/// outer one that the inner transactions need (each inner's initiator, its Counterparty, its co-signing Sponsor),
/// ascending, each once.
fn batch_signers_match(top: &[Field<'_>]) -> Result<(), Refusal> {
    let outer = get(top, 8, 1).map(|f| f.value).unwrap_or_default();
    let mut required: Vec<&[u8]> = Vec::new();
    let raw = get(top, 15, 30).and_then(inner).unwrap_or_default();
    let inners: Vec<Vec<Field<'_>>> = raw.iter().map(|m| inner(m).unwrap_or_default()).collect();
    for stx in &inners {
        let initiator = get(stx, 8, 12).or_else(|| get(stx, 8, 1)).map(|f| f.value).unwrap_or_default();
        if initiator != outer {
            required.push(initiator);
        }
        if let Some(cp) = get(stx, 8, 26) {
            if cp.value != outer {
                required.push(cp.value);
            }
        }
        if let (Some(sp), Some(_)) = (get(stx, 8, 27), get(stx, 14, 38)) {
            if sp.value != outer {
                required.push(sp.value);
            }
        }
    }
    required.sort();
    required.dedup();
    let mut matched = 0usize;
    if let Some(bs) = get(top, 15, 31) {
        let mut last: &[u8] = &[0u8; 20];
        for m in inner(bs).unwrap_or_default() {
            let obj = inner(&m).unwrap_or_default();
            let account = get(&obj, 8, 1).map(|f| f.value).unwrap_or_default();
            if account == outer || account == last || account < last {
                return Err(invalid("temBAD_SIGNER"));
            }
            last = account;
            if required.get(matched) != Some(&account) {
                return Err(invalid("temBAD_SIGNER"));
            }
            matched += 1;
        }
    }
    if matched != required.len() {
        return Err(invalid("temBAD_SIGNER"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_match_xrplds() {
        // tfUniversalMask, tfBatchMask (rejects tfInnerBatchTxn, TxFlags.h:275-280), tfPaymentChannelClaimMask.
        assert_eq!(TF_UNIVERSAL_MASK, 0x3FFF_FFFF);
        assert_eq!(TF_BATCH_MASK & TF_INNER_BATCH_TXN, TF_INNER_BATCH_TXN);
        assert_eq!(TF_BATCH_MASK & (TF_ALL_OR_NOTHING | TF_INDEPENDENT), 0);
        assert_eq!(TF_PAYCHAN_CLAIM_MASK & (TF_RENEW | TF_CLOSE | TF_INNER_BATCH_TXN), 0);
        assert!(!universal_mask(0) && universal_mask(1) && !universal_mask(71) && universal_mask(5));
    }

    #[test]
    fn memo_characters_are_rfc_3986() {
        assert!(b"text/plain;charset=utf-8".iter().all(|c| url_char(*c)));
        assert!(!url_char(b' ') && !url_char(b'"') && !url_char(0x80));
    }
}
