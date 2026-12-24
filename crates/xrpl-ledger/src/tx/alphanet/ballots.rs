//! Secret ballots (amendment `ConfidentialVoting`): `BallotCreate.cpp`, `BallotCastVote.cpp`, `BallotFinalize.cpp`, `BallotDelete.cpp`.
//! A vote is one ciphertext per option under the ballot's key; the ledger adds them up without reading them, and whoever has the key shows
//! what the sums hold. A vote weighs what the voter holds of a token, which it cannot spend before the ballot closes, or one per member of
//! a domain. The curve is the node's ([`Curve`]).
//!
//! A vote's range proof is checked by a library function that takes one or two values, so a ballot of more options is created, and every
//! vote on it refused.

use std::sync::OnceLock;

use super::*;

type Id = [u8; 20];

/// secp256k1 as the node has it: keys and points are 33 bytes, a ciphertext is two points.
pub trait Curve: Sync {
    fn encrypt(&self, amount: u64, key: &[u8], blinding: &[u8]) -> Option<Vec<u8>>;
    fn sum(&self, a: &[u8], b: &[u8]) -> Option<Vec<u8>>;
    fn difference(&self, a: &[u8], b: &[u8]) -> Option<Vec<u8>>;
    /// Nothing, as everybody writes it for this holder of this token.
    fn nothing(&self, key: &[u8], who: &Id, token: &[u8; 24]) -> Option<Vec<u8>>;
    /// Who made the proof has the key's secret.
    fn owns(&self, key: &[u8], proof: &[u8], about: &[u8; 32]) -> bool;
    /// The ciphertext holds the amount.
    fn holds(&self, amount: u64, key: &[u8], ciphertext: &[u8], proof: &[u8], about: &[u8; 32]) -> bool;
    /// Every commitment is to a number of 64 bits.
    fn in_range(&self, commitments: &[&[u8]], proof: &[u8], about: &[u8; 32]) -> bool;
    /// The second points under these keys, with one first point, and the commitment are of one amount.
    fn linked(&self, keys: &[&[u8]], first: &[u8], seconds: &[&[u8]], commitment: &[u8], proof: &[u8], about: &[u8; 32]) -> bool;
    /// The same of an encrypted transfer: and the first commitment is of that amount, the second of the sender's (the first key's) balance, and
    /// neither the amount nor what is left is below zero. The proof has a part for each of the two.
    #[allow(clippy::too_many_arguments)]
    fn can_send(&self, keys: &[&[u8]], first: &[u8], seconds: &[&[u8]], commitments: [&[u8]; 2], balance: &[u8], proof: (&[u8], &[u8]), about: &[u8; 32]) -> bool;
    /// The commitment is of the balance under the key, and it has the amount and what is left is not below zero.
    fn has_left(&self, key: &[u8], balance: &[u8], commitment: &[u8], amount: u64, proof: (&[u8], &[u8]), about: &[u8; 32]) -> bool;
}

static CURVE: OnceLock<&'static dyn Curve> = OnceLock::new();

/// Give this crate the node's curve. The first one stays.
pub fn set_curve(c: &'static dyn Curve) {
    let _ = CURVE.set(c);
}

pub(super) fn curve() -> Said<&'static dyn Curve> {
    CURVE.get().copied().ok_or(TxResult::Unsupported)
}

const BAD: TxResult = TxResult::Own("tecBAD_PROOF");
const FINALIZED: u32 = 0x01;
const RECOVERABLE: u32 = 0x02;
const POINT: usize = 33;
const LINK: usize = 192;
const SHOWN: usize = 64;
const TOKEN: &str = "MPTokenIssuanceID";
const AUDITOR: &str = "AuditorEncryptionKey";

fn bytes(v: &Value, f: &str) -> Vec<u8> {
    v.get(f).and_then(|b| hex::decode(b.as_str()?).ok()).unwrap_or_default()
}

fn vote_key(ballot: &Hash256, who: &Id) -> Hash256 {
    index(b'Y', &[&ballot.0, who])
}

fn ballot(tx: &TxFields, sb: &Sandbox) -> Said<(Hash256, Value)> {
    let k = hash(&tx.fields, "BallotID").ok_or(TxResult::Malformed)?;
    read(sb, &k, "Ballot").map(|b| (k, b)).ok_or(TxResult::NoEntry)
}

/// The entries of one of the arrays: what is inside `BallotOption` or `BallotResult`.
fn each<'a>(v: &'a Value, array: &str, inner: &'a str) -> Vec<&'a Value> {
    v.get(array).and_then(Value::as_array).into_iter().flatten().map(|e| &e[inner]).collect()
}

fn ciphertexts(v: &Value, array: &str) -> Vec<Vec<u8>> {
    each(v, array, "BallotOption").into_iter().map(|e| bytes(e, "EncryptedVote")).collect()
}

