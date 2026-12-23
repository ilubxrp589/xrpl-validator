//! Feature `pq`: an `STAmount` and an `Issue` read from their bytes (`STAmount::STAmount(SerialIter&)`, `STIssue`), for the
//! rules that compare amounts (`authority/firewall.rs`, `authority/delegate.rs`).

use xrpl_ledger::tx::mpt::HeldAsset;
use xrpl_ledger::tx::number::{MantissaScale, ScaleGuard};
use xrpl_ledger::tx::st_number::Amount;

use super::context::amendment_enabled;
use super::stobject::mpt_of_issue;

/// The amount in a field's value: 8 bytes of XRP, 33 of an MPT, 48 of an IOU.
pub(crate) fn amount(v: &[u8]) -> Option<Amount> {
    let head = u64::from_be_bytes(v.get(..8)?.try_into().ok()?);
    let negative = head & (1 << 62) == 0;
    let whole = |asset, mantissa: u64| Amount { asset, negative: negative && mantissa != 0, mantissa, exponent: 0 };
    match v.len() {
        8 => Some(whole(HeldAsset::Xrp, head & 0x1FFF_FFFF_FFFF_FFFF)),
        33 => Some(whole(HeldAsset::Mpt(v[9..].try_into().ok()?), u64::from_be_bytes(v[1..9].try_into().ok()?))),
        48 => {
            let asset = HeldAsset::Iou { currency: v[8..28].try_into().ok()?, issuer: v[28..].try_into().ok()? };
            let mantissa = head & ((1 << 54) - 1);
            Some(match mantissa {
                0 => Amount::zero(asset),
                m => Amount { asset, negative, mantissa: m, exponent: ((head >> 54) & 0xFF) as i32 - 97 },
            })
        }
        _ => None,
    }
}

/// The asset an `Issue` field's value names.
pub(crate) fn asset(v: &[u8]) -> Option<HeldAsset> {
    match v.len() {
        20 => Some(HeldAsset::Xrp),
        40 => Some(HeldAsset::Iou { currency: v[..20].try_into().ok()?, issuer: v[20..].try_into().ok()? }),
        _ => mpt_of_issue(v).map(HeldAsset::Mpt),
    }
}

/// The asset's issuer (None: XRP).
pub(crate) fn issuer(asset: &HeldAsset) -> Option<[u8; 20]> {
    match asset {
        HeldAsset::Xrp => None,
        HeldAsset::Iou { issuer, .. } => Some(*issuer),
        HeldAsset::Mpt(id) => id[4..].try_into().ok(),
    }
}

/// `a > b`, by value (both canonical, of one asset or of two that count alike).
pub(crate) fn more(a: &Amount, b: &Amount) -> bool {
    let size = |x: &Amount| if x.mantissa == 0 { (i32::MIN, 0) } else { (x.exponent, x.mantissa) };
    match (a.negative, b.negative) {
        (false, false) => size(a) > size(b),
        (true, true) => size(a) < size(b),
        (a_negative, _) => !a_negative,
    }
}

/// Above 100 billion XRP (`isLegalNet`), below nothing, or a token amount above 2^63 - 1 (`isLegalMPT`).
pub(crate) fn illegal(a: &Amount) -> bool {
    let most = match a.asset {
        HeldAsset::Xrp => 100_000_000_000_000_000,
        HeldAsset::Mpt(_) => i64::MAX as u64,
        HeldAsset::Iou { .. } => u64::MAX,
    };
    a.negative || a.mantissa > most
}

/// xrpld's `Number` at the scale the ledger's rules give it (`setCurrentTransactionRules`): sums of amounts round there.
pub(crate) fn number_rules() -> ScaleGuard {
    let on = |name| amendment_enabled(name) != Some(false);
    ScaleGuard::new(MantissaScale::for_rules(on("SingleAssetVault"), on("LendingProtocol")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The serialized forms (`STAmount::add`): the sign bit is set for a positive amount.
    #[test]
    fn amounts_read_from_their_bytes() {
        let xrp = |n: u64| amount(&n.to_be_bytes()).unwrap();
        assert_eq!((xrp(0x4000_0000_0000_0005).mantissa, xrp(0x4000_0000_0000_0005).negative), (5, false));
        assert_eq!((xrp(5).mantissa, xrp(5).negative), (5, true));
        let iou = |head: u64| amount(&[&head.to_be_bytes()[..], &[1; 20], &[2; 20]].concat()).unwrap();
        // 1: mantissa 10^15, exponent -15.
        let one = iou(0xD483_8D7E_A4C6_8000);
        assert_eq!((one.mantissa, one.exponent, one.negative), (1_000_000_000_000_000, -15, false));
        assert_eq!(iou(0x8000_0000_0000_0000), Amount::zero(HeldAsset::Iou { currency: [1; 20], issuer: [2; 20] }));
        let mut m = vec![0x60];
        m.extend_from_slice(&7u64.to_be_bytes());
        m.extend_from_slice(&[3; 24]);
        let m = amount(&m).unwrap();
        assert_eq!((m.asset, m.mantissa, m.negative), (HeldAsset::Mpt([3; 24]), 7, false));
        assert_eq!(amount(&[0; 9]), None);
        // By value: 0 < 1 < 10, and a negative below them all.
        let (zero, ten, minus) = (iou(0x8000_0000_0000_0000), Amount { exponent: -14, ..one }, one.negated());
        for (a, b) in [(&one, &zero), (&ten, &one), (&zero, &minus), (&one, &minus)] {
            assert!(more(a, b) && !more(b, a) && !more(a, a));
        }
        assert!(illegal(&xrp(5)) && illegal(&xrp(0x4000_0000_0000_0000 + 100_000_000_000_000_001)));
        assert!(!illegal(&xrp(0x4000_0000_0000_0000 + 100_000_000_000_000_000)));
    }
}
