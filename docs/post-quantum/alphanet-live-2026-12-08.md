# XRPLF's AlphaNet, heard live by the engine (branch `pq/algorithms`) — 2026-12-08

**Branch:** `pq/algorithms`, from `93eb065a`. **Feature:** `pq`. **Status:** a test branch: not merged, not deployed, not pushed. The lab's write-up, with every number, is `alphanet/live-listen-2026-12-08.md` (in [ilubxrp589/xrpl-pq-lab](https://github.com/ilubxrp589/xrpl-pq-lab), local commit).

Until today the engine's Falcon-512 checks (`falcon-2026-12-08.md`) had met XRPLF's real network only through its validator list (`tests/pq_falcon.rs`, `alphanet_live_validator_list`). Its proposals and validations came from a private network of XRPLF's code. This log covers the engine's own peer code joining **XRPLF's public AlphaNet** (network 24100) as a listen-only peer for 45 minutes. James approved the connection, listen-only.

## 1. What ran

`examples/pq_peer_listen.rs`, through the engine's own handshake (`peer::handshake::outbound_handshake`), with AlphaNet's profile and amendments:

```sh
pq_peer_listen --peer alphanet.rpc.xrplf.org:51245 --network-id 24100 --algo falcon --profile alphanet \
  --quantum on --quantum-falcon on --quantum-uov on --on-chain-manifests on \
  --vl vl.json --vl-pin <the publisher key AlphaNet served at 15:45> --want-keys 6 --crawl private --reconnects 3 --secs 2700
```

- **The endpoint.** AlphaNet's status feed names no endpoint. Its public RPC's `server_info` lists a peer port (51245) on `alphanet.rpc.xrplf.org`, which accepts TCP and answers `/crawl` with 8 inbound peers (the six validators among them): the hub, `pnode1`.
- **Listen-only.** The listener answers pings and sends nothing else: no transaction, proposal, validation, request or relay. One connection; up to three reconnects were allowed and none was needed.
- **Its node identity** is a fresh secp256k1 key (`NodeIdentity::generate`).
- **Nothing public but AlphaNet.** The listener refuses a peer that is not on this machine unless the network ID is AlphaNet's.

The amendments are forced as a node's `[features]` would set them (the listener holds no ledger). Quantum, QuantumFalcon, QuantumUOV and OnChainManifests were read from AlphaNet's validated Amendments object at the start; WitnessSeparation was off.

## 2. What changed in the engine for it

| File | Change | Builds |
|---|---|---|
| `src/peer/handshake.rs` | `set_crawl_private(bool)`: the handshake sends `Crawl: private` instead of `Crawl: public`. xrpld lists a peer's IP address in `/crawl` only when that peer sent `Crawl: public` (`PeerImp.cpp:472`; `OverlayImpl.cpp:842-848` in `xrplf/alphanet-uov-falcon` @`8b755aec22`), so the listener's address is not published by AlphaNet's hub. Default unchanged (`public`) | every build; nothing calls it but the listener |
| `examples/pq_peer_listen.rs` | `--vl FILE` / `--vl-pin`: the network's list, verified by `unl_verify::verify_vl`; its validators are trusted, and the engine's own tally (`own_validated::Tally`) counts their full validations toward the list's quorum. The record holds every ledger that reached quorum, with its hash. It also records each validator's counts, messages from keys the list does not name, every `TMManifests` (each manifest verified, its algorithms and sequence), every validator-list message (each blob verified as a list), and every other message type. `--crawl private`, `--reconnects N` / `--reconnect-wait S`, `--keep N`, `--on-chain-manifests on\|off`; the AlphaNet-only guard | `pq` (the example needs it) |
| `tests/pq_alphanet.rs` (new), `tests/vectors/pq_alphanet_live_2026-12-08.json` (new, 367 KB) | §4 | `pq` |

No verify site changed: this job checks the code `falcon-2026-12-08.md` built. Commits: `82caad2c` (the handshake), `e919f788` (the listener, with the manifest options of `ledger-manifests-2026-12-08.md`), `15470ac9` (the test and vectors), and this log.

