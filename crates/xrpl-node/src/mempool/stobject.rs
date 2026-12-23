//! A transaction's fields read from its own bytes, by type and field code, the way xrpld's `STObject` reads them
//! (`STObject::set(SerialIter&)`), with no field names and no definitions file.
//!
//! The mempool's signature checks build the exact bytes xrpld signs (`STObject::addWithoutSigningFields`: the top-level
//! fields less the `kNotSigning` ones, in canonical order), and its preflight and preclaim subsets read a few fields
//! by code. Reading the bytes, not the codec's JSON, means a field the engine's codec does not know is still covered
//! by the signature it belongs under, exactly as xrpld covers it.
//!
//! Field codes are the same in rippled 3.5.0 (tag `3.5.0`, commit `fc46e966d2`), XRPLF `xrplf/quantum` @683bd971f0
//! and `xrplf/alphanet-uov-falcon` @8b755aec22 for every field this module names (`sfields.macro`); only the
//! post-quantum fields differ, and those are the profile's ([`crate::pq::Numbers`]).

use crate::consensus::sig_verify::{read_field_header, read_vl_length};

/// One field: its type and field codes, its bytes from header to end, and its value (a VL field without its length
/// prefix; an object or array without its end marker).
pub(crate) struct Field<'a> {
    pub t: u8,
    pub f: u8,
    pub raw: &'a [u8],
    pub value: &'a [u8],
}

// Serialized type codes (`SField.h`, `STI_*`).
const STI_OBJECT: u8 = 14;
const STI_ARRAY: u8 = 15;

/// AlphaNet's two (`SField.h`: `STI_DATA`, `STI_DATATYPE`).
#[cfg(feature = "pq")]
const STI_DATA: u8 = 27;
#[cfg(feature = "pq")]
const STI_DATA_TYPE: u8 = 28;

/// The end marker of an object (`E1`) and of an array (`F1`): field 1 of those types.
const OBJECT_END: u8 = 0xE1;
const ARRAY_END: u8 = 0xF1;

/// `noAccount()`, the account ID 1 an MPT issue writes after its issuer (`STIssue.cpp:40-46`).
const NO_ACCOUNT: [u8; 20] = {
    let mut a = [0u8; 20];
    a[19] = 1;
    a
};

/// The length of an `Issue` (STI 24) at `v`: 20 bytes for XRP, 40 for an IOU (currency, issuer), 44 for an MPT
/// (issuer, `noAccount()`, sequence) (`STIssue::STIssue(SerialIter&)`, `STIssue.cpp:29-70`).
fn issue_len(b: &[u8], v: usize) -> Option<usize> {
    let first = b.get(v..v + 20)?;
    if first.iter().all(|x| *x == 0) {
        return Some(20);
    }
    let second = b.get(v + 20..v + 40)?;
    Some(if second == NO_ACCOUNT { 44 } else { 40 })
}

/// The MPTokenIssuanceID an `Issue` of an MPT names (None: XRP or an IOU). Its last four bytes are the ID's first four
/// backwards (`STIssue::add` reads the sequence as a little-endian number and writes it big-endian).
#[cfg(feature = "pq")]
pub(crate) fn mpt_of_issue(value: &[u8]) -> Option<[u8; 24]> {
    if value.len() != 44 || value[20..40] != NO_ACCOUNT {
        return None;
    }
    let mut id = [0u8; 24];
    id[..4].copy_from_slice(&value[40..]);
    id[..4].reverse();
    id[4..].copy_from_slice(&value[..20]);
    Some(id)
}

