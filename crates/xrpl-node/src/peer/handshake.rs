//! XRPL peer handshake — HTTP upgrade from HTTPS to XRPL/2.0.
//!
//! Uses OpenSSL for TLS (required for `SSL_get_finished` compatibility
//! with rippled's session cookie mechanism).

use openssl::ssl::{SslConnector, SslMethod, SslVerifyMode};
use sha2::{Digest, Sha512};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use zeroize::Zeroize;

use super::identity::NodeIdentity;
use crate::NodeError;

/// Network ID constants.
pub const NETWORK_ID_MAINNET: u32 = 0;
pub const NETWORK_ID_TESTNET: u32 = 1;
pub const NETWORK_ID_DEVNET: u32 = 2;

/// Whether the handshake asks the peer to keep this node out of its public `/crawl` answer (`Crawl: private`).
static CRAWL_PRIVATE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Ask peers to keep this node out of their public `/crawl` answer (`Crawl: private`) instead of listing it with its
/// address (`Crawl: public`, the default and what the engine always sent). xrpld lists a peer's IP address in
/// `/crawl` only when that peer sent `Crawl: public` (`PeerImp::crawl`, `PeerImp.cpp:472`; `OverlayImpl.cpp:842-848`
/// in `xrplf/alphanet-uov-falcon` @8b755aec22). A listen-only tool on someone else's network sets this, so its
/// address is not published there.
pub fn set_crawl_private(private: bool) {
    CRAWL_PRIVATE.store(private, std::sync::atomic::Ordering::Relaxed);
}

/// Result of a successful handshake.
pub struct HandshakeResult {
    /// The TLS stream, ready for binary framing.
    pub stream: tokio_openssl::SslStream<TcpStream>,
    /// The peer's public key (extracted from their Public-Key header).
    pub peer_public_key: Vec<u8>,
    /// The peer's reported ledger sequence (if any).
    pub peer_ledger_seq: Option<u32>,
    /// Any bytes read after the HTTP headers that belong to the binary protocol.
    /// Must be prepended to the framed codec's buffer.
    pub remaining_bytes: Vec<u8>,
    /// The link's record layer and key ratchet, when [`outbound_handshake_sealed`] offered it and the peer accepted:
    /// everything after the handshake (`remaining_bytes` included) is then read with [`super::ratchet::SealedCodec`].
    #[cfg(feature = "pq")]
    pub ratchet: Option<super::ratchet::PqRatchet>,
}

/// Perform an outbound handshake to an XRPL peer.
pub async fn outbound_handshake(
    addr: &str,
    identity: &NodeIdentity,
    network_id: u32,
) -> Result<HandshakeResult, NodeError> {
    handshake_with(addr, identity, network_id, "").await
}

/// [`outbound_handshake`], offering XRPLF's post-quantum link encryption (`X-Protocol-Ctl: pqratchet=1;`,
/// [`super::ratchet`]). A peer that does not know it ignores the offer and the link is an ordinary one.
#[cfg(feature = "pq")]
pub async fn outbound_handshake_sealed(
    addr: &str,
    identity: &NodeIdentity,
    network_id: u32,
) -> Result<HandshakeResult, NodeError> {
    handshake_with(addr, identity, network_id, "X-Protocol-Ctl: pqratchet=1;\r\n").await
}

/// The inbound side of the handshake, for the checks of [`super::ratchet`] against an xrpld that dials us
/// (`examples/pq_ratchet_accept.rs`); the live engine accepts no peer. Reads the request, refuses another network or a
/// session signature that does not hold, answers `101`, and takes `pqratchet` when the peer offered it, as xrpld's
/// `PeerImp::doAccept` does.
#[cfg(feature = "pq")]
pub async fn inbound_handshake_sealed(
    tcp: TcpStream,
    acceptor: &openssl::ssl::SslAcceptor,
    identity: &NodeIdentity,
    network_id: u32,
) -> Result<HandshakeResult, NodeError> {
    use tokio::io::AsyncReadExt;
    let refuse = |m: &str| NodeError::HandshakeFailed(m.to_string());
    let ssl = openssl::ssl::Ssl::new(acceptor.context()).map_err(|e| NodeError::Connection(format!("SSL create: {e}")))?;
    let mut tls = tokio_openssl::SslStream::new(ssl, tcp).map_err(|e| NodeError::Connection(format!("SSL stream: {e}")))?;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    tokio::time::timeout_at(deadline, std::pin::Pin::new(&mut tls).accept())
        .await
        .map_err(|_| refuse("TLS accept timed out"))?
        .map_err(|e| NodeError::Connection(format!("TLS accept: {e}")))?;
    let mut shared_value = compute_shared_value(&tls)?;

    let mut buf = Vec::with_capacity(4096);
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 16384 {
            return Err(refuse("headers too large"));
        }
        let n = tokio::time::timeout_at(deadline, tls.read_buf(&mut buf))
            .await
            .map_err(|_| refuse("header read timed out"))?
            .map_err(|e| NodeError::HandshakeFailed(format!("read request: {e}")))?;
        if n == 0 {
            return Err(refuse("connection closed during headers"));
        }
    };
    let remaining_bytes = buf.split_off(header_end);
    let head = String::from_utf8_lossy(&buf);
    let header = |name: &str| {
        head.split("\r\n").skip(1).filter_map(|l| l.split_once(':')).find(|(k, _)| k.trim().eq_ignore_ascii_case(name)).map(|(_, v)| v.trim())
    };
    if !head.starts_with("GET / HTTP/1.1") {
        return Err(refuse("not a peer request"));
    }
    if let Some(n) = header("Network-ID").filter(|n| n.parse() != Ok(network_id)) {
        return Err(NodeError::HandshakeFailed(format!("the peer is on network {n}")));
    }
    let version = ["XRPL/2.2", "XRPL/2.1", "XRPL/2.0"]
        .into_iter()
        .find(|v| header("Upgrade").is_some_and(|u| u.split(',').any(|o| o.trim() == *v)))
        .ok_or_else(|| refuse("no protocol version in common"))?;
    let peer_public_key = header("Public-Key").and_then(decode_node_public_key).ok_or_else(|| refuse("no Public-Key"))?;
    let signature = base64_decode(header("Session-Signature").ok_or_else(|| refuse("no Session-Signature"))?)
        .map_err(|_| refuse("invalid base64 in Session-Signature"))?;
    if !session_signature_valid(&peer_public_key, &shared_value, &signature)? {
        return Err(refuse("peer session signature verification failed"));
    }
    let sealed = header("X-Protocol-Ctl").is_some_and(super::ratchet::accepted);

    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Connection: Upgrade\r\n\
         Upgrade: {version}\r\n\
         Connect-As: Peer\r\n\
         Server: {}\r\n\
         Crawl: private\r\n\
         {}\
         Network-ID: {network_id}\r\n\
         Public-Key: {}\r\n\
         Session-Signature: {}\r\n\r\n",
        crate::version::PEER_VERSION,
        if sealed { "X-Protocol-Ctl: pqratchet=1;\r\n" } else { "" },
        encode_node_public_key(identity.public_key()),
        base64_encode(&identity.sign(&shared_value)?),
    );
    shared_value.zeroize();
    let ratchet = if sealed {
        Some(super::ratchet::PqRatchet::from_exporter(tls.ssl(), super::ratchet::Side::Inbound)?)
    } else {
        None
    };
    tls.write_all(response.as_bytes()).await.map_err(|e| NodeError::HandshakeFailed(format!("write response: {e}")))?;
    Ok(HandshakeResult { stream: tls, peer_public_key, peer_ledger_seq: None, remaining_bytes, ratchet })
}

