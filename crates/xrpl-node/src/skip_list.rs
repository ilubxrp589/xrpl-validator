//! A ledger's skip list: the hashes of the ledgers before it, as its own state holds them. With it, the walk back
//! from a ledger the trusted validators reached quorum on ([`crate::peer_ledgers::Chain`]) learns up to 256 earlier
//! hashes from one proven state object, where it used to fetch one header per ledger.
//!
//! rippled 3.4.1:
//! - `Ledger::updateSkipList` (src/libxrpl/ledger/Ledger.cpp:808-877) runs as ledger N is built. It appends
//!   `parentHash` (the hash of N-1) to the `Hashes` of the LedgerHashes object at `keylet::skip()`, dropping the
//!   oldest once there are 256, and sets `LastLedgerSequence` = N-1. When N-1 is a multiple of 256 it also
//!   appends that hash to the every-256th list at `keylet::skip(N-1)` (one object per 65,536 ledgers).
//! - `hashOfSeq` (src/libxrpl/ledger/View.cpp:348-403) reads ledger N's state for hash(N-d), 1 <= d <= 256, as
//!   `Hashes[len - d]`, with `LastLedgerSequence` == N-1.
//!
//! The every-256th list is not read here. A warm start's catch-up needs every hash between the store and the quorum
//! ledger, not every 256th, so the walk goes back through consecutive short lists, each from a ledger the previous
//! list proved: at most four for the 1,000-ledger warm gap ([`crate::resume::MAX_WARM_GAP`]).

/// `ltLEDGER_HASHES`.
pub const LT_LEDGER_HASHES: u16 = 0x0068;
/// The short list's length once full.
pub const MAX_HASHES: usize = 256;

/// A LedgerHashes object, decoded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerHashes {
    pub flags: u32,
    pub first: Option<u32>,
    pub last: u32,
    pub hashes: Vec<[u8; 32]>,
}

fn vl_len(b: &[u8], at: &mut usize) -> Result<usize, String> {
    let byte = |i: usize| b.get(i).copied().map(usize::from).ok_or_else(|| "a length cut short".to_string());
    let b0 = byte(*at)?;
    let (len, used) = match b0 {
        0..=192 => (b0, 1),
        193..=240 => (193 + (b0 - 193) * 256 + byte(*at + 1)?, 2),
        241..=254 => (12_481 + (b0 - 241) * 65_536 + byte(*at + 1)? * 256 + byte(*at + 2)?, 3),
        _ => return Err("an invalid length prefix".into()),
    };
    *at += used;
    Ok(len)
}

fn take<'a>(b: &'a [u8], at: &mut usize, n: usize) -> Result<&'a [u8], String> {
    let s = b.get(*at..*at + n).ok_or_else(|| "a field cut short".to_string())?;
    *at += n;
    Ok(s)
}

/// Decode a LedgerHashes object's bytes (a state leaf's object, without its key). Strict: only the fields rippled
/// writes there, each once and in canonical order, nothing after them.
pub fn parse(b: &[u8]) -> Result<LedgerHashes, String> {
    let mut at = 0usize;
    let (mut entry_type, mut flags, mut first, mut last, mut hashes) = (None, 0u32, None, None, None);
    let mut prev: (u8, u8) = (0, 0);
    while at < b.len() {
        let h = take(b, &mut at, 1)?[0];
        let mut ty = h >> 4;
        let mut field = h & 0x0F;
        if ty == 0 {
            ty = take(b, &mut at, 1)?[0];
        }
        if field == 0 {
            field = take(b, &mut at, 1)?[0];
        }
        if (ty, field) <= prev {
            return Err(format!("field ({ty},{field}) out of canonical order"));
        }
        prev = (ty, field);
        let u32_at = |s: &[u8]| u32::from_be_bytes([s[0], s[1], s[2], s[3]]);
        match (ty, field) {
            (1, 1) => {
                let s = take(b, &mut at, 2)?;
                entry_type = Some(u16::from_be_bytes([s[0], s[1]]));
            }
            (2, 2) => flags = u32_at(take(b, &mut at, 4)?),
            (2, 26) => first = Some(u32_at(take(b, &mut at, 4)?)),
            (2, 27) => last = Some(u32_at(take(b, &mut at, 4)?)),
            (19, 2) => {
                let n = vl_len(b, &mut at)?;
                if n % 32 != 0 {
                    return Err(format!("Hashes of {n} bytes, not a whole number of hashes"));
                }
                let s = take(b, &mut at, n)?;
                hashes = Some(s.chunks_exact(32).map(|c| <[u8; 32]>::try_from(c).expect("32 bytes")).collect::<Vec<_>>());
            }
            _ => return Err(format!("field ({ty},{field}) does not belong in LedgerHashes")),
        }
    }
    match entry_type {
        Some(LT_LEDGER_HASHES) => {}
        Some(t) => return Err(format!("LedgerEntryType {t:#06x}, not LedgerHashes")),
        None => return Err("no LedgerEntryType".into()),
    }
    let last = last.ok_or("no LastLedgerSequence")?;
    let hashes = hashes.ok_or("no Hashes")?;
    if hashes.len() > MAX_HASHES {
        return Err(format!("{} hashes, more than {MAX_HASHES}", hashes.len()));
    }
    Ok(LedgerHashes { flags, first, last, hashes })
}

