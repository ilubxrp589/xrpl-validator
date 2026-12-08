# Post-quantum (ML-DSA-44, "dilithium") signatures in the engine — full log, 2026-12-04

**Branch:** `pq/verify-dilithium` (from `main` 06e348b). **Feature:** `pq`, off by default. **Status:** a test branch: not merged and not deployed. Without `--features pq` the engine behaves exactly as `main`.

XRPLF is trialling post-quantum signatures on its AlphaNet test network, behind the `Quantum` amendment:
- **ML-DSA-44** (FIPS 204), which rippled's `xrplf/quantum` branch calls `dilithium`: 1312-byte public keys, 2420-byte signatures.
- **UOV** comes next. Work for it here waits until XRPLF posts its findings from the UOV drill.

This log covers what the engine needed to follow a network whose validators, peers and accounts sign with ML-DSA-44, how each change was checked, and what is still open.

## 1. Why: what the engine did before (feature off)

When a validator on our UNL switches to an ML-DSA-44 key, the engine **drops its validations and never counts them**:
- `consensus/sig_verify.rs:273-292` calls any key that isn't 33 bytes `Invalid`.
- `bin/live_viewer.rs:2653-2669` passes only `Valid` validations to the quorum tally (`own_validated`).
- A switched validator stays in the UNL size, so the quorum stays at 28 of 35, but it can never vote. **The 8th validator to switch stops validated ledgers** (the 7th with one validator on the negative UNL).

`crates/xrpl-node/tests/pq_drop_or_log.rs` (default build only) records this.

## 2. What rippled checks (`XRPLF/rippled` `xrplf/quantum` @ee54310ad4)

| What | rippled | The ML-DSA message |
|---|---|---|
| Key type | `publicKeyType` (`PublicKey.cpp:204-215`): exactly 1312 bytes, no prefix byte | — |
| Signature | exactly 2420 bytes; FIPS 204 pure ML-DSA, empty context (`pqcrystals_dilithium2_ref_verify`) | — |
| Validations | `STValidation.cpp:130` `verifyDigest` | SHA-512Half('VAL\0'‖fields), 32 bytes |
| Proposals | `RCLCxPeerPos.cpp:38` `verifyDigest` | the proposal's signing hash, 32 bytes |
| Manifests, validator lists | `Manifest::verify`, `ValidatorList::verify` → `verify` | the raw message ('MAN\0'‖fields, the list blob) |
| Transactions | `STTx::checkSign` → `verify` | the raw 'STX\0'‖fields |
| Peer identity | `Handshake.cpp:203-208` signs, `:316-321` checks (`verifyDigest`) | the 32-byte TLS shared value |

**When Dilithium counts:** only while `Quantum` is enabled in the rules of the last validated ledger (`enabledPublicKeyType`, `PublicKey.cpp:244-251`). With no validated ledger, the config's `[features]` decides (`LedgerMaster.cpp:1606-1615`). Before that, xrpld:
- drops Dilithium validations (`PeerImp.cpp:2532-2537`);
- calls proposals malformed (`PeerImp.cpp:1939-1948`);
- refuses manifests and lists (`ValidatorList.cpp:1130`) and transactions (`Transactor.cpp:127`);
- refuses Dilithium peer identities (`Handshake.cpp:288-300`).

A node first started with `[validator_key_type] dilithium` also gets a Dilithium *peer identity* (`NodeIdentity.cpp:44-67`). It keeps whichever identity it was first given.

## 3. What changed (all behind `#[cfg(feature = "pq")]`)

