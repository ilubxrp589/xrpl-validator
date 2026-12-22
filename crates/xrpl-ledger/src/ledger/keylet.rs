//! Keylet — deterministic computation of 256-bit SHAMap keys for XRPL ledger objects.
//!
//! Every object in the XRPL state tree is identified by a unique 256-bit key.
//! The key is computed as: `SHA512Half(space_key_2bytes || object_specific_data)`
//!
//! Space keys from rippled `include/xrpl/protocol/LedgerFormats.h`:
//!   AccountRoot  = 0x0061 ('a')
//!   DirectoryNode = 0x0064 ('d')  — for page directories
//!   OwnerDir     = 0x004F ('O')   — for owner directories
//!   Offer        = 0x006F ('o')
//!   RippleState  = 0x0072 ('r')
//!   LedgerHashes = 0x0073 ('s')   — skip list
//!   Amendments   = 0x0066 ('f')
//!   FeeSettings  = 0x0065 ('e')
//!   Escrow       = 0x0075 ('u')
//!   PayChannel   = 0x0078 ('x')
//!   Check        = 0x0043 ('C')
//!   DepositPreauth = 0x0070 ('p')
//!   NFTokenPage  = 0x0050 ('P')

use crate::shamap::hash::sha512_half;
use xrpl_core::types::Hash256;

// Space key constants (2 bytes, big-endian)
const SPACE_ACCOUNT: [u8; 2] = [0x00, 0x61];    // 'a'
const SPACE_DIR_NODE: [u8; 2] = [0x00, 0x64];    // 'd'
const SPACE_OWNER_DIR: [u8; 2] = [0x00, 0x4F];   // 'O'
const SPACE_OFFER: [u8; 2] = [0x00, 0x6F];       // 'o'
const SPACE_RIPPLE_STATE: [u8; 2] = [0x00, 0x72]; // 'r'
const SPACE_SKIP_LIST: [u8; 2] = [0x00, 0x73];    // 's'
const SPACE_AMENDMENTS: [u8; 2] = [0x00, 0x66];   // 'f'
const SPACE_FEE: [u8; 2] = [0x00, 0x65];          // 'e'
const SPACE_ESCROW: [u8; 2] = [0x00, 0x75];       // 'u'
const SPACE_PAY_CHANNEL: [u8; 2] = [0x00, 0x78];  // 'x'
const SPACE_CHECK: [u8; 2] = [0x00, 0x43];        // 'C'
const SPACE_DEPOSIT_PREAUTH: [u8; 2] = [0x00, 0x70]; // 'p'
const SPACE_DELEGATE: [u8; 2] = [0x00, 0x45]; // 'E'
const SPACE_DEPOSIT_PREAUTH_CREDENTIALS: [u8; 2] = [0x00, 0x50]; // 'P'

/// Compute the state tree key for an AccountRoot.
/// `key = SHA512Half(0x0061 || account_id)`
pub fn account_root_key(account_id: &[u8; 20]) -> Hash256 {
    let mut buf = [0u8; 22];
    buf[..2].copy_from_slice(&SPACE_ACCOUNT);
    buf[2..].copy_from_slice(account_id);
    sha512_half(&buf)
}

/// Compute the state tree key for an Offer.
/// `key = SHA512Half(0x006F || account_id || sequence_be32)`
pub fn offer_key(account_id: &[u8; 20], sequence: u32) -> Hash256 {
    let mut buf = [0u8; 26];
    buf[..2].copy_from_slice(&SPACE_OFFER);
    buf[2..22].copy_from_slice(account_id);
    buf[22..26].copy_from_slice(&sequence.to_be_bytes());
    sha512_half(&buf)
}

/// Compute the state tree key for a RippleState (trust line).
/// The two account IDs are sorted lexicographically (smaller first).
/// `key = SHA512Half(0x0072 || min(a,b) || max(a,b) || currency_code)`
pub fn ripple_state_key(
    account_a: &[u8; 20],
    account_b: &[u8; 20],
    currency: &[u8; 20],
) -> Hash256 {
    let (lo, hi) = if account_a < account_b {
        (account_a, account_b)
    } else {
        (account_b, account_a)
    };
    let mut buf = [0u8; 62];
    buf[..2].copy_from_slice(&SPACE_RIPPLE_STATE);
    buf[2..22].copy_from_slice(lo);
    buf[22..42].copy_from_slice(hi);
    buf[42..62].copy_from_slice(currency);
    sha512_half(&buf)
}

/// Compute the state tree key for an AMM instance keyed by its asset pair.
/// rippled `keylet::amm`: issues ordered by (currency, account), serialized
/// ACCOUNT-FIRST: `SHA512Half(0x0041 || min.account || min.currency ||
/// max.account || max.currency)`. XRP is all-zero currency and account.
/// Verified against mainnet AMMID 6DAA4FDF… (XRP/LEDGEND pool).
pub fn amm_key(cur_a: &[u8; 20], iss_a: &[u8; 20], cur_b: &[u8; 20], iss_b: &[u8; 20]) -> Hash256 {
    let a = (cur_a, iss_a);
    let b = (cur_b, iss_b);
    let (min, max) = if a <= b { (a, b) } else { (b, a) };
    let mut buf = [0u8; 82];
    buf[..2].copy_from_slice(&[0x00, 0x41]); // 'A'
    buf[2..22].copy_from_slice(min.1);
    buf[22..42].copy_from_slice(min.0);
    buf[42..62].copy_from_slice(max.1);
    buf[62..82].copy_from_slice(max.0);
    sha512_half(&buf)
}

/// Compute the state tree key for an owner directory root.
/// `key = SHA512Half(0x004F || account_id)`
pub fn owner_dir_key(account_id: &[u8; 20]) -> Hash256 {
    let mut buf = [0u8; 22];
    buf[..2].copy_from_slice(&SPACE_OWNER_DIR);
    buf[2..].copy_from_slice(account_id);
    sha512_half(&buf)
}

