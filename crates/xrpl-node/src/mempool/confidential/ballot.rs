//! Feature `pq`, AlphaNet's profile: ConfidentialVoting's four ballot types (xrpld 5f17c29, `V/Ballot*.cpp`) up to
//! their first proof: the inner formats of their arrays, `checkExtraFeatures`, each type's `preflight`, the fee, and
//! the prediction: each type's `preclaim` in xrpld's order, `Unknown` at the first proof, and `BallotDelete` (which has
//! no proof) to its result. Every rule and its `file:line`: `docs/post-quantum/ballots-2026-12-17.md` §1.

use super::super::stobject::inner;
use super::{
    acct, amendment_enabled, amendment_on, ec_ciphertext, ec_point, fields, flags_of, get, has, len, parent_close_time,
    read, tec, tem, tem_because, u32_of, unknown, val, vote_lock, Ctx, Field, Prediction, Refusal, State, ACCOUNT,
    AMOUNT_COMMITMENT, AUDITOR_KEY, CLOSE_TIME, CREDENTIAL_IDS, DOMAIN_ID, EC_CIPHERTEXT, EC_CLAWBACK_PROOF,
    EC_SCHNORR_PROOF, F, ISSUANCE_ID, LSF_MPT_AUTHORIZED, LSF_MPT_LOCKED, LSF_MPT_REQUIRE_AUTH, LT_BALLOT,
    LT_MPTOKEN_ISSUANCE, MPT_AMOUNT, ZK_PROOF,
};
use super::BALLOT_ID;

pub(crate) const TT_BALLOT_CREATE: u16 = 214;
pub(crate) const TT_BALLOT_CAST_VOTE: u16 = 215;
pub(crate) const TT_BALLOT_FINALIZE: u16 = 216;
pub(crate) const TT_BALLOT_DELETE: u16 = 217;

/// One of the four ballot types (`transactions.macro:1555-1604`, each gated by ConfidentialVoting).
pub(crate) fn is_ballot(tt: u16) -> bool {
    (TT_BALLOT_CREATE..=TT_BALLOT_DELETE).contains(&tt)
}

/// `tfBallotCreateMask` (`TxFlags.h:304-306`): every flag but the universal ones and `tfVoterRecoverable` (0x2).
pub(crate) const TF_BALLOT_CREATE_MASK: u32 = !(0x8000_0000 | 0x4000_0000 | LSF_VOTER_RECOVERABLE);

// Fields (type, nth) in AlphaNet's numbering (42FEACC3).
const OPTION_COUNT: F = (16, 252);
const OPEN_TIME: F = (2, 242);
const TALLY_KEY: F = (7, 249);
const URI: F = (7, 5);
const ENCRYPTED_VOTES: F = (15, 252);
const AUDITOR_VOTES: F = (15, 251);
const VOTER_VOTES: F = (15, 250);
const VOTER_KEY: F = (7, 248);
const RESULTS: F = (15, 249);
const ENCRYPTED_TALLY: F = (15, 253);
const BALLOT_OPTION: F = (14, 252);
const BALLOT_RESULT: F = (14, 251);
const ENCRYPTED_VOTE: F = (7, 250);
const BALLOT_WEIGHT: F = (3, 254);
const OWNER: F = (8, 2);

// The Ballot's flags (`LedgerFormats.h:242-244`).
const LSF_BALLOT_FINALIZED: u32 = 0x01;
const LSF_VOTER_RECOVERABLE: u32 = 0x02;

/// `kMinBallotOptions`, `kMaxBallotOptions`, `kMaxBallotUriLength` (`V/BallotCreate.cpp:33-35`).
const MIN_OPTIONS: usize = 2;
const MAX_OPTIONS: usize = 8;
const MAX_URI: usize = 256;
/// `kEcSendSigmaProofLength` (`Protocol.h:627`): a linkage proof.
const EC_LINK_PROOF: usize = 192;
/// `kBallotFinalizeGrace` (`V/BallotDelete.cpp:24`).
const FINALIZE_GRACE: u32 = 86_400;

/// Where the engine stops (§1): each type's first proof.
const AT_SCHNORR: &str = "the tally key's Schnorr proof (verifySchnorrProof, V/BallotCreate.cpp:108-113) is an EC proof \
                          the engine does not verify; past it: the issuance or domain, the issuer or owner, one open ballot";