fn options(all: &[Vec<u8>]) -> Value {
    all.iter().map(|c| json!({"BallotOption": {"EncryptedVote": hex::encode_upper(c)}})).collect()
}

fn number(v: &Value, f: &str) -> u32 {
    u32_of(v, f).unwrap_or(0)
}

fn weight(v: &Value) -> u64 {
    v.get("BallotWeight").and_then(|w| u64::from_str_radix(w.as_str()?, 16).ok()).unwrap_or(0)
}

/// `getBallotCastContextHash`, `getBallotFinalizeContextHash`: what a proof is about.
fn about(tag: &[u8; 2], tx: &TxFields, ballot: &Hash256) -> [u8; 32] {
    sha512_half(&[&tag[..], &tx.account, &ballot.0, &sequence(tx).to_be_bytes()].concat())
}

// ---- BallotCreate ---------------------------------------------------------------------------------------------------

fn new_key(tx: &TxFields) -> Hash256 {
    index(b'X', &[&tx.account, &sequence(tx).to_be_bytes()])
}

pub(super) fn create_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    let f = &tx.fields;
    no(!curve()?.owns(&bytes(f, "TallyPublicKey"), &bytes(f, "ZKProof"), &new_key(tx).0), BAD)?;
    if !has(f, TOKEN) {
        let d = hash(f, "DomainID").and_then(|k| read(sb, &k, "PermissionedDomain")).ok_or(TxResult::ObjectNotFound)?;
        return no(account(&d, "Owner") != Some(tx.account), TxResult::NoPermission);
    }
    let iss = issuance_key(f).and_then(|k| read(sb, &k, "MPTokenIssuance")).ok_or(TxResult::ObjectNotFound)?;
    no(account(&iss, "Issuer") != Some(tx.account), TxResult::NoPermission)?;
    let open = hash(&iss, "BallotID").and_then(|k| read(sb, &k, "Ballot"));
    no(open.is_some_and(|b| now(sb) < number(&b, "CloseTime")), TxResult::Own("tecBALLOT_EXISTS"))
}

fn issuance_key(v: &Value) -> Option<Hash256> {
    Some(keylet::mpt_issuance_key(&bytes(v, TOKEN).try_into().ok()?))
}

pub(super) fn create(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (f, me) = (&tx.fields, tx.account);
    sponsor::affords(sb, tx, 1, TxResult::InsufficientReserve)?;
    let k = new_key(tx);
    let mut b = json!({"LedgerEntryType": "Ballot", "Flags": flags(f) & RECOVERABLE, "Owner": hex::encode(me), "Sequence": sequence(tx)});
    for name in ["Digest", "OptionCount", "TallyPublicKey", "OpenTime", "CloseTime", TOKEN, "DomainID", "URI", AUDITOR] {
        if has(f, name) {
            b[name] = f[name].clone();
        }
    }
    let key = bytes(f, "TallyPublicKey");
    let nothing = |i: u32| curve()?.encrypt(0, &key, &sha512_half(&[&k.0[..], &[i as u8]].concat())).ok_or(TxResult::TecInternal);
    let tally = (0..number(f, "OptionCount")).map(nothing).collect::<Said<Vec<_>>>()?;
    b["EncryptedTally"] = options(&tally);
    let by = sponsor::payer(tx, &me);
    b["OwnerNode"] = listed(sb, &me, &k);
    sponsor::mark(&mut b, "Sponsor", by);
    put_json(sb, k, &b);
    sponsor::owner_count(sb, &me, by, 1);
    if let Some(at) = issuance_key(f) {
        let mut iss = read(sb, &at, "MPTokenIssuance").ok_or(TxResult::TecInternal)?;
        iss["BallotID"] = json!(hex::encode_upper(k.0));
        put_json(sb, at, &iss);
    }
    Ok(())
}

// ---- BallotCastVote -------------------------------------------------------------------------------------------------

/// What the voter's word weighs: what it holds and may use, or one.
fn weighs(sb: &Sandbox, b: &Value, who: &Id) -> u64 {
    let token: Option<[u8; 24]> = bytes(b, TOKEN).try_into().ok();
    token.map_or(1, |t| crate::tx::mpt::account_holds(sb, &t, who, true, true))
}

/// `verifySumToWeight`: all the votes together, under this key, are the weight encrypted with the blinding that everybody sees.
fn sums_to(votes: &[Vec<u8>], key: &[u8], weight: u64, blinding: &[u8]) -> Step {
    let c = curve()?;
    let mut rest = votes.iter();
    let first = rest.next().cloned();
    let sum = rest.fold(first, |sum, v| c.sum(&sum?, v));
    no(sum.is_none() || sum != c.encrypt(weight, key, blinding), BAD)
}