| File | Change |
|---|---|
| `crates/xrpl-node/Cargo.toml` | feature `pq = ["dep:ml-dsa"]`; `ml-dsa = "=0.1.2"` (RustCrypto, verify only). The same crate and version the SDK's `pq/dilithium` branch checked against NIST's ACVP vectors and xrpld. Its authors say it has not been independently audited. Example `pq_peer_listen` (`required-features = ["pq"]`). |
| `src/pq.rs` (new) | `verify` and `verify_digest`, exactly as rippled: 1312-byte key, exactly 2420-byte signature, pure ML-DSA, empty context; never panics. `quantum_enabled()`, `force_quantum()`. |
| `src/consensus/sig_verify.rs` | Proposals and validations: ML-DSA-44 over the 32-byte digest. |
| `src/unl_verify.rs` | `verify_key_sig` (manifests, publisher manifest, list blob): ML-DSA-44 over the raw message. |
| `src/mempool/validate.rs` | Single-signed transactions: ML-DSA-44 over the raw 'STX\0'‖fields. |
| `src/peer/handshake.rs` | Decodes a 1799-character `p…` `Public-Key` (0x1C ‖ 1312 bytes ‖ checksum) and checks the ML-DSA session signature over the shared value. The session check moved into `session_signature_valid()`: the same code, now testable without TLS. |

`quantum_enabled()` is our equivalent of xrpld's rules:
- `Quantum` (ID 8BDE7A46…390B) is in the Amendments object the native shadow read last (`amendment_guard::enabled()`);
- or `XRPL_FEATURE_QUANTUM=1` stands in for `[features] Quantum`.

Before that:
- a Dilithium proposal or validation is `SigOutcome::Unsupported`: not counted, and no longer reported as a forgery;
- a Dilithium manifest, list, transaction or peer identity is refused.

## 4. Proof

All tests ran on a separate build machine (15 GB RAM).

### Offline: `tests/pq_verify.rs`, 7/7

Vectors: `tests/vectors/pq_dilithium_2026-12-04.json`.

| Test | Data | Result |
|---|---|---|
| `real_xrpld_validations_verify_once_quantum_is_on` | 32 validations signed by XRPLF's xrpld (a private 3-validator ML-DSA-44 network, below) | 32 Valid; 96 one-byte forgeries (signature, ledger hash, key) Invalid; before Quantum, 32 Unsupported |
| `real_xrpld_validations_reach_quorum_in_our_tally` | the same 32, through the live gate copied from `live_viewer.rs` | quorum on ledgers 24–32, each on the hash the network validated. Ledger 22: one validation predates the recording. Ledger 23: one validation is *partial* (flags 0x80000000), which xrpld and our tally both leave out |
| `real_xrpld_proposals_verify_when_recorded` | 30 proposals from xrpld, received by our own peer code | all Valid; a flipped signature byte or a changed sequence is Invalid |
| `real_dilithium_transactions_verify` | 12 Payments signed by our Rust SDK, by xrpld's `sign`, by xrpl.js (2 of them validated on XRPLF's public AlphaNet: `1B42FEC9…5C39`, `AA3DBFE3…3B5D`), and 6 one-byte forgeries | 12 Valid, 6 Invalid; before Quantum all refused |
| `proposals_sign_the_digest` | made here | the digest verifies; a signature over the 76-byte preimage does not |
| `switched_validators_count_again` | 35-validator UNL, k switched (table below) | with Quantum on, all 35 count at every k |
| `dilithium_manifests_and_a_dilithium_signed_validator_list` | publisher with an ML-DSA-44 signing key, 10 ML-DSA-44 validator manifests | verifies; a forged blob or manifest is refused; before Quantum the list is refused |

The 35-validator UNL test, in full:

| Switched | Quantum on: counted | validated? | Quantum off (= `main`): counted | validated? |
|---|---|---|---|---|
| 0 | 35 | yes | 35 | yes |
| 7 | 35 | yes | 28 | yes |
| 8 | 35 | **yes** | 27 | **no** |
| 20 | 35 | yes | 15 | no |
| 35 | 35 | yes | 0 | no |

### Offline: handshake unit tests (`src/peer/handshake.rs`, `pq_identity_tests`), 3/3

