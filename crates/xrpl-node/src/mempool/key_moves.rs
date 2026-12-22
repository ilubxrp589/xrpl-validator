//! Feature `pq`, AlphaNet's profile: what AlphaNet's build `c755b98` adds to the rules of keys, from XRPLF's public
//! branches that AlphaNet's `server_definitions` `2E6A6538…` numbers (`docs/post-quantum/key-moves-2026-12-21.md`):
//!
//! - `xrplf/paychan-key-move` @502f5027a2: `PaymentChannelRotate` (199, amendment PaymentChannelRotate) replaces a
//!   channel's key; the channel keeps the old one as `PreviousPublicKey` until `PreviousKeyExpiration`, and
//!   `PaymentChannelClaim` pays a claim the previous key signed until then.
//! - `xrplf/quantum-sunset` @49dc7caf65: QuantumSunset retires secp256k1 and Ed25519 signing keys
//!   (`sunsetGatesSignature`: in `checkValidity` and `preflight1`); `QuantumRecover` (198, under QuantumSunset) moves
//!   the authority of a retired key over `Owner` to the sending account, by a RISC Zero seed proof.
//!
//! The third branch, `xrplf/confidential-balance-move` (`ConfidentialMPTMigrate`, 254), is `confidential.rs`'s.
//!
//! Citations are `file:line` at those commits (`PaymentChannelRotate.cpp`, `PaymentChannelClaim.cpp`,
//! `QuantumRecover.cpp`, `apply.cpp`, `Transactor.cpp`, `STTx.cpp`). The proof checks are the SDK's
//! (`halcyon-xrpl-core` 7709245, its `zk-receipts` feature: XRPLF's `crates/recover` and `crates/migrate`, risc0-zkvm
//! 3.2.0 verify only), except under the lab-only feature `lab-image-ids` ([`set_lab_image_ids`]).

use std::sync::atomic::{AtomicU8, Ordering};

use super::context::{amendment_enabled, network_id};
use super::preflight::Refusal;
use super::sign::State;
use super::stobject::{account20, be_u16, be_u32, fields, get, inner, Field};
use super::ter;
use super::Prediction;

/// `QuantumRecover` (`transactions.macro`, `xrplf/quantum-sunset`).
pub(crate) const TT_QUANTUM_RECOVER: u16 = 198;
/// `PaymentChannelRotate` (`transactions.macro`, `xrplf/paychan-key-move`).
pub(crate) const TT_PAYCHAN_ROTATE: u16 = 199;
const TT_PAYCHAN_CLAIM: u16 = 15;

/// Fields (type, nth) in AlphaNet's numbering (`2E6A6538…`).
type F = (u8, u8);
const ACCOUNT: F = (8, 1);
const OWNER: F = (8, 2);
const DESTINATION: F = (8, 3);
const REGULAR_KEY: F = (8, 8);
const FLAGS: F = (2, 2);
const SEQUENCE: F = (2, 4);
const TICKET_SEQUENCE: F = (2, 41);
const EXPIRATION: F = (2, 10);
const CANCEL_AFTER: F = (2, 36);
const PREVIOUS_KEY_EXPIRATION: F = (2, 186);
const CHANNEL: F = (5, 22);
const BALANCE: F = (6, 2);
const PUBLIC_KEY: F = (7, 1);
const SIGNING_PUB_KEY: F = (7, 3);
const SIGNATURE: F = (7, 6);
const ZK_PROOF: F = (7, 37);
const PREVIOUS_PUBLIC_KEY: F = (7, 244);
const SIGNERS: F = (15, 3);
const BATCH_SIGNERS: F = (15, 31);
const COUNTERPARTY_SIGNATURE: F = (14, 37);
const SPONSOR_SIGNATURE: F = (14, 38);

const LT_ACCOUNT_ROOT: u16 = 0x61;
const LT_PAYCHAN: u16 = 0x78;
const LSF_DISABLE_MASTER: u32 = 0x0010_0000;

/// The largest seed proof (`kMaxRecoveryProofBytes`, `Protocol.h`).
pub(crate) const MAX_RECOVERY_PROOF: usize = 245_663;

/// xrpld's `checkValidity` reason for a retired key (`apply.cpp`, after the ML-DSA-65 gate).
pub const RETIRED_BY_SUNSET: &str = "Key type retired by QuantumSunset.";

/// Whether these rules apply: AlphaNet's profile.
pub(crate) fn applies() -> bool {
    crate::pq::profile() == crate::pq::Profile::AlphaNet
}

