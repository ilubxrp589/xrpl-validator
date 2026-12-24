//! What xrpld checks of a pool of ranges or of bins after a transaction (`ValidAMM::finalizeClActiveLiquidity`,
//! `finalizeBinnedConsistency`). A swap of xrpld's that ends on the boundary it has just crossed fails the first: its liquidity no longer is
//! what the ranges there add up to. Ours makes the same swap, so it has to be refused here too.

use std::collections::{BTreeMap, BTreeSet};

use super::curves::{marked, signed, tick_key, BINS, RANGES};
use super::*;
use crate::tx::st_number::number_field;

/// Where a pool's price is, and the liquidity there.
type State = (i32, u64);

#[derive(Default)]
pub(crate) struct Touched {
    pools: BTreeMap<[u8; 32], (Option<State>, Option<State>)>,
    /// What a tick adds, before and after.
    ticks: BTreeMap<[u8; 32], BTreeMap<i32, (i64, i64)>>,
    last: Option<(Hash256, Value)>,
    /// The ticks that are new.
    new: Vec<(Hash256, i32)>,
    /// What a unit of liquidity has earned in all, before and after, of each side of a pool.
    earned: Vec<(Number, Number)>,
}

fn long(v: &Value, f: &str) -> u64 {
    v[f].as_str().and_then(|s| u64::from_str_radix(s, 16).ok()).unwrap_or(0)
}

fn net(tick: &Value) -> i64 {
    long(tick, "LiquidityNet") as i64
}

fn state(pool: &Value) -> Option<State> {
    (u32_of(pool, "CurveType") == Some(RANGES)).then(|| (signed(pool, "CurrentTick").unwrap_or(0), long(pool, "ActiveLiquidity")))
}

