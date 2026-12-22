//! The inbound side of the post-quantum peer link against an xrpld that dials us (`[ips_fixed]`), on a private network.
//! `pq_ratchet_accept <127.0.0.1:port> <network id> <seconds> [break]`
//! Accepts one peer, answers pings, sends each status change back (so that xrpld keeps the link), and prints one JSON
//! line. With `break`, one byte of the first record sent after 20 s is flipped: xrpld must close the link.
use futures::StreamExt;
use serde_json::json;
use std::{collections::BTreeMap, time::{Duration, Instant}};
use tokio::io::AsyncWriteExt;
use tokio_util::codec::{Encoder, Framed};
use xrpl_node::peer::{codec::MessageCodec, handshake, identity::NodeIdentity, message::PeerMessage, protocol, ratchet::SealedCodec};

/// The answer to a message, if it gets one.
fn answer(m: PeerMessage) -> Option<PeerMessage> {
    match m {
        PeerMessage::Ping(p) if p.r#type == protocol::tm_ping::PingType::PtPing as i32 => {
            Some(PeerMessage::Ping(protocol::TmPing { r#type: protocol::tm_ping::PingType::PtPong as i32, ..p }))
        }
        m @ PeerMessage::StatusChange(_) => Some(m),
        _ => None,
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let a: Vec<String> = std::env::args().skip(1).collect();
    let (at, net, secs): (std::net::SocketAddr, u32, u64) = (a[0].parse()?, a[1].parse()?, a[2].parse()?);
    if !at.ip().is_loopback() {
        return Err("a private network only: listen on 127.0.0.1".into());
    }
    let mut to_break = a.get(3).is_some_and(|x| x == "break");
    let listener = tokio::net::TcpListener::bind(at).await?;
    let (acceptor, id) = (handshake::self_signed_acceptor()?, NodeIdentity::generate()?);
    let hs = loop {
        match handshake::inbound_handshake_sealed(listener.accept().await?.0, &acceptor, &id, net).await {
            Ok(h) => break h,
            Err(e) => eprintln!("refused: {e}"),
        }
    };
    let tls = format!("{} {}", hs.stream.ssl().version_str(), hs.stream.ssl().current_cipher().map_or("?", |c| c.name()));
    let (start, end) = (Instant::now(), tokio::time::Instant::now() + Duration::from_secs(secs));
    let (mut counts, mut epochs, mut sent) = (BTreeMap::<&'static str, u64>::new(), vec![], 0u64);
    let mut ended = "time up".to_string();
    let sealed = hs.ratchet.is_some();
    if let Some(r) = hs.ratchet {
        let mut f = Framed::new(hs.stream, SealedCodec::new(r));
        f.read_buffer_mut().extend_from_slice(&hs.remaining_bytes);
        loop {
            let m = tokio::select! { _ = tokio::time::sleep_until(end) => break, m = f.next() => m };
            let mut out = f.codec_mut().take_outgoing();
            match m {
                Some(Ok(Some(m))) => {
                    *counts.entry(m.name()).or_default() += 1;
                    if let Some(reply) = answer(m) {
                        f.codec_mut().encode(reply, &mut out)?;
                        sent += 1;
                        if to_break && start.elapsed() > Duration::from_secs(20) {
                            *out.last_mut().expect("a record") ^= 1;
                            to_break = false;
                            epochs.push(json!(["one byte flipped", start.elapsed().as_secs()]));
                        }
                    }
                }
                Some(Ok(None)) => epochs.push(json!([f.codec().ratchet().epoch(), start.elapsed().as_secs()])),
                Some(Err(e)) => { ended = e.to_string(); break }
                None => { ended = "the peer closed the link".into(); break }
            }
            if !out.is_empty() {
                if let Err(e) = f.get_mut().write_all(&out).await { ended = format!("write: {e}"); break }
            }
        }
    } else {
        let mut f = Framed::new(hs.stream, MessageCodec);
        f.read_buffer_mut().extend_from_slice(&hs.remaining_bytes);
        loop {
            match tokio::select! { _ = tokio::time::sleep_until(end) => break, m = f.next() => m } {
                Some(Ok(m)) => {
                    *counts.entry(m.name()).or_default() += 1;
                    if let Some(reply) = answer(m) {
                        futures::SinkExt::send(&mut f, reply).await?;
                        sent += 1;
                    }
                }
                Some(Err(e)) => { ended = e.to_string(); break }
                None => { ended = "the peer closed the link".into(); break }
            }
        }
    }
    println!("{}", json!({"sealed": sealed, "tls": tls, "seconds": start.elapsed().as_secs(), "ratchet_steps": epochs,
        "read": counts, "sent": sent, "ended": ended}));
    Ok(())
}