/// A TLS acceptor with a fresh self-signed certificate, for [`inbound_handshake_sealed`]: peers do not verify it, the
/// session signature names the node.
#[cfg(feature = "pq")]
pub fn self_signed_acceptor() -> Result<openssl::ssl::SslAcceptor, NodeError> {
    use openssl::{asn1::Asn1Time, bn::BigNum, ec, hash::MessageDigest, nid::Nid, pkey::PKey, ssl, x509};
    let build = || -> Result<ssl::SslAcceptor, openssl::error::ErrorStack> {
        let key = PKey::from_ec_key(ec::EcKey::generate(ec::EcGroup::from_curve_name(Nid::X9_62_PRIME256V1)?.as_ref())?)?;
        let mut name = x509::X509NameBuilder::new()?;
        name.append_entry_by_nid(Nid::COMMONNAME, "peer")?;
        let name = name.build();
        let mut cert = x509::X509Builder::new()?;
        cert.set_version(2)?;
        cert.set_serial_number(BigNum::from_u32(1)?.to_asn1_integer()?.as_ref())?;
        cert.set_subject_name(&name)?;
        cert.set_issuer_name(&name)?;
        cert.set_pubkey(&key)?;
        cert.set_not_before(Asn1Time::days_from_now(0)?.as_ref())?;
        cert.set_not_after(Asn1Time::days_from_now(30)?.as_ref())?;
        cert.sign(&key, MessageDigest::sha256())?;
        let mut a = ssl::SslAcceptor::mozilla_intermediate_v5(SslMethod::tls())?;
        a.set_verify(SslVerifyMode::NONE);
        a.set_private_key(&key)?;
        a.set_certificate(&cert.build())?;
        Ok(a.build())
    };
    build().map_err(|e| NodeError::Connection(format!("SSL acceptor: {e}")))
}