## 3. Results

| | |
|---|---|
| Connection | `alphanet.rpc.xrplf.org:51245`, **2,700 s, one connection, never dropped** (22:20-23:05 UTC), after a 90-s smoke test (22:18: 362 messages `Valid`, 29 ledgers, all 29 agreeing with AlphaNet's RPC) |
| The list | `vl.json`: a Falcon-512 publisher, sequence 1796668356, 6 validators, every manifest verified; the hub's `ValidatorListCollection` (v2) carried the same list, verified too |
| Messages | **10,798 proposals and validations, all from the six listed validators, all `Valid`**: 5,500 distinct proposals (898-976 per validator), 5,298 distinct validations (883 per validator). None `Invalid`, none `Unsupported`, none from any other key |
| Forgeries (live) | a flipped signature byte in a proposal and in a validation: `Invalid`; a proposal's compressed signature: `Invalid`; with QuantumFalcon off, or only Quantum on: `Unsupported` |
| The engine's tally | quorum 5 of 6: **883 ledgers (951922-952804), all 883 reached quorum**; the 881 between the run's edges all with all six validators; no ledger had a second hash |
| **Against AlphaNet's RPC** | **883 of 883 agree**: `ledger` by index gives the same hash, `validated: true` |
| Also received | one `TMManifests` on connect with **36 manifests, all verified**: the six listed validators' Falcon/Falcon (3,168 B), and, not listed, 6 UOV/UOV (93,498 B), 6 ML-DSA-44/ML-DSA-44 (7,506 B) and 18 classic; 1,482 relayed transactions; 734 `GetLedger` requests from the hub (unanswered: the link held); `StatusChange`, `HaveTransactionSet`, `Endpoints` |

## 4. Tests

`tests/pq_alphanet.rs` (feature `pq`):

| Test | Checks |
|---|---|
| `alphanet_live_messages_verify_and_the_tally_validates_alphanets_ledgers` | **real**: the list verifies, pinned (6 entries, every manifest); 60 validations (all six validators on ten consecutive ledgers, 952363-952372) and 30 proposals (five a validator) `Valid`; one flipped byte in each's signature, ledger hash (validations), sequence (proposals) or Falcon key: `Invalid`; every key is a signing key the list gives; the tally counts all six on each of the ten ledgers, on the hash AlphaNet's RPC gave; quorum 5; before QuantumFalcon every message `Unsupported` and the list refused |
| `alphanet_whole_capture` (`#[ignore]`, given `PQ_ALPHANET_CAPTURE` and `PQ_ALPHANET_VL`) | the same on the **whole capture**: 5,298 validations and 5,500 proposals `Valid`, each with three flipped bytes `Invalid`; the tally at quorum again on all 883 ledgers. Run on the build machine: **passed** (27 s) |

Counts are in `ledger-manifests-2026-12-08.md` §4, which covers both jobs' commits.

## 5. Where this differs from the spec, or adds to it

Nothing in the specs turned out wrong. Added:
- **AlphaNet's hub takes inbound peers** at the peer port its `server_info` lists (51245); `/crawl` there shows the six validators connected inbound.
- **Each AlphaNet validator signs with a Falcon signing key distinct from its Falcon master**, bound by its list manifest (sequence 2), as `rippled-falcon-spec.md` H read from the list; every live message used exactly that key.
- **The hub keeps, and gives every new peer, manifests of keys no longer listed** (ML-DSA-44, UOV and classic, sequence 2).
- **A listen-only peer is asked for ledgers** about every 4 s and is not dropped for not answering.

## 6. Lessons

- **Find the peer port in `server_info`'s `ports`**, not in a status page.
- **Say `Crawl: private` on someone else's network**: with `public` (the engine's default for mainnet) the hub lists the peer's address in its public `/crawl`.
- **A 45-minute run fits in one connection** with pongs alone; the reconnect logic stayed unused.

## 7. Still open

- The engine's own **mempool** has not judged AlphaNet's live transactions (1,482 arrived; the mempool drill ran on private networks).
- `live_viewer` itself follows mainnet only; this was the listener.
