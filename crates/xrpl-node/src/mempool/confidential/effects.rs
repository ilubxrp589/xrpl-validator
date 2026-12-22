//! What a confidential transaction that xrpld applies with `tesSUCCESS` writes under the lattice rules: each type's
//! `doApply`, ported field by field, for the overlay of pending transactions (`ledger_overlay.rs`;
//! `docs/post-quantum/open-ledger-2026-12-15.md` §10). Everything here is public ledger data; the ciphertext arithmetic
//! (modulo q, coefficient by coefficient) is `xrpl_lattice::wire`'s, xrpld's `LatticeConfidential.cpp:292-348`.
//!
//! Citations are `file:line` in XRPLF's code for AlphaNet with the three branches of `c755b98` merged
//! (`T` is `src/libxrpl/tx/transactors/token`). A field xrpld's format marks `SoeDefault` is absent when it is zero
//! (`STObject::Proxy::assign`, `STObject.h:782-786`): `MPTAmount`, `ConfidentialBalanceVersion` and
//! `ConfidentialOutstandingAmount` (`ledger_entries.macro:384-438`). `ConfidentialAdds` is `SoeOptional`: a zero stays.
//!
//! Not written: `PreviousTxnID` and `PreviousTxnLgrSeq`. No prediction reads them.

use std::collections::BTreeMap;

use xrpl_lattice::wire;

use super::*;

/// An entry after a transaction: its key and its bytes, or None when it was deleted.
pub(crate) type Write = ([u8; 32], Option<Vec<u8>>);

const ISSUER_MIRROR_KEY: F = (7, 50);
const INITIAL_ISSUER_KEY: F = (7, 49);
const RECOVERY_KEY: F = (7, 48);
const COUPON_INDEX: F = (6, 247);
/// `lsfMPTCouponSchedule` (`LedgerFormats.h:210`).
const LSF_MPT_COUPON_SCHEDULE: u32 = 0x100;

/// A serialized object that can be changed: its top-level fields by code, which is their canonical order.
pub(crate) struct Entry(BTreeMap<F, Vec<u8>>);

fn header(f: F) -> Vec<u8> {
    match f {
        (t, n) if t < 16 && n < 16 => vec![t << 4 | n],
        (t, n) if t < 16 => vec![t << 4, n],
        (t, n) if n < 16 => vec![n, t],
        (t, n) => vec![0, t, n],
    }
}

/// A VL length prefix (`Serializer::encodeLengthLength`); no field here is longer than 918,744 bytes.
fn length(n: usize) -> Vec<u8> {
    let b = |x: usize| (x & 0xFF) as u8;
    if n <= 192 {
        return vec![b(n)];
    }
    if n <= 12_480 {
        let x = n - 193;
        return vec![b(193 + (x >> 8)), b(x)];
    }
    let x = n - 12_481;
    vec![b(241 + (x >> 16)), b(x >> 8), b(x)]
}

impl Entry {
    /// A new entry of `ty`, its Flags `flags`.
    pub(crate) fn new(ty: u16, flags: u32) -> Self {
        let mut e = Entry(BTreeMap::new());
        e.fixed((1, 1), &ty.to_be_bytes());
        e.u32(FLAGS, flags);
        e
    }
    pub(crate) fn read(b: &[u8]) -> Option<Self> {
        Some(Entry(fields(b)?.iter().map(|x| ((x.t, x.f), x.raw.to_vec())).collect()))
    }
    pub(crate) fn bytes(&self) -> Vec<u8> {
        self.0.values().flatten().copied().collect()
    }
    fn fixed(&mut self, f: F, v: &[u8]) {
        self.0.insert(f, [&header(f)[..], v].concat());
    }
    pub(crate) fn raw(&mut self, f: F, raw: Vec<u8>) {
        self.0.insert(f, raw);
    }
    pub(crate) fn vl(&mut self, f: F, v: &[u8]) {
        self.0.insert(f, [&header(f)[..], &length(v.len()), v].concat());
    }
    pub(crate) fn u32(&mut self, f: F, v: u32) {
        self.fixed(f, &v.to_be_bytes());
    }
    /// A `SoeDefault` UInt32: absent at 0.
    fn u32_default(&mut self, f: F, v: u32) {
        if v == 0 {
            self.remove(f);
        } else {
            self.u32(f, v);
        }
    }
    fn u64(&mut self, f: F, v: u64) {
        self.fixed(f, &v.to_be_bytes());
    }
    /// A `SoeDefault` UInt64: absent at 0.
    fn u64_default(&mut self, f: F, v: u64) {
        if v == 0 {
            self.remove(f);
        } else {
            self.u64(f, v);
        }
    }
    pub(crate) fn remove(&mut self, f: F) {
        self.0.remove(&f);
    }
    fn ct(&mut self, f: F, c: &wire::Ciphertext) {
        self.vl(f, &c.encode());
    }
}