/// The handshake, with `offers` (whole header lines, or nothing) added to the request.
async fn handshake_with(
    addr: &str,
    identity: &NodeIdentity,
    network_id: u32,
    offers: &str,
) -> Result<HandshakeResult, NodeError> {
    let (host, _port) = parse_addr(addr)?;

    // TCP connect
    let tcp = TcpStream::connect(addr)
        .await
        .map_err(|e| NodeError::Connection(format!("TCP connect to {addr}: {e}")))?;

    // OpenSSL TLS connect (required for SSL_get_finished compatibility).
    // ONE connector for the process: `SslConnector::builder` loads the
    // system certificate store (X509_STORE_set_default_paths — every PEM
    // under /etc/ssl/certs decoded) each time it runs, and the outbound
    // loop ran it for every attempt at 8-25 attempts/s against full or
    // dead peers — 36% of live_viewer's CPU in libcrypto plus a stream of
    // OpenSSL rwlock traffic (perf, 2026-09-01; memory
    // project_validator_wssync_lag_2026_09_01). Peer certs are never
    // verified (self-signed network), so the store is dead weight anyway.
    static CONNECTOR: std::sync::OnceLock<SslConnector> = std::sync::OnceLock::new();
    let ssl_connector = match CONNECTOR.get() {
        Some(c) => c,
        None => {
            let mut ssl_builder = SslConnector::builder(SslMethod::tls())
                .map_err(|e| NodeError::Connection(format!("SSL builder: {e}")))?;
            // Don't verify peer certs (self-signed network)
            ssl_builder.set_verify(SslVerifyMode::NONE);
            let _ = CONNECTOR.set(ssl_builder.build());
            CONNECTOR.get().expect("connector just set")
        }
    };
    let ssl = ssl_connector
        .configure()
        .map_err(|e| NodeError::Connection(format!("SSL configure: {e}")))?
        .into_ssl(host)
        .map_err(|e| NodeError::Connection(format!("SSL create: {e}")))?;

    let mut tls = tokio_openssl::SslStream::new(ssl, tcp)
        .map_err(|e| NodeError::Connection(format!("SSL stream: {e}")))?;

    std::pin::Pin::new(&mut tls)
        .connect()
        .await
        .map_err(|e| NodeError::Connection(format!("TLS handshake to {addr}: {e}")))?;

    // Compute shared value from TLS finished messages
    let mut shared_value = compute_shared_value(&tls)?;

    // Sign the shared value with our node key
    let signature = identity.sign(&shared_value)?;
    let sig_b64 = base64_encode(&signature);

    // Encode our public key as base58 with node public key prefix (0x1C)
    let pubkey_b58 = encode_node_public_key(identity.public_key());

    // Build HTTP upgrade request
    let user_agent = crate::version::PEER_VERSION;
    let crawl = if CRAWL_PRIVATE.load(std::sync::atomic::Ordering::Relaxed) { "private" } else { "public" };
    let request = format!(
        "GET / HTTP/1.1\r\n\
         Upgrade: XRPL/2.2, XRPL/2.1, XRPL/2.0\r\n\
         Connection: Upgrade\r\n\
         Connect-As: Peer\r\n\
         Public-Key: {pubkey_b58}\r\n\
         Session-Signature: {sig_b64}\r\n\
         Crawl: {crawl}\r\n\
         Network-ID: {network_id}\r\n\
         Server-Name: xrpl-rust-validator\r\n\
         User-Agent: {user_agent}\r\n\
         {offers}\r\n"
    );

    tls.write_all(request.as_bytes())
        .await
        .map_err(|e| NodeError::HandshakeFailed(format!("write request: {e}")))?;

    // Read HTTP response into a buffer, then split at the header boundary.
    // We read in chunks and look for \r\n\r\n. Any bytes after the headers
    // belong to the binary protocol and must be preserved.
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::with_capacity(4096);
    let header_end;

    let read_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        let mut chunk = [0u8; 1024];
        let n = match tokio::time::timeout_at(read_deadline, tls.read(&mut chunk)).await {
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(NodeError::HandshakeFailed(format!("read response: {e}"))),
            Err(_) => return Err(NodeError::HandshakeFailed("header read timed out".to_string())),
        };
        if n == 0 {
            return Err(NodeError::HandshakeFailed("connection closed during headers".to_string()));
        }
        buf.extend_from_slice(&chunk[..n]);

        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }

        if buf.len() > 16384 {
            return Err(NodeError::HandshakeFailed("headers too large".to_string()));
        }
    }
    let header_bytes = &buf[..header_end];
    let remaining = buf[header_end..].to_vec();

    // Parse headers
    let header_str = String::from_utf8_lossy(header_bytes);

    tracing::debug!(
        buf_len = buf.len(),
        header_end,
        remaining = remaining.len(),
        "parsed HTTP response headers"
    );
    let lines: Vec<&str> = header_str.split("\r\n").collect();

    let status_line = lines.first().unwrap_or(&"");
    // Parse status code: "HTTP/1.1 101 Switching Protocols"
    let status_ok = status_line
        .split_whitespace()
        .nth(1)
        .is_some_and(|code| code == "101");
    if !status_ok {
        return Err(NodeError::HandshakeFailed(format!(
            "expected 101, got: {status_line}"
        )));
    }

    let mut peer_public_key = Vec::new();
    let mut peer_session_sig = String::new();
    #[cfg(feature = "pq")]
    let mut ratchet_accepted = false;
    let peer_ledger_seq = None;

    for line in &lines[1..] {
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_lowercase();
            let value = value.trim();

            match key.as_str() {
                "public-key" => {
                    // Peer sends base58-encoded node public key (n9K...)
                    // Decode from base58 to get the raw 33-byte compressed key
                    peer_public_key = decode_node_public_key(value)
                        .unwrap_or_else(|| {
                            // Fallback: try hex decode
                            hex::decode(value).unwrap_or_default()
                        });
                }
                "session-signature" => {
                    peer_session_sig = value.to_string();
                }
                #[cfg(feature = "pq")]
                "x-protocol-ctl" => {
                    ratchet_accepted = !offers.is_empty() && super::ratchet::accepted(value);
                }
                _ => {}
            }
        }
    }

    // Reject peers that don't provide a public key
    if peer_public_key.is_empty() {
        return Err(NodeError::HandshakeFailed(
            "peer did not provide a Public-Key header".to_string()
        ));
    }

    // Reject peers that don't provide a session signature
    if peer_session_sig.is_empty() {
        return Err(NodeError::HandshakeFailed(
            "peer did not provide a Session-Signature header".to_string()
        ));
    }

    // Decode and verify session signature — reject on ANY failure
    let sig_bytes = base64_decode(&peer_session_sig).map_err(|_| {
        NodeError::HandshakeFailed("invalid base64 in Session-Signature".to_string())
    })?;

    let valid = session_signature_valid(&peer_public_key, &shared_value, &sig_bytes)?;

    if valid {
        tracing::debug!("peer session signature verified");
    } else {
        return Err(NodeError::HandshakeFailed(
            "peer session signature verification failed".to_string()
        ));
    }

    // Zeroize shared value now that signature verification is complete
    shared_value.zeroize();

    // Log TLS cert vs advertised key mismatch for security monitoring
    // (Full cert pinning requires changing SslVerifyMode which breaks self-signed peers)
    if !peer_public_key.is_empty() {
        if let Some(peer_cert) = tls.ssl().peer_certificate() {
            match peer_cert.public_key() {
                Ok(cert_pkey) => match cert_pkey.public_key_to_der() {
                    Ok(cert_pubkey_der) => {
                        // The advertised Public-Key header is a 33-byte compressed secp256k1 key.
                        // The TLS certificate's public key is DER-encoded (SubjectPublicKeyInfo).
                        // We can't directly compare them since they use different formats/algorithms,
                        // but if the cert's raw key bytes contain the advertised key bytes,
                        // that suggests they match. Otherwise, log a warning.
                        let contains_key = cert_pubkey_der.windows(peer_public_key.len())
                            .any(|w| w == peer_public_key.as_slice());
                        if !contains_key {
                            // XRPL peers use ephemeral TLS keys separate from their node identity.
                            // The TLS cert key and protocol Public-Key are intentionally different.
                            // This is by design — authentication happens via session signatures, not TLS.
                            tracing::debug!(
                                "peer TLS cert key differs from protocol Public-Key (expected in XRPL)"
                            );
                        }
                    }
                    Err(_) => {
                        tracing::debug!("could not extract DER public key from peer TLS certificate");
                    }
                },
                Err(_) => {
                    tracing::debug!("could not extract public key from peer TLS certificate");
                }
            }
        } else {
            tracing::debug!("no peer TLS certificate available for key comparison");
        }
    }

    #[cfg(feature = "pq")]
    let ratchet = if ratchet_accepted {
        Some(super::ratchet::PqRatchet::from_exporter(tls.ssl(), super::ratchet::Side::Outbound)?)
    } else {
        None
    };

    Ok(HandshakeResult {
        #[cfg(feature = "pq")]
        ratchet,
        stream: tls,
        peer_public_key,
        peer_ledger_seq,
        remaining_bytes: remaining,
    })
}