const AT_RANGE: &str = "the cast's range proof (verifyBallotRangeProof, V/BallotCastVote.cpp:262-276) is an EC proof the \
                        engine does not verify; past it: sum-to-weight, the mirrors, the linkage proofs";
const AT_DECRYPT: &str = "the decryption proofs (verifyClawbackProof, V/BallotFinalize.cpp:89-106) are EC proofs the \
                          engine does not verify";
const NO_TIME: &str = "a ballot's window needs the parent close time, which is not known here";

// ---- the template's inner formats (`InnerObjectFormats.cpp:198-214`, applied as each array is read, `STArray.cpp:74-76`)

/// The members of the ballot arrays against their own formats: a `BallotOption` holds `EncryptedVote` (required),
/// `AmountCommitment` and `ZKProof`; a `BallotResult` holds `BallotWeight` (required). xrpld throws while it reads the
/// transaction, before the type's own format (E1), so `submit` answers `invalidTransaction`.
pub(crate) fn inner_formats(top: &[Field<'_>], tt: u16) -> Result<(), String> {
    if !is_ballot(tt) {
        return Ok(());
    }
    for array in [ENCRYPTED_VOTES, AUDITOR_VOTES, VOTER_VOTES, RESULTS] {
        let Some(a) = get(top, array.0, array.1) else { continue };
        for m in inner(a).unwrap_or_default() {
            let (required, allowed): ((F, &str), &[F]) = match (m.t, m.f) {
                BALLOT_OPTION => ((ENCRYPTED_VOTE, "EncryptedVote"), &[ENCRYPTED_VOTE, AMOUNT_COMMITMENT, ZK_PROOF]),
                BALLOT_RESULT => ((BALLOT_WEIGHT, "BallotWeight"), &[BALLOT_WEIGHT]),
                _ => continue,
            };
            let f = inner(&m).unwrap_or_default();
            if !has(&f, required.0) {
                return Err(format!("invalidTransaction: Field '{}' is required but missing.", required.1));
            }
            if let Some(x) = f.iter().find(|x| !allowed.contains(&(x.t, x.f))) {
                let name = crate::numbering::alphanet()
                    .field_by_id(u16::from(x.t), u16::from(x.f))
                    .map_or_else(|| format!("({}, {})", x.t, x.f), |d| d.name.clone());
                return Err(format!("invalidTransaction: Field '{name}' found in disallowed location."));
            }
        }
    }
    Ok(())
}

// ---- the gates and preflight -------------------------------------------------------------------------------------------

/// `checkExtraFeatures`: a credential-mode BallotCreate needs PermissionedDomains and Credentials
/// (`V/BallotCreate.cpp:38-48`); a BallotCastVote's `CredentialIDs` need Credentials (`V/BallotCastVote.cpp:140-144`).
pub(crate) fn extra_features(top: &[Field<'_>], tt: u16) -> Result<(), Refusal> {
    let off = |name: &str| amendment_enabled(name) == Some(false);
    match tt {
        TT_BALLOT_CREATE if has(top, DOMAIN_ID) && (off("PermissionedDomains") || off("Credentials")) => Err(tem("temDISABLED")),
        TT_BALLOT_CAST_VOTE if has(top, CREDENTIAL_IDS) && off("Credentials") => Err(tem("temDISABLED")),
        _ => Ok(()),
    }
}

/// The type's own `preflight`.
pub(crate) fn preflight(top: &[Field<'_>], tt: u16) -> Result<(), Refusal> {
    match tt {
        TT_BALLOT_CREATE => create(top),
        TT_BALLOT_CAST_VOTE => cast_vote(top),
        TT_BALLOT_FINALIZE => finalize(top),
        TT_BALLOT_DELETE => delete(top),
        _ => Ok(()),
    }
}

fn malformed(why: &str) -> Refusal {
    tem_because("temMALFORMED", why)
}

/// BallotCreate (`V/BallotCreate.cpp:57-93`).
fn create(top: &[Field<'_>]) -> Result<(), Refusal> {
    if has(top, ISSUANCE_ID) == has(top, DOMAIN_ID) {
        return Err(malformed("exactly one of MPTokenIssuanceID and DomainID"));
    }
    if val(top, DOMAIN_ID).is_some_and(|d| d.iter().all(|b| *b == 0)) {
        return Err(malformed("a zero DomainID"));
    }
    let n = val(top, OPTION_COUNT).and_then(|v| v.first().copied()).unwrap_or(0);
    if !(MIN_OPTIONS..=MAX_OPTIONS).contains(&usize::from(n)) {
        return Err(tem_because("temINVALID_COUNT", "OptionCount is 2 to 8"));
    }
    if u32_of(top, OPEN_TIME).unwrap_or(0) >= u32_of(top, CLOSE_TIME).unwrap_or(0) {
        return Err(malformed("OpenTime is before CloseTime"));
    }
    if !val(top, TALLY_KEY).is_some_and(ec_point) {
        return Err(malformed("the tally key is a compressed point on the curve"));
    }
    if len(top, ZK_PROOF) != EC_SCHNORR_PROOF {
        return Err(malformed("the Schnorr proof is 64 bytes"));
    }
    if val(top, AUDITOR_KEY).is_some_and(|k| !ec_point(k)) {
        return Err(malformed("the auditor key is a compressed point on the curve"));
    }
    if val(top, URI).is_some_and(|u| u.is_empty() || u.len() > MAX_URI) {
        return Err(malformed("the URI is 1 to 256 bytes"));
    }
    Ok(())
}

/// The members of an array field, each as its fields.
fn members<'a>(top: &[Field<'a>], f: F) -> Vec<Vec<Field<'a>>> {
    get(top, f.0, f.1)
        .and_then(inner)
        .unwrap_or_default()
        .iter()
        .map(|m| inner(m).unwrap_or_default())
        .collect()
}

/// `validCiphertextEntry` (`V/BallotCastVote.cpp:42-68`): a 66-byte ciphertext of two points; a commitment (a point)
/// exactly when `with_commitment`, and then a 192-byte linkage proof.
fn ciphertext_entry(m: &[Field<'_>], with_commitment: bool) -> bool {
    let ct = val(m, ENCRYPTED_VOTE);
    if !ct.is_some_and(|c| c.len() == EC_CIPHERTEXT && ec_ciphertext(c)) {
        return false;
    }
    let commitment = val(m, AMOUNT_COMMITMENT);
    if commitment.is_some() != with_commitment || commitment.is_some_and(|c| !ec_point(c)) {
        return false;
    }
    !with_commitment || len(m, ZK_PROOF) == EC_LINK_PROOF
}

/// A mirror vector (the auditor's, the voter's): as many members as the cast, each a ciphertext without commitment.
fn mirror_ok(top: &[Field<'_>], f: F, n: usize) -> bool {
    let m = members(top, f);
    m.len() == n && m.iter().all(|x| ciphertext_entry(x, false))
}

/// BallotCastVote (`V/BallotCastVote.cpp:146-187`).
fn cast_vote(top: &[Field<'_>]) -> Result<(), Refusal> {
    let votes = members(top, ENCRYPTED_VOTES);
    if votes.is_empty() || votes.len() > MAX_OPTIONS {
        return Err(malformed("1 to 8 encrypted votes"));
    }
    if !votes.iter().all(|m| ciphertext_entry(m, true)) {
        return Err(tem_because("temBAD_CIPHERTEXT", "a vote's ciphertext, commitment or linkage proof"));
    }
    if has(top, AUDITOR_VOTES) && !mirror_ok(top, AUDITOR_VOTES, votes.len()) {
        return Err(tem_because("temBAD_CIPHERTEXT", "the auditor's vector"));
    }
    if has(top, VOTER_KEY) != has(top, VOTER_VOTES) {
        return Err(malformed("VoterPublicKey comes with VoterEncryptedVotes"));
    }
    if let Some(k) = val(top, VOTER_KEY) {
        if !ec_point(k) {
            return Err(malformed("the voter key is a compressed point on the curve"));
        }
        if !mirror_ok(top, VOTER_VOTES, votes.len()) {
            return Err(tem_because("temBAD_CIPHERTEXT", "the voter's vector"));
        }
    }
    if len(top, ZK_PROOF) == 0 {
        return Err(malformed("the range proof is empty"));
    }
    super::credential_fields(top)
}

/// BallotFinalize (`V/BallotFinalize.cpp:26-47`).
fn finalize(top: &[Field<'_>]) -> Result<(), Refusal> {
    let results = members(top, RESULTS);
    if results.is_empty() || results.len() > MAX_OPTIONS {
        return Err(malformed("1 to 8 results"));
    }
    if !results.iter().all(|r| has(r, BALLOT_WEIGHT)) {
        return Err(malformed("a result without BallotWeight"));
    }
    let n = len(top, ZK_PROOF);
    if n == 0 || n % EC_CLAWBACK_PROOF != 0 || n / EC_CLAWBACK_PROOF != results.len() {
        return Err(malformed("one 64-byte decryption proof per result"));
    }
    Ok(())
}

/// BallotDelete (`V/BallotDelete.cpp:26-32`).
fn delete(top: &[Field<'_>]) -> Result<(), Refusal> {
    if val(top, BALLOT_ID).is_some_and(|b| b.iter().all(|x| *x == 0)) {
        return Err(malformed("a zero BallotID"));
    }
    Ok(())
}

/// `calculateBaseFee(view, tx, kConfidentialFeeMultiplier)`: 9 base fees more for BallotCreate, BallotCastVote and
/// BallotFinalize (`V/BallotCreate.cpp:96-99`, `V/BallotCastVote.cpp:190-193`, `V/BallotFinalize.cpp:50-53`);
/// BallotDelete pays the base fee.
pub(crate) fn fee_multiplier(tt: u16) -> u64 {
    match tt {
        TT_BALLOT_CREATE | TT_BALLOT_CAST_VOTE | TT_BALLOT_FINALIZE => 9,
        _ => 0,
    }
}

// ---- the prediction: preclaim up to the first proof ----------------------------------------------------------------------

type Step = Result<Prediction, Prediction>;

fn code(c: &str, why: &str) -> Step {
    Err(tec(c, why))
}

/// The ballot at `BallotID` (a typed read), with its fields' bytes.
fn ballot_of(state: State<'_>, top: &[Field<'_>]) -> Result<Option<([u8; 32], Vec<u8>)>, Prediction> {
    let Some(id) = val(top, BALLOT_ID).and_then(|v| <[u8; 32]>::try_from(v).ok()) else {
        return Err(unknown("no 32-byte BallotID"));
    };
    Ok(read(state, &id, LT_BALLOT).map(|b| (id, b)))
}

fn now() -> Result<u32, Prediction> {
    parent_close_time().ok_or_else(|| unknown(NO_TIME))
}

fn required(b: &[Field<'_>], f: F, name: &str) -> Result<u32, Prediction> {
    u32_of(b, f).ok_or_else(|| unknown(&format!("a Ballot without its {name} (a required field)")))
}

/// `keylet::ballotVote` (`Indexes.cpp:800-804`): SHA-512Half of the space `'Y'` (u16), the ballot, the voter.
pub(crate) fn ballot_vote_key(ballot: &[u8; 32], voter: &[u8; 20]) -> [u8; 32] {
    xrpl_core::crypto::signing::sha512_half(&[&[0x00, b'Y'][..], &ballot[..], &voter[..]].concat())
}

/// `keylet::ballot(owner, sequence)` (`Indexes.cpp:794-798`): SHA-512Half of the space `'X'` (u16), the owner, the
/// sequence.
pub(crate) fn ballot_key(owner: &[u8; 20], sequence: u32) -> [u8; 32] {
    xrpl_core::crypto::signing::sha512_half(&[&[0x00, b'X'][..], &owner[..], &sequence.to_be_bytes()[..]].concat())
}

/// `ReadView::exists`: any entry at the key (untyped).
fn exists(state: State<'_>, key: &[u8; 32]) -> bool {
    state(key).is_some()
}

/// The prediction for a ballot type the checks before it call `Valid` (§1).
pub(crate) fn predict(top: &[Field<'_>], tt: u16, state: State<'_>) -> Prediction {
    match amendment_enabled("ConfidentialVoting") {
        Some(true) => {}
        Some(false) => return unknown("ConfidentialVoting is off (refused in preflight)"),
        None => return unknown("the rules are unknown (no ledger read)"),
    }
    if super::super::preclaim::read_fees(state).is_none() {
        return unknown("no ledger state");
    }
    let Some(account) = acct(top, ACCOUNT) else { return unknown("no Account") };
    let step = match tt {
        // The account (`terNO_ACCOUNT`) is checked before, as for every type; then the first proof.
        TT_BALLOT_CREATE => Ok(unknown(AT_SCHNORR)),
        TT_BALLOT_CAST_VOTE => cast_vote_claim(top, state, &account),
        TT_BALLOT_FINALIZE => finalize_claim(top, state),
        TT_BALLOT_DELETE => delete_claim(top, state, &account),
        _ => Ok(Prediction::None),
    };
    step.unwrap_or_else(|p| p)
}

/// BallotCastVote (`V/BallotCastVote.cpp:195-262`).
fn cast_vote_claim(top: &[Field<'_>], state: State<'_>, account: &[u8; 20]) -> Step {
    let Some((id, raw)) = ballot_of(state, top)? else { return code("tecNO_ENTRY", "no Ballot at BallotID") };
    let b = fields(&raw).unwrap_or_default();
    if flags_of(&b) & LSF_BALLOT_FINALIZED != 0 {
        return code("tecBALLOT_CLOSED", "the ballot is finalized");
    }
    let (open, close) = (required(&b, OPEN_TIME, "OpenTime")?, required(&b, CLOSE_TIME, "CloseTime")?);
    let now = now()?;
    if now < open {
        return code("tecBALLOT_NOT_OPEN", "before the ballot's OpenTime");
    }
    if now >= close {
        return code("tecBALLOT_CLOSED", "at or after the ballot's CloseTime");
    }
    let options = val(&b, OPTION_COUNT).and_then(|v| v.first().copied()).ok_or_else(|| unknown("a Ballot without its OptionCount"))?;
    if members(top, ENCRYPTED_VOTES).len() != usize::from(options) {
        return code("tecBALLOT_BAD_OPTIONS", "not one vote per option");
    }
    if has(&b, AUDITOR_KEY) != has(top, AUDITOR_VOTES) {
        return code("tecNO_PERMISSION", "the auditor vector and the ballot's auditor key");
    }
    if (flags_of(&b) & LSF_VOTER_RECOVERABLE != 0) != has(top, VOTER_KEY) {
        return code("tecNO_PERMISSION", "the voter vector and the ballot's lsfVoterRecoverable");
    }
    if exists(state, &ballot_vote_key(&id, account)) {
        return code("tecBALLOT_VOTED", "a BallotVote of this account on this ballot");
    }
    let Some(issuance) = val(&b, ISSUANCE_ID).and_then(|v| <[u8; 24]>::try_from(v).ok()) else {
        return Err(unknown("credential mode: the voter's membership of the domain (permissioned_dex::accountInDomain) is not ported"));
    };
    let iss_key = xrpl_ledger::ledger::keylet::mpt_issuance_key(&issuance);
    let mpt_key = xrpl_ledger::ledger::keylet::mptoken_key(&iss_key, account).0;
    let Some(m_raw) = state(&mpt_key) else { return code("tecNO_ENTRY", "no MPToken of the voter") };
    if weight(state, &issuance, account, &m_raw)? == 0 {
        return code("tecNO_ENTRY", "the voter's weight (accountHolds) is 0");
    }
    Ok(unknown(AT_RANGE))
}

/// The weight: `accountHolds(…, ZeroIfFrozen, ZeroIfUnauthorized)` (`TH:441-519`) for an MPToken that exists. 0 when
/// the issuance or the MPToken is locked (`isFrozen`, `MH:88-108`) or `requireAuth` fails (`MH:389-499`, with
/// ConfidentialTransfer or SingleAssetVault on; else the RequireAuth flag alone); then less an active vote lock.
fn weight(state: State<'_>, issuance: &[u8; 24], account: &[u8; 20], m_raw: &[u8]) -> Result<u64, Prediction> {
    let iss_key = xrpl_ledger::ledger::keylet::mpt_issuance_key(issuance);
    let m = fields(m_raw).unwrap_or_default();
    let Some(iss_raw) = read(state, &iss_key.0, LT_MPTOKEN_ISSUANCE) else {
        return Err(unknown("an MPToken without its issuance"));
    };
    let iss = fields(&iss_raw).unwrap_or_default();
    if flags_of(&iss) & LSF_MPT_LOCKED != 0 || flags_of(&m) & LSF_MPT_LOCKED != 0 {
        return Ok(0);
    }
    let issuer = acct(&iss, super::ISSUER).unwrap_or_default();
    let c = Ctx { state, id: *issuance, iss_raw: iss_raw.clone(), iss_key, issuer };
    if c.is_vault_share() {
        return Err(unknown("a vault share's freeze is not ported"));
    }
    if amendment_on("ConfidentialTransfer") || amendment_on("SingleAssetVault") {
        match c.require_auth(account) {
            Ok(()) => {}
            Err(Prediction::Code(_)) => return Ok(0),
            Err(other) => return Err(other),
        }
    } else if flags_of(&iss) & LSF_MPT_REQUIRE_AUTH != 0 && flags_of(&m) & LSF_MPT_AUTHORIZED == 0 {
        return Ok(0);
    }
    let held = super::u64_of(&m, MPT_AMOUNT).unwrap_or(0);
    Ok(held.saturating_sub(vote_lock(state, &m)?))
}

/// BallotFinalize (`V/BallotFinalize.cpp:55-108`).
fn finalize_claim(top: &[Field<'_>], state: State<'_>) -> Step {
    let Some((_, raw)) = ballot_of(state, top)? else { return code("tecNO_ENTRY", "no Ballot at BallotID") };
    let b = fields(&raw).unwrap_or_default();
    if flags_of(&b) & LSF_BALLOT_FINALIZED != 0 {
        return code("tecDUPLICATE", "the ballot is finalized already");
    }
    let close = required(&b, CLOSE_TIME, "CloseTime")?;
    if now()? < close {
        return code("tecTOO_SOON", "before the ballot's CloseTime");
    }
    let options = val(&b, OPTION_COUNT).and_then(|v| v.first().copied()).ok_or_else(|| unknown("a Ballot without its OptionCount"))?;
    let n = usize::from(options);
    if members(top, RESULTS).len() != n || len(top, ZK_PROOF) != n * EC_CLAWBACK_PROOF {
        return code("tecBALLOT_BAD_OPTIONS", "not one result and one proof per option");
    }
    if members(&b, ENCRYPTED_TALLY).len() != n {
        return Err(unknown("a tally that is not one ciphertext per option (xrpld: tecINTERNAL, unreachable)"));
    }
    Ok(unknown(AT_DECRYPT))
}

/// BallotDelete (`V/BallotDelete.cpp:34-98`): whole.
fn delete_claim(top: &[Field<'_>], state: State<'_>, account: &[u8; 20]) -> Step {
    let Some(id) = val(top, BALLOT_ID).and_then(|v| <[u8; 32]>::try_from(v).ok()) else {
        return Err(unknown("no 32-byte BallotID"));
    };
    let ballot = read(state, &id, LT_BALLOT);
    let b = ballot.as_deref().and_then(fields).unwrap_or_default();
    // The voter deletes its own BallotVote once the ballot (if it is still there) has closed.
    if exists(state, &ballot_vote_key(&id, account)) {
        if ballot.is_some() && now()? < required(&b, CLOSE_TIME, "CloseTime")? {
            return code("tecTOO_SOON", "the voter's own vote, before the ballot's CloseTime");
        }
        return Ok(Prediction::Code("tesSUCCESS".into()));
    }
    if ballot.is_none() {
        return code("tecNO_ENTRY", "no Ballot and no BallotVote of this account");
    }
    if acct(&b, OWNER).as_ref() != Some(account) {
        return code("tecNO_PERMISSION", "not the ballot's Owner");
    }
    if flags_of(&b) & LSF_BALLOT_FINALIZED == 0 {
        // `CloseTime + kBallotFinalizeGrace` is 32-bit and wraps, as in xrpld (`:65`).
        let close = required(&b, CLOSE_TIME, "CloseTime")?;
        if now()? < close.wrapping_add(FINALIZE_GRACE) {
            return code("tecTOO_SOON", "not finalized, and less than a day past CloseTime");
        }
    }
    Ok(Prediction::Code("tesSUCCESS".into()))
}