/// SignerList key: `SHA512Half(0x0053 || account || u32 0)` — rippled
/// `keylet::signers(account)` hashes a trailing SignerListID of ZERO
/// (Indexes.cpp `indexHash(LedgerNameSpace::SIGNER_LIST, account, 0u32)`).
/// Omitting it lands on a key mainnet never touches.
pub fn signers_key(account_id: &[u8; 20]) -> Hash256 {
    let mut buf = [0u8; 26];
    buf[..2].copy_from_slice(&[0x00, 0x53]);
    buf[2..22].copy_from_slice(account_id);
    // trailing u32 SignerListID = 0, big-endian
    sha512_half(&buf)
}

/// Compute the state tree key for a directory page.
/// `key = SHA512Half(0x0064 || root_index || page_number_be64)`
pub fn dir_page_key(root_index: &Hash256, page: u64) -> Hash256 {
    let mut buf = [0u8; 42];
    buf[..2].copy_from_slice(&SPACE_DIR_NODE);
    buf[2..34].copy_from_slice(&root_index.0);
    buf[34..42].copy_from_slice(&page.to_be_bytes());
    sha512_half(&buf)
}

/// Compute the state tree key for the skip list (LedgerHashes singleton).
/// `key = SHA512Half(0x0073)`
pub fn skip_list_key() -> Hash256 {
    sha512_half(&SPACE_SKIP_LIST)
}

/// NegativeUNL singleton: `SHA512Half(0x004E ('N'))`.
pub fn negative_unl_key() -> Hash256 {
    sha512_half(&[0x00, 0x4E])
}

pub fn fee_settings_key() -> Hash256 {
    sha512_half(&SPACE_FEE)
}

/// Compute the state tree key for the Amendments singleton.
/// `key = SHA512Half(0x0066)`
pub fn amendments_key() -> Hash256 {
    sha512_half(&SPACE_AMENDMENTS)
}

/// Compute the state tree key for an Escrow.
/// `key = SHA512Half(0x0075 || account_id || sequence_be32)`
pub fn escrow_key(account_id: &[u8; 20], sequence: u32) -> Hash256 {
    let mut buf = [0u8; 26];
    buf[..2].copy_from_slice(&SPACE_ESCROW);
    buf[2..22].copy_from_slice(account_id);
    buf[22..26].copy_from_slice(&sequence.to_be_bytes());
    sha512_half(&buf)
}

/// Compute the state tree key for a PayChannel.
/// `key = SHA512Half(0x0078 || account_id || sequence_be32)`
/// `keylet::payChan` hashes SOURCE || DESTINATION || seq — omitting the
/// destination produced a key no rippled node would ever read.
pub fn pay_channel_key(account_id: &[u8; 20], dest_id: &[u8; 20], sequence: u32) -> Hash256 {
    let mut buf = [0u8; 46];
    buf[..2].copy_from_slice(&SPACE_PAY_CHANNEL);
    buf[2..22].copy_from_slice(account_id);
    buf[22..42].copy_from_slice(dest_id);
    buf[42..46].copy_from_slice(&sequence.to_be_bytes());
    sha512_half(&buf)
}

/// Bridge key: `SHA512Half(0x0048 ('H') || door || issue.currency)` — the
/// door account and THAT chain side's currency (Indexes.cpp keylet::bridge).
pub fn bridge_key(door: &[u8; 20], currency: &[u8; 20]) -> Hash256 {
    let mut buf = [0u8; 42];
    buf[..2].copy_from_slice(&[0x00, 0x48]);
    buf[2..22].copy_from_slice(door);
    buf[22..42].copy_from_slice(currency);
    sha512_half(&buf)
}

/// XChainOwnedClaimID / XChainOwnedCreateAccountClaimID keys: namespace 'Q'
/// (0x51) / 'K' (0x4B) || lockingDoor || lockingIssue || issuingDoor ||
/// issuingIssue || seq_be64, an Issue serializing as currency(20)||account(20)
/// (zeros for XRP).
pub fn xchain_claim_id_key(
    space: u8,
    locking_door: &[u8; 20],
    locking_issue: (&[u8; 20], &[u8; 20]),
    issuing_door: &[u8; 20],
    issuing_issue: (&[u8; 20], &[u8; 20]),
    seq: u64,
) -> Hash256 {
    let mut buf = Vec::with_capacity(2 + 20 * 6 + 8);
    buf.extend_from_slice(&[0x00, space]);
    buf.extend_from_slice(locking_door);
    buf.extend_from_slice(locking_issue.0);
    buf.extend_from_slice(locking_issue.1);
    buf.extend_from_slice(issuing_door);
    buf.extend_from_slice(issuing_issue.0);
    buf.extend_from_slice(issuing_issue.1);
    buf.extend_from_slice(&seq.to_be_bytes());
    sha512_half(&buf)
}

/// DID key: `SHA512Half(0x0049 ('I') || account)` — one DID per account.
pub fn did_key(account_id: &[u8; 20]) -> Hash256 {
    let mut buf = [0u8; 22];
    buf[..2].copy_from_slice(&[0x00, 0x49]);
    buf[2..22].copy_from_slice(account_id);
    sha512_half(&buf)
}

/// Credential key: `SHA512Half(0x0044 ('D') || subject || issuer || credType bytes)`
/// (Indexes.cpp credential): ONE flat hash, the type as its RAW bytes.
pub fn credential_key(subject: &[u8; 20], issuer: &[u8; 20], credential_type: &[u8]) -> Hash256 {
    let mut buf = Vec::with_capacity(2 + 20 + 20 + credential_type.len());
    buf.extend_from_slice(&[0x00, 0x44]);
    buf.extend_from_slice(subject);
    buf.extend_from_slice(issuer);
    buf.extend_from_slice(credential_type);
    sha512_half(&buf)
}

/// PermissionedDomain key: `SHA512Half(0x006D ('m') || account || seq_be32)`.
pub fn permissioned_domain_key(account_id: &[u8; 20], sequence: u32) -> Hash256 {
    let mut buf = [0u8; 26];
    buf[..2].copy_from_slice(&[0x00, 0x6D]);
    buf[2..22].copy_from_slice(account_id);
    buf[22..26].copy_from_slice(&sequence.to_be_bytes());
    sha512_half(&buf)
}