/// Whether `sig_bytes` is the peer's session signature over the TLS `shared_value`, under the node identity it
/// sent in `Public-Key` (rippled `verifyHandshake`: `verifyDigest(publicKey, sharedValue, sig)`). With feature `pq`,
/// an ML-DSA-44 identity is an error until Quantum is enabled, and a Falcon-512 identity until QuantumFalcon is, as
/// rippled refuses them.
///
/// An Ed25519 identity is an error in every build: xrpld takes only a secp256k1 node key (rippled 3.5.0, the mainnet
/// release: "Unsupported public key type" for any other type, `Handshake.cpp:288-302`; `xrplf/quantum` and
/// `xrplf/alphanet-uov-falcon` @8b755aec22 the same, adding ML-DSA-44 and Falcon-512 behind their amendments, "Ed25519
/// has never been valid for node identity", `Handshake.cpp:288-309` there). Until 2026-12-08 the engine verified an
/// Ed25519 session signature over the raw shared value and connected.
///
/// UOV never is a node identity: it has no base58 form, so a `Public-Key` token cannot carry one, and AUF's
/// `enabledPublicKeyType` refuses UOV under every rule set (`PublicKey.cpp:40-100`, `:298-306`). A 33-byte token whose
/// key starts `0xF2` (a UOV validator reference) is therefore no key here either: it never verifies.
///
/// ML-DSA-65, SLH-DSA and SHRINCS (xrpld 5f17c29, `Handshake.cpp:288-310`) are never a node identity, under any rules:
/// "Unsupported public key type". A SLH-DSA or SHRINCS validator keeps a secp256k1 node key.
fn session_signature_valid(peer_public_key: &[u8], shared_value: &[u8; 32], sig_bytes: &[u8]) -> Result<bool, NodeError> {
    #[cfg(feature = "pq")]
    if let Some(algo) = crate::pq::Algo::of(peer_public_key) {
        return Err(NodeError::HandshakeFailed(format!(
            "{} node identity: Unsupported public key type (xrpld takes secp256k1, ML-DSA-44 with Quantum, Falcon-512 with QuantumFalcon)",
            algo.name()
        )));
    }
    let valid = if peer_public_key.len() == 33 {
        if peer_public_key[0] == 0x02 || peer_public_key[0] == 0x03 {
            xrpl_core::crypto::secp256k1::verify(peer_public_key, shared_value, sig_bytes)
                .unwrap_or(false)
        } else if peer_public_key[0] == 0xED {
            return Err(NodeError::HandshakeFailed(
                "Ed25519 node identity: Unsupported public key type (xrpld takes only secp256k1)".to_string(),
            ));
        } else {
            false
        }
    } else {
        #[allow(unused_mut)]
        let mut ok = false;
        #[cfg(feature = "pq")]
        if crate::pq::is_dilithium_key(peer_public_key) {
            // rippled verifyHandshake: a Dilithium identity counts only once Quantum is enabled (Handshake.cpp:288-300,
            // "Unsupported public key type" before), and its session signature is signDigest over the 32-byte shared
            // value, checked with verifyDigest (Handshake.cpp:203-208, :316-321): ML-DSA-44 with the shared value as
            // the message.
            if !crate::pq::quantum_enabled() {
                return Err(NodeError::HandshakeFailed(
                    "ML-DSA-44 (dilithium) node identity before Quantum".to_string(),
                ));
            }
            ok = crate::pq::verify_digest(peer_public_key, shared_value, sig_bytes);
        }
        #[cfg(feature = "pq")]
        if crate::pq::is_falcon_key(peer_public_key) {
            // xrpld (xrplf/alphanet-uov-falcon @8b755aec22) `verifyHandshake`: a Falcon node key is accepted once
            // QuantumFalcon is enabled in the validated rules, else "Unsupported public key type" (Handshake.cpp:
            // 288-307). Its session signature is `signDigest` over the 32-byte shared value, checked with
            // `verifyDigest` (:326): Falcon with the shared value as the message, exactly 666 bytes (888 base64
            // characters).
            if !crate::pq::quantum_falcon_enabled() {
                return Err(NodeError::HandshakeFailed(
                    "Falcon-512 (falcon) node identity before QuantumFalcon".to_string(),
                ));
            }
            ok = crate::pq::falcon_verify_digest(peer_public_key, shared_value, sig_bytes);
        }
        ok
    };
    Ok(valid)
}

