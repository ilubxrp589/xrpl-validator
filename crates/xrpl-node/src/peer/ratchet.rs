//! The ML-KEM-768 key ratchet and AES-256-GCM record layer of a peer link (feature `pq`), as XRPLF's
//! `xrplf/alphanet-pq-peering` @64fde56e55 has it (`overlay/detail/PQRatchet.{h,cpp}`, `crypto/MLKEM.cpp`). It is
//! negotiated in the handshake (`X-Protocol-Ctl: pqratchet=1;`), not by an amendment.
//!
//! After the handshake every message travels as one record under TLS: a 4-byte big-endian length, then the
//! AES-256-GCM sealing of the message's wire bytes with its 16-byte tag. Each direction has its own key, and the nonce
//! counts the records of the epoch. Epoch 0's key comes from the TLS exporter; each ratchet mixes a fresh ML-KEM-768
//! secret into it: the outbound side sends `key`, the inbound side answers `ciphertext`, the outbound side ends with
//! `done`, and each side changes a direction's key right after the last record under the old one.

use std::time::{Duration, Instant};

use bytes::{Buf, BufMut, BytesMut};
use ml_kem::{Decapsulate, KeyExport, MlKem768, TryKeyInit};
use openssl::{md::Md, pkey::Id, pkey_ctx::PkeyCtx, symm};
use prost::Message as _;
use tokio_util::codec::{Decoder, Encoder};
use zeroize::{Zeroize, Zeroizing};

use super::{codec::MessageCodec, message::PeerMessage};
use crate::NodeError;

/// The feature's name in `X-Protocol-Ctl` (`Handshake.h`, `kFeaturePQRatchet`).
pub const FEATURE: &str = "pqratchet";
const EXPORTER_LABEL: &str = "EXPORTER-xrpld-pq-ratchet";
const EPOCH_INFO: &[u8] = b"xrpld pq-ratchet v1";
const OUT_TO_IN: &[u8] = b"out->in";
const IN_TO_OUT: &[u8] = b"in->out";
/// `mtPQ_RATCHET` (`xrpl.proto`).
const MT_PQ_RATCHET: u16 = 65;
const TAG: usize = 16;
/// `kMaximumMessageSize` + `kHeaderBytesCompressed` + the tag.
const MAX_RECORD: usize = 64 * 1024 * 1024 + 10 + TAG;
/// `kMaximumPQRatchetMessageSize`: header and payload.
const MAX_RATCHET_MESSAGE: usize = 2 * 1024;
/// `tuning::kPQRatchetMessages`, `kPQRatchetInterval`, `kPQRatchetMinGap`.
const RATCHET_MESSAGES: u64 = 10_000;
pub const RATCHET_INTERVAL: Duration = Duration::from_secs(300);
pub const RATCHET_MIN_GAP: Duration = Duration::from_secs(30);

type Key = Zeroizing<[u8; 32]>;

/// `TMPQRatchet`: exactly one field is set.
#[derive(Clone, PartialEq, ::prost::Message)]
struct TmPqRatchet {
    #[prost(bytes = "vec", optional, tag = "1")]
    key: Option<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "2")]
    ciphertext: Option<Vec<u8>>,
    #[prost(bool, optional, tag = "3")]
    done: Option<bool>,
}

/// Which side of the TCP connection this peer is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Outbound,
    Inbound,
}

struct Direction {
    key: Key,
    counter: u64,
}

fn bad(why: impl std::fmt::Display) -> NodeError {
    NodeError::MessageDecode(format!("PQ ratchet: {why}"))
}

/// HKDF-SHA256 with a 32-byte output; an empty salt is RFC 5869's default.
fn hkdf(salt: &[u8], ikm: &[u8], info: &[u8]) -> Result<Key, NodeError> {
    let derive = || -> Result<Key, openssl::error::ErrorStack> {
        let mut c = PkeyCtx::new_id(Id::HKDF)?;
        c.derive_init()?;
        c.set_hkdf_md(Md::sha256())?;
        if !salt.is_empty() {
            c.set_hkdf_salt(salt)?;
        }
        c.set_hkdf_key(ikm)?;
        if !info.is_empty() {
            c.add_hkdf_info(info)?;
        }
        let mut out = Key::default();
        c.derive(Some(&mut out[..]))?;
        Ok(out)
    };
    derive().map_err(|e| bad(format!("HKDF: {e}")))
}

