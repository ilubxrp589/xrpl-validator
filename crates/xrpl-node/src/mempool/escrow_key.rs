//! Feature `pq`: what an escrow's `Condition` and `Fulfillment` may be, and escrows that a key releases, as XRPLF's
//! `xrplf/escrow-key-condition` branch has them (9e1d6a1f12, 16 December 2026; amendment `EscrowKeyCondition`, on no public
//! network yet, AlphaNet included).
//!
//! rippled takes one type of crypto-condition, the hash of a preimage. The branch adds a second (type 5): the hash of a
//! public key. The fulfillment holds the key and its signature over `ECD\0` ‖ the network ID ‖ the escrow's ledger key, so it
//! is good for one escrow of one network. The condition names no algorithm: any key of the server's table does, whose
//! amendment is on (here [`claim_key_verifies`]: secp256k1, Ed25519, and the profile's post-quantum keys but UOV, which is
//! named by reference and verifies nothing by itself).
//!
//! What is refused (`temMALFORMED`): on an EscrowCreate a condition that does not parse; on an EscrowFinish one of the two
//! without the other, and with fixCleanup3_5_0 either one that does not parse. A key condition does not parse while
//! `EscrowKeyCondition` is off, nor a key whose algorithm is. A signature that is not the key's is no refusal: it takes the fee
//! (`tecCRYPTOCONDITION_ERROR`), which [`predict`] says. `docs/post-quantum/escrow-key-condition-2026-12-23.md`.

use sha2::{Digest, Sha256};
use xrpl_ledger::ledger::keylet;

use super::context::{amendment_enabled, network_id};
use super::preflight::{claim_key_verifies, Refusal};
use super::sign::State;
use super::stobject::{account20, be_u16, be_u32, fields, get, Field};
use super::{ter, Prediction};

const TT_ESCROW_CREATE: u16 = 1;
const TT_ESCROW_FINISH: u16 = 2;
const LT_ESCROW: u16 = 0x0075;
const FULFILLMENT: (u8, u8) = (7, 16);
const CONDITION: (u8, u8) = (7, 17);
/// `kMaxSerializedCondition`, `kMaxSerializedFulfillment` (a preimage's; a key signature's has no limit of its own) and
/// `PreimageSha256::kMaxPreimageLength`.
const MAX_CONDITION: usize = 128;
const MAX_FULFILLMENT: usize = 256;
const MAX_PREIMAGE: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Preimage,
    Key,
}

/// `Condition`: its type, fingerprint and cost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Condition {
    kind: Kind,
    fingerprint: [u8; 32],
    cost: u32,
}

/// `Fulfillment`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fulfillment<'a> {
    Preimage(&'a [u8]),
    Key { key: &'a [u8], signature: &'a [u8] },
}

/// `der::parsePreamble` and the bytes it announces: the identifier, the value and what follows it. A length may be written
/// in more octets than it needs, at most eight; not as zero in the long form.
fn element(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&id, b) = b.split_first()?;
    let (&first, b) = b.split_first()?;
    if id & 0x1F == 0x1F {
        return None; // A tag of more than one octet.
    }
    let (length, b) = if first & 0x80 == 0 {
        (u64::from(first), b)
    } else {
        let octets = usize::from(first & 0x7F);
        if octets == 0 || octets > 8 || octets > b.len() {
            return None;
        }
        let (n, b) = b.split_at(octets);
        (n.iter().fold(0, |n, b| n << 8 | u64::from(*b)), b)
    };
    if first & 0x80 != 0 && length == 0 {
        return None;
    }
    let length = usize::try_from(length).ok().filter(|n| *n <= b.len())?;
    let (value, rest) = b.split_at(length);
    Some((id, value, rest))
}

/// The field with the context tag `tag`, primitive, and what follows it.
fn field(b: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    element(b).filter(|(id, _, _)| *id == 0x80 | tag).map(|(_, value, rest)| (value, rest))
}

