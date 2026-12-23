//! What a ledger refuses for what is in it (`preclaim`, where it answers `tem`, `tef`, `ter` or `tel` and takes no fee), for
//! the types the main network has. A transaction refused so never gets into a ledger, so the transactors the engine applies
//! ledgers with do not all say it. As in XRPLF's code of AlphaNet's build, `src/libxrpl/tx/transactors/*`.

use serde_json::{Map, Value};
use xrpl_ledger::ledger::keylet;
use xrpl_ledger::tx::mpt::HeldAsset;

use super::super::amount::{amount, asset, issuer};
use super::super::own_rules::pool_key;
use super::super::sign::State;
use super::super::stobject::{fields, get, Field};
use super::result::{told, Told};
use super::{number, off};

const PARTIAL: i64 = 0x0002_0000;

struct L<'a> {
    tx: &'a Map<String, Value>,
    top: &'a [Field<'a>],
    state: State<'a>,
    me: [u8; 20],
}

impl L<'_> {
    fn n(&self, f: &str) -> Option<i64> {
        number(self.tx, f)
    }
    fn raw(&self, f: &str) -> Option<&[u8]> {
        let d = crate::numbering::alphanet().field(f)?;
        get(self.top, u8::try_from(d.type_code).ok()?, u8::try_from(d.field_code).ok()?).map(|x| x.value)
    }
    fn id(&self, f: &str) -> Option<[u8; 20]> {
        self.raw(f)?.try_into().ok()
    }
    fn asset(&self, f: &str) -> Option<HeldAsset> {
        amount(self.raw(f)?).map(|a| a.asset)
    }
    fn entry(&self, key: &[u8; 32]) -> Option<Value> {
        crate::numbering::decode(&crate::numbering::active(), &(self.state)(key)?).ok()
    }
    fn root(&self, id: &[u8; 20]) -> Option<Value> {
        self.entry(&keylet::account_root_key(id).0)
    }
    /// The main network's rules take the fee for it, with one of these codes or any (none named).
    fn fee_taken(&self, codes: &[&str]) -> bool {
        matches!(told(self.top, self.state), Some(Told::Code(c)) if c.starts_with("tec") && (codes.is_empty() || codes.contains(&c.as_str())))
    }
}

fn flags(e: &Value) -> i64 {
    e["Flags"].as_i64().unwrap_or(0)
}