/// 4 zero bytes, then the record number big-endian.
fn nonce(counter: u64) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[4..].copy_from_slice(&counter.to_be_bytes());
    n
}

fn direction(epoch_key: &Key, outbound_to_inbound: bool) -> Result<Direction, NodeError> {
    let info = if outbound_to_inbound { OUT_TO_IN } else { IN_TO_OUT };
    Ok(Direction { key: hkdf(&[], &epoch_key[..], info)?, counter: 0 })
}

/// One link's record layer and ratchet, with no socket.
pub struct PqRatchet {
    side: Side,
    epoch_key: Key,
    send: Direction,
    receive: Direction,
    /// Outbound: the key pair whose `key` was sent, until its `ciphertext` arrives.
    pending_pair: Option<ml_kem::ml_kem_768::DecapsulationKey>,
    pending_ticks: u32,
    /// Inbound: the receiving key of the next epoch, until `done` arrives.
    pending_receive: Option<Direction>,
    sealed_this_epoch: u64,
    epoch: u64,
    epoch_start: Instant,
    /// Time without a ratchet after which the outbound side starts one ([`RATCHET_INTERVAL`]).
    interval: Duration,
}

impl PqRatchet {
    pub fn new(side: Side, epoch_key: [u8; 32], now: Instant) -> Result<Self, NodeError> {
        let epoch_key = Zeroizing::new(epoch_key);
        Ok(Self {
            side,
            send: direction(&epoch_key, side == Side::Outbound)?,
            receive: direction(&epoch_key, side == Side::Inbound)?,
            epoch_key,
            pending_pair: None,
            pending_ticks: 0,
            pending_receive: None,
            sealed_this_epoch: 0,
            epoch: 0,
            epoch_start: now,
            interval: RATCHET_INTERVAL,
        })
    }

    /// Epoch 0 of an established TLS session: 32 bytes of its exporter, no context.
    pub fn from_exporter(ssl: &openssl::ssl::SslRef, side: Side) -> Result<Self, NodeError> {
        let mut key = [0u8; 32];
        ssl.export_keying_material(&mut key, EXPORTER_LABEL, None).map_err(|e| bad(format!("TLS exporter: {e}")))?;
        let r = Self::new(side, key, Instant::now());
        key.zeroize();
        r
    }

    /// Ratchet more often than xrpld does (never sooner than [`RATCHET_MIN_GAP`], which the peer enforces).
    pub fn set_interval(&mut self, interval: Duration) {
        self.interval = interval.max(RATCHET_MIN_GAP);
    }

    /// The ratchets this side has finished.
    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// Append the record of one message's wire bytes.
    fn seal(&mut self, message: &[u8], out: &mut BytesMut) -> Result<(), NodeError> {
        let mut tag = [0u8; TAG];
        let n = nonce(self.send.counter);
        let body = symm::encrypt_aead(symm::Cipher::aes_256_gcm(), &self.send.key[..], Some(&n), &[], message, &mut tag)
            .map_err(|e| bad(format!("seal: {e}")))?;
        self.send.counter += 1;
        self.sealed_this_epoch += 1;
        out.reserve(4 + body.len() + TAG);
        out.put_u32((body.len() + TAG) as u32);
        out.put_slice(&body);
        out.put_slice(&tag);
        Ok(())
    }

    /// Open one record body (the bytes after its length).
    fn open(&mut self, body: &[u8]) -> Result<Vec<u8>, NodeError> {
        let at = body.len().checked_sub(TAG).ok_or_else(|| bad("a record under the tag's size"))?;
        let (text, tag) = body.split_at(at);
        let n = nonce(self.receive.counter);
        let p = symm::decrypt_aead(symm::Cipher::aes_256_gcm(), &self.receive.key[..], Some(&n), &[], text, tag)
            .map_err(|_| bad("a record's tag does not hold"))?;
        self.receive.counter += 1;
        Ok(p)
    }