- A 1312-byte key round-trips through `encode_node_public_key` / `decode_node_public_key` (1799 characters, `p…`). One changed character fails the checksum. A 33-byte key decodes as before.
- The three real `p…` validator keys xrpld printed decode to their raw bytes.
- Session signatures:
  - ML-DSA-44 over the shared value verifies.
  - Another session's value, a forged signature, and a signature over a *hash* of the shared value are all refused.
  - Before Quantum, the identity is refused.
  - secp256k1 identities are unaffected.

### Live: the engine as a listen-only peer (`examples/pq_peer_listen.rs`)

The test network is three XRPLF xrpld validators (`xrplf/quantum` @ee54310ad4) on one machine, localhost only, network_id 24199. The script is `privnet/run.sh` in [ilubxrp589/xrpl-pq-lab](https://github.com/ilubxrp589/xrpl-pq-lab).

| Run | The network | What the engine saw in 60 s |
|---|---|---|
| Rolling switch (validators moved from secp256k1 to ML-DSA-44 one at a time; peer identities stay secp256k1) | 3 ML-DSA-44 validators | 62 proposals + 60 validations, **all Valid**; one-byte forgeries Invalid |
| **Brand-new all-ML-DSA-44 network** (`[features] Quantum` in every config; every node's *peer identity* is ML-DSA-44 too) | 3 ML-DSA-44 validators, ML-DSA-44 identities | With Quantum off: the handshake refuses the identity (`ML-DSA-44 (dilithium) node identity before Quantum`). With it on: **connected to a node with a 1312-byte identity, its session signature verified**; 60 proposals + 60 validations, all Valid; forgeries Invalid |

### Regression: the full `xrpl-node` suite

- Default build: 1,886 passed.
- `--features pq`: 1,894 passed: 1,886 − 4 default-only drop-or-log tests + 7 `pq_verify` + 2 `pq` unit tests + 3 handshake tests.
- Both builds have the same 502 failures, all in 5 data-vector files (`vault`, `loan`, `loan_broker`, `campaign27`, `campaign28`). Those files fail with identical counts on an untouched `main` with the same SDK snapshot, so the snapshot used cannot decode their fixtures; this branch doesn't cause them.

## 5. How to reproduce

The engine path-depends on `../XRPL Rust SDK/crates/xrpl-core`, as on `main`.

```sh
# Build notes from this machine: bindgen (rocksdb) needed GCC's headers; prost needs protoc.
export BINDGEN_EXTRA_CLANG_ARGS="-I$(gcc -print-file-name=include)" PROTOC=/path/to/protoc
# Without debug info: with it, the ~120 test binaries of the full suite took 63 GB; without, about 6 GB.
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
cargo test -p xrpl-node --features pq --test pq_verify -- --nocapture
cargo test -p xrpl-node --features pq --lib peer::handshake
cargo test -p xrpl-node --test pq_drop_or_log -- --nocapture          # today's behaviour (no pq)
cargo build -p xrpl-node --features pq --example pq_peer_listen
# with a private network up (xrpl-pq-lab privnet/run.sh; MODE=fresh for ML-DSA-44 peer identities):
target/debug/examples/pq_peer_listen --peer 127.0.0.1:15911 --network-id 24199 --secs 60 --want-pq-identity --out capture.json
```

## 6. Things that tripped us, for the next person

- **Partial validations.** One of xrpld's real validations has flags 0x80000000 (no `vfFullValidation`). It verifies, but no quorum counts it. Our first expectation ("all three on every ledger") was wrong, not the engine.
- **The validations stream gives `ledger_index` as a string** (API v1) or a number (v2+).
- **Peer identities persist.** Switching `[validator_key_type]` on an existing node changes its validator key, not its peer identity. Only a fresh node gets an ML-DSA-44 identity. Testing the handshake therefore needs a brand-new network.
- **Recording a network that is catching up:** count validated ledgers (`server_info.validated_ledger.seq`), not `ledgerClosed` events, which a catching-up node replays in a burst.
- **A tool with no ledger state** (the listener) cannot read `Quantum` from an Amendments object. It uses `force_quantum`, the same as xrpld's `[features] Quantum`.
- **rustls needs a process-wide provider** before `NodeIdentity::generate()` (`rustls::crypto::ring::default_provider().install_default()`), as the engine does elsewhere.

## 7. Still open

- **Multi-signed transactions** are not signature-checked in the mempool, for any key type. This was the case before this branch. Since the catch-up (§8), a Dilithium key in any signer *is* refused before Quantum, as in rippled. After Quantum, multi-signatures are still not verified here, as for secp256k1.
- **Inbound peers** get no handshake at all yet (`live_viewer.rs`: "simplified — no full handshake for now").
- `unl_fetch.rs:80`: the unverified fallback (off in enforce mode) still takes 33-byte keys only.
- `consensus/quorum.rs:66` (negative-UNL keys); `live_viewer.rs:2977-2994` (key scan for the dashboard).
- The `xrpl-ledger` key-type checks: `tx/misc.rs:122`, `tx/account.rs:137`, `tx/pseudo.rs:79-123`, `tx/loan.rs:422-443`. Ledger application would diverge for Dilithium master keys, UNLModify and CounterpartySignature once Quantum is active.
- `validation.rs:305-310` writes the 3-byte VL length wrongly (fields > 12,480 bytes, e.g. a UOV key).
- Our own validator signing with ML-DSA-44 (`validation.rs:268-272`, `:427/:432`).
- **UOV**: waits until XRPLF posts its findings from the UOV drill.

## 8. Catch-up with `xrplf/quantum` @d3b91dc310 (2026-12-04/05)

Sections 1–7 were checked against `XRPLF/rippled` `xrplf/quantum` @ee54310ad4. On 12-03 and 12-04, XRPLF pushed 36 commits to that branch, most of them hardening its Dilithium code. The head reached `d3b91dc310292ae2fe4e6d2e8d3a8d97f6428542`. The Dilithium library itself did not change: `XRPLF/dilithium` is a fork of the earlier source, pinned to the same commit `3032292c`.

Every commit that changes non-test code in an area this branch copies was read and compared with the engine:

| XRPLF commit | Change | The engine |
|---|---|---|
| `1fab68d84b` | a proposal's Dilithium signature must be exactly 2420 bytes | already so (`pq::verify_digest`) |
| `5c919aaa4a` | before Quantum, refuse without verifying | already so at all five sites: the Quantum check comes first |
| `268a1a6ec6` + `quantumGatesSignature` (`apply.cpp`) | before Quantum, a Dilithium key in **any** signature object refuses the transaction: the transaction's own key, its `Signers`, `CounterpartySignature` / `SponsorSignature` (and their `Signers`), each `BatchSigner` (and its `Signers`) | **gap, fixed**: `mempool/validate.rs` checked only the transaction's own key. The new `quantum_gates_signature` reads every object and refuses with rippled's message `ML-DSA-44 (dilithium) key before Quantum`, before any signature check. |
| `681fa6b1b8` | no cached verdict for a refusal caused only by Quantum being off | not needed: the mempool caches no verdicts |
| `924c554d0c` | stored manifests are applied at startup only if their key type is enabled | not needed: the engine stores no manifests |
| `ab1c949ebd` | on activation, re-parse pending validator lists | equivalent: the list is fetched again on the refresh timer |
| `17277a3d25`, `42f47b7bd0` | 1 MiB socket buffers on outbound peers (for macOS) | not needed on Linux; no messages lost in the runs below |

**New test:** `tests/pq_verify.rs` `quantum_gates_every_signature_object`, vector file `tests/vectors/pq_dilithium_catchup_2026-12-04.json`.
- It uses a **real** Payment multisigned by one Dilithium signer, applied and validated by XRPLF's xrpld (hash `6D103C6E7F4DD4FF9C3AD3D161353875EF37D24A0EAA8D3EB61AAD6DD81C80E2`). Before Quantum it is refused; after Quantum it is `Valid`.
- Four more cases are built from it: a counterparty and a batch signer, each with its own key and with a multi-signer. All four are refused before Quantum. Their secp256k1 twins are not.
- The six one-byte forgeries get the gate's message before Quantum, without any verifying.
- The test was also run with the fix switched off. It **fails** as it should (the real Payment comes back `Valid` before Quantum), so it catches the gap.

**Results:**
- `pq_verify`: 8/8.
- Full `xrpl-node` suite with `--features pq`: 1,895 passed (+1). The same 502 failures as in §4 remain, in the same five files with the same counts. No regressions.
- Against xrpld rebuilt at d3b91dc310 (sha256 `b1c2ea36…4baa`), on 12-05 00:01–00:15 EST, every live run of §4 was repeated:
  - Rolling switch: 60 proposals and 60 validations from 3 ML-DSA-44 keys, all `Valid`; one-byte forgeries `Invalid`.
  - Brand-new ML-DSA-44 network, Quantum off: the handshake refuses the identity.
  - The same network, Quantum on: the 1312-byte identity and its session signature verify; 60 + 60, all `Valid`.
- Full log, transcripts and captures: `referee/catchup-2026-12-04.md` in [ilubxrp589/xrpl-pq-lab](https://github.com/ilubxrp589/xrpl-pq-lab).

To repeat a catch-up: read every non-test change in `gh api repos/XRPLF/rippled/compare/<old>...xrplf/quantum` against this branch, then rebuild xrpld at the new head and re-run `pq_verify` and the two live runs.

## 9. Catch-up 2 with `xrplf/quantum` @683bd971f0 (2026-12-08)

Validator references (`F2`) in proposals and validations, Ed25519-signed validations now `Invalid` as xrpld refuses them, and the amendment guard naming `Quantum`, `OnChainManifests` and `WitnessSeparation`: see [catchup-2-2026-12-08.md](catchup-2-2026-12-08.md).

## 10. Falcon-512 (branch `pq/algorithms`, 2026-12-08)

Falcon-512 at every verify site (amendment `QuantumFalcon`, the rules of XRPLF's `xrplf/alphanet-uov-falcon` @8b755aec22, which AlphaNet runs), tested offline and on a private network of XRPLF validators signing with Falcon: see [falcon-2026-12-08.md](falcon-2026-12-08.md).

## 11. UOV (branch `pq/algorithms`, 2026-12-08)

UOV at every verify site (amendment `QuantumUOV`, the same AlphaNet rules; a post-quantum profile for AlphaNet's numbers), two corrections that match xrpld (an ML-DSA-44 master left out of a list before Quantum; an Ed25519 node identity refused), tested offline and on a private network of XRPLF validators whose signing keys are UOV: see [uov-2026-12-08.md](uov-2026-12-08.md).

## 12. XRPLF's AlphaNet, heard live (branch `pq/algorithms`, 2026-12-08)

The engine's own peer code on the public AlphaNet for 45 minutes, listen-only: 10,798 Falcon-512 proposals and validations from the six validators, all `Valid`, and the engine's tally on 883 ledgers, every one the hash AlphaNet's RPC calls validated: see [alphanet-live-2026-12-08.md](alphanet-live-2026-12-08.md).

## 13. Validator manifests from the ledger and from peers (branch `pq/algorithms`, 2026-12-08)

Catch-up 2's item 5: one manifest cache by xrpld's rules for the list, peers (`TMManifests`) and the ledger (`Manifest` entries), so a UOV validator resolves without any list, and rotations and revocations are followed; tested on real entries and live with no manifest file: see [ledger-manifests-2026-12-08.md](ledger-manifests-2026-12-08.md).