/// The length of a `PathSet` (STI 18) at `v` (`STPathSet::STPathSet(SerialIter&)`, `STPathSet.cpp:108-165`): elements
/// of a type byte (account 0x01: 20 bytes; currency 0x10: 20; issuer 0x20: 20; MPT 0x40: 24), paths split by `FF`,
/// the set ended by `00`. An empty path, an unknown type bit, or currency and MPT together: malformed.
fn path_set_len(b: &[u8], v: usize) -> Option<usize> {
    let mut i = v;
    let mut in_path = 0usize;
    loop {
        let kind = *b.get(i)?;
        i += 1;
        if kind == 0x00 || kind == 0xFF {
            if in_path == 0 {
                return None;
            }
            in_path = 0;
            if kind == 0x00 {
                return Some(i - v);
            }
            continue;
        }
        if kind & !0x71 != 0 || (kind & 0x10 != 0 && kind & 0x40 != 0) {
            return None;
        }
        for (bit, n) in [(0x01u8, 20usize), (0x10, 20), (0x40, 24), (0x20, 20)] {
            if kind & bit != 0 {
                i += n;
            }
        }
        if i > b.len() {
            return None;
        }
        in_path += 1;
    }
}

/// The length of an `XChainBridge` (STI 25): locking door (account, VL), locking issue, issuing door, issuing issue.
fn xchain_bridge_len(b: &[u8], v: usize) -> Option<usize> {
    let mut i = v;
    for _ in 0..2 {
        let (n, p) = read_vl_length(b, i)?;
        i += p + n;
        i += issue_len(b, i)?;
    }
    Some(i - v)
}

/// The fields from `i` to the end of `b`, or (with `end`) to that end marker; returns them and the index after the
/// marker. None: a malformed field, an end marker where none belongs (xrpld: "Transaction contains an object
/// terminator", `STTx.cpp:86-87`), or a type code xrpld does not have.
fn walk(b: &[u8], mut i: usize, end: Option<u8>, depth: u8) -> Option<(Vec<Field<'_>>, usize)> {
    if depth > 10 {
        return None;
    }
    let mut out = Vec::new();
    loop {
        if i >= b.len() {
            return end.is_none().then_some((out, i));
        }
        if end == Some(b[i]) {
            return Some((out, i + 1));
        }
        let start = i;
        let (t, f, hdr) = read_field_header(b, i)?;
        if f == 1 && (t == STI_OBJECT || t == STI_ARRAY) {
            return None; // an end marker out of place
        }
        let v = i + hdr;
        let (vs, ve, e) = match t {
            STI_OBJECT => {
                let (_, after) = walk(b, v, Some(OBJECT_END), depth + 1)?;
                (v, after - 1, after)
            }
            STI_ARRAY => {
                // An array holds objects only, each ended by E1; the array by F1.
                let (members, after) = walk(b, v, Some(ARRAY_END), depth + 1)?;
                if members.iter().any(|m| m.t != STI_OBJECT) {
                    return None;
                }
                (v, after - 1, after)
            }
            // `STData` (a contract's parameter): the serialized type of what follows, and a value of it; `STDataType`: only
            // the type (AlphaNet's build, `STData.cpp`, `STDataType.cpp`).
            #[cfg(feature = "pq")]
            STI_DATA => {
                let of = b.get(v..v + 2).and_then(be_u16)?;
                if !matches!(of, 1..=9 | 16 | 17 | 21 | 24 | 26) {
                    return None;
                }
                let (_, _, e) = extent(b, v + 2, of as u8)?;
                (v, e, e)
            }
            #[cfg(feature = "pq")]
            STI_DATA_TYPE => (v, v + 2, v + 2),
            _ => extent(b, v, t)?,
        };
        if e > b.len() {
            return None;
        }
        out.push(Field { t, f, raw: &b[start..e], value: &b[vs..ve] });
        i = e;
    }
}