/// The outermost element, constructed: its type and its payload. Nothing may follow it.
fn outer(b: &[u8]) -> Option<(Kind, &[u8])> {
    let (id, payload, rest) = element(b)?;
    let kind = match id {
        0xA0 => Kind::Preimage,
        0xA5 => Kind::Key,
        _ => return None,
    };
    rest.is_empty().then_some((kind, payload))
}

/// `Condition::deserialize`.
fn condition(b: &[u8]) -> Option<Condition> {
    let (kind, payload) = outer(b)?;
    if payload.len() > MAX_CONDITION {
        return None;
    }
    let (fingerprint, rest) = field(payload, 0)?;
    let (cost, rest) = field(rest, 1)?;
    // `parseInteger<uint32>`: a signed number's octets, a fifth only to say that it is not negative.
    let negative = cost.first().is_none_or(|b| b & 0x80 != 0);
    if !rest.is_empty() || negative || cost.len() > 5 || (cost.len() == 5 && cost[0] != 0) {
        return None;
    }
    let cost = cost.iter().fold(0u64, |n, b| n << 8 | u64::from(*b));
    if kind == Kind::Preimage && cost > MAX_PREIMAGE as u64 {
        return None;
    }
    Some(Condition { kind, fingerprint: fingerprint.try_into().ok()?, cost: u32::try_from(cost).ok()? })
}

/// `Fulfillment::deserialize`.
fn fulfillment(b: &[u8]) -> Option<Fulfillment<'_>> {
    let (kind, payload) = outer(b)?;
    let (first, rest) = field(payload, 0)?;
    match kind {
        Kind::Preimage => {
            let fits = payload.len() <= MAX_FULFILLMENT && first.len() <= MAX_PREIMAGE && rest.is_empty();
            fits.then_some(Fulfillment::Preimage(first))
        }
        Kind::Key => {
            let (signature, rest) = field(rest, 1)?;
            // `parseOctetString`'s own limit.
            let fits = first.len() <= 65_535 && signature.len() <= 65_535 && rest.is_empty();
            fits.then_some(Fulfillment::Key { key: first, signature })
        }
    }
}

impl Fulfillment<'_> {
    /// The condition it fulfills: a preimage's SHA-256 and length; the SHA-256 of the DER sequence that holds the key, and
    /// the key's length.
    fn condition(&self) -> Condition {
        let (kind, fingerprint, cost) = match self {
            Self::Preimage(p) => (Kind::Preimage, Sha256::digest(p), p.len()),
            Self::Key { key, .. } => (Kind::Key, Sha256::digest(der(0x30, &der(0x80, key))), key.len()),
        };
        Condition { kind, fingerprint: fingerprint.into(), cost: cost as u32 }
    }
}

/// A DER element: its length in the fewest octets.
fn der(id: u8, value: &[u8]) -> Vec<u8> {
    let octets: Vec<u8> = value.len().to_be_bytes().into_iter().skip_while(|b| *b == 0).collect();
    let length = match value.len() {
        n @ 0..=0x7F => vec![n as u8],
        _ => [&[0x80 | octets.len() as u8][..], &octets].concat(),
    };
    [&[id][..], &length, value].concat()
}

/// `validate`: the fulfillment is the condition's, and good for `message` (a preimage's for any).
fn fulfills(f: &Fulfillment<'_>, c: &Condition, message: &[u8]) -> bool {
    if f.condition() != *c {
        return false;
    }
    match f {
        Fulfillment::Preimage(_) => true,
        Fulfillment::Key { key, signature } => {
            !xrpl_core::crypto::ed25519::is_weak_public_key(key) && claim_key_verifies(key, message, signature) == Some(true)
        }
    }
}

/// `keyConditionMessage`: `HashPrefix::EscrowCondition`, the network ID, the escrow's ledger key.
fn message(network: u32, escrow: &[u8; 32]) -> Vec<u8> {
    [&b"ECD\0"[..], &network.to_be_bytes(), escrow].concat()
}

