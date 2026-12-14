//! xrpld's signature check of a whole transaction (`STTx::checkSign`), read from the transaction's bytes: the
//! transaction's own signature (single or multi), its `CounterpartySignature` and `SponsorSignature`, and each
//! `BatchSigner`, for every key type the engine knows (secp256k1 and Ed25519 in every build; with feature `pq` also
//! ML-DSA-44, Falcon-512, and `F1` account references resolved in the state, [`super::pq_tx::verify_any_key`]; and on
//! AlphaNet's profile P-256, plain or as a passkey, [`super::passkey`]).
//!
//! Citations are `file:line` in XRPLF `xrplf/alphanet-uov-falcon` @8b755aec22 ("AUF"); rippled 3.5.0 (tag `3.5.0`) has
//! the same functions, the same order and the same messages, without the post-quantum key types (`STTx.cpp`,
//! `Sign.cpp`, `Batch.h` and `HashPrefix.h` compared line by line: `Sign.cpp`, `Batch.h` and `HashPrefix.h` are
//! identical; `STTx.cpp` differs only by the key lookup that verifies references).
//!
//! | Object | Signing data | xrpld |
//! |---|---|---|
//! | the transaction, single | `STX\0` ‖ signed fields | `checkSingleSign`, `STTx.cpp:659-670`; `getSigningData`, `:171-178` |
//! | the transaction, multi | `SMT\0` ‖ signed fields ‖ signer's account | `checkMultiSign`, `:805-837`; `Sign.cpp:132-147`; `Sign.h:127-131` |
//! | `CounterpartySignature` | as the transaction, prefix `CPT\0` / `CPM\0` once `fixCleanup3_4_0` is on, else `STX\0` / `SMT\0` | `:304-311`; `signingPrefix`, `Sign.cpp:53-73` |
//! | `SponsorSignature` | the same with `SPN\0` / `SPM\0` | `:313-320` |
//! | a `BatchSigner`, single | `BCH\0` ‖ outer account ‖ outer sequence ‖ flags ‖ count ‖ inner IDs ‖ batch signer's account | `checkBatchSingleSign`, `:673-687`; `serializeBatch`, `Batch.h:14-28` |
//! | a `BatchSigner`, multi | the same ‖ signer's account | `checkBatchMultiSign`, `:773-802` |
//!
//! The signed fields are the transaction's top-level fields less the `kNotSigning` ones (TxnSignature, Signature,
//! MasterSignature, CounterpartySignature, SponsorSignature, Signers, BatchSigners, and the profile's
//! PQKeySignature), in canonical order (`STObject::addWithoutSigningFields`). The multi-signature rules are
//! `multiSignHelper`'s (`STTx.cpp:689-770`): 1 to 32 signers, sorted by account and unique, none the transaction's own
//! account (or its `Delegate`), each verified.
//!
//! A reference the state cannot resolve is not verified (xrpld's `PQReferencePolicy::Defer`, `verifyAnyKey`,
//! `:519-526`): the check passes and says so, and the mempool holds the transaction (`terNO_PQ_KEY` at preclaim).

use super::stobject::{account20, be_u32, get, inner, signed_fields, Field};

/// A reader of current state: an entry's binary bytes by its key.
pub type State<'a> = &'a dyn Fn(&[u8; 32]) -> Option<Vec<u8>>;

/// The outcome of one signature check.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KeyCheck {
    Good,
    /// "Invalid signature.": the key names no signer, or the signature does not verify.
    Bad,
    /// A reference the state cannot resolve: not checked. (Feature `pq` only: classic keys name no reference.)
    #[cfg_attr(not(feature = "pq"), allow(dead_code))]
    Deferred,
    /// A reference whose `PQPublicKey` entry does not hold the key its id names: "PQ key reference does not match
    /// key." (`STTx.cpp:527-531`).
    #[cfg_attr(not(feature = "pq"), allow(dead_code))]
    NotBinding,
}

/// Transaction types this module names (the same numbers in every branch).
pub(crate) const TT_BATCH: u16 = 71;
pub(crate) const TT_LOAN_SET: u16 = 80;