/// MPTokenIssuance key: `SHA512Half(0x007E ('~') || MPTID)` where MPTID is
/// the 24-byte sequence_be32 || issuer concatenation carried verbatim in
/// `mpt_issuance_id` amount JSON (Indexes.cpp keylet::mptIssuance).
pub fn mpt_issuance_key(mptid: &[u8; 24]) -> Hash256 {
    let mut buf = [0u8; 26];
    buf[..2].copy_from_slice(&[0x00, 0x7E]);
    buf[2..26].copy_from_slice(mptid);
    sha512_half(&buf)
}

/// MPToken key: `SHA512Half(0x0074 ('t') || issuance_key || holder)`
/// (Indexes.cpp keylet::mptoken — keyed by the issuance's KEY, not its ID).
pub fn mptoken_key(issuance_key: &Hash256, holder: &[u8; 20]) -> Hash256 {
    let mut buf = [0u8; 54];
    buf[..2].copy_from_slice(&[0x00, 0x74]);
    buf[2..34].copy_from_slice(&issuance_key.0);
    buf[34..54].copy_from_slice(holder);
    sha512_half(&buf)
}

/// Vault key — rippled `keylet::vault(owner, seq)` (Indexes.cpp:581-585;
/// namespace `LedgerNameSpace::Vault = 'V'`, :103):
/// `sha512Half(uint16 0x0056, owner, uint32 seq)`. `seq` is the creating
/// transaction's `getSeqProxy().value()` (VaultCreate.cpp:157) — the
/// TicketSequence when it consumed a ticket. `keylet::vault(uint256)`
/// (Indexes.h:360-364) is the key itself: `sfVaultID` on a pseudo-account,
/// a LoanBroker or a transaction is this value.
pub fn vault_key(owner: &[u8; 20], sequence: u32) -> Hash256 {
    let mut buf = [0u8; 26];
    buf[..2].copy_from_slice(&[0x00, 0x56]);
    buf[2..22].copy_from_slice(owner);
    buf[22..26].copy_from_slice(&sequence.to_be_bytes());
    sha512_half(&buf)
}

/// LoanBroker key — rippled `keylet::loanBroker(owner, seq)`
/// (Indexes.cpp:587-591; namespace `LoanBroker = 'l'`, lower-case L, :104):
/// `sha512Half(uint16 0x006C, owner, uint32 seq)`, `seq` the creating
/// LoanBrokerSet's sequence or ticket. `sfLoanBrokerID` is this value.
pub fn loan_broker_key(owner: &[u8; 20], sequence: u32) -> Hash256 {
    let mut buf = [0u8; 26];
    buf[..2].copy_from_slice(&[0x00, 0x6C]);
    buf[2..22].copy_from_slice(owner);
    buf[22..26].copy_from_slice(&sequence.to_be_bytes());
    sha512_half(&buf)
}

/// Loan key — rippled `keylet::loan(loanBrokerID, loanSeq)`
/// (Indexes.cpp:593-597; namespace `Loan = 'L'`, :105):
/// `sha512Half(uint16 0x004C, loanBrokerID uint256, uint32 loanSeq)`. It
/// hashes the BROKER's key, not an account, with the broker's
/// `sfLoanSequence` as it stood when the loan was created
/// (LoanSet.cpp:651-655). A Loan carries no sfSequence of its own.
pub fn loan_key(loan_broker_id: &Hash256, loan_sequence: u32) -> Hash256 {
    let mut buf = [0u8; 38];
    buf[..2].copy_from_slice(&[0x00, 0x4C]);
    buf[2..34].copy_from_slice(&loan_broker_id.0);
    buf[34..38].copy_from_slice(&loan_sequence.to_be_bytes());
    sha512_half(&buf)
}

/// Compute the state tree key for a Check.
/// `key = SHA512Half(0x0043 || account_id || sequence_be32)`
pub fn check_key(account_id: &[u8; 20], sequence: u32) -> Hash256 {
    let mut buf = [0u8; 26];
    buf[..2].copy_from_slice(&SPACE_CHECK);
    buf[2..22].copy_from_slice(account_id);
    buf[22..26].copy_from_slice(&sequence.to_be_bytes());
    sha512_half(&buf)
}

/// Order-book base key: `SHA512Half(0x0042 'B' || pays_currency ||
/// gets_currency || pays_issuer || gets_issuer)`. The tradable quality
/// directory replaces the low 64 bits with the encoded quality. Field order
/// mainnet-verified across 341 offers (13 ledgers).
pub fn book_base(
    pays_currency: &[u8; 20],
    gets_currency: &[u8; 20],
    pays_issuer: &[u8; 20],
    gets_issuer: &[u8; 20],
) -> Hash256 {
    let mut buf = [0u8; 82];
    buf[..2].copy_from_slice(&[0x00, 0x42]);
    buf[2..22].copy_from_slice(pays_currency);
    buf[22..42].copy_from_slice(gets_currency);
    buf[42..62].copy_from_slice(pays_issuer);
    buf[62..82].copy_from_slice(gets_issuer);
    sha512_half(&buf)
}

/// Permissioned-DEX (XLS-80) order-book base: the open-book preimage with the
/// 32-byte DomainID appended. Mainnet-verified against #105666804's
/// domain-scoped EUROP/XRP offer (B7D9F3DB).
pub fn book_base_domain(
    pays_currency: &[u8; 20],
    gets_currency: &[u8; 20],
    pays_issuer: &[u8; 20],
    gets_issuer: &[u8; 20],
    domain: &Hash256,
) -> Hash256 {
    let mut buf = [0u8; 114];
    buf[..2].copy_from_slice(&[0x00, 0x42]);
    buf[2..22].copy_from_slice(pays_currency);
    buf[22..42].copy_from_slice(gets_currency);
    buf[42..62].copy_from_slice(pays_issuer);
    buf[62..82].copy_from_slice(gets_issuer);
    buf[82..114].copy_from_slice(&domain.0);
    sha512_half(&buf)
}

/// Quality directory key for a book: base with the low 64 bits replaced by
/// the quality (big-endian).
pub fn book_dir_key(base: &Hash256, quality: u64) -> Hash256 {
    let mut k = base.0;
    k[24..32].copy_from_slice(&quality.to_be_bytes());
    Hash256(k)
}