/// The ledgers ledger `seq`'s own skip list names, as (sequence, hash), oldest first and ending at `seq - 1`:
/// `Hashes[len - d]` is ledger `seq - d` (hashOfSeq). Checked as hashOfSeq relies on: `LastLedgerSequence` is
/// `seq - 1`, and the newest entry is the ledger's own parent hash (`parent_hash`, from its proven header).
pub fn named_by(seq: u32, parent_hash: &[u8; 32], list: &LedgerHashes) -> Result<Vec<(u32, [u8; 32])>, String> {
    if list.last != seq.wrapping_sub(1) {
        return Err(format!("the skip list of #{seq} ends at #{}, not #{}", list.last, seq.wrapping_sub(1)));
    }
    let newest = list.hashes.last().ok_or_else(|| format!("the skip list of #{seq} is empty"))?;
    if newest != parent_hash {
        return Err(format!("the skip list of #{seq} ends at a hash that is not its parent's"));
    }
    let n = list.hashes.len() as u32;
    if n > seq {
        return Err(format!("the skip list of #{seq} names {n} ledgers before it"));
    }
    Ok(list.hashes.iter().enumerate().map(|(i, h)| (seq - n + i as u32, *h)).collect())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Mainnet #108631600's skip list (s2.ripple.com, validated), its header and four hashes the same server gives.
    pub(crate) fn mainnet() -> (serde_json::Value, Vec<u8>) {
        let v: serde_json::Value = serde_json::from_str(include_str!("../tests/vectors_skip/skip_list_108631600.json")).unwrap();
        let bytes = hex::decode(v["skip_binary"].as_str().unwrap()).unwrap();
        (v, bytes)
    }

    fn h32(s: &str) -> [u8; 32] {
        hex::decode(s).unwrap().try_into().unwrap()
    }

    /// LedgerHashes bytes as rippled writes them (FirstLedgerSequence only on old objects).
    pub(crate) fn encode(last: u32, hashes: &[[u8; 32]]) -> Vec<u8> {
        let mut b = vec![0x11, 0x00, 0x68, 0x22, 0, 0, 0, 0, 0x20, 0x1B];
        b.extend_from_slice(&last.to_be_bytes());
        b.extend_from_slice(&[0x02, 0x13]);
        let n = hashes.len() * 32;
        if n <= 192 {
            b.push(n as u8);
        } else {
            let m = n - 193;
            b.push((193 + (m >> 8)) as u8);
            b.push((m & 0xFF) as u8);
        }
        for h in hashes {
            b.extend_from_slice(h);
        }
        b
    }

    #[test]
    fn mainnet_skip_list_names_the_256_ledgers_before_it() {
        let (v, bytes) = mainnet();
        let seq = v["seq"].as_u64().unwrap() as u32;
        let list = parse(&bytes).unwrap();
        assert_eq!(list.last, seq - 1);
        assert_eq!(list.first, Some(2), "mainnet's list still carries FirstLedgerSequence");
        assert_eq!(list.hashes.len(), 256);
        let named = named_by(seq, &h32(v["parent_hash"].as_str().unwrap()), &list).unwrap();
        assert_eq!(named.first().unwrap().0, seq - 256);
        assert_eq!(named.last().unwrap().0, seq - 1);
        for (s, want) in v["hash_of"].as_object().unwrap() {
            let s: u32 = s.parse().unwrap();
            let got = named.iter().find(|(q, _)| *q == s).unwrap().1;
            assert_eq!(hex::encode_upper(got), want.as_str().unwrap(), "#{s}");
        }
    }

    #[test]
    fn the_skip_key_is_rippleds() {
        let (v, _) = mainnet();
        assert_eq!(hex::encode_upper(xrpl_ledger::ledger::keylet::skip_list_key().0), v["skip_key"].as_str().unwrap());
    }

    #[test]
    fn a_list_of_another_ledger_or_not_ending_at_the_parent_is_refused() {
        let (v, bytes) = mainnet();
        let seq = v["seq"].as_u64().unwrap() as u32;
        let parent = h32(v["parent_hash"].as_str().unwrap());
        let list = parse(&bytes).unwrap();
        assert!(named_by(seq + 1, &parent, &list).unwrap_err().contains("ends at #"));
        assert!(named_by(seq, &[7; 32], &list).unwrap_err().contains("not its parent's"));
    }

    #[test]
    fn a_short_list_maps_from_its_end() {
        let hs: Vec<[u8; 32]> = (1..=5u8).map(|i| [i; 32]).collect();
        let list = parse(&encode(9, &hs)).unwrap();
        let named = named_by(10, &[5; 32], &list).unwrap();
        assert_eq!(named, vec![(5, [1; 32]), (6, [2; 32]), (7, [3; 32]), (8, [4; 32]), (9, [5; 32])]);
    }

    #[test]
    fn bytes_that_are_not_a_ledger_hashes_object_are_refused() {
        let hs = [[1u8; 32]];
        let mut b = encode(9, &hs);
        b[2] = 0x61; // AccountRoot
        assert!(parse(&b).unwrap_err().contains("not LedgerHashes"));
        let mut b = encode(9, &hs);
        b.push(0);
        assert!(parse(&b).is_err(), "trailing bytes");
        let b = encode(9, &hs);
        assert!(parse(&b[..b.len() - 1]).is_err(), "cut short");
        let b = encode(9, &hs);
        let mut c = b[..3].to_vec(); // Sequence (2,4) between LedgerEntryType and Flags: out of order
        c.extend_from_slice(&[0x24, 0, 0, 0, 1]);
        c.extend_from_slice(&b[3..]);
        assert!(parse(&c).is_err());
        let many: Vec<[u8; 32]> = (0..257).map(|i| [(i % 251) as u8; 32]).collect();
        assert!(parse(&encode(300, &many)).unwrap_err().contains("more than 256"));
    }
}