    fn send_step(&mut self, m: &TmPqRatchet, out: &mut BytesMut) -> Result<(), NodeError> {
        let payload = m.encode_to_vec();
        let mut frame = Vec::with_capacity(6 + payload.len());
        frame.put_u32(payload.len() as u32);
        frame.put_u16(MT_PQ_RATCHET);
        frame.put_slice(&payload);
        self.seal(&frame, out)
    }

    fn finish_epoch(&mut self, now: Instant) {
        self.sealed_this_epoch = 0;
        self.epoch_start = now;
        self.epoch += 1;
    }

    /// Call every 60 s, as xrpld's peer timer does: the outbound side starts a ratchet when one is due. An error closes
    /// the link (no `ciphertext` by the second tick after `key`).
    pub fn on_timer(&mut self, now: Instant, out: &mut BytesMut) -> Result<(), NodeError> {
        if self.side != Side::Outbound {
            return Ok(());
        }
        if self.pending_pair.is_some() {
            self.pending_ticks += 1;
            return if self.pending_ticks >= 2 { Err(bad("no ciphertext for the key")) } else { Ok(()) };
        }
        let age = now.saturating_duration_since(self.epoch_start);
        if age < RATCHET_MIN_GAP || (self.sealed_this_epoch < RATCHET_MESSAGES && age < self.interval) {
            return Ok(());
        }
        let mut seed = ml_kem::Seed::default();
        openssl::rand::rand_bytes(&mut seed).map_err(|e| bad(format!("random: {e}")))?;
        let pair = ml_kem::ml_kem_768::DecapsulationKey::from_seed(seed);
        seed.zeroize();
        let key = pair.encapsulation_key().to_bytes().to_vec();
        self.pending_pair = Some(pair);
        self.pending_ticks = 0;
        self.send_step(&TmPqRatchet { key: Some(key), ..Default::default() }, out)
    }

    /// Handle a `TMPQRatchet`, before the next record is opened. An error closes the link.
    fn on_ratchet(&mut self, m: &TmPqRatchet, now: Instant, out: &mut BytesMut) -> Result<(), NodeError> {
        if u8::from(m.key.is_some()) + u8::from(m.ciphertext.is_some()) + u8::from(m.done.is_some()) != 1 {
            return Err(bad("a message sets exactly one field"));
        }
        if self.side == Side::Outbound {
            let Some(ct) = &m.ciphertext else { return Err(bad("key or done at the outbound side")) };
            let pair = self.pending_pair.take().ok_or_else(|| bad("ciphertext with no ratchet pending"))?;
            let ct = ml_kem::Ciphertext::<MlKem768>::try_from(&ct[..]).map_err(|_| bad("bad ciphertext"))?;
            let mut secret = pair.decapsulate(&ct);
            let next = hkdf(&self.epoch_key[..], &secret, EPOCH_INFO)?;
            secret.zeroize();
            self.receive = direction(&next, false)?;
            self.send_step(&TmPqRatchet { done: Some(true), ..Default::default() }, out)?;
            self.send = direction(&next, true)?;
            self.epoch_key = next;
            self.finish_epoch(now);
            return Ok(());
        }
        if m.ciphertext.is_some() {
            return Err(bad("ciphertext at the inbound side"));
        }
        if let Some(key) = &m.key {
            if self.pending_receive.is_some() {
                return Err(bad("second key before done"));
            }
            if now.saturating_duration_since(self.epoch_start) < RATCHET_MIN_GAP / 2 {
                return Err(bad("key too soon after the last ratchet"));
            }
            let key = ml_kem::Key::<ml_kem::ml_kem_768::EncapsulationKey>::try_from(&key[..]).map_err(|_| bad("bad key"))?;
            let key = ml_kem::ml_kem_768::EncapsulationKey::new(&key).map_err(|_| bad("bad key"))?;
            let mut coins = ml_kem::B32::default();
            openssl::rand::rand_bytes(&mut coins).map_err(|e| bad(format!("random: {e}")))?;
            let (ct, mut secret) = key.encapsulate_deterministic(&coins);
            coins.zeroize();
            let next = hkdf(&self.epoch_key[..], &secret, EPOCH_INFO)?;
            secret.zeroize();
            self.send_step(&TmPqRatchet { ciphertext: Some(ct.to_vec()), ..Default::default() }, out)?;
            self.send = direction(&next, false)?;
            self.pending_receive = Some(direction(&next, true)?);
            self.epoch_key = next;
            return Ok(());
        }
        if m.done != Some(true) {
            return Err(bad("done is false"));
        }
        self.receive = self.pending_receive.take().ok_or_else(|| bad("done with no ratchet pending"))?;
        self.finish_epoch(now);
        Ok(())
    }
}