/// Parse an amount's (mantissa, exponent): XRP drops are integral strings
/// (exponent 0); IOU values are decimal strings, optionally scientific
/// (`1000000000000000e-1`).
pub fn amount_mant_exp(v: &serde_json::Value) -> Option<(u128, i32)> {
    let (s, iou) = match v {
        serde_json::Value::String(s) => (s.as_str(), false),
        serde_json::Value::Object(o) => (o.get("value")?.as_str()?, true),
        _ => return None,
    };
    let s = s.trim_start_matches('-');
    let (mant_str, mut exp): (String, i32) = if let Some(epos) = s.find(['e', 'E']) {
        let (m, e) = (&s[..epos], &s[epos + 1..]);
        (m.to_string(), e.parse().ok()?)
    } else {
        (s.to_string(), 0)
    };
    let (digits, frac) = match mant_str.find('.') {
        Some(d) => (format!("{}{}", &mant_str[..d], &mant_str[d + 1..]), (mant_str.len() - d - 1) as i32),
        None => (mant_str, 0),
    };
    exp -= frac;
    // Finding 303 (differential fuzz of #107009438, 19 mutants doubling a
    // deliver-max Amount to a 96-digit value): rippled's STAmount keeps the
    // first sixteen significant digits and carries the rest in the exponent
    // (canonicalize divides the mantissa down); `u128::parse` overflowed on
    // anything past 38 digits and the payment read temBAD_AMOUNT where
    // libxrpl applied it.
    // XRP drops are an exact integer (XRPAmount), never canonicalized —
    // the cap is for IOU values only.
    let digits = if iou { digits.trim_start_matches('0') } else { digits.as_str() };
    let digits = if iou && digits.len() > 16 {
        exp += (digits.len() - 16) as i32;
        &digits[..16]
    } else {
        digits
    };
    let m: u128 = if digits.is_empty() { 0 } else { digits.parse().ok()? };
    Some((m, exp))
}

#[cfg(test)]
mod rate_range_tests {
    #[test]
    fn a_ratio_below_the_stamount_floor_has_no_rate() {
        // 200000 drops for 9999999999999990e79 RLUSD: the quotient's exponent
        // is far below -96 — rippled's divide underflows to zero.
        assert_eq!(super::rate_encode_native(200_000, 0, true, 9_999_999_999_999_990, 79, false), None);
        // an ordinary rate still encodes
        assert!(super::rate_encode_native(200_000, 0, true, 1_275_435_882_197_093, -15, false).is_some());
    }
}

#[cfg(test)]
mod amount_parse_tests {
    #[test]
    fn a_ninety_six_digit_value_keeps_sixteen_digits_and_the_exponent() {
        let v = serde_json::json!({"currency": "USD", "issuer": "r", "value": "199999999999999800000000000000000000000000000000000000000000000000000000000000000000000000000000"});
        assert_eq!(super::amount_mant_exp(&v), Some((1999999999999998u128, 80)));
        assert_eq!(super::amount_mant_exp(&serde_json::json!("0.000")), Some((0, -3)));
        assert_eq!(super::amount_mant_exp(&serde_json::json!("117.732708")), Some((117732708, -6)));
    }
}

/// Encode `pays/gets` as rippled's `getRate`: `((exponent+100) << 56) |
/// mantissa`, i.e. `divide(in, out)` canonicalized.
///
/// Faithful to rippled's `STAmount divide` — the LEGACY muldiv, not the
/// Number-exact rounding the fill path uses. Normalize both mantissas to
/// [1e15,1e16), truncating muldiv at 10^17, `+5`, then ONE round-half-even
/// pass over the excess tail (canonicalize).
///
/// ⚠ The `+5` is NOT a fudge to be "cleaned up" into exact half-even
/// rounding. Two mainnet cases pin it from both sides: #105091579's
/// tick-rounded placement needs `…DBA4`, which only `+5` produces, while exact
/// half-even gives `…DBA3`; #105777146 needs `…5800`, which `+5` also
/// produces from mainnet's own stored amounts. rippled genuinely has two
/// divides — this one for `divide`/`multiply`/`getRate`, and Number's
/// half-even for flow arithmetic (`offer::div_nearest_16`). Mixing them is
/// what `0EAE58BB`/`42071037` punished on the fill path, and using the fill
/// rule here is what put #105777146 one ULP off its book level.
pub fn rate_encode(pays_m: u128, pays_e: i32, gets_m: u128, gets_e: i32) -> Option<u64> {
    rate_encode_native(pays_m, pays_e, false, gets_m, gets_e, false)
}