/// Compute the shared value from TLS finished messages.
///
/// Algorithm (matching rippled exactly):
/// 1. cookie1 = SHA512(SSL_get_finished())
/// 2. cookie2 = SHA512(SSL_get_peer_finished())
/// 3. result = cookie1 XOR cookie2
/// 4. shared_value = SHA512Half(result)
fn compute_shared_value(
    tls: &tokio_openssl::SslStream<TcpStream>,
) -> Result<[u8; 32], NodeError> {
    let ssl = tls.ssl();

    // Get local finished message
    let mut local_finished = vec![0u8; 64];
    let local_len = ssl.finished(&mut local_finished);
    if local_len == 0 {
        return Err(NodeError::HandshakeFailed(
            "SSL_get_finished returned empty".to_string(),
        ));
    }
    local_finished.truncate(local_len);

    // Get peer finished message
    let mut peer_finished = vec![0u8; 64];
    let peer_len = ssl.peer_finished(&mut peer_finished);
    if peer_len == 0 {
        return Err(NodeError::HandshakeFailed(
            "SSL_get_peer_finished returned empty".to_string(),
        ));
    }
    peer_finished.truncate(peer_len);

    // Hash both with SHA-512
    let mut cookie1: [u8; 64] = Sha512::digest(&local_finished).into();
    let mut cookie2: [u8; 64] = Sha512::digest(&peer_finished).into();

    // XOR the two hashes
    let mut xored = [0u8; 64];
    for i in 0..64 {
        xored[i] = cookie1[i] ^ cookie2[i];
    }

    // SHA512-half of the XOR result
    let hash = Sha512::digest(&xored);
    let mut result = [0u8; 32];
    result.copy_from_slice(&hash[..32]);

    // Zeroize intermediate cryptographic material
    cookie1.zeroize();
    cookie2.zeroize();
    xored.zeroize();

    Ok(result)
}

fn parse_addr(addr: &str) -> Result<(&str, u16), NodeError> {
    if let Some((host, port_str)) = addr.rsplit_once(':') {
        let port = port_str
            .parse::<u16>()
            .map_err(|_| NodeError::Connection(format!("invalid port in {addr}")))?;
        Ok((host, port))
    } else {
        Ok((addr, 51235))
    }
}

