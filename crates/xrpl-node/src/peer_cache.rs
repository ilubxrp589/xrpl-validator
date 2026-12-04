//! Peer addresses that answered last time, dialled first next time (`--peer-cache FILE` for `peer_state_sync`,
//! `XRPL_PEER_CACHE` for live_viewer). A cold start's first minutes went to learning addresses: two bootstrap peers,
//! then whatever their TMEndpoints named, most of them full (HTTP 503). A cache trusts nothing: an address is only
//! somewhere to dial, every node and header a peer sends is still proven, and a dead address just fails its dial.
//!
//! The file is one `host:port` per line; `#` starts a comment. Unreadable lines are skipped.

use std::path::Path;

/// Addresses kept at most.
pub const MAX: usize = 200;

/// A `host:port` worth dialling: a host with no whitespace or `/`, and a port 1-65535.
fn valid(a: &str) -> bool {
    let Some((host, port)) = a.rsplit_once(':') else { return false };
    !host.is_empty()
        && host.len() <= 253
        && !host.chars().any(|c| c.is_whitespace() || c == '/' || c == '@')
        && port.parse::<u16>().is_ok_and(|p| p > 0)
}

/// The addresses in a cache file's text, in order, each once, at most [`MAX`].
pub fn parse(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for line in text.lines() {
        let a = line.split('#').next().unwrap_or("").trim();
        if valid(a) && !out.iter().any(|o| o == a) {
            out.push(a.to_string());
            if out.len() == MAX {
                break;
            }
        }
    }
    out
}

/// The cache at `path`; empty when there is none.
pub fn read(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path).map(|t| parse(&t)).unwrap_or_default()
}

/// Write `addrs` (the valid ones, at most [`MAX`]) to `path`, replacing it whole (written beside it, then renamed).
pub fn write(path: &Path, addrs: &[String]) -> std::io::Result<usize> {
    let keep = parse(&addrs.join("\n"));
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, keep.iter().map(|a| format!("{a}\n")).collect::<String>())?;
    std::fs::rename(&tmp, path)?;
    Ok(keep.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_addresses_each_once_in_order() {
        let t = "# peers\n1.2.3.4:51235\n\n  s1.ripple.com:51235  # bootstrap\n1.2.3.4:51235\nno-port\nbad host:1\nx:0\nx:70000\n[::1]:2459\nh/p:1\n";
        assert_eq!(parse(t), vec!["1.2.3.4:51235", "s1.ripple.com:51235", "[::1]:2459"]);
    }

    #[test]
    fn at_most_max_and_a_round_trip() {
        let many: Vec<String> = (0..300).map(|i| format!("198.51.{}.{}:51235", i / 250, i % 250)).collect();
        assert_eq!(parse(&many.join("\n")).len(), MAX);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("peers.cache");
        assert!(read(&p).is_empty(), "no file, no addresses");
        assert_eq!(write(&p, &many[..3]).unwrap(), 3);
        assert_eq!(read(&p), many[..3].to_vec());
    }
}