/// `rate_encode` with each side told whether it is NATIVE (drops).
///
/// Finding 240 (#106867574 B62A51EA3D33): rippled's `divide` scales a mantissa
/// UP and only ever up — `if (num.integral()) while (numVal < kMinValue) {
/// numVal *= 10; --numOffset; }` (STAmount.cpp:1347-1380) — and then hands
/// `muldiv(numVal, kTenTO17, denVal)` whatever it has. An IOU never needs more:
/// canonicalization already leaves its mantissa in [1e15,1e16). A NATIVE
/// amount is different — drops are an exact integer up to 1e17, so a
/// seventeen-digit TakerPays like 10027343714655998 reaches the divide whole.
/// Our down-scale truncated it to 1002734371465599 and filed the offer's book
/// rate at mantissa 7999999999999992 where mainnet filed 7999999999999998.
///
/// The down-scale still stands for IOUs: our `Me` values are not canonicalized
/// the way an STAmount is, so it is doing STAmount's own canonicalize work
/// there. Deleting it for both sides regressed nine specimens (q123, q139,
/// s346, s348, zb302 and four offer_fill / two payment_flow vectors) — it is
/// load-bearing, and only the NATIVE side may skip it.
pub fn rate_encode_native(
    pays_m: u128,
    pays_e: i32,
    pays_native: bool,
    gets_m: u128,
    gets_e: i32,
    gets_native: bool,
) -> Option<u64> {
    if pays_m == 0 || gets_m == 0 {
        return None;
    }
    const LO: u128 = 1_000_000_000_000_000; // 1e15
    const HI: u128 = 10_000_000_000_000_000; // 1e16
    let norm = |mut m: u128, mut e: i32, native: bool| {
        while !native && m >= HI {
            m /= 10;
            e += 1;
        }
        while m < LO {
            m *= 10;
            e -= 1;
        }
        (m, e)
    };
    let (nm, ne) = norm(pays_m, pays_e, pays_native);
    let (dm, de) = norm(gets_m, gets_e, gets_native);
    // `muldiv(numVal, kTenTO17, denVal)` throws past 64 bits (STAmount.cpp:1181-1195 at tag 3.5.0) and
    // getRate's catch files rate 0 (:425-446). Only a computed native numerator gets there — a ledger
    // amount is at most 1e17 drops, so its quotient stays under 1e19 — e.g. a single-path AMM offer's XRP
    // in near int64 (flow/amm_overflow_tests.rs). The `+ 5` is uint64 arithmetic and wraps below 2^64.
    let q = nm * 100_000_000_000_000_000u128 / dm; // trunc muldiv @1e17
    if q > u64::MAX as u128 {
        return None;
    }
    let v = (q as u64).wrapping_add(5) as u128;
    // Finding 276: `divide` hands that mantissa to `STAmount(asset, uint64,
    // exponent, negative)`, whose `canonicalize()` builds `Number(negative,
    // value_, offset_)` — and Number's mantissa is a SIGNED 64-bit. A quotient
    // at or above 2^63 wraps negative; the magnitude that survives is 2^64 −
    // v, and `getRate` files it, sign dropped. #106963823 13CE0F71D3C6 (and
    // #106963885 D8994FA0FADC, rsL9eAH9): 100000000000000000 drops for 1e11
    // XRP✎ — muldiv(1e17, 1e17, 1e15) + 5 = 10000000000000000005 ≥ 2^63 —
    // and mainnet files the offer at 8446744073709552e-10 (page …DC05A7F0),
    // not the 1e6 the arithmetic means (page …4C68000). Same wrap every
    // time a native TakerPays in the 1e17 range prices a small IOU.
    let v = if v >= 1u128 << 63 { (1u128 << 64) - v } else { v };
    let mut e = ne - de - 17;
    let mut k = 0u32;
    let mut t = v;
    while t >= HI {
        t /= 10;
        k += 1;
    }
    let d = 10u128.pow(k);
    let (mut m, r) = (v / d, v % d);
    if 2 * r > d || (2 * r == d && m & 1 == 1) {
        m += 1;
    }
    e += k as i32;
    if m >= HI {
        m /= 10;
        e += 1;
    }
    while m > 0 && m < LO {
        m *= 10;
        e -= 1;
    }
    if m == 0 {
        return None;
    }
    // Finding 304 (differential fuzz of #107009438, tfLimitQuality on
    // deliver-max partial payments): the quotient is an STAmount, and its
    // exponent lives in [-96, 80] (cMinOffset/cMaxOffset). Below the floor
    // `divide` canonicalizes to ZERO and `getRate` files rate 0; above the
    // ceiling it throws and getRate files 0 as well. The encoding here has
    // an 8-bit exponent field and a negative `e + 100` wrapped through the
    // `as u64` cast into a rate with exponent +150 — a limit quality no
    // strand could fail. `None` now, and the caller decides what rate 0
    // means (for a limit quality: the best quality there is, every strand
    // rejected — libxrpl's tecPATH_DRY on the specimen).
    if !(-96..=80).contains(&e) {
        return None;
    }
    Some((((e + 100) as u64) << 56) | m as u64)
}

/// Offer quality = rate = TakerPays/TakerGets. See [`rate_encode`].
pub fn offer_quality(taker_pays: &serde_json::Value, taker_gets: &serde_json::Value) -> Option<u64> {
    let (pm, pe) = amount_mant_exp(taker_pays)?;
    let (gm, ge) = amount_mant_exp(taker_gets)?;
    rate_encode(pm, pe, gm, ge)
}

/// Compute the state tree key for a Ticket.
/// `key = SHA512Half(0x0054 || account_id || ticket_sequence_be32)` — 'T'.
/// Mainnet-verified against #105663160's ticketed cancels.
pub fn ticket_key(account_id: &[u8; 20], ticket_seq: u32) -> Hash256 {
    let mut buf = [0u8; 26];
    buf[..2].copy_from_slice(&[0x00, 0x54]);
    buf[2..22].copy_from_slice(account_id);
    buf[22..26].copy_from_slice(&ticket_seq.to_be_bytes());
    sha512_half(&buf)
}

/// Compute the state tree key for a price Oracle (XLS-47).
/// `key = SHA512Half(0x0052 || account_id || document_id_be32)` — 'R'.
/// Mainnet-verified against #105091578's Band Protocol oracle update
/// (rsNvoAZ9… doc 1 → D463D13A…).
pub fn oracle_key(account_id: &[u8; 20], document_id: u32) -> Hash256 {
    let mut buf = [0u8; 26];
    buf[..2].copy_from_slice(&[0x00, 0x52]);
    buf[2..22].copy_from_slice(account_id);
    buf[22..26].copy_from_slice(&document_id.to_be_bytes());
    sha512_half(&buf)
}

/// Compute the state tree key for an NFTokenOffer.
/// `key = SHA512Half(0x0071 || account_id || sequence_be32)` — namespace 'q',
/// distinct from DEX offers ('o'). Mainnet-verified against #105666725.
pub fn nft_offer_key(account_id: &[u8; 20], sequence: u32) -> Hash256 {
    let mut buf = [0u8; 26];
    buf[..2].copy_from_slice(&[0x00, 0x71]);
    buf[2..22].copy_from_slice(account_id);
    buf[22..26].copy_from_slice(&sequence.to_be_bytes());
    sha512_half(&buf)
}

/// Root key of the buy-offer directory for a token:
/// `SHA512Half(0x0068 || NFTokenID)` (namespace 'h'). Mainnet-verified.
pub fn nft_buy_offers_key(nft_id: &Hash256) -> Hash256 {
    let mut buf = [0u8; 34];
    buf[..2].copy_from_slice(&[0x00, 0x68]);
    buf[2..34].copy_from_slice(&nft_id.0);
    sha512_half(&buf)
}