/// [`MessageCodec`] inside sealed records. A `TMPQRatchet` is handled here and never reaches the caller; what it
/// answers waits in [`Self::take_outgoing`], which the caller must write before anything it encodes later (the encoder
/// also writes it first), so records go out in the order they were sealed.
pub struct SealedCodec {
    ratchet: PqRatchet,
    outgoing: BytesMut,
}

impl SealedCodec {
    pub fn new(ratchet: PqRatchet) -> Self {
        Self { ratchet, outgoing: BytesMut::new() }
    }

    pub fn ratchet(&self) -> &PqRatchet {
        &self.ratchet
    }

    pub fn on_timer(&mut self, now: Instant) -> Result<(), NodeError> {
        self.ratchet.on_timer(now, &mut self.outgoing)
    }

    /// The sealed ratchet steps not written yet.
    pub fn take_outgoing(&mut self) -> BytesMut {
        self.outgoing.split()
    }
}

impl Decoder for SealedCodec {
    /// `None`: a ratchet step was handled; write [`SealedCodec::take_outgoing`] and read on.
    type Item = Option<PeerMessage>;
    type Error = NodeError;

    fn decode(&mut self, src: &mut BytesMut) -> Result<Option<Self::Item>, NodeError> {
        loop {
            if src.len() < 4 {
                return Ok(None);
            }
            let body = u32::from_be_bytes([src[0], src[1], src[2], src[3]]) as usize;
            if !(TAG..=MAX_RECORD).contains(&body) {
                return Err(bad(format!("a record of {body} bytes")));
            }
            if src.len() < 4 + body {
                src.reserve(4 + body - src.len());
                return Ok(None);
            }
            src.advance(4);
            let sealed = src.split_to(body);
            let plain = self.ratchet.open(&sealed)?;
            // Exactly one complete message. Compression was not negotiated, so the header is the 6-byte one.
            if plain.len() < 6 || u32::from_be_bytes([plain[0], plain[1], plain[2], plain[3]]) as usize != plain.len() - 6 {
                return Err(bad("a record does not hold exactly one message"));
            }
            if u16::from_be_bytes([plain[4], plain[5]]) == MT_PQ_RATCHET {
                if plain.len() > MAX_RATCHET_MESSAGE {
                    return Err(bad("an oversized ratchet message"));
                }
                let m = TmPqRatchet::decode(&plain[6..]).map_err(bad)?;
                self.ratchet.on_ratchet(&m, Instant::now(), &mut self.outgoing)?;
                return Ok(Some(None));
            }
            // A message type the engine does not know is skipped, as on an unsealed link.
            if let Some(m) = MessageCodec.decode(&mut BytesMut::from(&plain[..]))? {
                return Ok(Some(Some(m)));
            }
        }
    }
}

impl Encoder<PeerMessage> for SealedCodec {
    type Error = NodeError;

    fn encode(&mut self, item: PeerMessage, dst: &mut BytesMut) -> Result<(), NodeError> {
        dst.put(self.outgoing.split());
        let mut frame = BytesMut::new();
        MessageCodec.encode(item, &mut frame)?;
        self.ratchet.seal(&frame, dst)
    }
}