/// `OracleSet::preclaim`, past the times: the prices, and who gives them.
fn oracle(l: &L<'_>) -> Option<&'static str> {
    const BAD: Option<&str> = Some("temMALFORMED");
    if l.fee_taken(&["tecINVALID_UPDATE_TIME"]) {
        return None;
    }
    let old = l.entry(&keylet::oracle_key(&l.me, u32::try_from(l.n("OracleDocumentID")?).ok()?).0);
    let mut seen = Vec::new();
    for p in l.tx.get("PriceDataSeries")?.as_array()? {
        let p = p.get("PriceData")?;
        let pair = (p.get("BaseAsset")?, p.get("QuoteAsset")?);
        let priced = p.get("AssetPrice").is_some();
        if pair.0 == pair.1 || seen.contains(&pair) || p["Scale"].as_i64() > Some(20) || (!priced && old.is_none()) {
            return BAD;
        }
        seen.push(pair);
    }
    let same = |f: &str| match (&old, l.tx.get(f)) {
        (Some(old), Some(now)) => old.get(f) == Some(now),
        (Some(_), None) => true,
        (None, given) => given.is_some(),
    };
    if same("Provider") && same("AssetClass") { None } else { BAD }
}

/// What refuses the transaction, and nothing before it that takes the fee.
fn why(kind: &str, l: &L<'_>) -> Option<&'static str> {
    let fl = l.n("Flags").unwrap_or(0);
    match kind {
        "TrustSet" => {
            const ALLOW: i64 = 0x0001_0000;
            const ALLOWS_FIRST: i64 = 0x0004_0000;
            let me = l.root(&l.me)?;
            if fl & ALLOW != 0 && flags(&me) & ALLOWS_FIRST == 0 {
                return Some("tefNO_AUTH_REQUIRED");
            }
            (issuer(&l.asset("LimitAmount")?) == Some(l.me)).then_some("temDST_IS_SRC")
        }
        "AMMDeposit" | "AMMWithdraw" | "AMMVote" | "AMMBid" | "AMMDelete" | "AMMClawback" => {
            let (a, b) = (asset(l.raw("Asset")?)?, asset(l.raw("Asset2")?)?);
            let curve = u8::try_from(l.n("CurveType").unwrap_or(0)).ok()?;
            if kind == "AMMClawback" && l.root(&l.id("Holder")?).is_none() {
                return Some("terNO_ACCOUNT");
            }
            (l.state)(&pool_key(&a, &b, curve)).is_none().then_some("terNO_AMM")
        }
        "Clawback" => {
            let of = match l.asset("Amount")? {
                HeldAsset::Iou { issuer, .. } => issuer,
                _ => l.id("Holder")?,
            };
            l.root(&of).is_none().then_some("terNO_ACCOUNT")
        }
        "OfferCancel" | "OfferCreate" => {
            let turn = l.root(&l.me)?["Sequence"].as_i64()?;
            (turn <= l.n("OfferSequence")? && !l.fee_taken(&["tecFROZEN", "tecUNFUNDED_OFFER"])).then_some("temBAD_SEQUENCE")
        }
        "Payment" => {
            let to = l.root(&l.id("Destination")?);
            if to.is_none() && fl & PARTIAL != 0 && l.asset("Amount")? == HeldAsset::Xrp {
                return Some("telNO_DST_PARTIAL");
            }
            let paths = l.tx.get("Paths")?.as_array()?;
            let too_many = paths.len() > 6 || paths.iter().any(|p| p.as_array().is_some_and(|p| p.len() > 8));
            (too_many && !l.fee_taken(&["tecNO_DST", "tecNO_DST_INSUF_XRP", "tecDST_TAG_NEEDED"])).then_some("telBAD_PATH_COUNT")
        }
        "CheckCash" => {
            let check = (l.state)(&l.raw("CheckID")?.try_into().ok()?)?;
            // SendMax.
            let most = fields(&check).and_then(|f| amount(get(&f, 6, 9)?.value))?.asset;
            let cashed = l.asset("Amount").or_else(|| l.asset("DeliverMin"))?;
            let before = ["tecNO_ENTRY", "tecNO_PERMISSION", "tecDST_TAG_NEEDED", "tecEXPIRED"];
            (cashed != most && !l.fee_taken(&before)).then_some("temMALFORMED")
        }
        "OracleSet" => oracle(l),
        "EscrowFinish" if !off("SmartEscrow") => {
            let escrow = l.entry(&keylet::escrow_key(&l.id("Owner")?, u32::try_from(l.n("OfferSequence")?).ok()?).0)?;
            match (escrow.get("Bytecode").is_some(), l.n("Gas").is_some()) {
                (true, false) => Some("tefBYTECODE_NOT_INCLUDED"),
                (false, true) => Some("tefNO_BYTECODE"),
                _ => None,
            }
        }
        // The rest as the main network's rules say it.
        "AMMCreate" => match told(l.top, l.state)? {
            Told::Code(c) if c == "terNO_RIPPLE" => Some("terNO_RIPPLE"),
            _ => None,
        },
        _ => None,
    }
}

/// The code that refuses it, for what the ledger holds.
pub(super) fn refusal(kind: &str, tx: &Map<String, Value>, top: &[Field<'_>], state: State<'_>) -> Option<&'static str> {
    let me = get(top, 8, 1).and_then(|f| f.value.try_into().ok())?;
    why(kind, &L { tx, top, state, me })
}