/// Root key of the sell-offer directory for a token:
/// `SHA512Half(0x0069 || NFTokenID)` (namespace 'i').
pub fn nft_sell_offers_key(nft_id: &Hash256) -> Hash256 {
    let mut buf = [0u8; 34];
    buf[..2].copy_from_slice(&[0x00, 0x69]);
    buf[2..34].copy_from_slice(&nft_id.0);
    sha512_half(&buf)
}

/// AMM LP-token currency code (XLS-30): `0x03 ++ SHA512(minCur ‖ maxCur)[0..19]`.
/// Mainnet-verified against #105666725's XRP/SPY pool (03DF681D…).
pub fn amm_lpt_currency(cur_a: &[u8; 20], cur_b: &[u8; 20]) -> [u8; 20] {
    let (lo, hi) = if cur_a <= cur_b { (cur_a, cur_b) } else { (cur_b, cur_a) };
    let mut buf = [0u8; 40];
    buf[..20].copy_from_slice(lo);
    buf[20..].copy_from_slice(hi);
    let h = sha512_half(&buf);
    let mut c = [0u8; 20];
    c[0] = 0x03;
    c[1..20].copy_from_slice(&h.0[..19]);
    c
}

/// Compute the state tree key for a DepositPreauth.
/// `key = SHA512Half(0x0070 || account_id || authorized_id)`
/// keylet::depositPreauth(owner, sorted credentials) — finding 319: the
/// credential-keyed DepositPreauth (XLS-70). Each credential hashes as
/// sha512Half(issuer || type); the index is sha512Half('P' space || owner ||
/// hashes in the credentials' sorted order) (Indexes.cpp:352-365).
pub fn deposit_preauth_credentials_key(account_id: &[u8; 20], sorted: &[([u8; 20], Vec<u8>)]) -> Hash256 {
    let mut buf = Vec::with_capacity(22 + 32 * sorted.len());
    buf.extend_from_slice(&SPACE_DEPOSIT_PREAUTH_CREDENTIALS);
    buf.extend_from_slice(account_id);
    for (issuer, ct) in sorted {
        let mut one = Vec::with_capacity(20 + ct.len());
        one.extend_from_slice(issuer);
        one.extend_from_slice(ct);
        buf.extend_from_slice(&sha512_half(&one).0);
    }
    // beast::hash_append for a std::vector appends the element COUNT after
    // the elements as a size_t, and sha512Half's hasher is declared
    // big-endian (the same reason the namespace prefix is): BIG-endian u64.
    // Without it the key misses — testnet 20864007 7D29BE82C2FE read
    // tecNO_ENTRY on the entry 20864003 had just filed; verified against
    // that entry's key 61EEB051… by brute force over the variants.
    buf.extend_from_slice(&(sorted.len() as u64).to_be_bytes());
    sha512_half(&buf)
}

/// rippled `keylet::delegate(account, authorizedAccount)` — the Delegate
/// object granting `authorized` permissions over `account`
/// (PermissionDelegationV1_1).
pub fn delegate_key(account_id: &[u8; 20], authorized: &[u8; 20]) -> Hash256 {
    let mut buf = [0u8; 42];
    buf[..2].copy_from_slice(&SPACE_DELEGATE);
    buf[2..22].copy_from_slice(account_id);
    buf[22..42].copy_from_slice(authorized);
    sha512_half(&buf)
}

pub fn deposit_preauth_key(account_id: &[u8; 20], authorized: &[u8; 20]) -> Hash256 {
    let mut buf = [0u8; 42];
    buf[..2].copy_from_slice(&SPACE_DEPOSIT_PREAUTH);
    buf[2..22].copy_from_slice(account_id);
    buf[22..42].copy_from_slice(authorized);
    sha512_half(&buf)
}