/// Whether an `X-Protocol-Ctl` value turns the ratchet on (`featureEnabled`: `pqratchet=1`).
pub fn accepted(x_protocol_ctl: &str) -> bool {
    x_protocol_ctl.split([';', ',']).any(|f| f.split_once('=').is_some_and(|(k, v)| k.trim() == FEATURE && v.trim() == "1"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::protocol;

    fn ping(seq: u32) -> PeerMessage {
        PeerMessage::Ping(protocol::TmPing { r#type: 0, seq: Some(seq), ping_time: None, net_time: None })
    }

    fn pair(now: Instant) -> (SealedCodec, SealedCodec) {
        let c = |s| SealedCodec::new(PqRatchet::new(s, [7; 32], now).unwrap());
        (c(Side::Outbound), c(Side::Inbound))
    }

    fn carry(from: &mut SealedCodec, to: &mut SealedCodec, seq: u32) {
        let mut wire = BytesMut::new();
        from.encode(ping(seq), &mut wire).unwrap();
        while let Some(got) = to.decode(&mut wire).unwrap() {
            if let Some(PeerMessage::Ping(p)) = got {
                assert_eq!(p.seq, Some(seq));
                assert!(wire.is_empty());
                return;
            }
        }
        panic!("ping {seq} did not arrive");
    }

    /// RFC 5869 A.1 and A.3 (first 32 bytes), the two cases of XRPLF's own test (`MLKEM.cpp`).
    #[test]
    fn hkdf_is_rfc_5869s() {
        let info: Vec<u8> = (0xf0..=0xf9).collect();
        let salt: Vec<u8> = (0..13).collect();
        let h = |k: Key| hex::encode_upper(&k[..]);
        assert_eq!(h(hkdf(&salt, &[0x0b; 22], &info).unwrap()), "3CB25F25FAACD57A90434F64D0362F2A2D2D0A90CF1A5A4C5DB02D56ECC4C5BF");
        assert_eq!(h(hkdf(&[], &[0x0b; 22], &[]).unwrap()), "8DA4E775A563C18F715F802A063C5A31B8A11F5C5EE1879EC3454E5F3C738D2D");
    }

    #[test]
    fn two_ratchets_change_every_key_and_no_message_is_lost() {
        let t0 = Instant::now().checked_sub(Duration::from_secs(1000)).unwrap();
        let (mut o, mut i) = pair(t0);
        carry(&mut o, &mut i, 1);
        carry(&mut i, &mut o, 2);
        for round in 1..=2u64 {
            // Both sides' epochs began long ago, so a ratchet is due and allowed.
            o.ratchet.epoch_start = t0;
            i.ratchet.epoch_start = t0;
            let (k0, s0) = (o.ratchet.epoch_key.clone(), o.ratchet.send.key.clone());
            o.on_timer(Instant::now()).unwrap();
            let mut wire = o.take_outgoing();
            assert_eq!(i.decode(&mut wire).unwrap().map(|m| m.is_none()), Some(true));
            // Before `ciphertext` arrives the outbound side still sends under the old key, and the inbound side opens it.
            carry(&mut o, &mut i, 3);
            // The encoder writes `ciphertext` before the next message, which is under the new key.
            carry(&mut i, &mut o, 4);
            carry(&mut o, &mut i, 5);
            assert_eq!((o.ratchet.epoch(), i.ratchet.epoch()), (round, round));
            assert_ne!(o.ratchet.epoch_key[..], k0[..]);
            assert_ne!(o.ratchet.send.key[..], s0[..]);
            assert_eq!(o.ratchet.epoch_key[..], i.ratchet.epoch_key[..]);
            carry(&mut i, &mut o, 6);
        }
    }

    #[test]
    fn a_changed_replayed_or_reordered_record_ends_the_link() {
        let (mut o, mut i) = pair(Instant::now());
        let mut a = BytesMut::new();
        o.encode(ping(1), &mut a).unwrap();
        let mut b = BytesMut::new();
        o.encode(ping(2), &mut b).unwrap();
        let mut flipped = a.clone();
        flipped[9] ^= 1;
        assert!(i.decode(&mut flipped).is_err(), "changed");
        assert!(i.decode(&mut b.clone()).is_err(), "out of order");
        assert!(i.decode(&mut a.clone()).unwrap().is_some());
        assert!(i.decode(&mut a.clone()).is_err(), "replayed");
        assert!(i.decode(&mut b).unwrap().is_some());
        for len in [0u32, 15, MAX_RECORD as u32 + 1] {
            assert!(i.decode(&mut BytesMut::from(&len.to_be_bytes()[..])).is_err(), "length {len}");
        }
        assert!(i.decode(&mut BytesMut::from(&[0u8, 0, 0][..])).unwrap().is_none(), "incomplete");
    }

    #[test]
    fn steps_out_of_place_end_the_link() {
        let old = Instant::now().checked_sub(Duration::from_secs(1000)).unwrap();
        let m = |key: Option<Vec<u8>>, ciphertext: Option<Vec<u8>>, done| TmPqRatchet { key, ciphertext, done };
        let mut out = BytesMut::new();
        let mut err = |side, start, m: &TmPqRatchet| {
            PqRatchet::new(side, [7; 32], start).unwrap().on_ratchet(m, Instant::now(), &mut out).unwrap_err().to_string()
        };
        assert!(err(Side::Outbound, old, &m(None, None, None)).contains("exactly one"));
        assert!(err(Side::Inbound, old, &m(Some(vec![]), None, Some(true))).contains("exactly one"));
        assert!(err(Side::Outbound, old, &m(None, None, Some(true))).contains("at the outbound side"));
        assert!(err(Side::Outbound, old, &m(None, Some(vec![0; 1088]), None)).contains("no ratchet pending"));
        assert!(err(Side::Inbound, old, &m(None, Some(vec![0; 1088]), None)).contains("at the inbound side"));
        assert!(err(Side::Inbound, old, &m(None, None, Some(false))).contains("done is false"));
        assert!(err(Side::Inbound, old, &m(None, None, Some(true))).contains("no ratchet pending"));
        assert!(err(Side::Inbound, Instant::now(), &m(Some(vec![0; 1184]), None, None)).contains("too soon"));
        assert!(err(Side::Inbound, old, &m(Some(vec![0; 1183]), None, None)).contains("bad key"));
        // Every coefficient above the modulus: FIPS 203's import check refuses it.
        assert!(err(Side::Inbound, old, &m(Some(vec![0xFF; 1184]), None, None)).contains("bad key"));
    }

    #[test]
    fn the_timer_starts_a_ratchet_only_when_due() {
        let now = Instant::now();
        let due = |age: u64, sealed: u64, side| {
            let mut r = PqRatchet::new(side, [7; 32], now).unwrap();
            r.sealed_this_epoch = sealed;
            let mut out = BytesMut::new();
            r.on_timer(now + Duration::from_secs(age), &mut out).unwrap();
            !out.is_empty()
        };
        assert!(!due(29, 10_000, Side::Outbound) && due(30, 10_000, Side::Outbound));
        assert!(!due(299, 9_999, Side::Outbound) && due(300, 0, Side::Outbound));
        assert!(!due(9_999, 99_999, Side::Inbound));
        // No answer by the second tick closes the link.
        let mut r = PqRatchet::new(Side::Outbound, [7; 32], now).unwrap();
        let mut out = BytesMut::new();
        let t = now + Duration::from_secs(300);
        assert!(r.on_timer(t, &mut out).is_ok() && r.on_timer(t, &mut out).is_ok() && r.on_timer(t, &mut out).is_err());
    }

    #[test]
    fn the_header_is_read_as_xrpld_reads_it() {
        assert!(accepted("pqratchet=1;") && accepted("compr=lz4; pqratchet=1"));
        assert!(!accepted("") && !accepted("pqratchet=0;") && !accepted("xpqratchet=1;"));
    }
}
