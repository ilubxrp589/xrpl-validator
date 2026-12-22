# The post-quantum peer link (`pqratchet`), 2026-12-22

XRPLF's `xrplf/alphanet-pq-peering` @64fde56e55 puts a second layer of encryption on each peer link: an AES-256-GCM
record around every message, under a key that both sides renew with ML-KEM-768. It has no amendment; the handshake
negotiates it (`X-Protocol-Ctl: pqratchet=1;`). The same branch also puts the TLS group SecP384r1MLKEM1024 first.

## AlphaNet runs it
On 2026-12-22 AlphaNet's peer port accepted a TLS handshake that offered only SecP384r1MLKEM1024. An xrpld built from
AlphaNet's published code without that branch refused the same offer (and accepted X25519MLKEM768 and X25519). AlphaNet
then answered the engine's offer of `pqratchet` with yes (below).

## What is ported (feature `pq`)
- `src/peer/ratchet.rs`: the record layer and the ratchet, both sides (the engine only dials out; the inbound side is
  for the tests), with xrpld's limits: a record's length, one message to a record, a ratchet message of at most 2 KiB,
  a ratchet after 10,000 messages or 300 s, none within 30 s, the link closed when no answer came by the second tick.
- `handshake::outbound_handshake_sealed`: the offer, and epoch 0's key from the TLS exporter. `outbound_handshake`, which
  the live engine uses, sends what it always sent.
- `examples/pq_ratchet_check.rs`: a listen-only check.

ML-KEM-768 is RustCrypto's `ml-kem` 0.3.8 (`pq` only); HKDF and AES-256-GCM are OpenSSL's, as in xrpld.

## Not ported
- The TLS group: the engine uses the system's OpenSSL, and OpenSSL before 3.5 has no ML-KEM group. The ratchet does not
  depend on it: its secrets are mixed in under any TLS group, but epoch 0 (the first 5 minutes) is then only as strong
  as the TLS key exchange.
- The live engine does not offer the ratchet. Mainnet's servers do not have it.

## Against AlphaNet
Listen-only (`pq_ratchet_check <peer> 24100 <seconds> <N>`: it answers pings and sends its ratchet steps, nothing else),
a fresh node identity each time, a ratchet asked for more often than xrpld's 300 s so that a short run sees some:

| Run | Ratchets finished | Read through the sealed link |
|---|---|---|
| 75 s, every 30 s | 1 | 142 proposals, 140 validations, 46 status changes |
| 420 s, every 35 s | 6 (at 35, 105, 175, 245, 315 and 385 s) | 785 proposals, 776 validations, 260 status changes, 7 pings |

Both ended because their time was up; no record failed its tag and AlphaNet did not close the link. The messages'
signatures were not checked in these runs. The inbound side is below.

## The inbound side, with xrpld dialling us
`handshake::inbound_handshake_sealed` (feature `pq`; the live engine still accepts no peer) and
`examples/pq_ratchet_accept.rs`, on two private networks of three validators: XRPLF's public branches with
`xrplf/alphanet-pq-peering`, and the same code without it. xrpld was told to dial our tool. Expected results were written
into the driver first (the lab's `privnet/peerlink_drill.py`): 4 of 4 as expected.

| Run | Result |
|---|---|
| a peering node dials us, 720 s | sealed; xrpld started 2 ratchets by its own timer (300 s and 660 s), both finished, and its `peers` showed the same epoch; 718 proposals and 720 validations read, 490 messages of ours opened by xrpld; the link lasted |
| one byte of one of our records flipped | xrpld closed the link within the second (its log, at `warning`, gave no reason) |
| a node without the branch dials us, 60 s | no offer, an ordinary link, 60 proposals and 60 validations read |
| the peering nodes' own links (control) | SecP384r1MLKEM1024, ratchet on |

The TLS group of our link was X25519, so the limit under "Not ported" holds for inbound links too.

## Tests
With the inbound side: `pq` 2,699 passed, 0 failed, 8 ignored (3 more: `tests/pq_ratchet_inbound.rs`); default 2,503
passed, 0 failed, 6 ignored, unchanged. Before it:

xrpl-node `--lib --bins --tests`: with `pq` 2,683 passed, 0 failed, 7 ignored (2,677 before: the 6 tests of `ratchet.rs`);
default 2,503 passed, 0 failed, 6 ignored, as before.