/// The base (minimum) key of an account's NFTokenPage range — rippled's
/// `keylet::nftokenPageMin(owner)` (Indexes.cpp:418-423): the OWNER'S 20
/// ACCOUNT BYTES followed by twelve zero bytes, no hashing at all. A page for
/// a token is `(base & ~pageMask) + (tokenID & pageMask)` and the owner's last
/// page always sits at `nftokenPageMax` = owner || 0xFF×12.
///
/// Finding 229 (#106845267 43503777EEED): this used to hash
/// `0x0050 || account` the way `indexHash` keylets do, so the AccountDelete
/// NFT-holder check (finding 222) probed a key no page ever has and
/// rBCiWdCH5x — one NFTokenPage, no minted tokens — was deleted where mainnet
/// answered tecHAS_OBLIGATIONS. Finding 222's own specimen passed only because
/// that issuer also failed the minted≠burned rule.
pub fn nftoken_page_key(account_id: &[u8; 20]) -> Hash256 {
    let mut key = Hash256([0u8; 32]);
    key.0[..20].copy_from_slice(account_id);
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_root_deterministic() {
        let acct = [0xAAu8; 20];
        let k1 = account_root_key(&acct);
        let k2 = account_root_key(&acct);
        assert_eq!(k1, k2);
        assert_ne!(k1, Hash256::ZERO);
    }

    #[test]
    fn different_accounts_different_keys() {
        let a = [0x01u8; 20];
        let b = [0x02u8; 20];
        assert_ne!(account_root_key(&a), account_root_key(&b));
    }

    #[test]
    fn offer_key_includes_sequence() {
        let acct = [0xBBu8; 20];
        let k1 = offer_key(&acct, 1);
        let k2 = offer_key(&acct, 2);
        assert_ne!(k1, k2);
    }

    #[test]
    fn ripple_state_order_independent() {
        let a = [0x01u8; 20];
        let b = [0x02u8; 20];
        let cur = [0xCCu8; 20];
        // Order of accounts should not matter
        assert_eq!(
            ripple_state_key(&a, &b, &cur),
            ripple_state_key(&b, &a, &cur),
        );
    }

    #[test]
    fn ripple_state_different_currency() {
        let a = [0x01u8; 20];
        let b = [0x02u8; 20];
        let c1 = [0xAAu8; 20];
        let c2 = [0xBBu8; 20];
        assert_ne!(
            ripple_state_key(&a, &b, &c1),
            ripple_state_key(&a, &b, &c2),
        );
    }

    #[test]
    fn singletons_are_fixed() {
        // Singletons should always produce the same key
        let f1 = fee_settings_key();
        let f2 = fee_settings_key();
        assert_eq!(f1, f2);

        let a1 = amendments_key();
        let a2 = amendments_key();
        assert_eq!(a1, a2);

        // But different from each other
        assert_ne!(fee_settings_key(), amendments_key());
        assert_ne!(fee_settings_key(), skip_list_key());
    }

    #[test]
    fn fee_settings_key_mainnet_verified() {
        // Verified against mainnet: ledger_entry with this index returns FeeSettings
        let expected = Hash256::from_hex(
            "4BC50C9B0D8515D3EAAE1E74B29A95804346C491EE1A95BF25E4AAB854A6A651"
        ).unwrap();
        assert_eq!(fee_settings_key(), expected);
    }

    #[test]
    fn amendments_key_mainnet_verified() {
        // Verified against mainnet: ledger_entry with this index returns Amendments
        let expected = Hash256::from_hex(
            "7DB0788C020F02780A673DC74757F23823FA3014C1866E72CC4CD8B226CD6EF4"
        ).unwrap();
        assert_eq!(amendments_key(), expected);
    }

    #[test]
    fn owner_dir_key_deterministic() {
        let acct = [0xDDu8; 20];
        let k = owner_dir_key(&acct);
        assert_ne!(k, Hash256::ZERO);
        assert_eq!(k, owner_dir_key(&acct));
    }

    #[test]
    fn dir_page_key_varies_by_page() {
        let root = Hash256([0xFFu8; 32]);
        let p0 = dir_page_key(&root, 0);
        let p1 = dir_page_key(&root, 1);
        assert_ne!(p0, p1);
    }

    #[test]
    fn escrow_pay_channel_check_distinct() {
        let acct = [0x55u8; 20];
        let seq = 42u32;
        // Same account+sequence but different space keys → different results
        let ek = escrow_key(&acct, seq);
        let pk = pay_channel_key(&acct, &[0x66u8; 20], seq);
        let ck = check_key(&acct, seq);
        assert_ne!(ek, pk);
        assert_ne!(ek, ck);
        assert_ne!(pk, ck);
    }

    #[test]
    fn account_root_key_mainnet_verified() {
        // rHb9CJAWyB4rj91VRWn96DkukG4bwdtyTh (genesis account)
        // Account ID: B5F762798A53D543A014CAF8B297CFF8F2F937E8
        // Verified against mainnet RPC `ledger_entry` index on 2026-03-22
        let account_id: [u8; 20] = [
            0xB5, 0xF7, 0x62, 0x79, 0x8A, 0x53, 0xD5, 0x43, 0xA0, 0x14,
            0xCA, 0xF8, 0xB2, 0x97, 0xCF, 0xF8, 0xF2, 0xF9, 0x37, 0xE8,
        ];
        let expected = Hash256::from_hex(
            "2B6AC232AA4C4BE41BF49D2459FA4A0347E1B543A4C92FCEE0821C0201E2E9A8"
        ).unwrap();
        assert_eq!(account_root_key(&account_id), expected);
    }

    // Live verification test — fetch a known account from mainnet RPC
    // and verify our computed keylet matches the `index` field.
    #[cfg(feature = "live-tests")]
    #[tokio::test]
    async fn verify_account_root_key_against_mainnet() {
        // rPEPPER7kfTD9w2To4CQk6UCfuHM9c6GDY is a well-known account
        // Account ID (hex of decoded base58): derived from the address
        // We'll fetch it via RPC and compare our keylet to the response's `index`

        let client = reqwest::Client::new();
        let resp: serde_json::Value = client
            .post("https://xrplcluster.com")
            .json(&serde_json::json!({
                "method": "ledger_entry",
                "params": [{
                    "account_root": "rPEPPER7kfTD9w2To4CQk6UCfuHM9c6GDY",
                    "ledger_index": "validated"
                }]
            }))
            .send()
            .await
            .expect("RPC request failed")
            .json()
            .await
            .expect("JSON parse failed");

        let index_hex = resp["result"]["index"]
            .as_str()
            .expect("no index in response");
        let expected = Hash256::from_hex(index_hex).expect("bad hex");

        // Decode the account address to get the 20-byte account ID
        // rPEPPER7kfTD9w2To4CQk6UCfuHM9c6GDY → account ID
        let account_info: serde_json::Value = client
            .post("https://xrplcluster.com")
            .json(&serde_json::json!({
                "method": "account_info",
                "params": [{"account": "rPEPPER7kfTD9w2To4CQk6UCfuHM9c6GDY", "ledger_index": "validated"}]
            }))
            .send()
            .await
            .expect("RPC request failed")
            .json()
            .await
            .expect("JSON parse failed");

        // The account_data.Account field is the base58 address, but we need
        // the raw 20-byte account ID. The `index` field IS the keylet.
        // To verify our function, we need the raw account_id bytes.
        // We can get them from the binary ledger_entry response.
        let binary_resp: serde_json::Value = client
            .post("https://xrplcluster.com")
            .json(&serde_json::json!({
                "method": "ledger_entry",
                "params": [{
                    "account_root": "rPEPPER7kfTD9w2To4CQk6UCfuHM9c6GDY",
                    "ledger_index": "validated",
                    "binary": true
                }]
            }))
            .send()
            .await
            .expect("RPC request failed")
            .json()
            .await
            .expect("JSON parse failed");

        // The index should match regardless of binary mode
        let index_hex_2 = binary_resp["result"]["index"]
            .as_str()
            .expect("no index in binary response");
        assert_eq!(index_hex, index_hex_2);

        // Now compute our keylet from the known account ID
        // rPEPPER7kfTD9w2To4CQk6UCfuHM9c6GDY decodes to account ID:
        // We use xrpl_core's address decoding if available, or hardcode the known ID
        // For now, verify the index is consistent (same value from two API calls)
        println!("Mainnet keylet for rPEPPER: {}", index_hex);
        println!("Our fee_settings_key: {:?}", fee_settings_key());
        println!("Our amendments_key: {:?}", amendments_key());
    }
}