/// Where a value of the serialized type `t` that starts at `v` begins and ends, and where the next field starts (not an
/// object's or an array's).
fn extent(b: &[u8], v: usize, t: u8) -> Option<(usize, usize, usize)> {
    let fixed = |n: usize| (v, v + n, v + n);
    Some(match t {
        1 => fixed(2),
        2 | 10 => fixed(4),
        3 | 11 => fixed(8),
        4 => fixed(16),
        5 => fixed(32),
        // Number (mantissa 8, exponent 4) and UInt96.
        9 | 20 => fixed(12),
        16 => fixed(1),
        17 | 26 => fixed(20),
        21 => fixed(24),
        22 => fixed(48),
        23 => fixed(64),
        // Amount: an IOU (first bit) is 48 bytes, an MPT amount (bit 0x20) 33, XRP 8.
        6 => {
            let first = *b.get(v)?;
            fixed(if first & 0x80 != 0 {
                48
            } else if first & 0x20 != 0 {
                33
            } else {
                8
            })
        }
        // Blob, AccountID, Vector256: a VL length prefix.
        7 | 8 | 19 => {
            let (n, p) = read_vl_length(b, v)?;
            (v + p, v + p + n, v + p + n)
        }
        18 => fixed(path_set_len(b, v)?),
        24 => fixed(issue_len(b, v)?),
        25 => fixed(xchain_bridge_len(b, v)?),
        _ => return None,
    })
}

/// The same bytes without every `Data` and `DataType` field, at any depth (None: there is none, or they do not read): what a
/// codec that does not know the two types can decode.
#[cfg(feature = "pq")]
pub(crate) fn without_data(b: &[u8]) -> Option<Vec<u8>> {
    fn copy(f: &[Field<'_>], out: &mut Vec<u8>, left: &mut bool) {
        for x in f {
            match x.t {
                STI_DATA | STI_DATA_TYPE => *left = true,
                STI_OBJECT | STI_ARRAY => {
                    let start = x.value.as_ptr() as usize - x.raw.as_ptr() as usize;
                    out.extend_from_slice(&x.raw[..start]);
                    copy(&inner(x).unwrap_or_default(), out, left);
                    out.push(if x.t == STI_OBJECT { OBJECT_END } else { ARRAY_END });
                }
                _ => out.extend_from_slice(x.raw),
            }
        }
    }
    let (mut out, mut left) = (Vec::with_capacity(b.len()), false);
    copy(&fields(b)?, &mut out, &mut left);
    left.then_some(out)
}

/// Every field of a whole STObject (a transaction or a ledger entry), or None.
pub(crate) fn fields(b: &[u8]) -> Option<Vec<Field<'_>>> {
    let (f, n) = walk(b, 0, None, 0)?;
    (n == b.len()).then_some(f)
}

/// The first field `(t, f)`, if present.
pub(crate) fn get<'a, 'b>(fields: &'b [Field<'a>], t: u8, f: u8) -> Option<&'b Field<'a>> {
    fields.iter().find(|x| (x.t, x.f) == (t, f))
}

/// The inner fields of an object field, or the members of an array field.
pub(crate) fn inner<'a>(field: &Field<'a>) -> Option<Vec<Field<'a>>> {
    fields(field.value)
}

