//! Fast cold start: the peer state fetch (`peer_state_sync`) and the warm start's mirror build, quicker, with every
//! node still proven to the hash its parent names. Profiled on the build box on 2026-11-28 (peer cold start of mainnet
//! #108631940, 28.8M nodes in 933 s):
//!
//! - **ramp** (0 to ~3:40): 2 to 10 peers; addresses arrive slowly (8 known at 2:01) and most handshakes get 503;
//! - **bulk** (~3:40 to ~9:30): 12 peers, one request each per 1.5 s gap, every reply full at rippled's 8,192-node
//!   soft cap: ~60k nodes/s, ~7 requests/s;
//! - **tail** (~9:30 to 15:20): the frontier is deep and sparse, each position brings one or two nodes, and a request
//!   carries at most 512 positions: ~900 nodes a reply, ~7k nodes/s, for six minutes.
//!
//! Every request costs the peer's view of our IP one `feeModerateBurdenPeer` (250; rippled 3.4.1 PeerImp.cpp:1575),
//! decaying over 32 s (warning at 5,000, drop at 25,000: Resource/detail/Tuning.h). The live validator shares that IP,
//! so nothing here asks any one peer more often: the gap per peer is unchanged.
//!
//! | switch | default | `XRPL_FAST_COLD=1` | what |
//! |---|---|---|---|
//! | `XRPL_COLD_STATE_IDS` | 512 | 8192 | positions in one state request. Up to rippled's soft cap there is no extra charge (PeerImp.cpp:1539-1575), and the tail's replies fill again |
//! | `XRPL_COLD_MAX_PEERS` | 12 | 24 | peers the fetch keeps (`--max-peers` wins). Each is asked at the same rate as before |
//! | `XRPL_COLD_DIALS` | 4 | 12 | handshakes at once (most addresses answer 503 at once) |
//! | `XRPL_SHADOW_HYDRATE_THREADS` | 1 | 6 | threads decoding the mirror at the warm start |
//!
//! The peer address cache (`--peer-cache FILE` / `XRPL_PEER_CACHE`, [`crate::peer_cache`]) is separate: it needs a path.
//!
//! Measured the same way afterwards (build box, 2026-11-28, mainnet #108635232, observe twin, `XRPL_FAST_RESUME=1`
//! both times):
//!
//! | | before | `XRPL_FAST_COLD=1` + peer cache |
//! |---|---|---|
//! | state fetch | 933 s, 12 peers, tail ~6 min at ~7k nodes/s | 353 s, 24 peers (26 of 28 dials up), 3,376 of 3,570 replies full |
//! | store (leaves_to_rocks) | 193 s | 170 s |
//! | warm start to `[resume] OK` | 70 s | 41 s |
//! | mirror build | 283 s | 67 s (6 threads) |
//! | warm start to the tip | 566 s | 178 s |
//! | **cold start to the tip** | **~28.2 min** | **~11.7 min** |
//!
//! Requests per peer did not change (one out, 1.5 s apart), no peer closed a session, and the validator sharing the
//! IP kept its 125 peers and signed every ledger throughout.

use std::sync::OnceLock;

/// Positions in one state request at most: rippled's soft reply cap, past which it charges a second fee.
pub const STATE_IDS_MAX: usize = crate::peer_state::SOFT_MAX_REPLY_NODES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    pub state_ids: usize,
    pub max_peers: usize,
    pub dials: usize,
    pub hydrate_threads: usize,
}

fn flag(v: Option<String>) -> Option<bool> {
    v.map(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
}

fn number(v: Option<String>) -> Option<usize> {
    v.and_then(|s| s.trim().parse().ok())
}

impl Settings {
    pub fn from(get: impl Fn(&str) -> Option<String>) -> Settings {
        let fast = flag(get("XRPL_FAST_COLD")).unwrap_or(false);
        let pick = |name: &str, today: usize, quick: usize| number(get(name)).unwrap_or(if fast { quick } else { today });
        Settings {
            state_ids: pick("XRPL_COLD_STATE_IDS", crate::peer_state::MAX_IDS, STATE_IDS_MAX).clamp(1, STATE_IDS_MAX),
            max_peers: pick("XRPL_COLD_MAX_PEERS", 12, 24).clamp(1, 64),
            dials: pick("XRPL_COLD_DIALS", 4, 12).clamp(1, 16),
            hydrate_threads: pick("XRPL_SHADOW_HYDRATE_THREADS", 1, 6).clamp(1, 16),
        }
    }

    pub fn summary(&self) -> String {
        format!(
            "state ids {}, max peers {}, dials {}, hydrate threads {}",
            self.state_ids, self.max_peers, self.dials, self.hydrate_threads
        )
    }
}

/// This process's settings, read once.
pub fn settings() -> &'static Settings {
    static S: OnceLock<Settings> = OnceLock::new();
    S.get_or_init(|| Settings::from(|k| std::env::var(k).ok()))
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
        assert_eq!(with(&[]), Settings { state_ids: 512, max_peers: 12, dials: 4, hydrate_threads: 1 });
    }

    #[test]
    fn the_umbrella_and_its_overrides() {
        assert_eq!(with(&[("XRPL_FAST_COLD", "1")]), Settings { state_ids: 8192, max_peers: 24, dials: 12, hydrate_threads: 6 });
        let s = with(&[("XRPL_FAST_COLD", "1"), ("XRPL_COLD_MAX_PEERS", "16"), ("XRPL_SHADOW_HYDRATE_THREADS", "1")]);
        assert_eq!((s.max_peers, s.hydrate_threads, s.state_ids), (16, 1, 8192));
    }

    #[test]
    fn never_past_rippleds_soft_cap() {
        let s = with(&[("XRPL_COLD_STATE_IDS", "20000"), ("XRPL_COLD_MAX_PEERS", "999"), ("XRPL_COLD_DIALS", "0")]);
        assert_eq!((s.state_ids, s.max_peers, s.dials), (8192, 64, 1));
    }
}