/// The type's amendment (`transactions.macro`): QuantumRecover is QuantumSunset's.
pub(crate) fn type_feature(tt: u16) -> Option<&'static str> {
    match tt {
        TT_QUANTUM_RECOVER if applies() => Some("QuantumSunset"),
        TT_PAYCHAN_ROTATE if applies() => Some("PaymentChannelRotate"),
        _ => None,
    }
}

fn val<'a>(o: &[Field<'a>], f: F) -> Option<&'a [u8]> {
    get(o, f.0, f.1).map(|x| x.value)
}

fn acct(o: &[Field<'_>], f: F) -> Option<[u8; 20]> {
    val(o, f).and_then(account20)
}

fn u32_of(o: &[Field<'_>], f: F) -> Option<u32> {
    val(o, f).and_then(be_u32)
}

fn members<'a>(o: &[Field<'a>], f: F) -> Vec<Vec<Field<'a>>> {
    get(o, f.0, f.1).and_then(inner).unwrap_or_default().iter().filter_map(inner).collect()
}

// ---- QuantumSunset ---------------------------------------------------------------------------------------------------

/// Every `SigningPubKey` of `top` as `forEachSigningPubKey` walks them (`STTx.cpp`): its own and its `Signers`', those
/// of `CounterpartySignature` and `SponsorSignature` and their `Signers`, and those of each `BatchSigner` and its
/// `Signers`.
pub(crate) fn signing_keys<'a>(top: &[Field<'a>]) -> Vec<&'a [u8]> {
    fn object<'a>(o: &[Field<'a>], out: &mut Vec<&'a [u8]>) {
        if let Some(k) = val(o, SIGNING_PUB_KEY) {
            out.push(k);
        }
        for s in members(o, SIGNERS) {
            if let Some(k) = val(&s, SIGNING_PUB_KEY) {
                out.push(k);
            }
        }
    }
    let mut out = Vec::new();
    object(top, &mut out);
    for role in [COUNTERPARTY_SIGNATURE, SPONSOR_SIGNATURE] {
        if let Some(o) = get(top, role.0, role.1).and_then(inner) {
            object(&o, &mut out);
        }
    }
    for b in members(top, BATCH_SIGNERS) {
        object(&b, &mut out);
    }
    out
}

/// A secp256k1 or an Ed25519 key, as `publicKeyType` reads it: 33 bytes, `02`/`03` or `ED`. A P-256 key (65 bytes,
/// `F6`) is not: `pq::signsWithClassical` does not name it, so it keeps signing after QuantumSunset.
pub(crate) fn is_classical(key: &[u8]) -> bool {
    key.len() == 33 && matches!(key[0], 0x02 | 0x03 | 0xED)
}

