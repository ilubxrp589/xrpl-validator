//! Fast resume: a warm start after a gap (a peer cold start's ~300 ledgers, or a restart) reaches the network's tip
//! sooner, with no .39. Measured on .220 on 2026-11-28 (~/xrpl-ops/nox/catchup): start to `[resume] OK` 349 s, of
//! which 317 s walked 289 peer headers back one at a time; then the mirror loaded for 327 s, and only after that did
//! the catch-up run at speed; at the tip 913 s after start.
//!
//! Four changes, each with its own switch and all OFF by default (today's behaviour):
//!
//! | switch | what it does |
//! |---|---|
//! | `XRPL_RESUME_SKIPLIST=1` | the walk back from a quorum ledger reads that ledger's skip list (up to 256 earlier hashes, proven to its state root) instead of one header per ledger ([`crate::peer_ledgers::Chain`]) |
//! | `XRPL_EARLY_MIRROR=1` | the native shadow's mirror starts loading at the warm start, beside the resume checks, instead of at ws-sync's first ledger ([`crate::native_shadow::start_early`]) |
//! | `XRPL_RESUME_TRIES=N` | attempts at the resume's account-hash check (default 3): one slow peer no longer ends the start in exit 75 |
//! | `XRPL_PEER_PREFETCH=N` | ledgers fetched ahead of the one being applied, at most [`MAX_PREFETCH`] (default 0) |
//!
//! `XRPL_FAST_RESUME=1` turns all four on (skip list, early mirror, 10 tries, prefetch 3); a switch set on its own
//! wins over it.

use std::sync::OnceLock;

/// Ledgers fetched ahead at most: the peer fetch driver runs [`crate::peer_fetch::MAX_ACTIVE`] awaited jobs at once,
/// and one stays for the ledger being applied.
pub const MAX_PREFETCH: u32 = crate::peer_fetch::MAX_ACTIVE as u32 - 1;

/// The resume's account-hash attempts today.
pub const TRIES_DEFAULT: u32 = 3;
/// ... and with `XRPL_FAST_RESUME=1`.
pub const TRIES_FAST: u32 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub skip_list: bool,
    pub early_mirror: bool,
    pub resume_tries: u32,
    pub prefetch: u32,
}

fn flag(v: Option<String>) -> Option<bool> {
    v.map(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn number(v: Option<String>) -> Option<u32> {
    v.and_then(|s| s.trim().parse().ok())
}

impl Settings {
    /// From an environment lookup (`std::env::var` in the process; a map in tests).
    pub fn from(get: impl Fn(&str) -> Option<String>) -> Settings {
        let fast = flag(get("XRPL_FAST_RESUME")).unwrap_or(false);
        Settings {
            skip_list: flag(get("XRPL_RESUME_SKIPLIST")).unwrap_or(fast),
            early_mirror: flag(get("XRPL_EARLY_MIRROR")).unwrap_or(fast),
            resume_tries: number(get("XRPL_RESUME_TRIES")).unwrap_or(if fast { TRIES_FAST } else { TRIES_DEFAULT }).max(1),
            prefetch: number(get("XRPL_PEER_PREFETCH")).unwrap_or(if fast { MAX_PREFETCH } else { 0 }).min(MAX_PREFETCH),
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "skip list {}, early mirror {}, resume tries {}, prefetch {}",
            if self.skip_list { "ON" } else { "off" },
            if self.early_mirror { "ON" } else { "off" },
            self.resume_tries,
            self.prefetch
        )
    }
}

/// This process's settings, read once.
pub fn settings() -> &'static Settings {
    static S: OnceLock<Settings> = OnceLock::new();
    S.get_or_init(|| Settings::from(|k| std::env::var(k).ok()))
}

pub fn skip_list() -> bool {
    settings().skip_list
}

pub fn early_mirror() -> bool {
    settings().early_mirror
}

pub fn resume_tries() -> u32 {
    settings().resume_tries
}

pub fn prefetch() -> u32 {
    settings().prefetch
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn with(pairs: &[(&str, &str)]) -> Settings {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Settings::from(|k| m.get(k).cloned())
    }

    #[test]
    fn unset_is_todays_behaviour() {
        assert_eq!(with(&[]), Settings { skip_list: false, early_mirror: false, resume_tries: 3, prefetch: 0 });
    }

    #[test]
    fn the_umbrella_turns_all_four_on() {
        assert_eq!(with(&[("XRPL_FAST_RESUME", "1")]), Settings { skip_list: true, early_mirror: true, resume_tries: 10, prefetch: 3 });
    }

    #[test]
    fn a_switch_of_its_own_wins_over_the_umbrella() {
        let s = with(&[("XRPL_FAST_RESUME", "1"), ("XRPL_EARLY_MIRROR", "0"), ("XRPL_RESUME_TRIES", "5")]);
        assert_eq!(s, Settings { skip_list: true, early_mirror: false, resume_tries: 5, prefetch: 3 });
        let s = with(&[("XRPL_RESUME_SKIPLIST", "1")]);
        assert_eq!(s, Settings { skip_list: true, early_mirror: false, resume_tries: 3, prefetch: 0 });
    }

    #[test]
    fn prefetch_is_capped_and_tries_never_zero() {
        let s = with(&[("XRPL_PEER_PREFETCH", "50"), ("XRPL_RESUME_TRIES", "0")]);
        assert_eq!((s.prefetch, s.resume_tries), (MAX_PREFETCH, 1));
        assert_eq!(with(&[("XRPL_RESUME_TRIES", "x")]).resume_tries, 3, "an unreadable number is the default");
    }
}
