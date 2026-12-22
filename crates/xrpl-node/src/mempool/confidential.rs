//! Feature `pq`, AlphaNet's profile: the confidential MPT transactions (XLS-96, types 56, 85-89, 92, 93) as xrpld 5f17c29
//! judges them, with `ConfidentialTransferLattice` ("Lether") on and off: their template (E1), their gates and
//! preflight with the lattice encodings (E2, E4), their fee multipliers (E3), and their `preclaim` state checks up to
//! the proof (E5), which give the result the engine predicts (E6). Since phase L4 the prediction verifies the lattice
//! proofs with the SDK's verifier (`xrpl_lattice`): `tesSUCCESS` or `tecBAD_PROOF` where L2 stopped. Only the prediction
//! verifies, and the live listener does not call it.
//!
//! Every rule, its `file:line` at xrpld 5f17c29 and the known differences: `docs/post-quantum/lether-l2-2026-12-14.md`
//! (sections 1-5 are this file's specification, written before it) and, for the proofs,
//! `docs/post-quantum/lether-l4-2026-12-15.md` (sections 0-2).
//!
//! ConfidentialVoting's ballot types (214-217) up to their first proof are in [`ballot`]
//! (`docs/post-quantum/ballots-2026-12-17.md`); this file routes them.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use std::time::Instant;

use serde_json::Value;

use super::context::amendment_enabled;
use super::preflight::Refusal;
use super::sign::State;
use super::stobject::{account20, be_u16, be_u32, fields, get, Field};
use super::ter;

mod ballot;
pub(crate) mod effects;
pub(crate) use ballot::{ballot_key, ballot_vote_key, is_ballot, TF_BALLOT_CREATE_MASK, TT_BALLOT_CAST_VOTE, TT_BALLOT_CREATE,
                        TT_BALLOT_DELETE, TT_BALLOT_FINALIZE};

/// Whether these rules apply: AlphaNet's profile (the only code with the confidential lattice transactions).
pub(crate) fn applies() -> bool {
    crate::pq::profile() == crate::pq::Profile::AlphaNet
}

pub(crate) const TT_ISSUANCE_SET: u16 = 56;
pub(crate) const TT_CONVERT: u16 = 85;
pub(crate) const TT_MERGE_INBOX: u16 = 86;
pub(crate) const TT_CONVERT_BACK: u16 = 87;
pub(crate) const TT_SEND: u16 = 88;
pub(crate) const TT_CLAWBACK: u16 = 89;
pub(crate) const TT_MIRROR_UPDATE: u16 = 92;
pub(crate) const TT_HOLDER_KEY_UPDATE: u16 = 93;
/// AlphaNet's `c755b98`: `ConfidentialMPTMigrate` (XRPLF's `xrplf/confidential-balance-move` @fb83da2288,
/// `transactions.macro`, amendment ConfidentialMPTMigration; `docs/post-quantum/key-moves-2026-12-21.md`).
pub(crate) const TT_MIGRATE: u16 = 254;

/// A confidential type (whose template E1 checks).
pub(crate) fn is_confidential(tt: u16) -> bool {
    matches!(tt, TT_ISSUANCE_SET | TT_CONVERT..=TT_CLAWBACK | TT_MIRROR_UPDATE | TT_HOLDER_KEY_UPDATE | TT_MIGRATE)
}

// ---- fields (type, nth) in AlphaNet's numbering (42FEACC3) ----------------------------------------------------------

type F = (u8, u8);
const ACCOUNT: F = (8, 1);
const FLAGS: F = (2, 2);
const ISSUANCE_ID: F = (21, 1);
const HOLDER: F = (8, 11);
const MPT_AMOUNT: F = (3, 26);
const ZK_PROOF: F = (7, 37);
const HOLDER_KEY: F = (7, 36);
const ISSUER_KEY: F = (7, 35);
const AUDITOR_KEY: F = (7, 44);
const HOLDER_AMOUNT: F = (7, 38);
const ISSUER_AMOUNT: F = (7, 39);
const AUDITOR_AMOUNT: F = (7, 43);
const BLINDING_FACTOR: F = (5, 40);
const BALANCE_COMMITMENT: F = (7, 46);
const AMOUNT_COMMITMENT: F = (7, 45);
const SENDER_AMOUNT: F = (7, 40);
const DESTINATION_AMOUNT: F = (7, 41);
const DESTINATION: F = (8, 3);
const DESTINATION_TAG: F = (2, 14);
const CREDENTIAL_IDS: F = (19, 5);
const SUBJECT: F = (8, 24);
const CREDENTIAL_TYPE: F = (7, 31);
const EXPIRATION: F = (2, 10);
const LSF_ACCEPTED: u32 = 0x0001_0000;
const CONFIDENTIAL_ADDS: F = (16, 245);
const IMMUTABLE_FLAGS: F = (2, 53);
const DOMAIN_ID: F = (5, 34);
const METADATA: F = (7, 30);
const SCHEMA: F = (7, 251);
const TRANSFER_FEE: F = (1, 4);
const INBOX: F = (7, 32);
const SPENDING: F = (7, 33);
const MIRROR: F = (7, 34);
const AUDITOR_BALANCE: F = (7, 42);
const COA: F = (3, 32);
const OUTSTANDING: F = (3, 25);
const ISSUER: F = (8, 4);
const ISSUER_KEY_EPOCH: F = (2, 77);
const AUDITOR_KEY_EPOCH: F = (2, 78);
const ISSUER_MIRROR_EPOCH: F = (2, 79);
const AUDITOR_MIRROR_EPOCH: F = (2, 80);
const REFERENCE_HOLDING: F = (5, 39);
const VOTE_LOCKED: F = (3, 253);
/// `BallotID` (Hash256 251) on an MPToken: the ballot holding its vote lock (ConfidentialVoting).
const BALLOT_ID: F = (5, 251);
/// `CloseTime` (UInt32 7) on a Ballot.
const CLOSE_TIME: F = (2, 7);
const VAULT_ID: F = (5, 35);
const SEQUENCE: F = (2, 4);
const TICKET_SEQUENCE: F = (2, 41);
/// `ConfidentialBalanceVersion` (UInt32 69).
const VERSION: F = (2, 69);
/// The pseudo-account fields (`kSmdPseudoAccount`, `sfields.macro:197-731`): AMMID, VaultID, LoanBrokerID, LoanID,
/// ContractID, OptionPairID, VaultManagerID, PerpExchangeID.
pub(crate) const PSEUDO: [F; 8] = [(5, 14), (5, 35), (5, 37), (5, 38), (5, 44), (5, 240), (5, 243), (5, 244)];

// Ledger flags (`LedgerFormats.h:156-215`) and transaction flags (`TxFlags.h:156-164`).
const LSF_REQUIRE_DEST_TAG: u32 = 0x0002_0000;
const LSF_DEPOSIT_AUTH: u32 = 0x0100_0000;
const LSF_MPT_LOCKED: u32 = 0x01;
const LSF_MPT_CAN_LOCK: u32 = 0x02;
const LSF_MPT_REQUIRE_AUTH: u32 = 0x04;
const LSF_MPT_CAN_TRANSFER: u32 = 0x20;
const LSF_MPT_CAN_CLAWBACK: u32 = 0x40;
const LSF_MPT_CAN_HOLD_CONFIDENTIAL: u32 = 0x80;
const LSF_MPT_AUTHORIZED: u32 = 0x02;
const TF_MPT_SET_CAN_HOLD_CONFIDENTIAL: u32 = 0x100;
const TIF_MPT_CAN_HOLD_CONFIDENTIAL: u32 = 0x80;
const TF_FULLY_CANONICAL_SIG: u32 = 0x8000_0000;

// Ledger entry types (42FEACC3 `LEDGER_ENTRY_TYPES`).
const LT_ACCOUNT_ROOT: u16 = 0x61;
const LT_DEPOSIT_PREAUTH: u16 = 0x70;
const LT_CREDENTIAL: u16 = 0x81;
const LT_MPTOKEN_ISSUANCE: u16 = 0x7E;
const LT_MPTOKEN: u16 = 0x7F;
/// `ltBALLOT` (`ledger_entries.macro:999`, ConfidentialVoting).
const LT_BALLOT: u16 = 0x0206;

// ---- E4: the lattice encodings (`LatticeConfidential.h:37-102`, `LC:60-81`, `:216-279`) -------------------------------

/// q, the lattice modulus.
pub(crate) const Q: u64 = 8_796_093_022_933;
const POLY_BYTES: usize = 352;
const KEY_RANK: usize = 28;
/// A public key: 25 polynomials.
pub(crate) const KEY_BYTES: usize = 25 * POLY_BYTES;
/// A ciphertext: 29 polynomials.
pub(crate) const CIPHERTEXT_BYTES: usize = (KEY_RANK + 1) * POLY_BYTES;
const MESSAGE_BYTES: usize = 64;
/// `kLatticeMaxAdds` (`Protocol.h:664`).
const MAX_ADDS: u8 = 23;
/// `kLatticeMaxProofLength` (`Protocol.h:687`).
pub(crate) const MAX_PROOF: usize = 49_152;
/// `kLatticeMaxAmount` (`Protocol.h:670`).
const MAX_LATTICE_AMOUNT: u64 = u32::MAX as u64;
/// `kMaxMpTokenAmount` (`Protocol.h:317`).
const MAX_MPT_AMOUNT: u64 = 0x7FFF_FFFF_FFFF_FFFF;
// EC lengths (mpt-crypto 1.0.2, `mpt_protocol.h:19-35`, `secp256k1_mpt.h:313-425`).
const EC_CIPHERTEXT: usize = 66;
const EC_SCHNORR_PROOF: usize = 64;
const EC_CONVERT_BACK_PROOF: usize = 128 + 688;
const EC_SEND_PROOF: usize = 192 + 754;
const EC_CLAWBACK_PROOF: usize = 64;

/// One polynomial: 64 coefficients of 44 bits, little-endian, coefficient 0 at bit 0, each below q (`unpack`,
/// `LC:60-81`).
fn reduced(poly: &[u8]) -> bool {
    let (mut acc, mut bits, mut next) = (0u64, 0usize, 0usize);
    for _ in 0..64 {
        while bits < 44 {
            acc |= u64::from(poly[next]) << bits;
            next += 1;
            bits += 8;
        }
        let c = acc & ((1u64 << 44) - 1);
        acc >>= 44;
        bits -= 44;
        if c >= Q {
            return false;
        }
    }
    true
}