// Hash prefixes (`HashPrefix.h:64-114`): three letters and a zero byte.
pub(crate) const STX: &[u8; 4] = b"STX\0";
pub(crate) const SMT: &[u8; 4] = b"SMT\0";
const CPT: &[u8; 4] = b"CPT\0";
const CPM: &[u8; 4] = b"CPM\0";
const SPN: &[u8; 4] = b"SPN\0";
const SPM: &[u8; 4] = b"SPM\0";
const BCH: &[u8; 4] = b"BCH\0";

/// The top-level fields no signature covers in rippled 3.5.0 (`kNotSigning` in `sfields.macro`): TxnSignature (7,4),
/// Signature (7,6), MasterSignature (7,18), CounterpartySignature (14,37), SponsorSignature (14,38), Signers (15,3),
/// BatchSigners (15,31). Feature `pq` adds the profile's PQKeySignature ([`crate::pq::Numbers::not_signing`]).
pub(crate) const NOT_SIGNING_CLASSIC: [(u8, u8); 7] = [(7, 4), (7, 6), (7, 18), (14, 37), (14, 38), (15, 3), (15, 31)];

/// The not-signing fields of the build (and, with `pq`, of the profile).
pub(crate) fn not_signing() -> Vec<(u8, u8)> {
    #[cfg(feature = "pq")]
    {
        let mut v = NOT_SIGNING_CLASSIC.to_vec();
        for &f in crate::pq::numbers().not_signing {
            if !v.contains(&f) {
                v.push(f);
            }
        }
        v
    }
    #[cfg(not(feature = "pq"))]
    NOT_SIGNING_CLASSIC.to_vec()
}

/// One signature by `key` over `data`: xrpld's `verifyAnyKey` (`STTx.cpp:491-537`). Without `pq`: a secp256k1 key
/// (33 bytes, `02`/`03`; ECDSA over SHA-512Half of the data) or an Ed25519 key (33 bytes, `ED`; over the data), and
/// nothing else names a signer. With `pq`: also every post-quantum key and reference the rules allow. `own` is the key
/// id and key a publishing `PQKeySet` carries.
pub(crate) fn verify_key(
    key: &[u8],
    data: &[u8],
    signature: &[u8],
    own: Option<(&[u8; 20], &[u8])>,
    state: State<'_>,
) -> KeyCheck {
    #[cfg(feature = "pq")]
    {
        super::pq_tx::verify_any_key(key, data, signature, own, state)
    }
    #[cfg(not(feature = "pq"))]
    {
        let _ = (own, state);
        verify_classic(key, data, signature)
    }
}

/// A secp256k1 or Ed25519 signature; anything else is "Invalid signature.".
pub(crate) fn verify_classic(key: &[u8], data: &[u8], signature: &[u8]) -> KeyCheck {
    let ok = if key.len() == 33 && key[0] == 0xED {
        matches!(xrpl_core::crypto::ed25519::verify(key, data, signature), Ok(true))
    } else if key.len() == 33 && (key[0] == 0x02 || key[0] == 0x03) {
        let digest = xrpl_core::crypto::signing::sha512_half(data);
        matches!(xrpl_core::crypto::secp256k1::verify(key, &digest, signature), Ok(true))
    } else {
        false
    };
    if ok {
        KeyCheck::Good
    } else {
        KeyCheck::Bad
    }
}

/// What a check needs besides the transaction.
pub(crate) struct SignCtx<'a> {
    /// A publishing `PQKeySet`'s key id and key: references to it resolve to it in every signature
    /// (`STTx.cpp:284-297`).
    pub own: Option<([u8; 20], &'a [u8])>,
    pub state: State<'a>,
    /// The transaction's own single signature was verified already (the codec path of [`super::validate`]); every
    /// other check here still runs.
    pub main_single_verified: bool,
}

/// The role a role signature speaks for, which decides its prefix (the transaction's own role always signs `STX\0` /
/// `SMT\0`).
#[derive(Clone, Copy)]
enum Role {
    Counterparty,
    Sponsor,
}