impl Touched {
    pub(crate) fn visit(&mut self, key: &Hash256, before: Option<&Value>, after: Option<&Value>, gone: bool) {
        let Some(any) = after.or(before) else { return };
        match any["LedgerEntryType"].as_str() {
            Some("AMMTick") => {
                let Some((pool, tick)) = hash(any, "AMMID").zip(signed(any, "TickIndex")) else { return };
                let now = if gone { 0 } else { after.map_or(0, net) };
                self.ticks.entry(pool.0).or_default().insert(tick, (before.map_or(0, net), now));
                if before.is_none() && !gone {
                    self.new.push((pool, tick));
                }
            }
            Some("AMM") if !gone => {
                if let Some(pool) = after {
                    self.last = Some((*key, pool.clone()));
                }
                if let (Some(was), Some(now)) = (before, after) {
                    let both = ["FeeGrowthGlobal0", "FeeGrowthGlobal1"].into_iter().filter(|f| has(was, f) && has(now, f));
                    self.earned.extend(both.map(|f| (number_field(was, f), number_field(now, f))));
                }
                let states = (before.and_then(state), after.and_then(state));
                if states != (None, None) {
                    self.pools.insert(key.0, states);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn fault(&self, read: &dyn Fn(&Hash256) -> Option<Value>) -> Option<String> {
        if self.earned.iter().any(|(was, now)| now < was) {
            return Some("what an AMM's liquidity has earned fell".into());
        }
        if let Some((_, tick)) = self.new.iter().find(|(pool, tick)| marked(read, pool, *tick, *tick).is_empty()) {
            return Some(format!("AMM tick {tick} is not in the map of ticks"));
        }
        let ranges = self.pools.iter().find_map(|(key, (was, now))| self.ranges(&Hash256(*key), *was, (*now)?, read));
        ranges.or_else(|| self.bins(read).err())
    }

    /// The liquidity in use changed by what the ticks between the two prices add, and by what changed at those below.
    fn ranges(&self, pool: &Hash256, was: Option<State>, now: State, read: &dyn Fn(&Hash256) -> Option<Value>) -> Option<String> {
        let was = was.unwrap_or((now.0, 0));
        let none = BTreeMap::new();
        let touched = self.ticks.get(&pool.0).unwrap_or(&none);
        let mut due: i128 = touched.range(..=now.0).map(|(_, (b, a))| i128::from(*a) - i128::from(*b)).sum();
        let (low, high) = (now.0.min(was.0), now.0.max(was.0));
        if low != high {
            let mut between: BTreeSet<i32> = touched.range(low + 1..=high).map(|(t, _)| *t).collect();
            between.extend(marked(read, pool, low + 1, high));
            let at = |t: &i32| match touched.get(t) {
                Some((before, _)) => *before,
                None => read(&tick_key(pool, *t)).map_or(0, |e| net(&e)),
            };
            let crossed: i128 = between.iter().map(|t| i128::from(at(t))).sum();
            due += if now.0 > was.0 { crossed } else { -crossed };
        }
        (i128::from(now.1) - i128::from(was.1) != due)
            .then(|| format!("AMM CL active liquidity {} at tick {} is not the in-range positions' sum, from {} at tick {}", now.1, now.0, was.1, was.0))
    }

    /// Of the pool seen last: its bins hold what it holds, and the one its price is in has shares, if any has.
    fn bins(&self, read: &dyn Fn(&Hash256) -> Option<Value>) -> Result<(), String> {
        let Some((key, pool)) = self.last.as_ref().filter(|(_, p)| u32_of(p, "CurveType") == Some(BINS)) else { return Ok(()) };
        let Some(id) = account(pool, "Account") else { return Ok(()) };
        let bad = |_| "a bin's sum cannot be counted".to_string();
        let active = signed(pool, "ActiveBinID").unwrap_or(0);
        let (mut sums, mut seen, mut empty, mut drift) = ([ZERO; 2], false, false, false);
        let root = keylet::owner_dir_key(&id);
        let mut page = 0;
        loop {
            let Some(dir) = read(&if page == 0 { root } else { keylet::dir_page_key(&root, page) }) else { break };
            for k in dir["Indexes"].as_array().into_iter().flatten().filter_map(|i| hash(&json!({ "k": i }), "k")) {
                let Some(bin) = read(&k).filter(|e| e["LedgerEntryType"] == "AMMBin" && hash(e, "AMMID") == Some(*key)) else { continue };
                for (n, fields) in [["Reserve0", "TokensOwed0"], ["Reserve1", "TokensOwed1"]].iter().enumerate() {
                    for f in fields {
                        sums[n] = NEAR.add(sums[n], amount(&bin, f).map_or(ZERO, |a| a.number())).map_err(bad)?;
                    }
                }
                let shares = dec_field(&bin, "OutstandingAmount");
                if signed(&bin, "BinID") == Some(active) {
                    seen = true;
                    empty = shares == 0;
                }
                let token = hex::decode(bin["MPTokenIssuanceID"].as_str().unwrap_or("")).ok().and_then(|b| <[u8; 24]>::try_from(b).ok());
                let issued = token.and_then(|t| read(&keylet::mpt_issuance_key(&t)));
                drift |= issued.is_some_and(|i| dec_field(&i, "OutstandingAmount") != shares);
            }
            page = dir["IndexNext"].as_u64().or_else(|| u64::from_str_radix(dir["IndexNext"].as_str()?, 16).ok()).unwrap_or(0);
            if page == 0 {
                break;
            }
        }
        for (sum, f) in sums.iter().zip(["Asset", "Asset2"]) {
            let has = crate::tx::mpt::parse_asset(&pool[f]).map_or(ZERO, |a| holds(read, &id, &a));
            if !near(*sum, has).map_err(bad)? {
                return Err(format!("Binned AMM reserves don't sum to trustlines ({f})"));
            }
        }
        let any = sums.iter().any(|s| *s > ZERO);
        match () {
            _ if any && !seen => Err(format!("Binned AMM has reserves but activeBinID {active} does not reference an existing bin")),
            _ if any && empty => Err(format!("Binned AMM activeBinID {active} references an empty bin while other bins hold shares")),
            _ if drift => Err("Binned AMM bin sfOutstandingAmount drifted from MPT issuance sfOutstandingAmount".into()),
            _ => Ok(()),
        }
    }
}

/// The pool's own balance.
fn holds(read: &dyn Fn(&Hash256) -> Option<Value>, id: &[u8; 20], asset: &HeldAsset) -> Number {
    match asset {
        HeldAsset::Xrp => read(&keylet::account_root_key(id)).and_then(|r| amount(&r, "Balance")).map_or(ZERO, |a| a.number()),
        HeldAsset::Iou { currency, issuer } => {
            let on = read(&keylet::ripple_state_key(id, issuer, currency)).and_then(|l| amount(&l, "Balance")).map_or(ZERO, |a| a.number());
            if id > issuer { on.negated() } else { on }
        }
        HeldAsset::Mpt(token) => {
            let held = read(&keylet::mptoken_key(&keylet::mpt_issuance_key(token), id));
            held.map_or(ZERO, |t| Number::from_parts(false, u128::from(dec_field(&t, "MPTAmount")), 0, Rounding::ToNearest).unwrap_or(ZERO))
        }
    }
}

/// Within a millionth.
fn near(a: Number, b: Number) -> Said<bool> {
    if a == b {
        return Ok(true);
    }
    let (low, high) = (least(a, b), most(a, b));
    let off = NEAR.sub(high, low)?;
    let small = |e| Number::new(1, e, Rounding::ToNearest).map_err(|_| TxResult::TefException);
    if high.is_zero() { Ok(off <= small(-9)?) } else { Ok(NEAR.div(off, high)? < small(-6)?) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::invariants::testkit::state_with;

    const POOL: Hash256 = Hash256([7; 32]);

    fn pool(earned: &str) -> Value {
        json!({"LedgerEntryType": "AMM", "CurveType": 1, "CurrentTick": 0, "ActiveLiquidity": "0", "FeeGrowthGlobal0": earned})
    }

    #[test]
    fn what_liquidity_earned_never_falls() {
        let said = |was: &str, now: &str| {
            let mut t = Touched::default();
            t.visit(&POOL, Some(&pool(was)), Some(&pool(now)), false);
            t.fault(&|_| None)
        };
        assert_eq!(said("1.5", "1.5"), None);
        assert_eq!(said("1.5", "2"), None);
        assert!(said("1.5", "1.4").is_some_and(|w| w.contains("earned fell")));
    }

    #[test]
    fn a_new_tick_is_in_the_map() {
        let st = state_with(&[]);
        let mut sb = Sandbox::new(&st);
        let tick = json!({"LedgerEntryType": "AMMTick", "AMMID": hex::encode_upper(POOL.0), "TickIndex": 60, "LiquidityNet": "5"});
        let said = |sb: &Sandbox, was: Option<&Value>, gone: bool| {
            let mut t = Touched::default();
            t.visit(&tick_key(&POOL, 60), was, Some(&tick), gone);
            t.fault(&|k| json_at(sb, k))
        };
        assert!(said(&sb, None, false).is_some_and(|w| w.contains("map of ticks")));
        assert_eq!(said(&sb, Some(&tick), false), None);
        assert_eq!(said(&sb, Some(&tick), true), None);
        super::super::curves::mark(&mut sb, &POOL, 60, true);
        assert_eq!(said(&sb, None, false), None);
    }
}