pub(super) fn cast_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    const CLOSED: TxResult = TxResult::Own("tecBALLOT_CLOSED");
    let f = &tx.fields;
    let (id, b) = ballot(tx, sb)?;
    no(flags(&b) & FINALIZED != 0, CLOSED)?;
    no(now(sb) < number(&b, "OpenTime"), TxResult::Own("tecBALLOT_NOT_OPEN"))?;
    no(now(sb) >= number(&b, "CloseTime"), CLOSED)?;
    let cast = each(f, "EncryptedVotes", "BallotOption");
    no(cast.len() != number(&b, "OptionCount") as usize, TxResult::Own("tecBALLOT_BAD_OPTIONS"))?;
    let (audited, recoverable) = (has(&b, AUDITOR), flags(&b) & RECOVERABLE != 0);
    no(audited != has(f, "AuditorEncryptedVotes") || recoverable != has(f, "VoterPublicKey"), TxResult::NoPermission)?;
    no(sb.exists(&vote_key(&id, &tx.account)), TxResult::Own("tecBALLOT_VOTED"))?;
    if has(&b, TOKEN) {
        no(weighs(sb, &b, &tx.account) == 0, TxResult::NoEntry)?;
    } else {
        let domain = hash(&b, "DomainID").ok_or(TxResult::TecInternal)?;
        no(!crate::tx::misc::account_in_domain(sb, &tx.account, &domain), TxResult::NoPermission)?;
    }
    let (weight, c, about) = (weighs(sb, &b, &tx.account), curve()?, about(b"BC", tx, &id));
    let commitments: Vec<_> = cast.iter().map(|v| bytes(v, "AmountCommitment")).collect();
    let all: Vec<&[u8]> = commitments.iter().map(|v| &v[..]).collect();
    no(!c.in_range(&all, &bytes(f, "ZKProof"), &about), BAD)?;
    // The same votes for each who may read them, all with one blinding.
    let mut readers = vec![(bytes(&b, "TallyPublicKey"), ciphertexts(f, "EncryptedVotes"))];
    if audited {
        readers.push((bytes(&b, AUDITOR), ciphertexts(f, "AuditorEncryptedVotes")));
    }
    if recoverable {
        readers.push((bytes(f, "VoterPublicKey"), ciphertexts(f, "VoterEncryptedVotes")));
    }
    let blinding = bytes(f, "BlindingFactor");
    readers.iter().try_for_each(|(key, votes)| sums_to(votes, key, weight, &blinding))?;
    let keys: Vec<&[u8]> = readers.iter().map(|r| &r.0[..]).collect();
    for (i, vote) in cast.iter().enumerate() {
        let of = readers.iter().map(|r| r.1.get(i).filter(|v| v.len() == 2 * POINT).map(|v| v.split_at(POINT)));
        let of: Vec<_> = of.collect::<Option<_>>().ok_or(BAD)?;
        no(of.iter().any(|(first, _)| *first != of[0].0), BAD)?;
        let seconds: Vec<&[u8]> = of.iter().map(|(_, second)| *second).collect();
        let proof = bytes(vote, "ZKProof");
        no(proof.len() != LINK || !c.linked(&keys, of[0].0, &seconds, &commitments[i], &proof, &about), BAD)?;
    }
    Ok(())
}

pub(super) fn cast(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (f, me, c) = (&tx.fields, tx.account, curve()?);
    let (id, mut b) = ballot(tx, sb)?;
    let (key, blinding) = (bytes(&b, "TallyPublicKey"), bytes(f, "BlindingFactor"));
    let (votes, tally) = (ciphertexts(f, "EncryptedVotes"), ciphertexts(&b, "EncryptedTally"));
    no(votes.len() != tally.len(), TxResult::TecInternal)?;
    // Each vote is made another ciphertext of the same number before it is added.
    let nothing = c.encrypt(0, &key, &blinding).ok_or(TxResult::TecInternal)?;
    let add = |(old, vote): (&Vec<u8>, &Vec<u8>)| c.sum(old, &c.sum(vote, &nothing)?);
    let tally: Option<Vec<_>> = tally.iter().zip(&votes).map(add).collect();
    b["EncryptedTally"] = options(&tally.ok_or(TxResult::TecInternal)?);
    b["VoteCount"] = json!(number(&b, "VoteCount") + 1);
    let weight = weighs(sb, &b, &me);
    let k = vote_key(&id, &me);
    let mut v = json!({"LedgerEntryType": "BallotVote", "Flags": 0, "Account": hex::encode(me), "BallotID": f["BallotID"], "BallotWeight": format!("{weight:x}")});
    for name in ["EncryptedVotes", "AuditorEncryptedVotes", "VoterEncryptedVotes"] {
        if has(f, name) {
            v[name] = options(&ciphertexts(f, name));
        }
    }
    if has(f, "VoterPublicKey") {
        v["VoterPublicKey"] = f["VoterPublicKey"].clone();
    }
    sponsor::affords(sb, tx, 1, TxResult::InsufficientReserve)?;
    let by = sponsor::payer(tx, &me);
    v["OwnerNode"] = listed(sb, &me, &k);
    sponsor::mark(&mut v, "Sponsor", by);
    put_json(sb, k, &v);
    sponsor::owner_count(sb, &me, by, 1);
    if let Some(token) = issuance_key(&b) {
        let at = keylet::mptoken_key(&token, &me);
        let mut m = read(sb, &at, "MPToken").ok_or(TxResult::TecInternal)?;
        m["VoteLockedAmount"] = json!(weight.to_string());
        m["BallotID"] = f["BallotID"].clone();
        put_json(sb, at, &m);
    }
    put_json(sb, id, &b);
    Ok(())
}