fn all_reduced(b: &[u8]) -> bool {
    b.len() % POLY_BYTES == 0 && b.chunks(POLY_BYTES).all(reduced)
}

/// `decodePublicKey` (`LC:216-225`).
pub(crate) fn is_key(b: &[u8]) -> bool {
    b.len() == KEY_BYTES && all_reduced(b)
}

/// `decodeCiphertext` (`LC:227-240`).
pub(crate) fn is_ciphertext(b: &[u8]) -> bool {
    b.len() == CIPHERTEXT_BYTES && all_reduced(b)
}

/// `decodeEncryption` of `parts` parts (`LC:242-252`): the shared 28 polynomials and one per part.
pub(crate) fn is_encryption(b: &[u8], parts: usize) -> bool {
    parts > 0 && b.len() == (KEY_RANK + parts) * POLY_BYTES && all_reduced(b)
}

/// `decodeMessage` (`LC:254-267`): 64 bytes, each at most 2 × 23.
fn message(b: &[u8]) -> Option<&[u8]> {
    (b.len() == MESSAGE_BYTES && b.iter().all(|x| *x <= 2 * MAX_ADDS)).then_some(b)
}

/// `messageValue` (`LC:269-279`): Σ 2^j (m_j − 23) over j < 32.
fn message_value(m: &[u8]) -> i64 {
    (0..32).map(|j| (1i64 << j) * (i64::from(m[j]) - i64::from(MAX_ADDS))).sum()
}

/// `isLatticeProofLength` (`CT:496-500`).
fn proof_length_ok(n: usize) -> bool {
    (1..=MAX_PROOF).contains(&n)
}

/// A compressed secp256k1 point (`isValidCompressedECPoint`, `CT:216-228`): 33 bytes, 02 or 03, on the curve. The
/// curve check is k256's, through the SDK: `secp256k1::verify` parses the key before anything else and errs on a point
/// off the curve (a valid point gives `Ok(false)` for this dummy signature, r = s = 1).
fn ec_point(b: &[u8]) -> bool {
    const DUMMY_DER: [u8; 8] = [0x30, 0x06, 0x02, 0x01, 0x01, 0x02, 0x01, 0x01];
    b.len() == 33 && matches!(b[0], 2 | 3) && xrpl_core::crypto::secp256k1::verify(b, &[0u8; 32], &DUMMY_DER).is_ok()
}

/// An ElGamal ciphertext (`isValidCiphertext`, `makeEcPair`, `CT:164-214`): two points.
fn ec_ciphertext(b: &[u8]) -> bool {
    b.len() == EC_CIPHERTEXT && ec_point(&b[..33]) && ec_point(&b[33..])
}

// ---- reading fields -------------------------------------------------------------------------------------------------

fn val<'a>(o: &[Field<'a>], f: F) -> Option<&'a [u8]> {
    get(o, f.0, f.1).map(|x| x.value)
}

