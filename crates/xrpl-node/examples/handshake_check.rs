//! One outbound peer handshake with a new node identity, then the messages that follow, for a drill against xrpld
//! (2026-12-09: the codec switch to the SDK's 0.9 core, whose secp256k1 functions the engine's handshake now calls
//! directly; the post-quantum lab's `privnet/mainline-codec-drill-2026-12-09.md`).
//!
//! xrpld checks the engine's session signature before it answers `101 Switching Protocols` and the engine checks
//! xrpld's (`peer::handshake`), so a handshake that completes, followed by xrpld's own messages, means each side
//! verified the other's signature. Writes one JSON object.
//!
//!     cargo run -p xrpl-node --example handshake_check -- 127.0.0.1:51235 <network_id> [seconds]
use std::time::Duration;

use bytes::BytesMut;
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::time::timeout;
use tokio_util::codec::Decoder;
use xrpl_node::peer::codec::MessageCodec;
use xrpl_node::peer::handshake;
use xrpl_node::peer::identity::NodeIdentity;

#[tokio::main]
async fn main() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let args: Vec<String> = std::env::args().collect();
    let addr = args.get(1).cloned().unwrap_or_else(|| "127.0.0.1:51235".into());
    let network_id: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
    let secs: u64 = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(10);
    let identity = NodeIdentity::generate().expect("a node identity");
    let key = identity.public_key_hex();
    let hs = match timeout(Duration::from_secs(15), handshake::outbound_handshake(&addr, &identity, network_id)).await {
        Ok(Ok(hs)) => hs,
        Ok(Err(e)) => {
            println!("{}", json!({"peer": addr, "node_public_key": key, "handshake": format!("refused: {e}")}));
            std::process::exit(1);
        }
        Err(_) => {
            println!("{}", json!({"peer": addr, "node_public_key": key, "handshake": "timed out"}));
            std::process::exit(1);
        }
    };
    let mut stream = hs.stream;
    let mut buf = BytesMut::from(&hs.remaining_bytes[..]);
    let mut codec = MessageCodec;
    let mut messages: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();
    let start = std::time::Instant::now();
    while start.elapsed() < Duration::from_secs(secs) {
        loop {
            match codec.decode(&mut buf) {
                Ok(Some(m)) => messages.push(m.name().to_string()),
                Ok(None) => break,
                Err(e) => {
                    errors.push(e.to_string());
                    break;
                }
            }
        }
        let mut chunk = vec![0u8; 65536];
        match timeout(Duration::from_secs(2), stream.read(&mut chunk)).await {
            Ok(Ok(0)) => {
                errors.push("the peer closed the connection".into());
                break;
            }
            Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
            Ok(Err(e)) => {
                errors.push(format!("read: {e}"));
                break;
            }
            Err(_) => {}
        }
    }
    let mut kinds: Vec<(String, usize)> = Vec::new();
    for m in &messages {
        match kinds.iter_mut().find(|(k, _)| k == m) {
            Some((_, n)) => *n += 1,
            None => kinds.push((m.clone(), 1)),
        }
    }
    println!(
        "{}",
        json!({"peer": addr, "node_public_key": key, "handshake": "accepted", "messages": messages.len(),
               "kinds": kinds, "errors": errors, "seconds": secs})
    );
}