fn value<'a>(f: &[Field<'a>], n: (u8, u8)) -> Option<&'a [u8]> {
    get(f, n.0, n.1).map(|x| x.value)
}

/// `isKeyConditionDisabled`: a key condition while its amendment is off, or a key of no algorithm that is on.
fn disabled(c: &Condition, f: Option<&Fulfillment<'_>>) -> bool {
    let off = amendment_enabled("EscrowKeyCondition") == Some(false);
    let key = match f {
        Some(Fulfillment::Key { key, .. }) => Some(*key),
        _ => None,
    };
    let no_algorithm = key.is_some_and(|k| claim_key_verifies(k, b"", b"").is_none());
    ((c.kind == Kind::Key || key.is_some()) && off) || no_algorithm
}

/// What `EscrowCreate::preflight`, `EscrowFinish::preflight` and `preflightSigValidated` say of the two fields.
pub(crate) fn preflight(top: &[Field<'_>], tt: u16) -> Result<(), Refusal> {
    let malformed = || Err(Refusal::Invalid(ter::reason("temMALFORMED")));
    let (c, f) = (value(top, CONDITION), value(top, FULFILLMENT));
    match (tt, c, f) {
        (TT_ESCROW_CREATE, Some(c), _) => match condition(c) {
            Some(c) if !disabled(&c, None) => Ok(()),
            _ => malformed(),
        },
        (TT_ESCROW_FINISH, Some(_), None) | (TT_ESCROW_FINISH, None, Some(_)) => malformed(),
        (TT_ESCROW_FINISH, Some(c), Some(f)) if amendment_enabled("fixCleanup3_5_0") == Some(true) => {
            match (condition(c), fulfillment(f)) {
                (Some(c), Some(f)) if !disabled(&c, Some(&f)) => Ok(()),
                _ => malformed(),
            }
        }
        _ => Ok(()),
    }
}

/// An EscrowFinish with a key condition: its result, as far as the escrow, its times and the signature decide it
/// (`EscrowFinish::preclaim`, `doApply`).
pub(crate) fn predict(top: &[Field<'_>], tt: u16, state: State<'_>) -> Prediction {
    let unknown = |why: &str| Prediction::Unknown(why.into());
    let code = |code: &str, why: &str| Prediction::Code(ter::reason_with(code, why));
    let named = value(top, CONDITION).and_then(condition).filter(|c| c.kind == Kind::Key);
    let (TT_ESCROW_FINISH, Some(named)) = (tt, named) else { return Prediction::None };
    let u32_of = |f: &[Field<'_>], n| get(f, 2, n).and_then(|x| be_u32(x.value));
    let (Some(owner), Some(sequence)) = (get(top, 8, 2).and_then(|x| account20(x.value)), u32_of(top, 25)) else {
        return unknown("no Owner or OfferSequence");
    };
    let key = keylet::escrow_key(&owner, sequence).0;
    let Some(entry) = state(&key) else { return code("tecNO_TARGET", "no such escrow") };
    let e = fields(&entry).unwrap_or_default();
    if get(&e, 1, 1).and_then(|x| be_u16(x.value)) != Some(LT_ESCROW) {
        return code("tecNO_TARGET", "no such escrow");
    }
    // FinishAfter, CancelAfter, against the parent close time.
    let (after, before) = (u32_of(&e, 37), u32_of(&e, 36));
    if after.is_some() || before.is_some() {
        let Some(now) = super::confidential::parent_close_time() else {
            return unknown("the escrow's times need the parent close time, which is not known here");
        };
        if after.is_some_and(|t| now <= t) || before.is_some_and(|t| now > t) {
            return code("tecNO_PERMISSION", "too soon, or too late");
        }
    }
    if amendment_enabled("SmartEscrow") != Some(false) {
        return unknown("with SmartEscrow the destination is looked at before the condition");
    }
    let given = value(top, FULFILLMENT).and_then(fulfillment);
    let good = given.is_some_and(|f| fulfills(&f, &named, &message(network_id(), &key)));
    if !good || value(&e, CONDITION) != value(top, CONDITION) {
        return code("tecCRYPTOCONDITION_ERROR", "the fulfillment is not the condition's, or the condition not the escrow's");
    }
    unknown("EscrowFinish's other rules are not ported")
}

#[cfg(test)]
mod tests {
    use super::*;
    use xrpl_core::crypto::{ed25519, secp256k1};

    fn der(tag: u8, v: &[u8]) -> Vec<u8> {
        let len = match v.len() {
            n @ 0..=127 => vec![n as u8],
            n @ 128..=255 => vec![0x81, n as u8],
            n => vec![0x82, (n >> 8) as u8, n as u8],
        };
        [&[tag][..], &len, v].concat()
    }

    fn key_condition(key: &[u8]) -> Vec<u8> {
        let hash = Sha256::digest(der(0x30, &der(0x80, key)));
        let cost = if key.len() < 128 { vec![key.len() as u8] } else { (key.len() as u16).to_be_bytes().to_vec() };
        der(0xA5, &[der(0x80, &hash), der(0x81, &cost)].concat())
    }

    fn key_fulfillment(key: &[u8], signature: &[u8]) -> Vec<u8> {
        der(0xA5, &[der(0x80, key), der(0x81, signature)].concat())
    }

    /// The preimage type as rippled's own tests have it (`PreimageSha256_test.cpp`: the empty preimage, and "aaa"), and the
    /// key type as the branch's `KeySignature_test.cpp` has it.
    #[test]
    fn conditions_and_fulfillments_parse_as_xrplds_do() {
        let empty = hex::decode("A0258020E3B0C44298FC1C149AFBF4C8996FB92427AE41E4649B934CA495991B7852B855810100").unwrap();
        let c = condition(&empty).expect("the empty preimage's");
        assert_eq!((c.kind, c.cost), (Kind::Preimage, 0));
        let f = hex::decode("A0028000").unwrap();
        assert_eq!(fulfillment(&f), Some(Fulfillment::Preimage(&[])));
        assert!(fulfills(&fulfillment(&f).unwrap(), &c, b""));
        let aaa = hex::decode("A0058003616161").unwrap();
        assert_eq!(fulfillment(&aaa), Some(Fulfillment::Preimage(b"aaa")));
        assert!(!fulfills(&fulfillment(&aaa).unwrap(), &c, b""));

        let key = [7u8; 1312];
        let c = key_condition(&key);
        assert_eq!(c.len(), 40);
        let c = condition(&c).expect("a key's");
        assert_eq!((c.kind, c.cost), (Kind::Key, 1312));
        let f = key_fulfillment(&key, &[9; 2420]);
        assert_eq!(fulfillment(&f), Some(Fulfillment::Key { key: &key, signature: &[9; 2420] }));
        // A key of 46,593 bytes parses too.
        assert!(matches!(fulfillment(&key_fulfillment(&[1; 46_593], &[0])), Some(Fulfillment::Key { .. })));
        // A length in more octets than it needs.
        let mut long = vec![0xA0, 0x84, 0, 0, 0, 5];
        long.extend_from_slice(&aaa[2..]);
        assert_eq!(fulfillment(&long), Some(Fulfillment::Preimage(b"aaa")));
    }

    #[test]
    fn what_does_not_parse() {
        for (bad, why) in [
            ("", "nothing"),
            ("A5", "no length"),
            ("A5028000", "no signature"),
            ("A50481008000", "the signature before the key"),
            ("A50480058100", "a key longer than the rest"),
            ("A50A80850100000001AA8100", "a length of 2^32 + 1"),
            ("A506800081008000", "a third field"),
            ("A502800000", "a byte after it"),
            ("A080", "the indefinite length"),
            ("A08100", "a zero in the long form"),
            ("A089010000000000000000", "nine octets of length"),
            ("8002", "not constructed"),
            ("25048000", "not context-specific"),
            ("BF0100", "a long tag"),
            ("A4048000", "Ed25519-SHA-256, which rippled does not take"),
            ("A6028000", "a type there is not"),
        ] {
            assert_eq!(fulfillment(&hex::decode(bad).unwrap()), None, "{why}");
        }
        assert_eq!(fulfillment(&der(0xA0, &der(0x80, &[1; 129]))), None, "a preimage of 129 bytes");
        let good = key_condition(&[7; 33]);
        let change = |at: usize, to: u8| {
            let mut c = good.clone();
            c[at] = to;
            condition(&c)
        };
        assert!(condition(&good).is_some());
        assert_eq!(change(0, 0xA4), None, "another type");
        assert_eq!(change(2, 0x81), None, "the fields' order");
        assert_eq!(change(3, 31), None, "a fingerprint of 31 bytes");
        assert_eq!(change(38, 0x80), None, "a negative cost");
        assert_eq!(condition(&[&good[..], &[0]].concat()), None, "a byte after it");
        let costly = der(0xA0, &[der(0x80, &[1; 32]), der(0x81, &[0, 129])].concat());
        assert_eq!(condition(&costly), None, "a preimage's cost above 128");
        let five = |first: u8| condition(&der(0xA5, &[der(0x80, &[1; 32]), der(0x81, &[first, 1, 2, 3, 4])].concat()));
        assert_eq!(five(0).map(|c| c.cost), Some(0x0102_0304));
        assert_eq!(five(1), None, "a cost above 32 bits");
    }

    /// The key's signature over the network and the escrow, and nothing else.
    #[test]
    fn a_key_releases_one_escrow_of_one_network() {
        let escrow = [0xE5; 32];
        let m = message(21_337, &escrow);
        assert_eq!(m, [&b"ECD\0"[..], &[0, 0, 0x53, 0x59], &escrow].concat());
        let (es, ek) = ed25519::derive_keypair(&[5; 16]).map(|(s, p)| (s.to_vec(), p.to_vec())).unwrap();
        let (ss, sk) = secp256k1::derive_keypair(&[6; 16]).map(|(s, p)| (s.to_vec(), p.to_vec())).unwrap();
        let ed = |m: &[u8]| ed25519::sign(&es, m).unwrap().to_vec();
        let secp = |m: &[u8]| secp256k1::sign(&ss, &xrpl_core::crypto::signing::sha512_half(m)).unwrap();
        for (key, signature) in [(&ek, ed(&m)), (&sk, secp(&m))] {
            let (c, f) = (key_condition(key), key_fulfillment(key, &signature));
            let (c, f) = (condition(&c).unwrap(), fulfillment(&f).unwrap());
            assert!(fulfills(&f, &c, &m));
            assert!(!fulfills(&f, &c, &message(21_336, &escrow)), "another network");
            assert!(!fulfills(&f, &c, &message(21_337, &[0xE6; 32])), "another escrow");
            assert!(!fulfills(&f, &condition(&key_condition(&[2; 33])).unwrap(), &m), "another key's condition");
            assert!(!fulfills(&f, &Condition { cost: 34, ..c }, &m), "another cost");
            assert!(!fulfills(&f, &Condition { kind: Kind::Preimage, ..c }, &m), "a preimage's condition");
        }
        // The neutral point: one signature is good for every message, so the key is refused.
        let mut weak = [0u8; 33];
        (weak[0], weak[1]) = (0xED, 1);
        let mut any = [0u8; 64];
        any[0] = 1;
        let (c, f) = (key_condition(&weak), key_fulfillment(&weak, &any));
        assert!(!fulfills(&fulfillment(&f).unwrap(), &condition(&c).unwrap(), &m), "a weak key");
    }
}