/// `setMirrorsCurrent` (`ConfidentialTransfer.cpp:568-611`), under ConfidentialMPTKeyRotation.
fn mirrors_current(iss: &[Field<'_>], before: &[Field<'_>], m: &mut Entry) {
    if !amendment_on("ConfidentialMPTKeyRotation") {
        return;
    }
    if let (Some(epoch), Some(key)) = (u32_of(iss, ISSUER_KEY_EPOCH).filter(|e| *e != 0), val(iss, ISSUER_KEY)) {
        m.u32(ISSUER_MIRROR_EPOCH, epoch);
        m.vl(ISSUER_MIRROR_KEY, key);
    }
    if has(before, AUDITOR_BALANCE) {
        if let Some(epoch) = u32_of(iss, AUDITOR_KEY_EPOCH).filter(|e| *e != 0) {
            m.u32(AUDITOR_MIRROR_EPOCH, epoch);
        }
    }
}

/// `incrementConfidentialVersion` (`ConfidentialTransfer.h:75-84`): one more, 0 after 2^32 - 1.
fn next_version(before: &[Field<'_>], m: &mut Entry) {
    m.u32_default(VERSION, version(before).wrapping_add(1));
}

/// One more add: preclaim refused a counter at 23.
fn next_adds(before: &[Field<'_>], m: &mut Entry) {
    m.fixed(CONFIDENTIAL_ADDS, &[adds(before).wrapping_add(1)]);
}

/// The entries `top` writes, applied to `state`, when its prediction there is `tesSUCCESS`. Err: why they are not
/// known; every such case is one preclaim excludes, or a rule that is not ported.
pub(crate) fn effects(top: &[Field<'_>], tt: u16, account: &[u8; 20], state: State<'_>) -> Result<Vec<Write>, String> {
    let gone = || "an entry or a field its checks read is missing".to_string();
    let id = issuance_id(top).ok_or_else(gone)?;
    let iss_key = xrpl_ledger::ledger::keylet::mpt_issuance_key(&id);
    let iss_raw = read(state, &iss_key.0, LT_MPTOKEN_ISSUANCE).ok_or_else(gone)?;
    let iss = fields(&iss_raw).ok_or_else(gone)?;
    let token_key = |who: &[u8; 20]| xrpl_ledger::ledger::keylet::mptoken_key(&iss_key, who).0;
    let amount = u64_of(top, MPT_AMOUNT).unwrap_or(0);
    let public_amount = || {
        u32::try_from(amount)
            .map(|a| wire::trivial(&wire::amount_message(a)))
            .map_err(|_| "an amount above 2^32 - 1".to_string())
    };
    if tt == TT_ISSUANCE_SET {
        // `T/MPTokenIssuanceSet.cpp:562-647`: the key alone (the prediction covers no other change). Over a stored key
        // that is not a lattice key (`isIssuerKeyMigration`, `:32-43`) the auditor's and the rotation's fields go
        // (`:588-598`).
        let mut out = Entry::read(&iss_raw).ok_or_else(gone)?;
        if has(&iss, ISSUER_KEY) {
            for f in [AUDITOR_KEY, ISSUER_KEY_EPOCH, AUDITOR_KEY_EPOCH, INITIAL_ISSUER_KEY] {
                out.remove(f);
            }
        }
        out.vl(ISSUER_KEY, val(top, ISSUER_KEY).ok_or_else(gone)?);
        return Ok(vec![(iss_key.0, Some(out.bytes()))]);
    }
    let holder = if tt == TT_CLAWBACK { acct(top, HOLDER).ok_or_else(gone)? } else { *account };
    let m_raw = read(state, &token_key(&holder), LT_MPTOKEN).ok_or_else(gone)?;
    let m = fields(&m_raw).ok_or_else(gone)?;
    let mut out = Entry::read(&m_raw).ok_or_else(gone)?;
    let coa = u64_of(&iss, COA).unwrap_or(0);
    // Convert and ConvertBack change the units held, so they settle a coupon schedule first
    // (`couponSettleIfScheduled`, `CouponHelpers.cpp:81-98`): not ported; without one a left-over index goes.
    if matches!(tt, TT_CONVERT | TT_CONVERT_BACK) {
        if flags_of(&iss) & LSF_MPT_COUPON_SCHEDULE != 0 {
            return Err("the issuance has a coupon schedule, which is not ported".into());
        }
        out.remove(COUPON_INDEX);
    }
    let mut writes = Vec::new();
    match tt {
        // `T/ConfidentialMPTConvert.cpp:349-401`, `latticeApply` `:77-114`.
        TT_CONVERT => {
            if let Some(k) = val(top, HOLDER_KEY) {
                out.vl(HOLDER_KEY, k);
            }
            let held = u64_of(&m, MPT_AMOUNT).unwrap_or(0);
            out.u64_default(MPT_AMOUNT, held.checked_sub(amount).ok_or_else(gone)?);
            let mut issuance = Entry::read(&iss_raw).ok_or_else(gone)?;
            issuance.u64_default(COA, coa.checked_add(amount).ok_or_else(gone)?);
            let added = public_amount()?;
            if has(&m, INBOX) {
                let (Some(inbox), Some(mirror)) = (lt_ct(&m, INBOX), lt_ct(&m, MIRROR)) else { return Err(gone()) };
                out.ct(INBOX, &wire::add(&inbox, &added));
                out.ct(MIRROR, &wire::add(&mirror, &added));
                next_adds(&m, &mut out);
            } else {
                out.ct(SPENDING, &wire::zero_balance());
                out.ct(INBOX, &added);
                out.ct(MIRROR, &wire::add(&wire::zero_balance(), &added));
                out.u32_default(VERSION, 0);
                out.fixed(CONFIDENTIAL_ADDS, &[1]);
                mirrors_current(&iss, &m, &mut out);
            }
            writes.push((iss_key.0, Some(issuance.bytes())));
        }
        // `T/ConfidentialMPTMergeInbox.cpp:168-233`: a refresh replaces the spending and the mirror and starts the
        // counter again; a plain merge adds, and the counter already holds every add to the inbox.
        TT_MERGE_INBOX => {
            if has(top, ZK_PROOF) {
                let refresh = lt_encryption(top, &[HOLDER_AMOUNT, ISSUER_AMOUNT]).ok_or_else(gone)?;
                out.ct(SPENDING, &wire::part_of(&refresh, 0).ok_or_else(gone)?);
                out.ct(MIRROR, &wire::part_of(&refresh, 1).ok_or_else(gone)?);
                out.fixed(CONFIDENTIAL_ADDS, &[1]);
            } else {
                let (Some(spending), Some(inbox)) = (lt_ct(&m, SPENDING), lt_ct(&m, INBOX)) else { return Err(gone()) };
                out.ct(SPENDING, &wire::add(&spending, &inbox));
            }
            out.ct(INBOX, &wire::zero_transfer());
            next_version(&m, &mut out);
        }
        // `T/ConfidentialMPTConvertBack.cpp:316-386`.
        TT_CONVERT_BACK => {
            let held = u64_of(&m, MPT_AMOUNT).unwrap_or(0);
            out.u64_default(MPT_AMOUNT, held.checked_add(amount).ok_or_else(gone)?);
            let mut issuance = Entry::read(&iss_raw).ok_or_else(gone)?;
            issuance.u64_default(COA, coa.checked_sub(amount).ok_or_else(gone)?);
            let (Some(spending), Some(mirror)) = (lt_ct(&m, SPENDING), lt_ct(&m, MIRROR)) else { return Err(gone()) };
            let removed = public_amount()?;
            out.ct(SPENDING, &wire::subtract(&spending, &removed));
            out.ct(MIRROR, &wire::subtract(&mirror, &removed));
            next_adds(&m, &mut out);
            next_version(&m, &mut out);
            writes.push((iss_key.0, Some(issuance.bytes())));
        }
        // `T/ConfidentialMPTSend.cpp:397-475`: the sender's part encrypts -m, so it is added; only the sender's version
        // moves. No credential expired (that is `tecEXPIRED`, `:420-422`), so none is deleted.
        TT_SEND => {
            let dest = acct(top, DESTINATION).ok_or_else(gone)?;
            let d_raw = read(state, &token_key(&dest), LT_MPTOKEN).ok_or_else(gone)?;
            let d = fields(&d_raw).ok_or_else(gone)?;
            let send = lt_encryption(top, &[SENDER_AMOUNT, DESTINATION_AMOUNT, ISSUER_AMOUNT]).ok_or_else(gone)?;
            let part = |n: usize| wire::part_of(&send, n).ok_or_else(gone);
            let (Some(spending), Some(mirror), Some(inbox), Some(dest_mirror)) =
                (lt_ct(&m, SPENDING), lt_ct(&m, MIRROR), lt_ct(&d, INBOX), lt_ct(&d, MIRROR))
            else {
                return Err(gone());
            };
            let issuer_part = part(2)?;
            out.ct(SPENDING, &wire::add(&spending, &part(0)?));
            out.ct(MIRROR, &wire::subtract(&mirror, &issuer_part));
            next_adds(&m, &mut out);
            next_version(&m, &mut out);
            let mut to = Entry::read(&d_raw).ok_or_else(gone)?;
            to.ct(INBOX, &wire::add(&inbox, &part(1)?));
            to.ct(MIRROR, &wire::add(&dest_mirror, &issuer_part));
            next_adds(&d, &mut to);
            writes.push((token_key(&dest), Some(to.bytes())));
        }
        // `T/ConfidentialMPTClawback.cpp:195-238`: everything the holder has; the counter is 0, and stays present.
        TT_CLAWBACK => {
            out.ct(SPENDING, &wire::zero_balance());
            out.ct(INBOX, &wire::zero_transfer());
            out.ct(MIRROR, &wire::zero_balance());
            out.fixed(CONFIDENTIAL_ADDS, &[0]);
            next_version(&m, &mut out);
            mirrors_current(&iss, &m, &mut out);
            let mut issuance = Entry::read(&iss_raw).ok_or_else(gone)?;
            issuance.u64_default(COA, coa.checked_sub(amount).ok_or_else(gone)?);
            let oa = u64_of(&iss, OUTSTANDING).ok_or_else(gone)?;
            issuance.u64(OUTSTANDING, oa.checked_sub(amount).ok_or_else(gone)?);
            writes.push((iss_key.0, Some(issuance.bytes())));
        }
        // `T/ConfidentialMPTMigrate.cpp:136-172`: a refresh's write with a new key; the EC path's fields go.
        TT_MIGRATE => {
            let moved = lt_encryption(top, &[HOLDER_AMOUNT, ISSUER_AMOUNT]).ok_or_else(gone)?;
            out.vl(HOLDER_KEY, val(top, HOLDER_KEY).ok_or_else(gone)?);
            out.ct(SPENDING, &wire::part_of(&moved, 0).ok_or_else(gone)?);
            out.ct(MIRROR, &wire::part_of(&moved, 1).ok_or_else(gone)?);
            out.ct(INBOX, &wire::zero_transfer());
            out.fixed(CONFIDENTIAL_ADDS, &[1]);
            next_version(&m, &mut out);
            for f in [AUDITOR_BALANCE, ISSUER_MIRROR_EPOCH, AUDITOR_MIRROR_EPOCH, ISSUER_MIRROR_KEY, RECOVERY_KEY] {
                out.remove(f);
            }
        }
        _ => return Err("its type's effects are not ported".into()),
    }
    writes.push((token_key(&holder), Some(out.bytes())));
    Ok(writes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_entry_reads_back_as_it_was_written() {
        let mut e = Entry::new(LT_MPTOKEN, 0);
        for n in [0usize, 192, 193, 12_480, 12_481, 70_000] {
            e.vl(HOLDER_KEY, &vec![7; n]);
            e.fixed(CONFIDENTIAL_ADDS, &[3]);
            let b = e.bytes();
            let f = fields(&b).expect("reads");
            assert_eq!(len(&f, HOLDER_KEY), n, "a VL of {n} bytes");
            assert_eq!(adds(&f), 3, "a field code above 15 under a type code above 15");
            assert_eq!(Entry::read(&b).expect("reads").bytes(), b);
        }
        e.u64_default(MPT_AMOUNT, 0);
        e.u32_default(VERSION, 0);
        let b = e.bytes();
        assert!(!has(&fields(&b).unwrap(), MPT_AMOUNT) && !has(&fields(&b).unwrap(), VERSION), "a default is absent");
    }

    #[test]
    fn the_version_wraps_to_an_absent_field() {
        let mut e = Entry::new(LT_MPTOKEN, 0);
        e.u32(VERSION, u32::MAX);
        let b = e.bytes();
        let mut out = Entry::read(&b).unwrap();
        next_version(&fields(&b).unwrap(), &mut out);
        assert!(!has(&fields(&out.bytes()).unwrap(), VERSION));
    }
}