/// `sunsetGatesSignature` (`apply.cpp`): QuantumSunset is enabled and a signing key of `top` is secp256k1 or Ed25519.
/// Unknown rules refuse nothing.
pub(crate) fn sunset_gates(top: &[Field<'_>]) -> bool {
    applies() && amendment_enabled("QuantumSunset") == Some(true) && signing_keys(top).iter().any(|k| is_classical(k))
}

/// `preflight1`'s check, right after the signing key's and the sponsor's passkey checks (`Transactor.cpp`; in our
/// composed build after the sponsor's): `tefKEY_RETIRED`, one result for every signature object.
pub(crate) fn preflight1(top: &[Field<'_>]) -> Result<(), Refusal> {
    if sunset_gates(top) {
        return Err(Refusal::Invalid(ter::reason("tefKEY_RETIRED")));
    }
    Ok(())
}

// ---- each type's preflight -------------------------------------------------------------------------------------------

/// `PaymentChannelRotate::preflight` (`PaymentChannelRotate.cpp:22-33`): a `Channel` that is not zero, a `PublicKey`
/// of a type `enabledPublicKeyType` takes (a UOV reference never): `temMALFORMED`.
fn rotate(top: &[Field<'_>]) -> Result<(), Refusal> {
    if val(top, CHANNEL).is_none_or(|c| c.iter().all(|b| *b == 0)) {
        return Err(Refusal::Invalid(ter::reason_with("temMALFORMED", "Channel is zero")));
    }
    if !val(top, PUBLIC_KEY).is_some_and(super::preflight::key_type_enabled) {
        return Err(Refusal::Invalid(ter::reason_with("temMALFORMED", super::preflight::CHANNEL_KEY_NOT_ENABLED)));
    }
    Ok(())
}

/// `QuantumRecover::preflight` (`QuantumRecover.cpp:114-140`): `Owner` is not `Account` (`temMALFORMED`), a
/// `ZKProof` of 1 to 245,663 bytes (`temMALFORMED`), a `SigningPubKey` that is a full key of a type the rules enable
/// (`temBAD_SIGNATURE`: an empty key or a reference names no key the authority can go to).
fn recover(top: &[Field<'_>]) -> Result<(), Refusal> {
    if acct(top, OWNER).is_some() && acct(top, OWNER) == acct(top, ACCOUNT) {
        return Err(Refusal::Invalid(ter::reason_with("temMALFORMED", "Owner is Account")));
    }
    let n = val(top, ZK_PROOF).map_or(0, <[u8]>::len);
    if n == 0 || n > MAX_RECOVERY_PROOF {
        return Err(Refusal::Invalid(ter::reason_with("temMALFORMED", &format!("ZKProof has {n} bytes"))));
    }
    if !val(top, SIGNING_PUB_KEY).is_some_and(super::preflight::key_type_enabled) {
        return Err(Refusal::Invalid(ter::reason_with(
            "temBAD_SIGNATURE",
            "SigningPubKey is not a full public key of a type these rules enable",
        )));
    }
    Ok(())
}

/// The type's own preflight, for the two key moves.
pub(crate) fn preflight(top: &[Field<'_>], tt: u16) -> Result<(), Refusal> {
    if !applies() {
        return Ok(());
    }
    match tt {
        TT_PAYCHAN_ROTATE => rotate(top),
        TT_QUANTUM_RECOVER => recover(top),
        _ => Ok(()),
    }
}

// ---- the predictions ------------------------------------------------------------------------------------------------

fn code(c: &str, why: &str) -> Prediction {
    Prediction::Code(format!("{c}: {why}"))
}

fn unknown(why: &str) -> Prediction {
    Prediction::Unknown(why.to_string())
}

fn read(state: State<'_>, key: &[u8; 32], ty: u16) -> Option<Vec<u8>> {
    let b = state(key)?;
    let f = fields(&b)?;
    (get(&f, 1, 1).and_then(|x| be_u16(x.value)) == Some(ty)).then_some(b)
}

fn seq_proxy(top: &[Field<'_>]) -> u32 {
    match u32_of(top, SEQUENCE).unwrap_or(0) {
        0 => u32_of(top, TICKET_SEQUENCE).unwrap_or(0),
        s => s,
    }
}

/// `isChannelExpired` (`PaymentChannelHelpers.cpp:83-91`): with fixCleanup3_2_0, expired only after the time
/// (`after(parentCloseTime, t)`); without it, at the time too. `Ok(false)` for no time; `Err` when the parent close
/// time or the rules are not known.
fn expired(t: Option<u32>) -> Result<bool, Prediction> {
    let Some(t) = t else { return Ok(false) };
    let Some(now) = super::confidential::parent_close_time() else {
        return Err(unknown("the parent close time is not known"));
    };
    match amendment_enabled("fixCleanup3_2_0") {
        Some(true) => Ok(now > t),
        Some(false) => Ok(now >= t),
        None => Err(unknown("the rules are unknown (fixCleanup3_2_0)")),
    }
}

/// The prediction for a key move, or a claim's key against a rotated channel. `Prediction::None` for another type.
pub(crate) fn predict(top: &[Field<'_>], tt: u16, state: State<'_>) -> Prediction {
    if !applies() {
        return Prediction::None;
    }
    if super::preclaim::read_fees(state).is_none() && matches!(tt, TT_PAYCHAN_ROTATE | TT_QUANTUM_RECOVER | TT_PAYCHAN_CLAIM) {
        return unknown("no ledger state");
    }
    let step = match tt {
        TT_PAYCHAN_ROTATE => rotate_apply(top, state),
        TT_PAYCHAN_CLAIM => claim_key(top, state),
        TT_QUANTUM_RECOVER => recover_claim(top, state),
        _ => return Prediction::None,
    };
    step.unwrap_or_else(|p| p)
}

type Step = Result<Prediction, Prediction>;

/// `PaymentChannelRotate::doApply` (`PaymentChannelRotate.cpp:35-72`), in its order.
fn rotate_apply(top: &[Field<'_>], state: State<'_>) -> Step {
    let Some(key) = val(top, CHANNEL).and_then(|c| <[u8; 32]>::try_from(c).ok()) else {
        return Err(unknown("no Channel"));
    };
    let Some(raw) = read(state, &key, LT_PAYCHAN) else { return Err(code("tecNO_ENTRY", "no such channel")) };
    let ch = fields(&raw).unwrap_or_default();
    if expired(u32_of(&ch, CANCEL_AFTER))? || expired(u32_of(&ch, EXPIRATION))? {
        return Err(code("tesSUCCESS", "the channel has expired: the rotation closes it (closeChannel)"));
    }
    if acct(top, ACCOUNT) != acct(&ch, ACCOUNT) {
        return Err(code("tecNO_PERMISSION", "not the channel's source"));
    }
    if val(top, PUBLIC_KEY) == val(&ch, PUBLIC_KEY) {
        return Err(code("tecDUPLICATE", "the channel has this key"));
    }
    if val(&ch, PREVIOUS_PUBLIC_KEY).is_some() && !expired(u32_of(&ch, PREVIOUS_KEY_EXPIRATION))? {
        return Err(code("tecTOO_SOON", "the previous key's time is not over"));
    }
    Ok(Prediction::Code("tesSUCCESS".into()))
}

/// `PaymentChannelClaim::doApply` (`PaymentChannelClaim.cpp:118-160`) up to its key check: the channel, its expiry,
/// the source or the destination, the destination's signature, and the claim's key: the channel's, or its previous
/// one while `PreviousKeyExpiration` is not over. The rest of `doApply` (funds, precision, the destination, deposit
/// authorization, the transfer) is not ported: a claim that passes the key check is `Unknown`.
fn claim_key(top: &[Field<'_>], state: State<'_>) -> Step {
    let Some(key) = val(top, CHANNEL).and_then(|c| <[u8; 32]>::try_from(c).ok()) else {
        return Err(unknown("no Channel"));
    };
    let Some(raw) = read(state, &key, LT_PAYCHAN) else { return Err(code("tecNO_TARGET", "no such channel")) };
    let ch = fields(&raw).unwrap_or_default();
    if expired(u32_of(&ch, CANCEL_AFTER))? || expired(u32_of(&ch, EXPIRATION))? {
        return Err(code("tesSUCCESS", "the channel has expired: the claim closes it (closeChannel)"));
    }
    let account = acct(top, ACCOUNT);
    if account != acct(&ch, ACCOUNT) && account != acct(&ch, DESTINATION) {
        return Err(code("tecNO_PERMISSION", "neither the channel's source nor its destination"));
    }
    if val(top, BALANCE).is_none() {
        return Err(unknown("no Balance: the rest of PaymentChannelClaim's doApply is not ported"));
    }
    let cleanup = match amendment_enabled("fixCleanup3_2_0") {
        Some(c) => c,
        None => return Err(unknown("the rules are unknown (fixCleanup3_2_0)")),
    };
    let Some(signed_by) = val(top, PUBLIC_KEY).filter(|_| val(top, SIGNATURE).is_some()) else {
        if account == acct(&ch, DESTINATION) {
            return Err(if cleanup {
                code("tecNO_PERMISSION", "the destination claims without a signature")
            } else {
                code("temBAD_SIGNATURE", "the destination claims without a signature")
            });
        }
        return Err(unknown("the source's claim: the rest of PaymentChannelClaim's doApply is not ported"));
    };
    let previous = val(&ch, PREVIOUS_PUBLIC_KEY);
    let previous_until = u32_of(&ch, PREVIOUS_KEY_EXPIRATION);
    let is_previous = match (previous, previous_until) {
        (Some(p), Some(t)) if p == signed_by => !expired(Some(t))?,
        _ => false,
    };
    if Some(signed_by) != val(&ch, PUBLIC_KEY) && !is_previous {
        let why = match (previous, previous_until) {
            (Some(p), Some(t)) if p == signed_by => format!("the previous key, whose time ended at {t}"),
            _ => "neither the channel's key nor its previous key".to_string(),
        };
        return Err(if cleanup { code("tecNO_PERMISSION", &why) } else { code("temBAD_SIGNER", &why) });
    }
    let by = if is_previous { "its previous key, until PreviousKeyExpiration" } else { "the channel's key" };
    Err(unknown(&format!(
        "the claim's key is {by}; the rest of PaymentChannelClaim's doApply (funds, the destination, deposit \
         authorization) is not ported"
    )))
}

/// `QuantumRecover::preclaim` (`QuantumRecover.cpp:150-197`), in its order, then `doApply`'s result.
fn recover_claim(top: &[Field<'_>], state: State<'_>) -> Step {
    let (Some(account), Some(owner)) = (acct(top, ACCOUNT), acct(top, OWNER)) else {
        return Err(unknown("no Account or Owner"));
    };
    // The master key of Account signs: the authority goes to Account's master key.
    let spk = val(top, SIGNING_PUB_KEY).unwrap_or_default();
    if super::preclaim::signing_key_account(spk) != Some(account) {
        return Err(code("tefBAD_AUTH", "the master key of Account does not sign"));
    }
    let Some(raw) = read(state, &xrpl_ledger::ledger::keylet::account_root_key(&owner).0, LT_ACCOUNT_ROOT) else {
        return Err(code("tecNO_TARGET", "Owner does not exist"));
    };
    let proof = val(top, ZK_PROOF).unwrap_or_default();
    let Some(proven) = zk::recover_read_account(proof) else {
        return Err(code("tecBAD_PROOF", "ZKProof is not a seed proof"));
    };
    let o = fields(&raw).unwrap_or_default();
    let disabled = u32_of(&o, FLAGS).unwrap_or(0) & LSF_DISABLE_MASTER != 0;
    let is_master = proven == owner;
    if (!is_master || disabled) && acct(&o, REGULAR_KEY) != Some(proven) {
        return Err(if is_master {
            code("tefMASTER_DISABLED", "the proof is for Owner's master key, which is disabled")
        } else {
            code("tefBAD_AUTH", "the proven account has no authority over Owner")
        });
    }
    let binding = recover_binding(network_id(), &owner, &account, seq_proxy(top));
    if !zk::recover_verify(proof, &binding) {
        return Err(code("tecBAD_PROOF", "the seal or the binding does not hold"));
    }
    Ok(Prediction::Code("tesSUCCESS".into()))
}

/// `bindingOf` (`QuantumRecover.cpp:78-90`): SHA-512Half of "XRPL-QuantumRecover-v1", the server's network ID,
/// Owner, Account, and the sequence or ticket.
pub(crate) fn recover_binding(network: u32, owner: &[u8; 20], account: &[u8; 20], sequence: u32) -> [u8; 32] {
    xrpl_zk::transaction::recover::binding(network, owner, account, sequence)
}

// ---- in flight -------------------------------------------------------------------------------------------------------

/// What a `QuantumRecover` in flight changes in who may sign for `Owner` (`QuantumRecover::doApply`): `Owner`'s
/// RegularKey becomes `Account`, and its master key is disabled when the proof is for it. None for a proof that does
/// not decode.
pub(crate) fn recover_effect(top: &[Field<'_>]) -> Option<([u8; 20], [u8; 20], bool)> {
    let (account, owner) = (acct(top, ACCOUNT)?, acct(top, OWNER)?);
    let proven = zk::recover_read_account(val(top, ZK_PROOF)?)?;
    Some((owner, account, proven == owner))
}

// ---- the proof checks --------------------------------------------------------------------------------------------------

/// 0: XRPLF's image IDs; set bits: a lab ID is in force (lab builds only).
static LAB: AtomicU8 = AtomicU8::new(0);

/// Lab builds only (feature `lab-image-ids`, never in a normal build): check receipts against these image IDs instead
/// of XRPLF's, for a lab server whose guests we built ourselves (a guest's image ID depends on where it was built). `None`
/// keeps XRPLF's.
#[cfg(feature = "lab-image-ids")]
pub fn set_lab_image_ids(recover: Option<[u8; 32]>, migrate: Option<[u8; 32]>) {
    let mut ids = zk::lab::IDS.write().unwrap_or_else(|e| e.into_inner());
    *ids = (recover, migrate);
    LAB.store(u8::from(recover.is_some()) | (u8::from(migrate.is_some()) << 1), Ordering::Relaxed);
}

/// The image IDs the receipt checks use: (QuantumRecover's, ConfidentialMPTMigrate's), and whether they are XRPLF's.
pub fn image_ids() -> ([u8; 32], [u8; 32], bool) {
    #[cfg(feature = "lab-image-ids")]
    if LAB.load(Ordering::Relaxed) != 0 {
        let ids = *zk::lab::IDS.read().unwrap_or_else(|e| e.into_inner());
        return (
            ids.0.unwrap_or(xrpl_zk::transaction::recover::IMAGE_ID),
            ids.1.unwrap_or(xrpl_zk::transaction::migrate::IMAGE_ID),
            false,
        );
    }
    let _ = LAB.load(Ordering::Relaxed);
    (xrpl_zk::transaction::recover::IMAGE_ID, xrpl_zk::transaction::migrate::IMAGE_ID, true)
}

pub(crate) mod zk {
    //! The receipt checks: the SDK's (XRPLF's IDs), or, in a lab build with a lab ID set, the same checks against it.

    /// `read_account`: the account a seed proof names, its seal not checked.
    pub(crate) fn recover_read_account(proof: &[u8]) -> Option<[u8; 20]> {
        xrpl_zk::transaction::recover::read_account(proof).ok()
    }

    /// `verify`: the seed proof holds for `binding`.
    pub(crate) fn recover_verify(proof: &[u8], binding: &[u8; 32]) -> bool {
        #[cfg(feature = "lab-image-ids")]
        if let Some(id) = lab::IDS.read().unwrap_or_else(|e| e.into_inner()).0 {
            return lab::recover_verify(proof, binding, id);
        }
        xrpl_zk::transaction::recover::verify(proof, binding).is_ok()
    }

    /// The migrate receipt holds for `binding`.
    pub(crate) fn migrate_verify(receipt: &[u8], binding: &[u8; 32]) -> bool {
        #[cfg(feature = "lab-image-ids")]
        if let Some(id) = lab::IDS.read().unwrap_or_else(|e| e.into_inner()).1 {
            return lab::migrate_verify(receipt, binding, id);
        }
        xrpl_zk::transaction::migrate::verify_receipt(receipt, binding)
    }

    #[cfg(feature = "lab-image-ids")]
    pub(crate) mod lab {
        //! The SDK's two checks (XRPLF's `crates/recover` and `crates/migrate`), step for step, with the image ID
        //! given. Lab builds only.
        use bincode::Options;
        use risc0_zkvm::{sha::Digest, ExitCode, InnerReceipt, Receipt, SuccinctReceiptVerifierParameters, VerifierContext};
        use std::sync::RwLock;

        pub(crate) static IDS: RwLock<(Option<[u8; 32]>, Option<[u8; 32]>)> = RwLock::new((None, None));

        fn context() -> VerifierContext {
            VerifierContext::empty()
                .with_suites(VerifierContext::default_hash_suites())
                .with_succinct_verifier_parameters(SuccinctReceiptVerifierParameters::default())
        }

        fn decode(bytes: &[u8], limit: usize, trailing: bool) -> Option<Receipt> {
            if bytes.get(..4) != Some(&1u32.to_le_bytes()[..]) {
                return None;
            }
            let o = bincode::DefaultOptions::new().with_fixint_encoding().with_limit(limit as u64);
            let r: Receipt = if trailing {
                o.allow_trailing_bytes().deserialize(bytes).ok()?
            } else {
                o.reject_trailing_bytes().deserialize(bytes).ok()?
            };
            matches!(r.inner, InnerReceipt::Succinct(_)).then_some(r)
        }

        fn halted(r: &Receipt) -> bool {
            matches!(r.claim().ok().and_then(|c| c.as_value().ok().map(|v| v.exit_code)), Some(ExitCode::Halted(0)))
        }

        pub(crate) fn recover_verify(proof: &[u8], binding: &[u8; 32], id: [u8; 32]) -> bool {
            std::panic::catch_unwind(|| {
                if proof.is_empty() || proof.len() > super::super::MAX_RECOVERY_PROOF {
                    return false;
                }
                let Some(r) = decode(proof, super::super::MAX_RECOVERY_PROOF, true) else { return false };
                halted(&r)
                    && r.journal.bytes.len() == 52
                    && r.journal.bytes[20..] == binding[..]
                    && r.verify_with_context(&context(), Digest::from(id)).is_ok()
            })
            .unwrap_or(false)
        }

        pub(crate) fn migrate_verify(receipt: &[u8], binding: &[u8; 32], id: [u8; 32]) -> bool {
            std::panic::catch_unwind(|| {
                let n = xrpl_zk::transaction::migrate::RECEIPT_BYTES;
                if receipt.len() != n {
                    return false;
                }
                let Some(r) = decode(receipt, n, false) else { return false };
                r.journal.bytes == binding[..] && halted(&r) && r.verify_with_context(&context(), Digest::from(id)).is_ok()
            })
            .unwrap_or(false)
        }
    }
}