/// `activeVoteLock`: what of this holding was voted with, on a ballot that is still open.
pub(crate) fn locked(sb: &Sandbox, holding: &Value) -> u64 {
    let n = crate::tx::mpt::dec_field(holding, "VoteLockedAmount");
    if n == 0 || !enabled(sb, "ConfidentialVoting") {
        return 0;
    }
    let open = hash(holding, "BallotID").and_then(|k| read(sb, &k, "Ballot")).is_some_and(|b| now(sb) < number(&b, "CloseTime"));
    if open { n } else { 0 }
}

// ---- BallotFinalize -------------------------------------------------------------------------------------------------

pub(super) fn finalize_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    const OTHER: TxResult = TxResult::Own("tecBALLOT_BAD_OPTIONS");
    let (id, b) = ballot(tx, sb)?;
    no(flags(&b) & FINALIZED != 0, TxResult::Duplicate)?;
    no(now(sb) < number(&b, "CloseTime"), TxResult::Own("tecTOO_SOON"))?;
    let (results, proof) = (each(&tx.fields, "Results", "BallotResult"), bytes(&tx.fields, "ZKProof"));
    let n = number(&b, "OptionCount") as usize;
    no(results.len() != n || proof.len() != n * SHOWN, OTHER)?;
    let (tally, key, about) = (ciphertexts(&b, "EncryptedTally"), bytes(&b, "TallyPublicKey"), about(b"BF", tx, &id));
    no(tally.len() != n, TxResult::TecInternal)?;
    let c = curve()?;
    let right = |((r, ct), p): ((&&Value, &Vec<u8>), &[u8])| c.holds(weight(r), &key, ct, p, &about);
    no(!results.iter().zip(&tally).zip(proof.chunks(SHOWN)).all(right), BAD)
}

pub(super) fn finalize(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (id, mut b) = ballot(tx, sb)?;
    let said = each(&tx.fields, "Results", "BallotResult");
    b["Results"] = said.into_iter().map(|r| json!({"BallotResult": {"BallotWeight": format!("{:x}", weight(r))}})).collect();
    b["Flags"] = json!(flags(&b) | FINALIZED);
    put_json(sb, id, &b);
    Ok(())
}

// ---- BallotDelete ---------------------------------------------------------------------------------------------------

/// The voter's own vote first, then the ballot.
fn mine(tx: &TxFields, sb: &Sandbox) -> Option<(Hash256, Value)> {
    let id = hash(&tx.fields, "BallotID")?;
    let vote = vote_key(&id, &tx.account);
    read(sb, &vote, "BallotVote").map(|v| (vote, v)).or_else(|| Some((id, read(sb, &id, "Ballot")?)))
}

pub(super) fn delete_preclaim(tx: &TxFields, sb: &Sandbox) -> Step {
    const A_DAY: u32 = 86_400;
    const SOON: TxResult = TxResult::Own("tecTOO_SOON");
    let b = hash(&tx.fields, "BallotID").and_then(|k| read(sb, &k, "Ballot"));
    let (_, e) = mine(tx, sb).ok_or(TxResult::NoEntry)?;
    if e["LedgerEntryType"] == "BallotVote" {
        return no(b.is_some_and(|b| now(sb) < number(&b, "CloseTime")), SOON);
    }
    no(account(&e, "Owner") != Some(tx.account), TxResult::NoPermission)?;
    no(flags(&e) & FINALIZED == 0 && now(sb) < number(&e, "CloseTime").wrapping_add(A_DAY), SOON)
}

pub(super) fn delete(tx: &TxFields, sb: &mut Sandbox) -> Step {
    let (k, e) = mine(tx, sb).ok_or(TxResult::TecInternal)?;
    crate::ledger::directory::owner_dir_remove(sb, &tx.account, &k, page(&e, "OwnerNode"), false);
    sponsor::gone(sb, &tx.account, &e, 1);
    sb.delete(k);
    Ok(())
}
