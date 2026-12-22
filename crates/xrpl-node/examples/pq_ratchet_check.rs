//! Listen-only check of the post-quantum peer link (`xrpl_node::peer::ratchet`) against an xrpld that offers it.
//! `pq_ratchet_check <host:port> <network id> <seconds> [ratchet every N seconds, at least 30]`
//! Connects with a fresh node identity, offers `pqratchet`, answers pings, and prints one JSON line: whether the peer
//! accepted, the messages read by type, and the ratchets finished. It sends nothing else.
use futures::{SinkExt, StreamExt};
use serde_json::json;
use std::{collections::BTreeMap, time::{Duration, Instant}};
use tokio_util::codec::Framed;
use xrpl_node::peer::{handshake, identity::NodeIdentity, message::PeerMessage, protocol, ratchet::SealedCodec};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let a: Vec<String> = std::env::args().skip(1).collect();
    let (peer, net, secs): (&str, u32, u64) = (&a[0], a[1].parse()?, a[2].parse()?);
    let every = a.get(3).map(|s| s.parse()).transpose()?.map(Duration::from_secs);
    handshake::set_crawl_private(true);
    if net == 24100 {
        // AlphaNet: its rules, and the amendments under which its hubs' node identities count.
        xrpl_node::pq::force_profile(Some(xrpl_node::pq::Profile::AlphaNet));
        xrpl_node::pq::force_quantum(Some(true));
        xrpl_node::pq::force_quantum_falcon(Some(true));
    }
    let hs = handshake::outbound_handshake_sealed(peer, &NodeIdentity::generate()?, net).await?;
    let tls = format!("{} {}", hs.stream.ssl().version_str(), hs.stream.ssl().current_cipher().map_or("?", |c| c.name()));
    let Some(mut r) = hs.ratchet else {
        println!("{}", json!({"accepted": false, "tls": tls}));
        return Ok(());
    };
    let tick = every.unwrap_or(Duration::from_secs(60)).min(Duration::from_secs(60));
    if let Some(e) = every {
        r.set_interval(e);
    }
    let mut f = Framed::new(hs.stream, SealedCodec::new(r));
    f.read_buffer_mut().extend_from_slice(&hs.remaining_bytes);
    let start = Instant::now();
    let end = tokio::time::Instant::now() + Duration::from_secs(secs);
    let mut timer = tokio::time::interval(tick);
    let mut counts: BTreeMap<&'static str, u64> = BTreeMap::new();
    let mut epochs = vec![];
    let mut ended = "time up".to_string();
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(end) => break,
            _ = timer.tick() => if let Err(e) = f.codec_mut().on_timer(Instant::now()) { ended = e.to_string(); break },
            m = f.next() => match m {
                Some(Ok(Some(PeerMessage::Ping(p)))) if p.r#type == protocol::tm_ping::PingType::PtPing as i32 => {
                    *counts.entry("ping").or_default() += 1;
                    f.send(PeerMessage::Ping(protocol::TmPing { r#type: protocol::tm_ping::PingType::PtPong as i32, ..p })).await?;
                }
                Some(Ok(Some(m))) => *counts.entry(m.name()).or_default() += 1,
                Some(Ok(None)) => epochs.push(json!([f.codec().ratchet().epoch(), start.elapsed().as_secs()])),
                Some(Err(e)) => { ended = e.to_string(); break }
                None => { ended = "the peer closed the link".into(); break }
            }
        }
        let out = f.codec_mut().take_outgoing();
        if !out.is_empty() {
            f.write_buffer_mut().extend_from_slice(&out);
            futures::SinkExt::<PeerMessage>::flush(&mut f).await?;
        }
    }
    println!("{}", json!({"accepted": true, "tls": tls, "seconds": start.elapsed().as_secs(), "ended": ended,
        "ratchets_finished": f.codec().ratchet().epoch(), "epoch_at_second": epochs, "messages": counts}));
    Ok(())
}