/// Encode a 33-byte public key as a base58check node public key.
/// Uses prefix byte `0x1C` (28), producing strings starting with 'n'.
pub(crate) fn encode_node_public_key(pubkey: &[u8]) -> String {
    use sha2::{Digest, Sha256};

    const XRPL_ALPHABET: &[u8; 58] =
        b"rpshnaf39wBUDNEGHJKLM4PQRST7VWXYZ2bcdeCg65jkm8oFqi1tuvAxyz";

    let mut payload = Vec::with_capacity(1 + pubkey.len() + 4);
    payload.push(0x1C);
    payload.extend_from_slice(pubkey);

    let hash1 = Sha256::digest(&payload);
    let hash2 = Sha256::digest(hash1);
    payload.extend_from_slice(&hash2[..4]);

    let leading_zeros = payload.iter().take_while(|&&b| b == 0).count();
    let mut digits: Vec<u8> = Vec::new();
    for &byte in &payload {
        let mut carry = byte as u32;
        for digit in digits.iter_mut() {
            carry += (*digit as u32) * 256;
            *digit = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }

    let mut result = String::with_capacity(leading_zeros + digits.len());
    for _ in 0..leading_zeros {
        result.push(XRPL_ALPHABET[0] as char);
    }
    for &d in digits.iter().rev() {
        result.push(XRPL_ALPHABET[d as usize] as char);
    }
    result
}

/// Decode a base58-encoded node public key (n...) to raw 33 bytes.
fn decode_node_public_key(encoded: &str) -> Option<Vec<u8>> {
    const XRPL_ALPHABET: &[u8; 58] =
        b"rpshnaf39wBUDNEGHJKLM4PQRST7VWXYZ2bcdeCg65jkm8oFqi1tuvAxyz";

    let mut n: Vec<u8> = vec![0];
    for ch in encoded.bytes() {
        let carry = XRPL_ALPHABET.iter().position(|&c| c == ch)?;
        let mut c = carry;
        for byte in n.iter_mut().rev() {
            c += (*byte as usize) * 58;
            *byte = (c & 0xFF) as u8;
            c >>= 8;
        }
        while c > 0 {
            n.insert(0, (c & 0xFF) as u8);
            c >>= 8;
        }
    }

    let leading = encoded.bytes().take_while(|&b| b == XRPL_ALPHABET[0]).count();
    let mut result = vec![0u8; leading];
    result.extend_from_slice(&n);

    // A 1312-byte ML-DSA-44 node identity: rippled's xrplf/quantum branch writes it like any node key,
    // 0x1C ‖ key ‖ SHA-256d checksum (Handshake.cpp:203, toBase58(TokenType::NodePublic, …)): 1799 characters
    // starting `p`. A node first started with `[validator_key_type] dilithium` gets one (NodeIdentity.cpp:44-67).
    #[cfg(feature = "pq")]
    if result.len() == 1 + crate::pq::PUBLIC_KEY_LEN + 4 {
        if result[0] != 0x1C {
            return None;
        }
        let (payload, checksum) = result.split_at(result.len() - 4);
        use sha2::{Digest as _, Sha256};
        if &Sha256::digest(Sha256::digest(payload))[..4] != checksum {
            return None;
        }
        return Some(payload[1..].to_vec());
    }
    // A Falcon-512 node identity (xrplf/alphanet-uov-falcon): 0x1C ‖ the 897-byte key ‖ checksum, always 1232
    // characters starting `hf`. A node first started with `[validator_key_type] falcon` gets one (NodeIdentity.cpp:
    // 46-63). xrpld's `PublicKey` takes 897 bytes only with the header 0x09 (PublicKey.cpp:293-294), so anything else
    // is no key.
    #[cfg(feature = "pq")]
    if result.len() == 1 + crate::pq::FALCON_PUBLIC_KEY_LEN + 4 {
        let (payload, checksum) = result.split_at(result.len() - 4);
        use sha2::{Digest as _, Sha256};
        if payload[0] != 0x1C || &Sha256::digest(Sha256::digest(payload))[..4] != checksum {
            return None;
        }
        return crate::pq::is_falcon_key(&payload[1..]).then(|| payload[1..].to_vec());
    }

    // result = 1 byte prefix (0x1C) + 33 bytes key + 4 bytes checksum
    if result.len() < 38 { return None; }
    if result[0] != 0x1C { return None; }

    // Verify SHA-256d checksum (last 4 bytes)
    let payload = &result[..34]; // prefix + key
    let checksum = &result[34..38];
    use sha2::{Digest as _, Sha256};
    let h1 = Sha256::digest(payload);
    let h2 = Sha256::digest(h1);
    if &h2[..4] != checksum {
        return None; // checksum mismatch — corrupted or tampered key
    }

    // Extract the 33-byte public key (skip prefix, drop checksum)
    Some(result[1..34].to_vec())
}

fn base64_decode(input: &str) -> Result<Vec<u8>, ()> {
    const DECODE: [u8; 128] = {
        let mut t = [255u8; 128];
        let chars = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut i = 0;
        while i < 64 { t[chars[i] as usize] = i as u8; i += 1; }
        t
    };
    let input = input.trim_end_matches('=');
    let mut out = Vec::with_capacity(input.len() * 3 / 4);
    let bytes = input.as_bytes();
    let mut i = 0;
    while i + 3 < bytes.len() {
        let (a, b, c, d) = (
            DECODE.get(bytes[i] as usize).copied().unwrap_or(255),
            DECODE.get(bytes[i+1] as usize).copied().unwrap_or(255),
            DECODE.get(bytes[i+2] as usize).copied().unwrap_or(255),
            DECODE.get(bytes[i+3] as usize).copied().unwrap_or(255),
        );
        if a == 255 || b == 255 { return Err(()); }
        out.push((a << 2) | (b >> 4));
        if c != 255 { out.push((b << 4) | (c >> 2)); }
        if d != 255 { out.push((c << 6) | d); }
        i += 4;
    }
    // Handle remaining 2-3 chars
    if i + 1 < bytes.len() {
        let a = DECODE.get(bytes[i] as usize).copied().unwrap_or(255);
        let b = DECODE.get(bytes[i+1] as usize).copied().unwrap_or(255);
        if a != 255 && b != 255 { out.push((a << 2) | (b >> 4)); }
        if i + 2 < bytes.len() {
            let c = DECODE.get(bytes[i+2] as usize).copied().unwrap_or(255);
            if c != 255 { out.push((b << 4) | (c >> 2)); }
        }
    }
    Ok(out)
}

fn base64_encode(data: &[u8]) -> String {
    use std::fmt::Write;
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut result = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        write!(result, "{}", CHARS[((triple >> 18) & 0x3F) as usize] as char).unwrap();
        write!(result, "{}", CHARS[((triple >> 12) & 0x3F) as usize] as char).unwrap();
        if chunk.len() > 1 {
            write!(result, "{}", CHARS[((triple >> 6) & 0x3F) as usize] as char).unwrap();
        } else {
            result.push('=');
        }
        if chunk.len() > 2 {
            write!(result, "{}", CHARS[(triple & 0x3F) as usize] as char).unwrap();
        } else {
            result.push('=');
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_addr() {
        let (host, port) = parse_addr("s.altnet.rippletest.net:51235").unwrap();
        assert_eq!(host, "s.altnet.rippletest.net");
        assert_eq!(port, 51235);
    }

    #[test]
    fn test_parse_addr_default_port() {
        let (host, port) = parse_addr("example.com").unwrap();
        assert_eq!(host, "example.com");
        assert_eq!(port, 51235);
    }

    #[test]
    fn test_base64_encode() {
        assert_eq!(base64_encode(b"hello"), "aGVsbG8=");
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
    }

    #[test]
    fn test_encode_node_public_key() {
        // A node public key should start with 'n'
        let fake_key = [0x02; 33]; // compressed secp256k1 point
        let encoded = encode_node_public_key(&fake_key);
        assert!(encoded.starts_with('n'), "expected 'n' prefix, got: {encoded}");
    }

    /// xrpld refuses a peer whose node identity is an Ed25519 key, however well it signs the session: "Unsupported
    /// public key type" (rippled 3.5.0 `Handshake.cpp:288-302`, any type but secp256k1; `xrplf/alphanet-uov-falcon`
    /// @8b755aec22 `Handshake.cpp:288-309`, "Ed25519 has never been valid for node identity"). Every build. Until
    /// 2026-12-08 the engine connected to it.
    #[test]
    fn an_ed25519_node_identity_is_refused_as_xrpld_refuses_it() {
        let (sk, pk) = xrpl_core::crypto::ed25519::derive_keypair(&[11u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
        assert_eq!((pk.len(), pk[0]), (33, 0xED));
        let shared = [0x3Cu8; 32];
        // A genuine Ed25519 signature over the shared value: the refusal is about the key's type, not a forgery.
        let sig = xrpl_core::crypto::ed25519::sign(&sk, &shared).unwrap();
        assert!(matches!(xrpl_core::crypto::ed25519::verify(&pk, &shared, &sig), Ok(true)));
        // Its token decodes (base58 has no key type), and the handshake then refuses the key.
        assert_eq!(decode_node_public_key(&encode_node_public_key(&pk)), Some(pk.clone()));
        let err = session_signature_valid(&pk, &shared, &sig).expect_err("an Ed25519 identity is refused");
        assert!(err.to_string().contains("Unsupported public key type"), "{err}");
        assert!(session_signature_valid(&pk, &shared, &[0u8; 64]).is_err(), "signed or not");
        // A secp256k1 identity is unaffected; a 33-byte key of no type (a UOV validator reference among them) never
        // verifies.
        let (ssk, spk) = xrpl_core::crypto::secp256k1::derive_keypair(&[12u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
        let ssig = xrpl_core::crypto::secp256k1::sign(&ssk, &shared).unwrap();
        assert!(session_signature_valid(&spk, &shared, &ssig).unwrap());
        let mut f2 = vec![0xF2];
        f2.extend([0x5Au8; 32]);
        assert_eq!(decode_node_public_key(&encode_node_public_key(&f2)), Some(f2.clone()));
        assert!(!session_signature_valid(&f2, &shared, &ssig).unwrap());
    }
}

/// Feature `pq`: ML-DSA-44 ("dilithium") node identities, as rippled's xrplf/quantum branch makes and checks them.
#[cfg(all(test, feature = "pq"))]
mod pq_identity_tests {
    use super::*;
    use ml_dsa::{ExpandedSigningKey, MlDsa44, B32};

    fn mldsa(seed: u8) -> (ExpandedSigningKey<MlDsa44>, Vec<u8>) {
        let mut xi = B32::default();
        xi.copy_from_slice(&[seed; 32]);
        let sk = ExpandedSigningKey::<MlDsa44>::from_seed(&xi);
        let pk = sk.verifying_key().encode().to_vec();
        (sk, pk)
    }

    #[test]
    fn a_dilithium_node_key_round_trips_and_a_classic_one_is_unchanged() {
        let (_, pk) = mldsa(3);
        let b58 = encode_node_public_key(&pk);
        assert_eq!((b58.len(), b58.chars().next()), (1799, Some('p')));
        assert_eq!(decode_node_public_key(&b58), Some(pk));
        // one character changed: the checksum refuses it
        let mut bad = b58.into_bytes();
        bad[900] = if bad[900] == b'a' { b'b' } else { b'a' };
        assert_eq!(decode_node_public_key(std::str::from_utf8(&bad).unwrap()), None);
        // a 33-byte secp256k1 identity decodes exactly as before
        let (_, secp) = xrpl_core::crypto::secp256k1::derive_keypair(&[1u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
        assert_eq!(decode_node_public_key(&encode_node_public_key(&secp)), Some(secp));
    }

    #[test]
    fn real_xrpld_dilithium_node_keys_decode() {
        // As xrpld prints them (server_info pubkey_validator: TokenType::NodePublic, the same encoding as Public-Key).
        let v: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/vectors/pq_dilithium_2026-12-04.json")).unwrap();
        let keys = v["validators"].as_array().unwrap();
        assert_eq!(keys.len(), 3);
        for k in keys {
            let want = hex::decode(k["public_key"].as_str().unwrap()).unwrap();
            assert_eq!(decode_node_public_key(k["base58"].as_str().unwrap()), Some(want));
        }
    }

    /// One test, because `pq::force_quantum` is process-wide.
    #[test]
    fn the_session_signature_of_a_dilithium_identity() {
        let (sk, pk) = mldsa(4);
        let shared = [0x5Au8; 32];
        let sig = sk.sign_deterministic(&shared, &[]).unwrap().encode().to_vec();
        crate::pq::force_quantum(Some(true));
        assert!(session_signature_valid(&pk, &shared, &sig).unwrap());
        let mut other = shared;
        other[0] ^= 1;
        assert!(!session_signature_valid(&pk, &other, &sig).unwrap(), "another TLS session's value");
        let mut forged = sig.clone();
        forged[500] ^= 1;
        assert!(!session_signature_valid(&pk, &shared, &forged).unwrap(), "a forged signature");
        // the shared value itself is the ML-DSA message, not a hash of it
        let hashed = sk.sign_deterministic(&xrpl_core::crypto::signing::sha512_half(&shared), &[]).unwrap().encode().to_vec();
        assert!(!session_signature_valid(&pk, &shared, &hashed).unwrap());
        crate::pq::force_quantum(Some(false));
        assert!(session_signature_valid(&pk, &shared, &sig).is_err(), "refused before Quantum, as rippled does");
        crate::pq::force_quantum(None);
        // secp256k1 identities are unaffected
        let (ssk, spk) = xrpl_core::crypto::secp256k1::derive_keypair(&[7u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
        let ssig = xrpl_core::crypto::secp256k1::sign(&ssk, &shared).unwrap();
        assert!(session_signature_valid(&spk, &shared, &ssig).unwrap());
    }
}

/// Feature `pq`: Falcon-512 node identities, as XRPLF's `xrplf/alphanet-uov-falcon` (@8b755aec22) makes and checks
/// them: a 1232-character `hf…` NodePublic token, and a 666-byte session signature over the shared value.
#[cfg(all(test, feature = "pq"))]
mod falcon_identity_tests {
    use super::*;

    /// A Falcon key pair from xrpld's seeded key generation: (secret key, public key bytes).
    fn falcon(seed: u8) -> (xrpl_falcon::Keypair, Vec<u8>) {
        let pair = xrpl_falcon::keypair_from_xrpl_seed(&[seed; 16]).expect("keygen");
        let pk = pair.1.to_vec();
        (pair, pk)
    }

    #[test]
    fn a_falcon_node_key_round_trips_as_an_hf_token() {
        let (_, pk) = falcon(3);
        let b58 = encode_node_public_key(&pk);
        assert_eq!((b58.len(), &b58[..2]), (1232, "hf"));
        assert_eq!(decode_node_public_key(&b58), Some(pk.clone()));
        // one character changed: the checksum refuses it
        let mut bad = b58.clone().into_bytes();
        bad[600] = if bad[600] == b'a' { b'b' } else { b'a' };
        assert_eq!(decode_node_public_key(std::str::from_utf8(&bad).unwrap()), None);
        // 897 bytes that do not start 0x09 are no key, with a good checksum or not
        let mut other = pk;
        other[0] = 0x0A;
        assert_eq!(decode_node_public_key(&encode_node_public_key(&other)), None);
    }

    /// The tokens xrpld's `validation_create` printed with `key_type: falcon` (the SDK branch pq/falcon recorded
    /// them), and the six AlphaNet validators' keys from its status feed: each decodes, and xrpld's own
    /// `wallet_propose` gave the same 897 bytes for the same seed.
    #[test]
    fn real_xrpld_falcon_node_tokens_decode() {
        let v: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/vectors/pq_falcon_2026-12-08.json")).unwrap();
        let keys = v["xrpld"]["keys"].as_array().unwrap();
        assert_eq!(keys.len(), 8);
        for k in keys {
            let want = hex::decode(k["public_key_hex"].as_str().unwrap()).unwrap();
            let token = k["validation_public_key"].as_str().unwrap();
            assert_eq!(decode_node_public_key(token), Some(want.clone()));
            assert_eq!(encode_node_public_key(&want), token);
        }
        let alphanet = v["alphanet"]["validator_keys"].as_object().unwrap();
        assert_eq!(alphanet.len(), 6);
        for token in alphanet.values() {
            let key = decode_node_public_key(token.as_str().unwrap()).expect("an AlphaNet validator key decodes");
            assert!(crate::pq::is_falcon_key(&key));
        }
    }

    /// One test, because `pq::force_quantum_falcon` is process-wide (no other lib test reads it).
    #[test]
    fn the_session_signature_of_a_falcon_identity() {
        let (sk, pk) = falcon(4);
        let shared = [0x5Au8; 32];
        let sig = xrpl_falcon::sign(&*sk.0, &shared, &[1; 40], &[2; 48]).unwrap();
        assert_eq!(base64_encode(&sig).len(), 888, "the Session-Signature header");
        crate::pq::force_quantum_falcon(Some(true));
        assert!(session_signature_valid(&pk, &shared, &sig).unwrap());
        assert_eq!(base64_decode(&base64_encode(&sig)).unwrap(), sig.to_vec());
        let mut other = shared;
        other[0] ^= 1;
        assert!(!session_signature_valid(&pk, &other, &sig).unwrap(), "another TLS session's value");
        let mut forged = sig;
        forged[300] ^= 1;
        assert!(!session_signature_valid(&pk, &shared, &forged).unwrap(), "a forged signature");
        // the shared value itself is the Falcon message, not a hash of it
        let hashed = xrpl_falcon::sign(&*sk.0, &xrpl_core::crypto::signing::sha512_half(&shared), &[1; 40], &[2; 48]).unwrap();
        assert!(!session_signature_valid(&pk, &shared, &hashed).unwrap());
        // only the padded 666 bytes: the unpadded (compressed) form that PQClean alone accepts is refused
        let compressed = &sig[..sig.iter().rposition(|&b| b != 0).unwrap() + 1];
        assert!(compressed.len() < 666 && xrpl_falcon::test_support::pqclean_verify(&pk, &shared, compressed));
        assert!(!session_signature_valid(&pk, &shared, compressed).unwrap());
        crate::pq::force_quantum_falcon(Some(false));
        let err = session_signature_valid(&pk, &shared, &sig).expect_err("refused before QuantumFalcon, as xrpld does");
        assert!(err.to_string().contains("before QuantumFalcon"), "{err}");
        crate::pq::force_quantum_falcon(None);
        // secp256k1 identities are unaffected
        let (ssk, spk) = xrpl_core::crypto::secp256k1::derive_keypair(&[7u8; 16]).map(|(s, p)| (s.to_vec(), p)).unwrap();
        let ssig = xrpl_core::crypto::secp256k1::sign(&ssk, &shared).unwrap();
        assert!(session_signature_valid(&spk, &shared, &ssig).unwrap());
    }

    /// xrpld 5f17c29 (`Handshake.cpp:288-310`): an ML-DSA-65, SLH-DSA or SHRINCS node identity is "Unsupported public key
    /// type" whatever the rules; the error names it. Only the key's type is read, so any signature bytes do.
    #[cfg(feature = "pq")]
    #[test]
    fn no_node_identity_of_the_three_algorithms() {
        let _g = crate::pq::THREE_SWITCHES_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let shared = [0x5Au8; 32];
        let mut slhdsa = vec![0xF5];
        slhdsa.extend_from_slice(&[0x11; 32]);
        let mut shrincs = vec![0xF7];
        shrincs.extend_from_slice(&[0x22; 48]);
        let mldsa65 = vec![0x33; 1952];
        for (key, name) in [(&slhdsa, "SLH-DSA-SHA2-128s"), (&shrincs, "SHRINCS"), (&mldsa65, "ML-DSA-65")] {
            for on in [false, true] {
                crate::pq::force_quantum_mldsa65(Some(on));
                crate::pq::force_quantum_sphincs(Some(on));
                crate::pq::force_quantum_shrincs(Some(on));
                let err = session_signature_valid(key, &shared, &[0u8; 64]).expect_err("refused");
                assert!(err.to_string().contains(name) && err.to_string().contains("Unsupported public key type"), "{err}");
            }
        }
        crate::pq::force_quantum_mldsa65(None);
        crate::pq::force_quantum_sphincs(None);
        crate::pq::force_quantum_shrincs(None);
    }
}