/// `signingPrefix` (`Sign.cpp:53-73`): before `fixCleanup3_4_0` every role signs as the transaction does.
fn prefixes(role: Role, role_prefixes: bool) -> (&'static [u8; 4], &'static [u8; 4]) {
    match (role, role_prefixes) {
        (_, false) => (STX, SMT),
        (Role::Counterparty, true) => (CPT, CPM),
        (Role::Sponsor, true) => (SPN, SPM),
    }
}

fn b58(id: &[u8; 20]) -> String {
    xrpl_core::address::encode_account_id(id)
}

/// The account of a signer object, or the error xrpld's missing-field throw becomes.
fn signer_account(obj: &[Field<'_>]) -> Result<[u8; 20], String> {
    get(obj, 8, 1).and_then(|f| account20(f.value)).ok_or_else(|| "Invalid signature.".to_string())
}

/// `multiSignHelper` (`STTx.cpp:689-770`) over a signature object's `Signers`; `start` is the signing data before the
/// signer's account.
fn multi_sign(obj: &[Field<'_>], txn_account: Option<[u8; 20]>, start: &[u8], ctx: &SignCtx<'_>, deferred: &mut bool) -> Result<(), String> {
    let Some(signers) = get(obj, 15, 3) else { return Err("Empty SigningPubKey.".into()) };
    if get(obj, 7, 4).is_some() {
        return Err("Cannot both single- and multi-sign.".into());
    }
    let members = inner(signers).ok_or("Invalid Signers array size.")?;
    if members.is_empty() || members.len() > 32 {
        return Err("Invalid Signers array size.".into());
    }
    let own = ctx.own.as_ref().map(|(id, k)| (id, *k));
    let mut last = [0u8; 20];
    for m in &members {
        // Every member of Signers is a Signer object (14,16) (the inner object template).
        if (m.t, m.f) != (14, 16) {
            return Err("Invalid signature.".into());
        }
        let s = inner(m).ok_or("Invalid signature.")?;
        let account = signer_account(&s)?;
        if txn_account == Some(account) {
            return Err("Invalid multisigner.".into());
        }
        if last == account {
            return Err("Duplicate Signers not allowed.".into());
        }
        if last > account {
            return Err("Unsorted Signers array.".into());
        }
        last = account;
        let key = get(&s, 7, 3).map(|f| f.value).unwrap_or_default();
        let sig = get(&s, 7, 4).map(|f| f.value).unwrap_or_default();
        let data = [start, &account[..]].concat();
        match verify_key(key, &data, sig, own, ctx.state) {
            KeyCheck::Good => {}
            KeyCheck::Deferred => *deferred = true,
            KeyCheck::Bad => return Err(format!("Invalid signature on account {}.", b58(&account))),
            KeyCheck::NotBinding => return Err(format!("PQ key reference does not match key. Account {}.", b58(&account))),
        }
    }
    Ok(())
}

/// One signature object: single-signed (`singleSignHelper`, `STTx.cpp:623-656`) when its SigningPubKey is not empty,
/// else multi-signed. `single` is the whole single-signing data; `multi_start` the multi-signing data before each
/// signer's account; `txn_account` the account that may not multi-sign for itself.
fn check_object(
    obj: &[Field<'_>],
    single: &[u8],
    multi_start: &[u8],
    txn_account: Option<[u8; 20]>,
    verified: bool,
    ctx: &SignCtx<'_>,
    deferred: &mut bool,
) -> Result<(), String> {
    let key = get(obj, 7, 3).map(|f| f.value).unwrap_or_default();
    if key.is_empty() {
        return multi_sign(obj, txn_account, multi_start, ctx, deferred);
    }
    if get(obj, 15, 3).is_some() {
        return Err("Cannot both single- and multi-sign.".into());
    }
    // A P-256 key (xrpld 5f17c29 `verifySignature`, `STTx.cpp:769-791`): verified here, with its `PasskeySignature`
    // when it has one, whatever the rules (preflight refuses it while Passkey is off). The codec path leaves it here.
    #[cfg(feature = "pq")]
    if super::passkey::is_p256_key(key) {
        return if super::passkey::verify_object(obj, key, single) { Ok(()) } else { Err("Invalid signature.".into()) };
    }
    let sig = get(obj, 7, 4).map(|f| f.value);
    if verified && sig.is_some() {
        return Ok(());
    }
    match verify_key(key, single, sig.unwrap_or_default(), ctx.own.as_ref().map(|(id, k)| (id, *k)), ctx.state) {
        KeyCheck::Good => Ok(()),
        KeyCheck::Deferred => {
            *deferred = true;
            Ok(())
        }
        KeyCheck::Bad => Err("Invalid signature.".into()),
        KeyCheck::NotBinding => Err("PQ key reference does not match key.".into()),
    }
}

/// A role signature (`CounterpartySignature`, `SponsorSignature`), under the era the rules give. Rules unknown (no
/// ledger read yet): either era's prefix is taken, so the mempool never refuses for a rule it cannot see.
fn check_role(obj: &[Field<'_>], role: Role, signed: &[u8], ctx: &SignCtx<'_>, deferred: &mut bool) -> Result<(), String> {
    let era = super::context::amendment_enabled("fixCleanup3_4_0");
    let attempt = |new: bool, d: &mut bool| {
        let (p1, p2) = prefixes(role, new);
        check_object(obj, &[&p1[..], signed].concat(), &[&p2[..], signed].concat(), None, false, ctx, d)
    };
    match era {
        Some(new) => attempt(new, deferred),
        None => {
            let mut d = false;
            match attempt(true, &mut d) {
                Ok(()) => {
                    *deferred |= d;
                    Ok(())
                }
                Err(e) => {
                    let mut d_old = false;
                    attempt(false, &mut d_old).map(|()| *deferred |= d_old).map_err(|_| e)
                }
            }
        }
    }
}

/// The IDs of a Batch's inner transactions, SHA-512Half(`TXN\0` ‖ each `RawTransaction`'s fields), in order
/// (`getBatchTransactionIDs`, `STTx.cpp:879-888`).
pub(crate) fn inner_ids(top: &[Field<'_>]) -> Option<Vec<[u8; 32]>> {
    let raw = get(top, 15, 30)?;
    inner(raw)?
        .iter()
        .map(|m| Some(xrpl_core::crypto::signing::sha512_half(&[&b"TXN\0"[..], m.value].concat())))
        .collect()
}

/// `serializeBatch` (`Batch.h:14-28`): `BCH\0` ‖ outer account ‖ outer sequence (its Sequence, or its TicketSequence
/// when Sequence is 0) ‖ flags ‖ the number of inner transactions ‖ their IDs.
fn batch_data(top: &[Field<'_>], ids: &[[u8; 32]]) -> Option<Vec<u8>> {
    let account = account20(get(top, 8, 1)?.value)?;
    let seq = get(top, 2, 4).and_then(|f| be_u32(f.value)).unwrap_or(0);
    let seq = if seq != 0 { seq } else { get(top, 2, 41).and_then(|f| be_u32(f.value)).unwrap_or(0) };
    let flags = get(top, 2, 2).and_then(|f| be_u32(f.value)).unwrap_or(0);
    let mut d = BCH.to_vec();
    d.extend_from_slice(&account);
    d.extend_from_slice(&seq.to_be_bytes());
    d.extend_from_slice(&flags.to_be_bytes());
    d.extend_from_slice(&(ids.len() as u32).to_be_bytes());
    for id in ids {
        d.extend_from_slice(id);
    }
    Some(d)
}

/// xrpld's `STTx::checkSign(rules, lookup, Defer)` (`STTx.cpp:277-330`) on the transaction's top-level fields, in its
/// order: the transaction's own signature, the counterparty's, the sponsor's, then the batch signers'. Ok(true) when a
/// reference could not be resolved (the signature it makes is not checked); Err with xrpld's words otherwise, the role
/// ones prefixed as xrpld prefixes them ("Counterparty: ", "Sponsor: ").
pub(crate) fn check_sign(top: &[Field<'_>], ctx: &SignCtx<'_>) -> Result<bool, String> {
    let signed = signed_fields(top, &not_signing());
    let mut deferred = false;
    // The transaction: the account that may not multi-sign for itself is its initiator, the Delegate when there is
    // one (`getInitiator`, `STTx.cpp:901-913`).
    let initiator = get(top, 8, 12).or_else(|| get(top, 8, 1)).and_then(|f| account20(f.value));
    check_object(
        top,
        &[&STX[..], &signed].concat(),
        &[&SMT[..], &signed].concat(),
        initiator,
        ctx.main_single_verified,
        ctx,
        &mut deferred,
    )?;
    if let Some(cp) = get(top, 14, 37) {
        let obj = inner(cp).ok_or("Counterparty: Invalid signature.")?;
        check_role(&obj, Role::Counterparty, &signed, ctx, &mut deferred).map_err(|e| format!("Counterparty: {e}"))?;
    }
    if let Some(sp) = get(top, 14, 38) {
        let obj = inner(sp).ok_or("Sponsor: Invalid signature.")?;
        check_role(&obj, Role::Sponsor, &signed, ctx, &mut deferred).map_err(|e| format!("Sponsor: {e}"))?;
    }
    if let Some(bs) = get(top, 15, 31) {
        // checkBatchSign (`STTx.cpp:332-386`): at most 24 entries (`kMaxBatchSigners`, `Protocol.h:487`) before any
        // is verified.
        let members = inner(bs).ok_or("Invalid signature.")?;
        if members.len() > 24 {
            return Err("BatchSigners array exceeds max entries.".into());
        }
        let ids = inner_ids(top).ok_or("Missing inner transactions.")?;
        let data = batch_data(top, &ids).ok_or("Missing inner transactions.")?;
        for m in &members {
            if (m.t, m.f) != (14, 35) {
                return Err("Invalid signature.".into());
            }
            let obj = inner(m).ok_or("Invalid signature.")?;
            let account = signer_account(&obj)?;
            let with_account = [&data[..], &account[..]].concat();
            check_object(&obj, &with_account, &with_account, Some(account), false, ctx, &mut deferred)?;
        }
    }
    Ok(deferred)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefixes_follow_the_era() {
        assert_eq!(prefixes(Role::Counterparty, false), (STX, SMT));
        assert_eq!(prefixes(Role::Sponsor, false), (STX, SMT));
        assert_eq!(prefixes(Role::Counterparty, true), (CPT, CPM));
        assert_eq!(prefixes(Role::Sponsor, true), (SPN, SPM));
        // HashPrefix: the three letters shifted into the top three bytes (HashPrefix.h:64-114).
        assert_eq!(u32::from_be_bytes(*STX), (u32::from(b'S') << 24) | (u32::from(b'T') << 16) | (u32::from(b'X') << 8));
        assert_eq!(u32::from_be_bytes(*BCH), 0x4243_4800);
    }

    /// A field header: type and field codes, each in the low nibble or a byte of its own.
    fn header(t: u8, f: u8) -> Vec<u8> {
        match (t < 16, f < 16) {
            (true, true) => vec![(t << 4) | f],
            (false, true) => vec![f, t],
            (true, false) => vec![t << 4, f],
            (false, false) => vec![0, t, f],
        }
    }

    fn assemble(mut fields: Vec<(u8, u8, Vec<u8>)>) -> Vec<u8> {
        fields.sort_by_key(|x| (x.0, x.1));
        fields.into_iter().flat_map(|(t, f, v)| [header(t, f), v].concat()).collect()
    }

    fn vl(b: &[u8]) -> Vec<u8> {
        [vec![b.len() as u8], b.to_vec()].concat()
    }

    /// `SponsorSignature` (`STTx.cpp:313-320`), which the engine's codec cannot encode, built here field by field: a
    /// Payment with `Sponsor` and `SponsorFlags`, the sponsor signing `SPN\0` / `SPM\0` once fixCleanup3_4_0 is on,
    /// `STX\0` / `SMT\0` before; the rules unknown, either.
    #[test]
    fn a_sponsor_signs_with_its_eras_prefix() {
        use xrpl_core::crypto::{secp256k1, signing::sha512_half};
        let key = |seed: u8| secp256k1::derive_keypair(&[seed; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
        let ((_, owner_pk), (sp_sk, sp_pk), (c1_sk, c1_pk), (c2_sk, c2_pk)) = (key(1), key(2), key(3), key(4));
        let id = |pk: &[u8]| xrpl_core::crypto::signing::public_key_to_account_id(pk);
        let drops = |d: u64| (0x4000_0000_0000_0000u64 | d).to_be_bytes().to_vec();
        let fields = vec![
            (1, 2, vec![0, 0]),
            (2, 2, vec![0, 0, 0, 0]),
            (2, 4, vec![0, 0, 0, 1]),
            (2, 74, vec![0, 0, 0, 1]),
            (6, 1, drops(1_000_000)),
            (6, 8, drops(12)),
            (7, 3, vl(&owner_pk)),
            (8, 1, vl(&id(&owner_pk))),
            (8, 3, vl(&[9; 20])),
            (8, 27, vl(&id(&sp_pk))),
        ];
        let signed = assemble(fields.clone());
        let sign = |sk: &[u8], data: &[u8]| secp256k1::sign(sk, &sha512_half(data)).unwrap();
        let with_sponsor = |object: Vec<u8>| {
            let mut f = fields.clone();
            f.push((7, 4, vl(&[0x30; 70])));
            f.push((14, 38, [object, vec![0xE1]].concat()));
            assemble(f)
        };
        let single = |prefix: &[u8; 4]| {
            with_sponsor([header(7, 3), vl(&sp_pk), header(7, 4), vl(&sign(&sp_sk, &[&prefix[..], &signed].concat()))].concat())
        };
        let multi = |prefix: &[u8; 4], flip: bool| {
            let mut signers: Vec<([u8; 20], Vec<u8>)> = [(&c1_sk, &c1_pk), (&c2_sk, &c2_pk)]
                .iter()
                .map(|(sk, pk)| {
                    let mut sig = sign(sk, &[&prefix[..], &signed, &id(pk)].concat());
                    if flip && pk == &&c2_pk {
                        sig[10] ^= 1;
                    }
                    (id(pk), [vec![0xE0, 0x10], header(7, 3), vl(pk), header(7, 4), vl(&sig), header(8, 1), vl(&id(pk)), vec![0xE1]].concat())
                })
                .collect();
            signers.sort_by(|a, b| a.0.cmp(&b.0));
            let array: Vec<u8> = signers.into_iter().flat_map(|(_, s)| s).collect();
            with_sponsor([header(7, 3), vec![0], vec![0xF3], array, vec![0xF1]].concat())
        };
        let none = |_: &[u8; 32]| -> Option<Vec<u8>> { None };
        let ctx = SignCtx { own: None, state: &none, main_single_verified: true };
        let judge = |blob: &[u8]| check_sign(&crate::mempool::stobject::fields(blob).expect("reads"), &ctx);
        let fix = crate::mempool::context::amendment_id("fixCleanup3_4_0");
        crate::mempool::context::force_amendments(Some(vec![fix]));
        assert_eq!(judge(&single(SPN)), Ok(false));
        assert_eq!(judge(&single(STX)), Err("Sponsor: Invalid signature.".into()));
        assert_eq!(judge(&multi(SPM, false)), Ok(false));
        assert!(judge(&multi(SPM, true)).unwrap_err().starts_with("Sponsor: Invalid signature on account"));
        crate::mempool::context::force_amendments(Some(vec![]));
        assert_eq!(judge(&single(STX)), Ok(false));
        assert_eq!(judge(&multi(SMT, false)), Ok(false));
        assert_eq!(judge(&single(SPN)), Err("Sponsor: Invalid signature.".into()));
        crate::mempool::context::force_amendments(None);
        if crate::amendment_guard::enabled().is_none() {
            assert_eq!((judge(&single(SPN)), judge(&single(STX))), (Ok(false), Ok(false)), "rules unknown: either era");
        }
    }

    #[test]
    fn only_secp256k1_and_ed25519_are_classic_keys() {
        assert_eq!(verify_classic(&[0x04; 33], b"m", &[0; 64]), KeyCheck::Bad);
        assert_eq!(verify_classic(&[], b"m", &[]), KeyCheck::Bad);
        assert_eq!(verify_classic(&[0xED; 33], b"m", &[0; 64]), KeyCheck::Bad);
    }
}