fn has(o: &[Field<'_>], f: F) -> bool {
    get(o, f.0, f.1).is_some()
}

fn len(o: &[Field<'_>], f: F) -> usize {
    val(o, f).map_or(0, <[u8]>::len)
}

fn u64_of(o: &[Field<'_>], f: F) -> Option<u64> {
    val(o, f).and_then(|v| <[u8; 8]>::try_from(v).ok()).map(u64::from_be_bytes)
}

fn u32_of(o: &[Field<'_>], f: F) -> Option<u32> {
    val(o, f).and_then(be_u32)
}

fn flags_of(o: &[Field<'_>]) -> u32 {
    u32_of(o, FLAGS).unwrap_or(0)
}

fn acct(o: &[Field<'_>], f: F) -> Option<[u8; 20]> {
    val(o, f).and_then(account20)
}

/// The issuance ID's issuer: its last 20 bytes (`MPTIssue::getIssuer`; the ID is the issuer's sequence ‖ the issuer).
fn id_issuer(top: &[Field<'_>]) -> Option<[u8; 20]> {
    val(top, ISSUANCE_ID).filter(|v| v.len() == 24).and_then(|v| <[u8; 20]>::try_from(&v[4..]).ok())
}

fn issuance_id(top: &[Field<'_>]) -> Option<[u8; 24]> {
    val(top, ISSUANCE_ID).and_then(|v| <[u8; 24]>::try_from(v).ok())
}

// ---- E1: the template ------------------------------------------------------------------------------------------------

/// A transaction format of the vendored answer (`2E6A6538…`, AlphaNet's `c755b98`; until 2026-12-21 `42FEACC3…`, whose
/// formats are the same for every type it has): the fields it requires and the ones it allows (with the common fields),
/// by code; names for the messages. The confidential and ballot types, and since `c755b98` the two key moves.
struct Template {
    required: Vec<(F, String)>,
    allowed: HashSet<F>,
}

static TEMPLATES: LazyLock<HashMap<u16, Template>> = LazyLock::new(|| {
    let mut out = HashMap::new();
    let Ok(v) = serde_json::from_str::<Value>(crate::numbering::ALPHANET_C755B98_JSON) else { return out };
    let r = v.get("result").unwrap_or(&v);
    let defs = crate::numbering::alphanet();
    let code = |name: &str| defs.field(name).and_then(|d| Some((u8::try_from(d.type_code).ok()?, u8::try_from(d.field_code).ok()?)));
    let list = |name: &str| -> Vec<(String, u64)> {
        r.pointer(&format!("/TRANSACTION_FORMATS/{name}"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|e| Some((e.get("name")?.as_str()?.to_string(), e.get("optionality")?.as_u64()?)))
                    .collect()
            })
            .unwrap_or_default()
    };
    let common = list("common");
    let Some(types) = r.get("TRANSACTION_TYPES").and_then(Value::as_object) else { return out };
    for (name, number) in types {
        let Some(tt) = number.as_u64().and_then(|n| u16::try_from(n).ok()) else { continue };
        if !is_confidential(tt) && !is_ballot(tt) && !matches!(tt, super::key_moves::TT_QUANTUM_RECOVER | super::key_moves::TT_PAYCHAN_ROTATE) {
            continue;
        }
        let mut t = Template { required: Vec::new(), allowed: HashSet::new() };
        for (field, optionality) in common.iter().chain(list(name).iter()) {
            let Some(c) = code(field) else { continue };
            t.allowed.insert(c);
            // `optionality`: 0 soeREQUIRED, 1 soeOPTIONAL, 2 soeDEFAULT.
            if *optionality == 0 {
                t.required.push((c, field.clone()));
            }
        }
        out.insert(tt, t);
    }
    out
});

/// E1 (`STObject::applyTemplate`, `STObject.cpp:160-205`, from `STTx.cpp:77`, `:94`): `ConfidentialAdds` belongs to no
/// transaction; a confidential type's required fields, and no field outside its format. xrpld throws while it builds
/// the transaction, so `submit` answers `invalidTransaction`. The ballot types too, their arrays' members first (they are
/// checked as xrpld reads them, before the type's format).
pub(crate) fn structure(top: &[Field<'_>], tt: u16) -> Result<(), String> {
    if !applies() {
        return Ok(());
    }
    if has(top, CONFIDENTIAL_ADDS) && !is_confidential(tt) {
        return Err("invalidTransaction: Field 'ConfidentialAdds' found in disallowed location.".into());
    }
    ballot::inner_formats(top, tt)?;
    let Some(t) = TEMPLATES.get(&tt) else { return Ok(()) };
    if let Some((_, name)) = t.required.iter().find(|(c, _)| !has(top, *c)) {
        return Err(format!("invalidTransaction: Field '{name}' is required but missing."));
    }
    if let Some(x) = top.iter().find(|x| !t.allowed.contains(&(x.t, x.f))) {
        let name = crate::numbering::alphanet()
            .field_by_id(u16::from(x.t), u16::from(x.f))
            .map_or_else(|| format!("({}, {})", x.t, x.f), |d| d.name.clone());
        return Err(format!("invalidTransaction: Field '{name}' found in disallowed location."));
    }
    Ok(())
}

// ---- E2 and E4: the gates and each type's preflight ------------------------------------------------------------------

fn tem(code: &str) -> Refusal {
    Refusal::Invalid(ter::reason(code))
}

fn tem_because(code: &str, why: &str) -> Refusal {
    Refusal::Invalid(ter::reason_with(code, why))
}

fn lattice() -> Option<bool> {
    amendment_enabled("ConfidentialTransferLattice")
}

/// `checkExtraFeatures` (after the type's amendment, before `preflight1`; `Transactor.h:736-740`): a Send's
/// `CredentialIDs` need `Credentials` (`T/ConfidentialMPTSend.cpp:28-32`); MirrorUpdate needs `ConfidentialTransfer`
/// (`T/ConfidentialMPTMirrorUpdate.cpp:22-27`); the ballot types' ([`ballot::extra_features`]).
pub(crate) fn extra_features(top: &[Field<'_>], tt: u16) -> Result<(), Refusal> {
    if !applies() {
        return Ok(());
    }
    if is_ballot(tt) {
        return ballot::extra_features(top, tt);
    }
    let off = |name: &str| amendment_enabled(name) == Some(false);
    match tt {
        TT_SEND if has(top, CREDENTIAL_IDS) && off("Credentials") => Err(tem("temDISABLED")),
        TT_MIRROR_UPDATE if off("ConfidentialTransfer") => Err(tem("temDISABLED")),
        // `ConfidentialMPTMigrate::checkExtraFeatures`: ConfidentialTransferLattice.
        TT_MIGRATE if off("ConfidentialTransferLattice") => Err(tem("temDISABLED")),
        _ => Ok(()),
    }
}

/// The type's own `preflight` (after `preflight1`), for the confidential types. Unknown rules (no ledger read) refuse
/// nothing that depends on them.
pub(crate) fn preflight(top: &[Field<'_>], tt: u16) -> Result<(), Refusal> {
    if !applies() {
        return Ok(());
    }
    if is_ballot(tt) {
        return ballot::preflight(top, tt);
    }
    let lattice = lattice();
    match tt {
        TT_CONVERT => convert(top, lattice),
        TT_MERGE_INBOX => merge_inbox(top, lattice),
        TT_CONVERT_BACK => convert_back(top, lattice),
        TT_SEND => send(top, lattice),
        TT_CLAWBACK => clawback(top, lattice),
        TT_ISSUANCE_SET => issuance_set(top, lattice),
        TT_MIGRATE => migrate(top),
        // No lattice form (`T/ConfidentialMPTMirrorUpdate.cpp:32-34`, `T/ConfidentialMPTHolderKeyUpdate.cpp:41-43`).
        TT_MIRROR_UPDATE | TT_HOLDER_KEY_UPDATE if lattice == Some(true) => Err(tem("temDISABLED")),
        _ => Ok(()),
    }
}

/// `refuseFields` (`CT:451-460`).
fn refuse(top: &[Field<'_>], list: &[F]) -> Result<(), Refusal> {
    if list.iter().any(|f| has(top, *f)) {
        return Err(tem("temMALFORMED"));
    }
    Ok(())
}

/// `requireFields` (`CT:440-449`).
fn require(top: &[Field<'_>], list: &[F]) -> Result<(), Refusal> {
    if list.iter().any(|f| !has(top, *f)) {
        return Err(tem("temMALFORMED"));
    }
    Ok(())
}

fn submitter_is_issuer(top: &[Field<'_>]) -> bool {
    id_issuer(top).is_some() && id_issuer(top) == acct(top, ACCOUNT)
}

fn proof_ok(top: &[Field<'_>]) -> bool {
    proof_length_ok(len(top, ZK_PROOF))
}

/// `checkEncryptedAmountFormat` (`CT:402-438`).
fn encrypted_amount_format(top: &[Field<'_>]) -> Result<(), Refusal> {
    let (h, i, a) = (val(top, HOLDER_AMOUNT).unwrap_or_default(), val(top, ISSUER_AMOUNT).unwrap_or_default(), val(top, AUDITOR_AMOUNT));
    if h.len() != EC_CIPHERTEXT || i.len() != EC_CIPHERTEXT || a.is_some_and(|a| a.len() != EC_CIPHERTEXT) {
        return Err(tem("temBAD_CIPHERTEXT"));
    }
    if !ec_ciphertext(h) || !ec_ciphertext(i) || a.is_some_and(|a| !ec_ciphertext(a)) {
        return Err(tem("temBAD_CIPHERTEXT"));
    }
    Ok(())
}

/// ConfidentialMPTConvert (`T/ConfidentialMPTConvert.cpp:118-187`).
fn convert(top: &[Field<'_>], lattice: Option<bool>) -> Result<(), Refusal> {
    if submitter_is_issuer(top) {
        return Err(tem_because("temMALFORMED", "the issuer cannot convert"));
    }
    let amount = u64_of(top, MPT_AMOUNT).unwrap_or(0);
    if amount > MAX_MPT_AMOUNT {
        return Err(tem("temBAD_AMOUNT"));
    }
    match lattice {
        Some(true) => {
            if amount > MAX_LATTICE_AMOUNT {
                return Err(tem_because("temBAD_AMOUNT", "a lattice amount is at most 2^32 - 1"));
            }
            refuse(top, &[HOLDER_AMOUNT, ISSUER_AMOUNT, AUDITOR_AMOUNT, BLINDING_FACTOR])?;
            if has(top, HOLDER_KEY) != has(top, ZK_PROOF) {
                return Err(tem_because("temMALFORMED", "a holder key comes with its register proof"));
            }
            if let Some(k) = val(top, HOLDER_KEY) {
                if !is_key(k) || !proof_ok(top) {
                    return Err(tem_because("temMALFORMED", "the holder key or the proof"));
                }
            }
        }
        Some(false) => {
            require(top, &[HOLDER_AMOUNT, ISSUER_AMOUNT, BLINDING_FACTOR])?;
            match val(top, HOLDER_KEY) {
                Some(k) => {
                    if !ec_point(k) || len(top, ZK_PROOF) != EC_SCHNORR_PROOF {
                        return Err(tem("temMALFORMED"));
                    }
                }
                None if has(top, ZK_PROOF) => return Err(tem("temMALFORMED")),
                None => {}
            }
            encrypted_amount_format(top)?;
        }
        None => {}
    }
    Ok(())
}

/// ConfidentialMPTMergeInbox (`T/ConfidentialMPTMergeInbox.cpp:66-97`).
fn merge_inbox(top: &[Field<'_>], lattice: Option<bool>) -> Result<(), Refusal> {
    if submitter_is_issuer(top) {
        return Err(tem_because("temMALFORMED", "the issuer cannot merge"));
    }
    match lattice {
        Some(false) => refuse(top, &[HOLDER_AMOUNT, ISSUER_AMOUNT, ZK_PROOF]),
        Some(true) => {
            let refresh = has(top, HOLDER_AMOUNT);
            if has(top, ISSUER_AMOUNT) != refresh || has(top, ZK_PROOF) != refresh {
                return Err(tem_because("temMALFORMED", "a refresh has HolderEncryptedAmount, IssuerEncryptedAmount and ZKProof"));
            }
            if !refresh {
                return Ok(());
            }
            let joined = [val(top, HOLDER_AMOUNT).unwrap_or_default(), val(top, ISSUER_AMOUNT).unwrap_or_default()].concat();
            if len(top, ISSUER_AMOUNT) != POLY_BYTES || !is_encryption(&joined, 2) {
                return Err(tem("temBAD_CIPHERTEXT"));
            }
            if !proof_ok(top) {
                return Err(tem_because("temMALFORMED", "the proof's length"));
            }
            Ok(())
        }
        None => Ok(()),
    }
}

/// ConfidentialMPTConvertBack (`T/ConfidentialMPTConvertBack.cpp:29-82`).
fn convert_back(top: &[Field<'_>], lattice: Option<bool>) -> Result<(), Refusal> {
    if submitter_is_issuer(top) {
        return Err(tem_because("temMALFORMED", "the issuer cannot convert back"));
    }
    let amount = u64_of(top, MPT_AMOUNT).unwrap_or(0);
    if amount == 0 || amount > MAX_MPT_AMOUNT {
        return Err(tem("temBAD_AMOUNT"));
    }
    match lattice {
        Some(true) => {
            if amount > MAX_LATTICE_AMOUNT {
                return Err(tem_because("temBAD_AMOUNT", "a lattice amount is at most 2^32 - 1"));
            }
            refuse(top, &[HOLDER_AMOUNT, ISSUER_AMOUNT, AUDITOR_AMOUNT, BLINDING_FACTOR, BALANCE_COMMITMENT])?;
            if !proof_ok(top) {
                return Err(tem_because("temMALFORMED", "the proof's length"));
            }
        }
        Some(false) => {
            require(top, &[HOLDER_AMOUNT, ISSUER_AMOUNT, BLINDING_FACTOR, BALANCE_COMMITMENT])?;
            if !ec_point(val(top, BALANCE_COMMITMENT).unwrap_or_default()) {
                return Err(tem("temMALFORMED"));
            }
            encrypted_amount_format(top)?;
            if len(top, ZK_PROOF) != EC_CONVERT_BACK_PROOF {
                return Err(tem("temMALFORMED"));
            }
        }
        None => {}
    }
    Ok(())
}

/// `credentials::checkFields` (`CH:131-164`).
fn credential_fields(top: &[Field<'_>]) -> Result<(), Refusal> {
    let Some(ids) = val(top, CREDENTIAL_IDS) else { return Ok(()) };
    let n = ids.len() / 32;
    if n == 0 || n > 8 {
        return Err(tem_because("temMALFORMED", "the CredentialIDs array's size"));
    }
    let list: Vec<&[u8]> = ids.chunks(32).collect();
    if amendment_enabled("fixCleanup3_4_0") == Some(true) && list.iter().any(|c| c.iter().all(|b| *b == 0)) {
        return Err(tem_because("temMALFORMED", "a zero credential ID"));
    }
    if list.iter().collect::<HashSet<_>>().len() != list.len() {
        return Err(tem_because("temMALFORMED", "duplicate credential IDs"));
    }
    Ok(())
}

/// ConfidentialMPTSend (`T/ConfidentialMPTSend.cpp:34-119`).
fn send(top: &[Field<'_>], lattice: Option<bool>) -> Result<(), Refusal> {
    let (a, d, i) = (acct(top, ACCOUNT), acct(top, DESTINATION), id_issuer(top));
    if a.is_some() && (a == i || a == d) || d.is_some() && d == i {
        return Err(tem_because("temMALFORMED", "the issuer, the sender and the destination must differ"));
    }
    match lattice {
        Some(true) => {
            refuse(top, &[AUDITOR_AMOUNT, AMOUNT_COMMITMENT, BALANCE_COMMITMENT])?;
            let joined = [SENDER_AMOUNT, DESTINATION_AMOUNT, ISSUER_AMOUNT].map(|f| val(top, f).unwrap_or_default()).concat();
            if len(top, DESTINATION_AMOUNT) != POLY_BYTES || len(top, ISSUER_AMOUNT) != POLY_BYTES || !is_encryption(&joined, 3) {
                return Err(tem("temBAD_CIPHERTEXT"));
            }
            if !proof_ok(top) {
                return Err(tem_because("temMALFORMED", "the proof's length"));
            }
            credential_fields(top)
        }
        Some(false) => {
            require(top, &[AMOUNT_COMMITMENT, BALANCE_COMMITMENT])?;
            let amounts = [SENDER_AMOUNT, DESTINATION_AMOUNT, ISSUER_AMOUNT].map(|f| val(top, f).unwrap_or_default());
            let auditor = val(top, AUDITOR_AMOUNT);
            if amounts.iter().any(|x| x.len() != EC_CIPHERTEXT) || auditor.is_some_and(|x| x.len() != EC_CIPHERTEXT) {
                return Err(tem("temBAD_CIPHERTEXT"));
            }
            if len(top, ZK_PROOF) != EC_SEND_PROOF {
                return Err(tem("temMALFORMED"));
            }
            if !ec_point(val(top, BALANCE_COMMITMENT).unwrap_or_default()) || !ec_point(val(top, AMOUNT_COMMITMENT).unwrap_or_default()) {
                return Err(tem("temMALFORMED"));
            }
            if amounts.iter().any(|x| !ec_ciphertext(x)) || auditor.is_some_and(|x| !ec_ciphertext(x)) {
                return Err(tem("temBAD_CIPHERTEXT"));
            }
            credential_fields(top)
        }
        None => Ok(()),
    }
}

/// ConfidentialMPTClawback (`T/ConfidentialMPTClawback.cpp:44-88`).
fn clawback(top: &[Field<'_>], lattice: Option<bool>) -> Result<(), Refusal> {
    let a = acct(top, ACCOUNT);
    if a.is_some() && a != id_issuer(top) {
        return Err(tem_because("temMALFORMED", "only the issuer claws back"));
    }
    if a.is_some() && a == acct(top, HOLDER) {
        return Err(tem_because("temMALFORMED", "the issuer cannot claw back from itself"));
    }
    let amount = u64_of(top, MPT_AMOUNT).unwrap_or(0);
    if amount == 0 || amount > MAX_MPT_AMOUNT {
        return Err(tem("temBAD_AMOUNT"));
    }
    match lattice {
        Some(true) => {
            if amount > MAX_LATTICE_AMOUNT {
                return Err(tem_because("temBAD_AMOUNT", "a lattice amount is at most 2^32 - 1"));
            }
            let f = val(top, ZK_PROOF).unwrap_or_default();
            if f.len() <= MESSAGE_BYTES || !proof_length_ok(f.len() - MESSAGE_BYTES) {
                return Err(tem_because("temMALFORMED", "the proof and message's length"));
            }
            let Some(m) = message(&f[f.len() - MESSAGE_BYTES..]) else {
                return Err(tem_because("temMALFORMED", "a message byte above 46"));
            };
            if i128::from(message_value(m)) != i128::from(amount) {
                return Err(tem_because("temBAD_AMOUNT", "the message's value is not MPTAmount"));
            }
            Ok(())
        }
        Some(false) if len(top, ZK_PROOF) != EC_CLAWBACK_PROOF => Err(tem("temMALFORMED")),
        _ => Ok(()),
    }
}

/// MPTokenIssuanceSet's confidential lines (`T/MPTokenIssuanceSet.cpp:70-73`, `:142-180`); its other rules are not
/// ported (the doc's §0.5).
fn issuance_set(top: &[Field<'_>], lattice: Option<bool>) -> Result<(), Refusal> {
    let enable_privacy = flags_of(top) & TF_MPT_SET_CAN_HOLD_CONFIDENTIAL != 0;
    let immutable_privacy = u32_of(top, IMMUTABLE_FLAGS).is_some_and(|f| f & TIF_MPT_CAN_HOLD_CONFIDENTIAL != 0);
    let (issuer_key, auditor_key) = (has(top, ISSUER_KEY), has(top, AUDITOR_KEY));
    if (issuer_key || auditor_key || enable_privacy || immutable_privacy) && amendment_enabled("ConfidentialTransfer") == Some(false) {
        return Err(tem("temDISABLED"));
    }
    if has(top, HOLDER) && (issuer_key || auditor_key) {
        return Err(tem("temMALFORMED"));
    }
    if auditor_key && !issuer_key && amendment_enabled("ConfidentialMPTKeyRotation") == Some(false) {
        return Err(tem("temMALFORMED"));
    }
    match lattice {
        Some(true) => {
            if auditor_key || issuer_key != has(top, ZK_PROOF) {
                return Err(tem_because("temMALFORMED", "a lattice issuer key comes with its register proof; no auditor"));
            }
            if issuer_key && (!is_key(val(top, ISSUER_KEY).unwrap_or_default()) || !proof_ok(top)) {
                return Err(tem_because("temMALFORMED", "the issuer key or the proof"));
            }
            Ok(())
        }
        Some(false) => {
            if has(top, ZK_PROOF) {
                return Err(tem("temMALFORMED"));
            }
            for k in [ISSUER_KEY, AUDITOR_KEY] {
                if val(top, k).is_some_and(|k| !ec_point(k)) {
                    return Err(tem("temMALFORMED"));
                }
            }
            Ok(())
        }
        None => Ok(()),
    }
}

/// `ConfidentialMPTMigrate::preflight` (`ConfidentialMPTMigrate.cpp:58-80`, `c755b98`'s), in its order: not by the
/// issuer (`temMALFORMED`); `HolderEncryptionKey` a lattice key (`temMALFORMED`); `IssuerEncryptedAmount` one part
/// and the joined encryption decoding (`temBAD_CIPHERTEXT`); `ZKProof` the 223,290-byte receipt, then a register proof
/// of 1 to 49,152 bytes (`temMALFORMED`).
fn migrate(top: &[Field<'_>]) -> Result<(), Refusal> {
    if submitter_is_issuer(top) {
        return Err(tem_because("temMALFORMED", "the issuer holds no confidential balance"));
    }
    if !key_ok(top, HOLDER_KEY) {
        return Err(tem_because("temMALFORMED", "HolderEncryptionKey is not a lattice key"));
    }
    let (h, i) = (val(top, HOLDER_AMOUNT).unwrap_or_default(), val(top, ISSUER_AMOUNT).unwrap_or_default());
    if i.len() != POLY_BYTES || !is_encryption(&[h, i].concat(), 2) {
        return Err(tem("temBAD_CIPHERTEXT"));
    }
    if xrpl_zk::transaction::migrate::split_proof(val(top, ZK_PROOF).unwrap_or_default()).is_none() {
        return Err(tem_because("temMALFORMED", "ZKProof is not the receipt and a register proof"));
    }
    Ok(())
}

// ---- E3: the fee ---------------------------------------------------------------------------------------------------

/// The extra base fees the type adds (`calculateBaseFee(view, tx, m)`, `Transactor.cpp:586-593`): `kConfidentialFee
/// Multiplier` 9, `kLatticeFeeMultiplier` 34 (`Protocol.h:658`, `:694`). Unknown rules: the off table, the lower floor.
/// None for another type. The ballot types: [`ballot::fee_multiplier`].
pub(crate) fn fee_multiplier(top: &[Field<'_>], tt: u16) -> Option<u64> {
    if applies() && is_ballot(tt) {
        return Some(ballot::fee_multiplier(tt));
    }
    if !applies() || !is_confidential(tt) {
        return None;
    }
    let lattice = lattice() == Some(true);
    Some(match tt {
        TT_CONVERT | TT_MIRROR_UPDATE | TT_HOLDER_KEY_UPDATE => 9,
        TT_MERGE_INBOX if lattice && has(top, ZK_PROOF) => 34,
        TT_MERGE_INBOX => 9,
        TT_CONVERT_BACK | TT_SEND | TT_CLAWBACK if lattice => 34,
        TT_CONVERT_BACK | TT_SEND | TT_CLAWBACK => 9,
        TT_ISSUANCE_SET if lattice && has(top, ZK_PROOF) => 9,
        // `ConfidentialMPTMigrate::calculateBaseFee`: kLatticeFeeMultiplier, always (it exists only under the lattice
        // rules).
        TT_MIGRATE => 34,
        _ => 0,
    })
}

// ---- E5 and E6: the state checks and the prediction ------------------------------------------------------------------

/// What the engine predicts xrpld's result will be for a transaction it calls `Valid` (E6's plumbing).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Prediction {
    /// Not a confidential transaction (or the profile is not AlphaNet's): nothing predicted.
    None,
    /// The code xrpld will apply, with why: `"tecNO_PERMISSION: …"`, or `"tesSUCCESS"`.
    Code(String),
    /// The engine stops before the result: a proof it does not verify, a rule it does not port, or rules it cannot see.
    Unknown(String),
}

type Step = Result<Prediction, Prediction>;

fn tec(code: &str, why: &str) -> Prediction {
    Prediction::Code(format!("{code}: {why}"))
}

fn unknown(why: &str) -> Prediction {
    Prediction::Unknown(why.to_string())
}


/// The parent close time of the ledger a transaction would apply in, in seconds since the XRPL epoch (L7): xrpld's
/// `view.header().parentCloseTime`, which judges a credential's `Expiration` in `doApply` (`CH:39-46`). The engine's
/// state has no ledger header; whoever installs the state gives its close time (`pq_mempool_check`: the closed ledger's
/// `close_time`, the open ledger's `parent_close_time`). `u64::MAX`: not known.
static PARENT_CLOSE_TIME: AtomicU64 = AtomicU64::new(u64::MAX);

/// See [`PARENT_CLOSE_TIME`]: `None` when not known.
pub fn set_parent_close_time(seconds: Option<u32>) {
    PARENT_CLOSE_TIME.store(seconds.map_or(u64::MAX, u64::from), Ordering::Relaxed);
}

pub(crate) fn parent_close_time() -> Option<u32> {
    u32::try_from(PARENT_CLOSE_TIME.load(Ordering::Relaxed)).ok()
}

/// One credential a transaction names (L7): its issuer, type and expiration.
struct Credential {
    issuer: [u8; 20],
    kind: Vec<u8>,
    expiration: Option<u32>,
}

/// `credentials::valid` (`CH:167-206`): each of `CredentialIDs` names a Credential (a typed read: another entry at the
/// key is none) whose Subject is `subject` and which is accepted, else `tecBAD_CREDENTIALS`; the expiry waits for
/// `doApply`. A zero ID was refused in preflight under fixCleanup3_4_0 (`CH:53-71`); without it, it names nothing.
/// `None`: the transaction names no credentials.
fn valid_credentials(c: &Ctx<'_>, top: &[Field<'_>], subject: &[u8; 20]) -> Result<Option<Vec<Credential>>, Prediction> {
    let Some(ids) = val(top, CREDENTIAL_IDS) else { return Ok(None) };
    let mut out = Vec::new();
    for id in ids.chunks(32) {
        let key: [u8; 32] = id.try_into().map_err(|_| unknown("a credential ID is not 32 bytes (refused in preflight)"))?;
        let Some(raw) = read(c.state, &key, LT_CREDENTIAL) else {
            return Err(tec("tecBAD_CREDENTIALS", "a credential does not exist"));
        };
        let f = fields(&raw).unwrap_or_default();
        need(acct(&f, SUBJECT) == Some(*subject), "tecBAD_CREDENTIALS", "a credential is not the sender's")?;
        need(flags_of(&f) & LSF_ACCEPTED != 0, "tecBAD_CREDENTIALS", "a credential is not accepted")?;
        let (Some(issuer), Some(kind)) = (acct(&f, ISSUER), val(&f, CREDENTIAL_TYPE)) else {
            return Err(unknown("a credential without its Issuer or CredentialType (both required)"));
        };
        out.push(Credential { issuer, kind: kind.to_vec(), expiration: u32_of(&f, EXPIRATION) });
    }
    Ok(Some(out))
}

/// `checkDepositPreauth` (`CH:372-401`) for a sender that is not the destination: a destination under DepositAuth takes
/// the sender preauthorized by account, or, when the transaction names credentials, by their sorted, distinct
/// (Issuer, CredentialType) pairs (`authorizedDepositPreauth`, `CH:226-252`; `keylet::depositPreauth(owner, sorted)`);
/// else `tecNO_PERMISSION`.
fn deposit_preauth(c: &Ctx<'_>, dest: &[u8; 20], sender: &[u8; 20], creds: Option<&[Credential]>) -> Result<(), Prediction> {
    if read(c.state, &xrpl_ledger::ledger::keylet::deposit_preauth_key(dest, sender).0, LT_DEPOSIT_PREAUTH).is_some() {
        return Ok(());
    }
    let Some(creds) = creds else {
        return Err(tec("tecNO_PERMISSION", "the destination has not preauthorized the sender"));
    };
    let mut sorted: Vec<([u8; 20], Vec<u8>)> = creds.iter().map(|x| (x.issuer, x.kind.clone())).collect();
    sorted.sort();
    let n = sorted.len();
    sorted.dedup();
    if sorted.len() != n {
        // Two credentials of one subject with one issuer and type are one key: unreachable after valid().
        return Err(unknown("two credentials with one issuer and type (xrpld: tefINTERNAL)"));
    }
    let key = xrpl_ledger::ledger::keylet::deposit_preauth_credentials_key(dest, &sorted);
    need(read(c.state, &key.0, LT_DEPOSIT_PREAUTH).is_some(), "tecNO_PERMISSION", "the destination has not preauthorized these credentials")
}

/// `doApply`'s `cleanupExpiredCredentials` (`T/ConfidentialMPTSend.cpp:418-423`, `CH:404-418`, `checkExpired`
/// `CH:39-46`): a credential whose `Expiration` is before the parent close time is deleted and the result is
/// `tecEXPIRED` (xrpld keeps the deletion). Unknown when a credential expires and the close time is not known.
fn expired_credentials(creds: Option<&[Credential]>) -> Result<bool, Prediction> {
    let expirations: Vec<u32> = creds.unwrap_or_default().iter().filter_map(|x| x.expiration).collect();
    if expirations.is_empty() {
        return Ok(false);
    }
    let Some(now) = parent_close_time() else {
        return Err(unknown("a credential's Expiration needs the parent close time, which is not known here"));
    };
    Ok(expirations.iter().any(|e| now > *e))
}

/// The lattice verifications this process has made (L4): how many, and their time measured inside the check.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VerifyTiming {
    /// Verifications made.
    pub count: u64,
    /// The last one's time, in nanoseconds.
    pub last_ns: u64,
    /// The longest, in nanoseconds.
    pub max_ns: u64,
    /// All of them together, in nanoseconds.
    pub total_ns: u64,
}

static VERIFY_COUNT: AtomicU64 = AtomicU64::new(0);
static VERIFY_LAST_NS: AtomicU64 = AtomicU64::new(0);
static VERIFY_MAX_NS: AtomicU64 = AtomicU64::new(0);
static VERIFY_TOTAL_NS: AtomicU64 = AtomicU64::new(0);

/// The lattice verifications so far ([`VerifyTiming`]).
pub fn verify_timing() -> VerifyTiming {
    VerifyTiming {
        count: VERIFY_COUNT.load(Ordering::Relaxed),
        last_ns: VERIFY_LAST_NS.load(Ordering::Relaxed),
        max_ns: VERIFY_MAX_NS.load(Ordering::Relaxed),
        total_ns: VERIFY_TOTAL_NS.load(Ordering::Relaxed),
    }
}

/// One verification, timed inside the check (L4 §0.5). It blocks for tens of milliseconds (a Send): a live listener
/// that ever predicts must call it off its networking threads (§0.2).
fn timed(verify: impl FnOnce() -> bool) -> bool {
    let start = Instant::now();
    let ok = verify();
    let ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
    VERIFY_COUNT.fetch_add(1, Ordering::Relaxed);
    VERIFY_LAST_NS.store(ns, Ordering::Relaxed);
    VERIFY_MAX_NS.fetch_max(ns, Ordering::Relaxed);
    VERIFY_TOTAL_NS.fetch_add(ns, Ordering::Relaxed);
    ok
}

/// A proof checked: [`timed`], or with the in-flight overlay on the verdict kept for the same statement
/// (`ledger_overlay::proof`; `parts` are every public input of the relation).
fn checked(relation: &str, parts: &[&[u8]], verify: impl FnOnce() -> bool) -> bool {
    super::ledger_overlay::proof(relation, parts, || timed(verify))
}

/// A field's bytes, or none.
fn bytes<'a>(o: &[Field<'a>], f: F) -> &'a [u8] {
    val(o, f).unwrap_or_default()
}

/// A proof's verdict (L4 §1): `tesSUCCESS` when it verifies (the last preclaim step), else `tecBAD_PROOF`.
fn proof_verdict(relation: &str, ok: bool) -> Prediction {
    if ok {
        Prediction::Code("tesSUCCESS".into())
    } else {
        tec("tecBAD_PROOF", &format!("the {relation} proof does not verify"))
    }
}

/// The number a context holds: `STTx::getSeqProxy().value()` (`STTx.cpp:209-223`): `Sequence` if not 0, else
/// `TicketSequence` if present, else 0.
fn seq_proxy(top: &[Field<'_>]) -> u32 {
    match u32_of(top, SEQUENCE).unwrap_or(0) {
        0 => u32_of(top, TICKET_SEQUENCE).unwrap_or(0),
        seq => seq,
    }
}

/// The proving MPToken's `ConfidentialBalanceVersion`, 0 when absent.
fn version(m: &[Field<'_>]) -> u32 {
    u32_of(m, VERSION).unwrap_or(0)
}

fn lt_key(o: &[Field<'_>], f: F) -> Option<xrpl_lattice::wire::PublicKey> {
    val(o, f).and_then(xrpl_lattice::wire::decode_public_key)
}

fn lt_ct(o: &[Field<'_>], f: F) -> Option<xrpl_lattice::wire::Ciphertext> {
    val(o, f).and_then(xrpl_lattice::wire::decode_ciphertext)
}

/// `readLatticeEncryption` (`CT:478-487`): the parts' fields joined, decoded with that many parts.
fn lt_encryption(top: &[Field<'_>], parts: &[F]) -> Option<xrpl_lattice::wire::Encryption> {
    let joined: Vec<u8> = parts.iter().flat_map(|f| val(top, *f).unwrap_or_default().iter().copied()).collect();
    xrpl_lattice::wire::decode_encryption(&joined, parts.len())
}

/// The engine's checks accepted bytes the SDK's decoder refuses: never a code (L4 §0.6).
fn decoders_disagree(what: &str) -> Prediction {
    unknown(&format!("the SDK's decoder refuses {what}, which the engine's checks accepted"))
}

/// An entry of `ty` at `key`, or None (another type at the key is no entry: xrpld's typed read).
fn read(state: State<'_>, key: &[u8; 32], ty: u16) -> Option<Vec<u8>> {
    let b = state(key)?;
    let f = fields(&b)?;
    (get(&f, 1, 1).and_then(|x| be_u16(x.value)) == Some(ty)).then_some(b)
}

fn root(state: State<'_>, id: &[u8; 20]) -> Option<Vec<u8>> {
    read(state, &xrpl_ledger::ledger::keylet::account_root_key(id).0, LT_ACCOUNT_ROOT)
}

fn amendment_on(name: &str) -> bool {
    amendment_enabled(name) == Some(true)
}

/// What the checks share: the issuance (read), its key, the issuer.
struct Ctx<'s> {
    state: State<'s>,
    /// The `MPTokenIssuanceID` (24 bytes).
    id: [u8; 24],
    iss_raw: Vec<u8>,
    iss_key: xrpl_core::types::Hash256,
    issuer: [u8; 20],
}

impl Ctx<'_> {
    fn iss(&self) -> Vec<Field<'_>> {
        fields(&self.iss_raw).unwrap_or_default()
    }
    fn mptoken(&self, holder: &[u8; 20]) -> Option<Vec<u8>> {
        read(self.state, &xrpl_ledger::ledger::keylet::mptoken_key(&self.iss_key, holder).0, LT_MPTOKEN)
    }
    fn can_hold(&self) -> bool {
        flags_of(&self.iss()) & LSF_MPT_CAN_HOLD_CONFIDENTIAL != 0
    }
    fn is_vault_share(&self) -> bool {
        amendment_enabled("SingleAssetVault") != Some(false)
            && (has(&self.iss(), REFERENCE_HOLDING)
                || root(self.state, &self.issuer).is_some_and(|r| fields(&r).is_some_and(|f| has(&f, VAULT_ID))))
    }

    /// `checkFrozen` (`TH:100-103`, `MH:77-86`): the issuance locked, the account's MPToken locked; a vault share's
    /// freeze (`View.cpp:73-176`) is not ported.
    fn check_frozen(&self, account: &[u8; 20]) -> Result<(), Prediction> {
        if flags_of(&self.iss()) & LSF_MPT_LOCKED != 0 {
            return Err(tec("tecLOCKED", "the issuance is locked"));
        }
        if let Some(m) = self.mptoken(account) {
            if flags_of(&fields(&m).unwrap_or_default()) & LSF_MPT_LOCKED != 0 {
                return Err(tec("tecLOCKED", "the MPToken is locked"));
            }
        }
        if self.is_vault_share() {
            return Err(unknown("a vault share's freeze is not ported"));
        }
        Ok(())
    }

    /// `requireAuth`, Legacy (`MH:390-500`).
    fn require_auth(&self, account: &[u8; 20]) -> Result<(), Prediction> {
        if *account == self.issuer {
            return Ok(());
        }
        let pseudo = root(self.state, account).is_some_and(|r| fields(&r).is_some_and(|f| PSEUDO.iter().any(|p| has(&f, *p))));
        if pseudo || self.is_vault_share() {
            return Err(unknown("a pseudo-account's or a vault share's authorization is not ported"));
        }
        let Some(m) = self.mptoken(account) else { return Err(tec("tecNO_AUTH", "no MPToken")) };
        let iss = self.iss();
        if has(&iss, DOMAIN_ID) {
            return Err(unknown("a domain's credentials (credentials::validDomain) are not ported"));
        }
        if flags_of(&iss) & LSF_MPT_REQUIRE_AUTH != 0 && flags_of(&fields(&m).unwrap_or_default()) & LSF_MPT_AUTHORIZED == 0 {
            return Err(tec("tecNO_AUTH", "the MPToken is not authorized"));
        }
        Ok(())
    }

    /// `areMirrorsCurrent` (`CT:502-535`), checked under ConfidentialMPTKeyRotation.
    fn mirrors_current(&self, m: &[Field<'_>]) -> bool {
        let iss = self.iss();
        let issuer_current = has(m, MIRROR) && u32_of(m, ISSUER_MIRROR_EPOCH).unwrap_or(0) == u32_of(&iss, ISSUER_KEY_EPOCH).unwrap_or(0);
        let auditor_current = !has(&iss, AUDITOR_KEY)
            || has(m, AUDITOR_BALANCE) && u32_of(m, AUDITOR_MIRROR_EPOCH).unwrap_or(0) == u32_of(&iss, AUDITOR_KEY_EPOCH).unwrap_or(0);
        issuer_current && auditor_current
    }
}

fn adds(m: &[Field<'_>]) -> u8 {
    val(m, CONFIDENTIAL_ADDS).and_then(|v| v.first().copied()).unwrap_or(0)
}

fn key_ok(o: &[Field<'_>], f: F) -> bool {
    val(o, f).is_some_and(is_key)
}

fn ct_ok(o: &[Field<'_>], f: F) -> bool {
    val(o, f).is_some_and(is_ciphertext)
}

/// The prediction for a transaction the checks before it call `Valid` (E5): each type's `preclaim` in xrpld's order,
/// up to its proof. Only under the lattice rules; with them off or unknown, or without a ledger, nothing is predicted.
/// The ballot types, with or without the lattice rules: [`ballot::predict`].
pub(crate) fn predict(top: &[Field<'_>], tt: u16, state: State<'_>) -> Prediction {
    if applies() && is_ballot(tt) {
        return ballot::predict(top, tt, state);
    }
    if !applies() || !is_confidential(tt) {
        return Prediction::None;
    }
    match lattice() {
        Some(true) => {}
        Some(false) => return unknown("the lattice rules are off: EC proofs and EC preclaim are not checked"),
        None => return unknown("the rules are unknown (no ledger read)"),
    }
    if super::preclaim::read_fees(state).is_none() {
        return unknown("no ledger state");
    }
    let (Some(account), Some(id)) = (acct(top, ACCOUNT), issuance_id(top)) else {
        return unknown("no Account or MPTokenIssuanceID");
    };
    // Send and Clawback read an account before the issuance.
    if tt == TT_SEND {
        let Some(dest) = acct(top, DESTINATION) else { return unknown("no Destination") };
        let Some(d) = root(state, &dest) else { return tec("tecNO_TARGET", "the destination does not exist") };
        if flags_of(&fields(&d).unwrap_or_default()) & LSF_REQUIRE_DEST_TAG != 0 && !has(top, DESTINATION_TAG) {
            return tec("tecDST_TAG_NEEDED", "the destination requires a tag");
        }
    }
    if tt == TT_CLAWBACK {
        let Some(holder) = acct(top, HOLDER) else { return unknown("no Holder") };
        if root(state, &holder).is_none() {
            return tec("tecNO_TARGET", "the holder does not exist");
        }
    }
    let iss_key = xrpl_ledger::ledger::keylet::mpt_issuance_key(&id);
    let Some(iss_raw) = read(state, &iss_key.0, LT_MPTOKEN_ISSUANCE) else {
        return tec("tecOBJECT_NOT_FOUND", "no MPTokenIssuance");
    };
    let issuer = fields(&iss_raw).and_then(|f| acct(&f, ISSUER)).unwrap_or_default();
    let c = Ctx { state, id, iss_raw, iss_key, issuer };
    let step = match tt {
        TT_CONVERT => convert_claim(top, &c, &account),
        TT_MERGE_INBOX => merge_claim(top, &c, &account),
        TT_CONVERT_BACK => convert_back_claim(top, &c, &account),
        TT_SEND => send_claim(top, &c, &account),
        TT_CLAWBACK => clawback_claim(top, &c, &account),
        TT_ISSUANCE_SET => issuance_set_claim(top, &c, &account),
        TT_MIGRATE => migrate_claim(top, &c, &account),
        _ => Ok(unknown("no lattice form")),
    };
    step.unwrap_or_else(|p| p)
}

fn need(ok: bool, code: &str, why: &str) -> Result<(), Prediction> {
    if ok {
        Ok(())
    } else {
        Err(tec(code, why))
    }
}

/// The auditor rule of Convert, ConvertBack and Send: the issuance has an auditor key exactly when the transaction has
/// an auditor amount (lattice: never, since an auditor amount is refused in preflight and no lattice issuance has an
/// auditor key).
fn auditor_matches(top: &[Field<'_>], c: &Ctx<'_>) -> Result<(), Prediction> {
    need(has(&c.iss(), AUDITOR_KEY) == has(top, AUDITOR_AMOUNT), "tecNO_PERMISSION", "the auditor key and amount")
}

/// ConfidentialMPTConvert (`T/ConfidentialMPTConvert.cpp:196-289`, `:37-73`).
fn convert_claim(top: &[Field<'_>], c: &Ctx<'_>, account: &[u8; 20]) -> Step {
    let iss = c.iss();
    need(c.can_hold() && has(&iss, ISSUER_KEY), "tecNO_PERMISSION", "no confidential balances or no issuer key")?;
    auditor_matches(top, c)?;
    let Some(m_raw) = c.mptoken(account) else { return Err(tec("tecOBJECT_NOT_FOUND", "no MPToken")) };
    let m = fields(&m_raw).unwrap_or_default();
    if amendment_on("ConfidentialMPTKeyRotation") && has(&m, MIRROR) && !c.mirrors_current(&m) {
        return Err(tec("tecNO_PERMISSION", "the mirrors are not current"));
    }
    c.check_frozen(account)?;
    c.require_auth(account)?;
    // `accountHolds` (`TH:441-519`): the MPTAmount less an active vote lock, at least 0 (`TH:506-512`).
    let locked = vote_lock(c.state, &m)?;
    let amount = u64_of(top, MPT_AMOUNT).unwrap_or(0);
    let held = u64_of(&m, MPT_AMOUNT).unwrap_or(0).saturating_sub(locked);
    need(held >= amount, "tecINSUFFICIENT_FUNDS", "MPTAmount less an active vote lock below the amount")?;
    let (on_ledger, in_tx) = (has(&m, HOLDER_KEY), has(top, HOLDER_KEY));
    need(on_ledger || in_tx, "tecNO_PERMISSION", "no holder key")?;
    need(!(on_ledger && in_tx), "tecDUPLICATE", "a holder key is registered already")?;
    let coa = u64_of(&iss, COA).unwrap_or(0);
    need(coa.saturating_add(amount) <= MAX_LATTICE_AMOUNT, "tecLIMIT_EXCEEDED", "the confidential outstanding amount")?;
    need(key_ok(&iss, ISSUER_KEY), "tecNO_PERMISSION", "the issuer key does not decode")?;
    if has(&m, INBOX) {
        need(ct_ok(&m, INBOX) && ct_ok(&m, MIRROR), "tecNO_PERMISSION", "the inbox or the mirror does not decode")?;
        need(adds(&m) < MAX_ADDS, "tecLIMIT_EXCEEDED", "ConfidentialAdds is 23")?;
    }
    if !in_tx {
        return Ok(Prediction::Code("tesSUCCESS".into()));
    }
    // L4 §1.1: the register proof (`:60-72`); a key that does not decode is `tecBAD_PROOF` too.
    let context = xrpl_lattice::context::convert(account, &c.id, seq_proxy(top));
    let proof = val(top, ZK_PROOF).unwrap_or_default();
    let ok = lt_key(top, HOLDER_KEY).is_some_and(|key| {
        checked("register", &[proof, &context, bytes(top, HOLDER_KEY)], || xrpl_lattice::verify::register(proof, &context, &key))
    });
    Ok(proof_verdict("register", ok))
}

/// ConfidentialVoting's vote lock on an MPToken `m` (`activeVoteLock`, `TH:417-438`; GAP E,
/// `docs/post-quantum/vote-lock-2026-12-17.md` §3): its `VoteLockedAmount` while ConfidentialVoting is on, it names a
/// `BallotID`, a Ballot is at that key (a typed read) and the parent close time is before the Ballot's `CloseTime`;
/// else 0. Unknown when a lock may apply and the parent close time is not known.
fn vote_lock(state: State<'_>, m: &[Field<'_>]) -> Result<u64, Prediction> {
    let (Some(locked), Some(id)) = (u64_of(m, VOTE_LOCKED), val(m, BALLOT_ID)) else { return Ok(0) };
    match amendment_enabled("ConfidentialVoting") {
        Some(true) => {}
        Some(false) => return Ok(0),
        None => return Err(unknown("ConfidentialVoting is not known (no ledger read)")),
    }
    let Ok(key) = <[u8; 32]>::try_from(id) else { return Err(unknown("a BallotID that is not 32 bytes")) };
    let Some(ballot) = read(state, &key, LT_BALLOT) else { return Ok(0) };
    let Some(close) = fields(&ballot).and_then(|f| u32_of(&f, CLOSE_TIME)) else {
        return Err(unknown("a Ballot without its CloseTime (a required field)"));
    };
    let Some(now) = parent_close_time() else {
        return Err(unknown("a vote lock needs the parent close time, which is not known here"));
    };
    if now >= close {
        return Ok(0);
    }
    // xrpld subtracts it as a signed 64-bit number (`TH:509-511`); a lock is a weight, at most the largest amount.
    if locked > MAX_MPT_AMOUNT {
        return Err(unknown("a VoteLockedAmount above 2^63 - 1"));
    }
    Ok(locked)
}

/// ConfidentialMPTMergeInbox (`T/ConfidentialMPTMergeInbox.cpp:110-165`, `:32-62`).
fn merge_claim(top: &[Field<'_>], c: &Ctx<'_>, account: &[u8; 20]) -> Step {
    need(c.can_hold(), "tecNO_PERMISSION", "no confidential balances")?;
    let Some(m_raw) = c.mptoken(account) else { return Err(tec("tecOBJECT_NOT_FOUND", "no MPToken")) };
    let m = fields(&m_raw).unwrap_or_default();
    need(has(&m, INBOX) && has(&m, SPENDING) && has(&m, HOLDER_KEY), "tecNO_PERMISSION", "no inbox, spending or holder key")?;
    c.check_frozen(account)?;
    c.require_auth(account)?;
    if has(top, ZK_PROOF) {
        let ok = key_ok(&m, HOLDER_KEY) && key_ok(&c.iss(), ISSUER_KEY) && ct_ok(&m, SPENDING) && ct_ok(&m, INBOX);
        need(ok, "tecNO_PERMISSION", "a key or balance does not decode")?;
        // L4 §1.3: the refresh proof (`:32-62`): the holder's spending plus inbox encrypted again.
        let (Some(holder), Some(issuer), Some(spending), Some(inbox)) =
            (lt_key(&m, HOLDER_KEY), lt_key(&c.iss(), ISSUER_KEY), lt_ct(&m, SPENDING), lt_ct(&m, INBOX))
        else {
            return Err(decoders_disagree("a key or balance"));
        };
        let Some(refresh) = lt_encryption(top, &[HOLDER_AMOUNT, ISSUER_AMOUNT]) else {
            return Err(unknown("the refresh does not decode (xrpld: tecINTERNAL, unreachable after preflight)"));
        };
        let context = xrpl_lattice::context::merge_inbox(account, &c.id, seq_proxy(top), version(&m));
        let balance = xrpl_lattice::wire::add(&spending, &inbox);
        let proof = val(top, ZK_PROOF).unwrap_or_default();
        let iss = c.iss();
        let parts = [proof, &context, bytes(&m, HOLDER_KEY), bytes(&iss, ISSUER_KEY), bytes(&m, SPENDING), bytes(&m, INBOX),
                     bytes(top, HOLDER_AMOUNT), bytes(top, ISSUER_AMOUNT)];
        let ok = checked("refresh", &parts, || xrpl_lattice::verify::refresh(proof, &context, &holder, &issuer, &balance, &refresh));
        return Ok(proof_verdict("refresh", ok));
    }
    need(ct_ok(&m, SPENDING) && ct_ok(&m, INBOX), "tecNO_PERMISSION", "the spending or inbox balance does not decode")?;
    Ok(Prediction::Code("tesSUCCESS".into()))
}

/// ConfidentialMPTConvertBack (`T/ConfidentialMPTConvertBack.cpp:219-313`, `:98-123`).
fn convert_back_claim(top: &[Field<'_>], c: &Ctx<'_>, account: &[u8; 20]) -> Step {
    let iss = c.iss();
    need(c.can_hold() && has(&iss, ISSUER_KEY), "tecNO_PERMISSION", "no confidential balances or no issuer key")?;
    auditor_matches(top, c)?;
    let Some(m_raw) = c.mptoken(account) else { return Err(tec("tecOBJECT_NOT_FOUND", "no MPToken")) };
    let m = fields(&m_raw).unwrap_or_default();
    need(has(&m, HOLDER_KEY) && has(&m, SPENDING) && has(&m, MIRROR), "tecNO_PERMISSION", "no holder key, spending or mirror")?;
    if amendment_on("ConfidentialMPTKeyRotation") && !c.mirrors_current(&m) {
        return Err(tec("tecNO_PERMISSION", "the mirrors are not current"));
    }
    let amount = u64_of(top, MPT_AMOUNT).unwrap_or(0);
    need(u64_of(&iss, COA).unwrap_or(0) >= amount, "tecINSUFFICIENT_FUNDS", "the confidential outstanding amount")?;
    c.check_frozen(account)?;
    c.require_auth(account)?;
    let ok = key_ok(&m, HOLDER_KEY) && ct_ok(&m, SPENDING) && ct_ok(&m, MIRROR);
    need(ok, "tecNO_PERMISSION", "the holder key, spending or mirror does not decode")?;
    need(adds(&m) < MAX_ADDS, "tecLIMIT_EXCEEDED", "ConfidentialAdds is 23")?;
    // L4 §1.4: the convert-back proof (`:109-120`): the stored spending less the amount (xrpld's `static_cast` to 32
    // bits; preflight kept it within them).
    let (Some(holder), Some(spending)) = (lt_key(&m, HOLDER_KEY), lt_ct(&m, SPENDING)) else {
        return Err(decoders_disagree("the holder key or the spending"));
    };
    let amount32 = u32::try_from(amount & u64::from(u32::MAX)).unwrap_or_default();
    let context = xrpl_lattice::context::convert_back(account, &c.id, seq_proxy(top), version(&m));
    let proof = val(top, ZK_PROOF).unwrap_or_default();
    let parts = [proof, &context, bytes(&m, HOLDER_KEY), bytes(&m, SPENDING), &amount32.to_be_bytes()];
    let ok = checked("convert-back", &parts, || xrpl_lattice::verify::convert_back(proof, &context, &holder, &spending, amount32));
    Ok(proof_verdict("convert-back", ok))
}

/// ConfidentialMPTSend (`T/ConfidentialMPTSend.cpp:248-394`, `:136-186`); the destination's root and tag were read
/// before the issuance ([`predict`]).
fn send_claim(top: &[Field<'_>], c: &Ctx<'_>, account: &[u8; 20]) -> Step {
    let iss = c.iss();
    let dest = acct(top, DESTINATION).unwrap_or_default();
    need(flags_of(&iss) & LSF_MPT_CAN_TRANSFER != 0, "tecNO_AUTH", "the issuance cannot be transferred")?;
    need(c.can_hold(), "tecNO_PERMISSION", "no confidential balances")?;
    need(val(&iss, TRANSFER_FEE).and_then(be_u16).unwrap_or(0) == 0, "tecNO_PERMISSION", "a transfer fee")?;
    need(has(&iss, ISSUER_KEY), "tecNO_PERMISSION", "no issuer key")?;
    auditor_matches(top, c)?;
    let Some(s_raw) = c.mptoken(account) else { return Err(tec("tecOBJECT_NOT_FOUND", "no sender MPToken")) };
    let s = fields(&s_raw).unwrap_or_default();
    need(has(&s, HOLDER_KEY) && has(&s, SPENDING) && has(&s, MIRROR), "tecNO_PERMISSION", "the sender's key, spending or mirror")?;
    let Some(d_raw) = c.mptoken(&dest) else { return Err(tec("tecOBJECT_NOT_FOUND", "no destination MPToken")) };
    let d = fields(&d_raw).unwrap_or_default();
    need(has(&d, HOLDER_KEY) && has(&d, INBOX) && has(&d, MIRROR), "tecNO_PERMISSION", "the destination's key, inbox or mirror")?;
    if amendment_on("ConfidentialMPTKeyRotation") && (!c.mirrors_current(&s) || !c.mirrors_current(&d)) {
        return Err(tec("tecNO_PERMISSION", "the mirrors are not current"));
    }
    c.check_frozen(account)?;
    c.check_frozen(&dest)?;
    c.require_auth(account)?;
    c.require_auth(&dest)?;
    // L7: the credentials (`:376-386`): valid, then the deposit preauthorization before the proof; the expiry in doApply.
    let creds = valid_credentials(c, top, account)?;
    let dest_root = root(c.state, &dest).unwrap_or_default();
    let dest_flags = flags_of(&fields(&dest_root).unwrap_or_default());
    if dest_flags & LSF_DEPOSIT_AUTH != 0 && *account != dest {
        deposit_preauth(c, &dest, account, creds.as_deref())?;
    }
    need(dest_flags & LSF_DEPOSIT_AUTH != 0, "tecNO_PERMISSION", "a lattice destination needs DepositAuth")?;
    let ok = key_ok(&s, HOLDER_KEY)
        && key_ok(&d, HOLDER_KEY)
        && key_ok(&iss, ISSUER_KEY)
        && ct_ok(&s, SPENDING)
        && ct_ok(&s, MIRROR)
        && ct_ok(&d, INBOX)
        && ct_ok(&d, MIRROR);
    need(ok, "tecNO_PERMISSION", "a key or balance does not decode")?;
    need(adds(&s) < MAX_ADDS && adds(&d) < MAX_ADDS, "tecLIMIT_EXCEEDED", "ConfidentialAdds is 23")?;
    // L4 §1.5: the send proof (`:163-183`): three keys, the sender's stored spending, the three parts; the context holds
    // the destination and the sender's version.
    let (Some(sender_key), Some(dest_key), Some(issuer_key), Some(spending)) =
        (lt_key(&s, HOLDER_KEY), lt_key(&d, HOLDER_KEY), lt_key(&iss, ISSUER_KEY), lt_ct(&s, SPENDING))
    else {
        return Err(decoders_disagree("a key or the spending"));
    };
    let Some(send) = lt_encryption(top, &[SENDER_AMOUNT, DESTINATION_AMOUNT, ISSUER_AMOUNT]) else {
        return Err(unknown("the send's parts do not decode (xrpld: tecINTERNAL, unreachable after preflight)"));
    };
    let context = xrpl_lattice::context::send(account, &c.id, seq_proxy(top), &dest, version(&s));
    let proof = val(top, ZK_PROOF).unwrap_or_default();
    let parts = [proof, &context, bytes(&s, HOLDER_KEY), bytes(&d, HOLDER_KEY), bytes(&iss, ISSUER_KEY), bytes(&s, SPENDING),
                 bytes(top, SENDER_AMOUNT), bytes(top, DESTINATION_AMOUNT), bytes(top, ISSUER_AMOUNT)];
    let ok = checked("send", &parts, || xrpl_lattice::verify::send(proof, &context, &sender_key, &dest_key, &issuer_key, &spending, &send));
    if ok && expired_credentials(creds.as_deref())? {
        return Ok(tec("tecEXPIRED", "a credential has expired (xrpld deletes it and keeps the deletion)"));
    }
    Ok(proof_verdict("send", ok))
}

/// ConfidentialMPTClawback (`T/ConfidentialMPTClawback.cpp:100-192`); the holder's root was read before the issuance.
fn clawback_claim(top: &[Field<'_>], c: &Ctx<'_>, account: &[u8; 20]) -> Step {
    let iss = c.iss();
    let holder = acct(top, HOLDER).unwrap_or_default();
    need(has(&iss, ISSUER_KEY), "tecNO_PERMISSION", "no issuer key")?;
    need(flags_of(&iss) & LSF_MPT_CAN_CLAWBACK != 0, "tecNO_PERMISSION", "the issuance cannot claw back")?;
    need(c.can_hold(), "tecNO_PERMISSION", "no confidential balances")?;
    let Some(m_raw) = c.mptoken(&holder) else { return Err(tec("tecOBJECT_NOT_FOUND", "no holder MPToken")) };
    let m = fields(&m_raw).unwrap_or_default();
    need(has(&m, MIRROR), "tecNO_PERMISSION", "no mirror")?;
    need(has(&m, HOLDER_KEY), "tecNO_PERMISSION", "no holder key")?;
    let amount = u64_of(top, MPT_AMOUNT).unwrap_or(0);
    let enough = amount <= u64_of(&iss, COA).unwrap_or(0) && amount <= u64_of(&iss, OUTSTANDING).unwrap_or(0);
    need(enough, "tecINSUFFICIENT_FUNDS", "more than the outstanding amounts")?;
    need(key_ok(&iss, ISSUER_KEY) && ct_ok(&m, MIRROR), "tecNO_PERMISSION", "the issuer key or the mirror does not decode")?;
    // L4 §1.6: the clawback proof (`:162-182`): ZKProof is the proof then the 64-byte message (`:31-40`); the context
    // holds the holder and no version.
    let field = val(top, ZK_PROOF).unwrap_or_default();
    let Some(cut) = field.len().checked_sub(MESSAGE_BYTES).filter(|n| *n > 0) else {
        return Err(unknown("ZKProof holds no proof before the message (refused in preflight)"));
    };
    let (proof, message) = field.split_at(cut);
    let Some(message) = xrpl_lattice::wire::decode_message(message) else {
        return Err(unknown("the message does not decode (xrpld: tecINTERNAL, unreachable after preflight)"));
    };
    let (Some(issuer_key), Some(mirror)) = (lt_key(&iss, ISSUER_KEY), lt_ct(&m, MIRROR)) else {
        return Err(decoders_disagree("the issuer key or the mirror"));
    };
    let context = xrpl_lattice::context::clawback(account, &c.id, seq_proxy(top), &holder);
    // `field` is the proof and the message.
    let parts = [field, &context, bytes(&iss, ISSUER_KEY), bytes(&m, MIRROR)];
    let ok = checked("clawback", &parts, || xrpl_lattice::verify::clawback(proof, &context, &issuer_key, &mirror, &message));
    Ok(proof_verdict("clawback", ok))
}

/// MPTokenIssuanceSet registering a lattice issuer key and changing nothing else (`T/MPTokenIssuanceSet.cpp:193-404`);
/// any other IssuanceSet is not predicted.
fn issuance_set_claim(top: &[Field<'_>], c: &Ctx<'_>, account: &[u8; 20]) -> Step {
    let others = [HOLDER, DOMAIN_ID, METADATA, SCHEMA, TRANSFER_FEE, IMMUTABLE_FLAGS, AUDITOR_KEY];
    if !has(top, ISSUER_KEY) || !has(top, ZK_PROOF) || others.iter().any(|f| has(top, *f)) || flags_of(top) & !TF_FULLY_CANONICAL_SIG != 0 {
        return Ok(unknown("MPTokenIssuanceSet's other rules are not ported"));
    }
    let iss = c.iss();
    if flags_of(&iss) & LSF_MPT_CAN_LOCK == 0 {
        match (amendment_enabled("SingleAssetVault"), amendment_enabled("DynamicMPT")) {
            (Some(false), Some(false)) => return Err(tec("tecNO_PERMISSION", "the issuance cannot lock")),
            (Some(true), _) | (_, Some(true)) => {}
            _ => return Err(unknown("the rules are unknown")),
        }
    }
    need(c.issuer == *account, "tecNO_PERMISSION", "not the issuer")?;
    if len(&iss, SCHEMA) > 0 && len(&iss, METADATA) > 0 {
        return Err(unknown("the issuance's schema and metadata (dataMatchesSchema) are not ported"));
    }
    // `c755b98` (`MPTokenIssuanceSet.cpp`, `isIssuerKeyMigration`): under ConfidentialMPTMigration a lattice key may
    // replace a stored key that is not a lattice key, also with a confidential outstanding amount, unless that amount
    // is above what a lattice ciphertext holds.
    let migrates = amendment_on("ConfidentialMPTMigration") && has(&iss, ISSUER_KEY) && !key_ok(&iss, ISSUER_KEY);
    need(!has(&iss, ISSUER_KEY) || migrates, "tecNO_PERMISSION", "a lattice issuer key is never replaced")?;
    need(c.can_hold(), "tecNO_PERMISSION", "no confidential balances")?;
    let coa = u64_of(&iss, COA).unwrap_or(0);
    need(coa == 0 || migrates, "tecNO_PERMISSION", "a confidential outstanding amount")?;
    need(!(migrates && coa > MAX_LATTICE_AMOUNT), "tecLIMIT_EXCEEDED", "the confidential outstanding amount is above 2^32 - 1")?;
    // L4 §1.2: the register proof (`:391-401`), the last step; a key that does not decode is `tecBAD_PROOF` too.
    let context = xrpl_lattice::context::issuance_set(account, &c.id, seq_proxy(top));
    let proof = val(top, ZK_PROOF).unwrap_or_default();
    let ok = lt_key(top, ISSUER_KEY).is_some_and(|key| {
        checked("register", &[proof, &context, bytes(top, ISSUER_KEY)], || xrpl_lattice::verify::register(proof, &context, &key))
    });
    Ok(proof_verdict("register", ok))
}

/// `ConfidentialMPTMigrate::preclaim` (`ConfidentialMPTMigrate.cpp:88-130`, `c755b98`'s), after the issuance
/// (`tecOBJECT_NOT_FOUND`, in [`predict`]): the issuance holds confidential balances under a lattice key; the MPToken
/// exists and holds an EC balance (a 33-byte key, two 66-byte ciphertexts, each valid); `checkFrozen`; `requireAuth`;
/// the register proof of the new key (type 254's context) before the receipt; the receipt against `getMigrateBinding`.
fn migrate_claim(top: &[Field<'_>], c: &Ctx<'_>, account: &[u8; 20]) -> Step {
    let iss = c.iss();
    need(c.can_hold() && key_ok(&iss, ISSUER_KEY), "tecNO_PERMISSION", "no confidential balances or no lattice issuer key")?;
    let Some(m_raw) = c.mptoken(account) else { return Err(tec("tecOBJECT_NOT_FOUND", "no MPToken")) };
    let m = fields(&m_raw).unwrap_or_default();
    let ec = |f: F, n: usize, ok: fn(&[u8]) -> bool| val(&m, f).is_some_and(|v| v.len() == n && ok(v));
    need(
        ec(HOLDER_KEY, 33, ec_point) && ec(SPENDING, EC_CIPHERTEXT, ec_ciphertext) && ec(INBOX, EC_CIPHERTEXT, ec_ciphertext),
        "tecNO_PERMISSION",
        "no EC balance, or it moved already",
    )?;
    c.check_frozen(account)?;
    c.require_auth(account)?;
    let proof = val(top, ZK_PROOF).unwrap_or_default();
    let Some((receipt, register)) = xrpl_zk::transaction::migrate::split_proof(proof) else {
        return Err(unknown("ZKProof does not split (preflight refuses it)"));
    };
    let reg_context = xrpl_zk::transaction::migrate::register_context(account, &c.id, seq_proxy(top));
    let ok = lt_key(top, HOLDER_KEY).is_some_and(|key| {
        let parts = [register, &reg_context, bytes(top, HOLDER_KEY)];
        checked("register", &parts, || xrpl_lattice::verify::register(register, &reg_context, &key))
    });
    if !ok {
        return Err(tec("tecBAD_PROOF", "the register proof of the new key does not verify"));
    }
    let context = xrpl_zk::transaction::migrate::context(account, &c.id, seq_proxy(top), version(&m));
    let parts = xrpl_zk::transaction::migrate::MigrateFields {
        stored_key: val(&m, HOLDER_KEY).unwrap_or_default(),
        spending: val(&m, SPENDING).unwrap_or_default(),
        inbox: val(&m, INBOX).unwrap_or_default(),
        new_key: val(top, HOLDER_KEY).unwrap_or_default(),
        issuer_key: val(&iss, ISSUER_KEY).unwrap_or_default(),
        holder_amount: val(top, HOLDER_AMOUNT).unwrap_or_default(),
        issuer_amount: val(top, ISSUER_AMOUNT).unwrap_or_default(),
    };
    let Ok(binding) = xrpl_zk::transaction::migrate::binding(&context, &parts) else {
        return Err(unknown("a field of the binding is not of its length"));
    };
    let image = super::key_moves::image_ids().1;
    let ok = super::ledger_overlay::proof("migrate", &[receipt, &binding, &image], || super::key_moves::zk::migrate_verify(receipt, &binding));
    if !ok {
        return Err(tec("tecBAD_PROOF", "the receipt does not hold for this transaction's binding"));
    }
    Ok(Prediction::Code("tesSUCCESS".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn poly_with(c0: u64) -> Vec<u8> {
        let mut p = vec![0u8; POLY_BYTES];
        for (i, b) in c0.to_le_bytes().iter().take(6).enumerate() {
            p[i] = *b;
        }
        // Bits above 44 belong to coefficient 1: keep them zero.
        p[5] &= 0x0F;
        p
    }

    #[test]
    fn a_coefficient_must_be_below_q() {
        assert!(reduced(&poly_with(Q - 1)));
        assert!(!reduced(&poly_with(Q)));
        assert!(!reduced(&poly_with((1 << 44) - 1)));
        // The last coefficient (63) sits in the last 44 bits: bytes 346..352.
        let mut p = vec![0u8; POLY_BYTES];
        p[346..].copy_from_slice(&[0xF0, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
        assert!(!reduced(&p));
        p[351] = 0x7F;
        assert!(reduced(&p), "2^43 - 1 is below q");
    }

    #[test]
    fn the_sizes_are_xrplds() {
        assert_eq!((KEY_BYTES, CIPHERTEXT_BYTES), (8_800, 10_208));
        assert!(is_encryption(&vec![0; 10_912], 3) && is_encryption(&vec![0; 10_560], 2));
        assert!(!is_encryption(&vec![0; 10_912], 2) && !is_encryption(&[], 0));
        assert!(is_key(&vec![0; 8_800]) && !is_key(&vec![0; 8_799]));
    }

    #[test]
    fn the_message_value_is_signed_bits() {
        let mut m = [23u8; 64];
        assert_eq!(message_value(&m), 0);
        m[0] = 24;
        m[3] = 24;
        assert_eq!(message_value(&m), 9);
        m[0] = 22;
        assert_eq!(message_value(&m), 7);
        assert!(message(&m).is_some());
        m[63] = 47;
        assert!(message(&m).is_none());
    }

    #[test]
    fn ec_points_are_checked_on_the_curve() {
        let (_, pk) = xrpl_core::crypto::secp256k1::derive_keypair(&[7; 16]).unwrap();
        assert!(ec_point(&pk));
        let mut off = pk.clone();
        off[1..].fill(0xFF); // x above p
        assert!(!ec_point(&off));
        let mut bad_prefix = pk.clone();
        bad_prefix[0] = 4;
        assert!(!ec_point(&bad_prefix));
        assert!(ec_ciphertext(&[pk.clone(), pk].concat()));
    }
}