/// The first field, at any depth (inside objects, and inside the objects an array holds, its members' own headers
/// included), whose `(type, field)` code `known` does not accept, in the order the bytes hold them; None when every one
/// is known. xrpld refuses such a transaction when it deserializes it, before anything else ("Unknown field",
/// `STObject::set`, AUF `STObject.cpp:246-251`; rippled 3.5.0 the same).
pub(crate) fn first_unknown(fields: &[Field<'_>], known: &dyn Fn(u8, u8) -> bool) -> Option<(u8, u8)> {
    for x in fields {
        if !known(x.t, x.f) {
            return Some((x.t, x.f));
        }
        if x.t == STI_OBJECT || x.t == STI_ARRAY {
            if let Some(u) = inner(x).and_then(|f| first_unknown(&f, known)) {
                return Some(u);
            }
        }
    }
    None
}

/// Whether a field code appears twice at this level (xrpld refuses a duplicate field when it deserializes).
pub(crate) fn has_duplicate(fields: &[Field<'_>]) -> bool {
    fields.iter().enumerate().any(|(i, a)| fields[..i].iter().any(|b| (a.t, a.f) == (b.t, b.f)))
}

/// `STObject::addWithoutSigningFields` of a transaction: its top-level fields less `not_signing`, in canonical order
/// (by type, then field). Nested objects are kept as they are (xrpld serializes a nested object with all its fields).
pub(crate) fn signed_fields(fields: &[Field<'_>], not_signing: &[(u8, u8)]) -> Vec<u8> {
    let mut kept: Vec<&Field<'_>> = fields.iter().filter(|x| !not_signing.contains(&(x.t, x.f))).collect();
    kept.sort_by_key(|x| (x.t, x.f));
    kept.iter().flat_map(|x| x.raw.iter().copied()).collect()
}

/// An XRP amount's drops, or None for an IOU or MPT amount or a negative one.
pub(crate) fn xrp_drops(v: &[u8]) -> Option<u64> {
    let a: [u8; 8] = v.try_into().ok()?;
    let n = u64::from_be_bytes(a);
    (n & 0x8000_0000_0000_0000 == 0 && n & 0x2000_0000_0000_0000 == 0 && n & 0x4000_0000_0000_0000 != 0)
        .then_some(n & 0x1FFF_FFFF_FFFF_FFFF)
}

/// Whether an Amount field is XRP (native) at all, whatever its sign: not an IOU (first bit) and not an MPT (0x20).
pub(crate) fn is_native(v: &[u8]) -> bool {
    v.len() == 8 && v[0] & 0x80 == 0 && v[0] & 0x20 == 0
}

pub(crate) fn be_u32(v: &[u8]) -> Option<u32> {
    Some(u32::from_be_bytes(v.try_into().ok()?))
}

pub(crate) fn be_u16(v: &[u8]) -> Option<u16> {
    Some(u16::from_be_bytes(v.try_into().ok()?))
}

/// A 20-byte AccountID field's value.
pub(crate) fn account20(v: &[u8]) -> Option<[u8; 20]> {
    v.try_into().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reader_walks_objects_and_arrays_and_sorts_signed_fields() {
        // TransactionType, a Memos array with one Memo holding a MemoData, Sequence (out of order), TxnSignature.
        let blob: Vec<u8> = [
            &[0x12, 0x00, 0x00][..],
            &[0xF9, 0xEA, 0x7D, 0x02, 0xAB, 0xCD, 0xE1, 0xF1],
            &[0x24, 0, 0, 0, 7],
            &[0x74, 0x02, 0x11, 0x22],
        ]
        .concat();
        let f = fields(&blob).expect("reads");
        assert_eq!(f.iter().map(|x| (x.t, x.f)).collect::<Vec<_>>(), vec![(1, 2), (15, 9), (2, 4), (7, 4)]);
        assert_eq!(inner(&f[1]).expect("members").len(), 1);
        assert_eq!(
            signed_fields(&f, &[(7, 4)]),
            [&[0x12, 0x00, 0x00][..], &[0x24, 0, 0, 0, 7], &[0xF9, 0xEA, 0x7D, 0x02, 0xAB, 0xCD, 0xE1, 0xF1]].concat()
        );
        assert!(fields(&blob[..blob.len() - 1]).is_none(), "a truncated field");
        // An object terminator at the top level, or an array member that is not an object, is malformed.
        assert!(fields(&[&blob[..], &[0xE1]].concat()).is_none());
        assert!(fields(&[0xF9, 0x24, 0, 0, 0, 7, 0xF1]).is_none());
    }

    /// The bytes xrpld writes for sequence 7 of issuer `AA…`: the issuer, account 1, `07000000`.
    #[cfg(feature = "pq")]
    #[test]
    fn the_token_an_issue_names() {
        let wire = [&[0xAA; 20][..], &NO_ACCOUNT, &[7, 0, 0, 0]].concat();
        let id = [&[0, 0, 0, 7][..], &[0xAA; 20]].concat();
        assert_eq!(mpt_of_issue(&wire).map(|x| x.to_vec()), Some(id));
        assert_eq!(mpt_of_issue(&[0; 20]), None);
        assert_eq!(mpt_of_issue(&[0xAA; 40]), None);
    }

    #[test]
    fn issue_path_set_and_bridge_lengths() {
        // Issue: XRP (20 zero bytes), an IOU (currency + issuer), an MPT (issuer + noAccount + sequence).
        let xrp = [0u8; 20];
        let iou = [[0x11u8; 20], [0x22u8; 20]].concat();
        let mpt = [&[0x33u8; 20][..], &NO_ACCOUNT[..], &[0, 0, 0, 5]].concat();
        for (bytes, n) in [(&xrp[..], 20), (&iou[..], 40), (&mpt[..], 44)] {
            let blob = [&[0x03, 0x18][..], bytes].concat(); // type 24 (extended), field 3
            let f = fields(&blob).expect("an issue");
            assert_eq!(f[0].value.len(), n);
        }
        // PathSet: one path of an account then a currency+issuer element, a boundary, a path of one account, end.
        let ps = [&[0x01][..], &[0xA1; 20], &[0x30], &[0xC1; 20], &[0xA2; 20], &[0xFF, 0x01], &[0xA3; 20], &[0x00]].concat();
        let blob = [&[0x01, 0x12][..], &ps[..]].concat(); // type 18 (extended), field 1 (Paths)
        assert_eq!(fields(&blob).expect("a path set")[0].value.len(), ps.len());
        assert!(fields(&[0x01, 0x12, 0x00]).is_none(), "an empty path");
        assert!(fields(&[&[0x01, 0x12, 0x50][..], &[0; 44], &[0x00]].concat()).is_none(), "currency and MPT");
        // XChainBridge: door (VL 20), XRP issue, door, IOU issue.
        let br = [&[0x14][..], &[0x44; 20], &xrp, &[0x14], &[0x55; 20], &iou].concat();
        let blob = [&[0x01, 0x19][..], &br[..]].concat();
        assert_eq!(fields(&blob).expect("a bridge")[0].value.len(), br.len());
    }

    #[test]
    fn the_first_unknown_field_is_found_at_any_depth() {
        // TransactionType, a Memos array whose Memo holds MemoData (7,13) and a made-up Blob (7,99), Sequence.
        let blob: Vec<u8> = [&[0x12, 0x00, 0x00][..], &[0xF9, 0xEA, 0x7D, 0x01, 0xAB, 0x70, 0x63, 0x01, 0xCD, 0xE1, 0xF1], &[0x24, 0, 0, 0, 7]].concat();
        let f = fields(&blob).expect("reads");
        let all_but = |t: u8, n: u8| move |a: u8, b: u8| (a, b) != (t, n);
        assert_eq!(first_unknown(&f, &all_but(7, 99)), Some((7, 99)), "inside a member of an array");
        assert_eq!(first_unknown(&f, &all_but(14, 10)), Some((14, 10)), "an array member's own header");
        assert_eq!(first_unknown(&f, &all_but(2, 4)), Some((2, 4)));
        assert_eq!(first_unknown(&f, &|_, _| true), None);
        // In the order the bytes hold them: the array (15,9) comes before Sequence here, as written.
        assert_eq!(first_unknown(&f, &|a, b| !matches!((a, b), (2, 4) | (7, 99))), Some((7, 99)));
    }

    #[test]
    fn amounts() {
        assert_eq!(xrp_drops(&0x4000_0000_0000_000Au64.to_be_bytes()), Some(10));
        assert_eq!(xrp_drops(&0x0000_0000_0000_000Au64.to_be_bytes()), None, "negative");
        assert!(is_native(&0x0000_0000_0000_000Au64.to_be_bytes()), "negative XRP is still XRP");
        assert_eq!(xrp_drops(&[0x60, 0, 0, 0, 0, 0, 0, 1]), None, "MPT");
        assert!(!is_native(&[0x60, 0, 0, 0, 0, 0, 0, 1]));
    }
}