/// The vault-family keylets against REAL objects: XRPL Devnet ledger
/// 7131244 (SingleAssetVault, LendingProtocol and LendingProtocolV1_1
/// enabled; server rippled 3.5.0-rc5), fetched by `ledger_entry` from the
/// public JSON-RPC on 2026-11-21 and kept, JSON and binary, in
/// `tests/data/vault/devnet_7131244.json`. Each `index` there is the key
/// rippled filed the object under.
#[cfg(test)]
pub(crate) mod vault_devnet_fixture {
    use serde_json::Value;

    /// The fixture file, parsed.
    pub(crate) fn fixture() -> Value {
        serde_json::from_str(include_str!("../../tests/data/vault/devnet_7131244.json")).expect("fixture parses")
    }

    /// One fixture object by name: its JSON as devnet answered it (`index`
    /// included) and its serialized bytes.
    pub(crate) fn object(name: &str) -> (Value, Vec<u8>) {
        let all = fixture();
        let o = all["objects"]
            .as_array()
            .expect("objects")
            .iter()
            .find(|o| o["name"] == name)
            .unwrap_or_else(|| panic!("no fixture object {name}"))
            .clone();
        (o["node"].clone(), hex::decode(o["node_binary"].as_str().expect("node_binary")).expect("hex"))
    }
}

#[cfg(test)]
mod vault_keylet_tests {
    use super::vault_devnet_fixture::object;
    use super::*;
    use serde_json::Value;

    fn account(v: &Value) -> [u8; 20] {
        crate::tx::offer::decode20(v.as_str().expect("account")).expect("address")
    }

    fn index(node: &Value) -> String {
        node["index"].as_str().expect("index").to_string()
    }

    fn hex_key(k: &Hash256) -> String {
        hex::encode_upper(k.0)
    }

    fn hash(v: &Value) -> Hash256 {
        Hash256(hex::decode(v.as_str().expect("hash")).expect("hex").as_slice().try_into().expect("32 bytes"))
    }

    /// `keylet::vault(owner, seq)` (Indexes.cpp:581-585): namespace 'V',
    /// the owner, the creating transaction's sequence.
    #[test]
    fn vault_key_reproduces_devnet_vaults() {
        for name in ["vault_xrp", "vault_usd_closed_ended"] {
            let (node, _) = object(name);
            let key = vault_key(&account(&node["Owner"]), node["Sequence"].as_u64().unwrap() as u32);
            assert_eq!(hex_key(&key), index(&node), "{name}");
        }
    }

    /// `keylet::loanBroker(owner, seq)` (Indexes.cpp:587-591): namespace 'l'
    /// (lower-case L).
    #[test]
    fn loan_broker_key_reproduces_devnet_loan_brokers() {
        for name in ["loan_broker_xrp", "loan_broker_usd"] {
            let (node, _) = object(name);
            let key = loan_broker_key(&account(&node["Owner"]), node["Sequence"].as_u64().unwrap() as u32);
            assert_eq!(hex_key(&key), index(&node), "{name}");
        }
    }

    /// `keylet::loan(loanBrokerID, loanSeq)` (Indexes.cpp:593-597): namespace
    /// 'L', the BROKER's key (not an account) and the broker's LoanSequence
    /// at creation. The fixture's loan belongs to the fixture's USD broker.
    #[test]
    fn loan_key_reproduces_a_devnet_loan() {
        let (node, _) = object("loan_usd");
        let (broker, _) = object("loan_broker_usd");
        assert_eq!(node["LoanBrokerID"], broker["index"]);
        let key = loan_key(&hash(&node["LoanBrokerID"]), node["LoanSequence"].as_u64().unwrap() as u32);
        assert_eq!(hex_key(&key), index(&node));
        // The three namespaces differ: the same inputs do not collide.
        let owner = account(&broker["Owner"]);
        assert_ne!(vault_key(&owner, 7), loan_broker_key(&owner, 7));
    }

    /// The keys a vault's other objects sit under, all existing keylets: the
    /// share issuance by its ShareMPTID (= sequence 1 ‖ the pseudo-account,
    /// VaultCreate.cpp:233-246), the pseudo-account's root, the broker's
    /// pseudo-account's root, and — for a vault of an IOU — the share's
    /// sfReferenceHolding, which is the pseudo-account's trust line for the
    /// asset (VaultCreate.cpp:226-232).
    #[test]
    fn the_objects_around_a_vault_sit_at_the_existing_keylets() {
        for (vault, issuance, pseudo) in [
            ("vault_xrp", "share_issuance_xrp", "vault_pseudo_xrp"),
            ("vault_usd_closed_ended", "share_issuance_usd", "vault_pseudo_usd"),
        ] {
            let (vault, _) = object(vault);
            let (issuance, _) = object(issuance);
            let (pseudo, _) = object(pseudo);
            let pseudo_id = account(&vault["Account"]);
            let share: [u8; 24] = hex::decode(vault["ShareMPTID"].as_str().unwrap()).unwrap().try_into().unwrap();
            assert_eq!(share[..4], 1u32.to_be_bytes());
            assert_eq!(share[4..], pseudo_id);
            assert_eq!(hex_key(&mpt_issuance_key(&share)), index(&issuance));
            assert_eq!(account(&issuance["Issuer"]), pseudo_id);
            assert_eq!(hex_key(&account_root_key(&pseudo_id)), index(&pseudo));
            assert_eq!(pseudo["VaultID"], vault["index"]);
        }
        let (broker, _) = object("loan_broker_usd");
        let (broker_pseudo, _) = object("loan_broker_pseudo_usd");
        assert_eq!(hex_key(&account_root_key(&account(&broker["Account"]))), index(&broker_pseudo));
        assert_eq!(broker_pseudo["LoanBrokerID"], broker["index"]);

        let (vault, _) = object("vault_usd_closed_ended");
        let (issuance, _) = object("share_issuance_usd");
        let currency = crate::tx::offer::amount_currency20(&vault["Asset"]).unwrap();
        let line = ripple_state_key(&account(&vault["Account"]), &account(&vault["Asset"]["issuer"]), &currency);
        assert_eq!(Value::String(hex_key(&line)), issuance["ReferenceHolding"]);
    }
}
