//! The inbound side of the post-quantum peer link over a real TLS socket, against our own outbound side.
//! Against xrpld: `examples/pq_ratchet_accept.rs` (docs/post-quantum/peer-ratchet-2026-12-22.md).
#![cfg(feature = "pq")]
use futures::{SinkExt, StreamExt};
use tokio_util::codec::Framed;
use xrpl_node::peer::{handshake as h, identity::NodeIdentity, message::PeerMessage, protocol::TmPing, ratchet::SealedCodec};

fn ping(seq: u32) -> PeerMessage {
    PeerMessage::Ping(TmPing { r#type: 0, seq: Some(seq), ping_time: None, net_time: None })
}

async fn listen(network: u32) -> (String, tokio::task::JoinHandle<Result<h::HandshakeResult, xrpl_node::NodeError>>, Vec<u8>) {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let at = l.local_addr().unwrap().to_string();
    let id = NodeIdentity::generate().unwrap();
    let key = id.public_key().to_vec();
    let task = tokio::spawn(async move {
        let acceptor = h::self_signed_acceptor().unwrap();
        h::inbound_handshake_sealed(l.accept().await.unwrap().0, &acceptor, &id, network).await
    });
    (at, task, key)
}

#[tokio::test]
async fn an_offered_ratchet_is_taken_and_both_directions_open() {
    let (at, task, key) = listen(24199).await;
    let me = NodeIdentity::generate().unwrap();
    let out = h::outbound_handshake_sealed(&at, &me, 24199).await.unwrap();
    let inb = task.await.unwrap().unwrap();
    assert_eq!((out.peer_public_key.as_slice(), inb.peer_public_key.as_slice()), (key.as_slice(), me.public_key()));
    let mut o = Framed::new(out.stream, SealedCodec::new(out.ratchet.expect("accepted")));
    let mut i = Framed::new(inb.stream, SealedCodec::new(inb.ratchet.expect("offered")));
    o.send(ping(1)).await.unwrap();
    assert!(matches!(i.next().await, Some(Ok(Some(PeerMessage::Ping(p)))) if p.seq == Some(1)));
    i.send(ping(2)).await.unwrap();
    assert!(matches!(o.next().await, Some(Ok(Some(PeerMessage::Ping(p)))) if p.seq == Some(2)));
}

#[tokio::test]
async fn without_an_offer_the_link_is_an_ordinary_one() {
    let (at, task, _) = listen(24199).await;
    let out = h::outbound_handshake(&at, &NodeIdentity::generate().unwrap(), 24199).await.unwrap();
    assert!(out.ratchet.is_none() && task.await.unwrap().unwrap().ratchet.is_none());
}

#[tokio::test]
async fn another_network_is_refused() {
    let (at, task, _) = listen(24199).await;
    assert!(h::outbound_handshake_sealed(&at, &NodeIdentity::generate().unwrap(), 24198).await.is_err());
    assert!(task.await.unwrap().err().unwrap().to_string().contains("network 24198"));
}
