# Validator manifests from the ledger and from peers (branch `pq/algorithms`) — full log, 2026-12-08

**Branch:** `pq/algorithms`, from `93eb065a`. **Feature:** `pq`, off by default; without it the engine is unchanged (the new module, its wiring and the tally's new lookup are all behind `#[cfg(feature = "pq")]`). **Status:** a test branch: not merged, not deployed, not pushed. This is catch-up 2's **engine item 5** (`catchup-2-2026-12-08.md` §6, the review's "on-chain manifests as a trust source").

**The rules followed** are xrpld's: XRPLF/rippled `xrplf/alphanet-uov-falcon` @`8b755aec22` ("AUF", what AlphaNet runs) under the engine's AlphaNet profile, and `xrplf/quantum` @`683bd971f0` ("Q") under the other one. Every citation is a `file:line` in AUF unless it says Q. The byte rules and the node behaviour were first written down in the lab's `research/rippled-onchain-manifests-spec.md` (its D and E sections, against the older `xrplf/alphanet-quantum-uov` @`69ab2cd898`); every line cited here was read again at AUF, and where the line numbers moved the AUF ones are given.

## 1. Why

Until now the engine knew a validator's signing key from one source: the manifests inside the published validator list (or, for the listener, a file given with `--manifests`).
- A **UOV** validator's manifest is 46,841 to 93,474 bytes, and "a list carries no manifest with a uov key: a validator's peers relay it" (`Manifest.h:307`): the list's bound for a listed manifest is 7,616 bytes at most. So `live_viewer` could **never** resolve a UOV validator's 33-byte reference (`F2`), and its validations and proposals stayed `Unsupported` (`uov-2026-12-08.md` §5, §13).
- For every key type, a validator that rotated its signing key was known only once the list caught up.

xrpld takes manifests from three more places than the list: peers (`TMManifests`), the ledger (`OnChainManifests`: the `Manifest` entries a `SetManifest` writes), and its own token and wallet database.

## 2. What xrpld does

| | xrpld | Where |
|---|---|---|
| One cache | Every source goes through `ManifestCache::applyManifest`: the list (`Uncapped`), peers (`Uncapped` for a listed master, else `Capped`), the ledger, the token and the wallet database | `Manifest.cpp:651-900`; `ValidatorList.cpp:1114-1134`; `OverlayImpl.cpp:741-744`; `Wallet.cpp:93` |
| **Precedence** | **None by source.** A manifest whose sequence is not above the one held is `Stale`; so the highest sequence wins, whatever brought it. A revocation (sequence 2^32-1) is final. The ledger is "a third source of manifests, not a more trusted one", and a ledger copy that is not newer is skipped, so the ledger never rolls a node back | `Manifest.cpp:671-680`, `:583-584`; `ManifestLookup.cpp:140-146`; lab spec E1 |
| The checks, in order | the untrusted cap (a new `Capped` master once 300 are held); stale; both signatures; a revocation is kept; `BadMasterKey` if the master is a held manifest's signing key; a non-revocation needs a signing key that is neither a held signing key nor a held master (`BadEphemeralKey`) | `Manifest.cpp:750-785`, `:671-745`; `Manifest.h:362` |
| What it keeps | master → current manifest; signing key → master, the old signing key erased on an update; a UOV key named by its `F2` | `Manifest.cpp:830-899`, `:872-881`; `manifestKey`, `:74-86` |
| Revocation and trust | a revoked master leaves the trusted keys, so the quorum is counted without it | `ValidatorList.cpp:2283-2321` |
| Peers | each new peer gets the whole cache (`doProtocolStart`); `[manifest_gossip] 0` drops every `TMManifests`; a manifest within `maxManifestBytes` of the validated rules (96,000 bytes with QuantumUOV, 7,616 with Quantum, else 358), its keys allowed by those rules; at most 300 untrusted manifests a message (the sender charged for more); an accepted one relayed | `PeerImp.cpp:975`; `OverlayImpl.cpp:681-799`; `Manifest.cpp:276-282` |
| The ledger, each round | when the previous ledger has OnChainManifests, the trusted masters' copies at `keylet::manifest(master)`: entry type `ltMANIFEST`; skipped if not newer; rebuilt and applied `Uncapped` | `NetworkOPs.cpp:2434-2446`; `Manifest.cpp:571-593` |
| An unknown `F2` (AUF) | `PeerImp::validatorKeyForm` → `ManifestLookup::keyFromLedger`: with OnChainManifests **and** QuantumUOV in the last validated ledger, one job per validated ledger applies the **trusted masters' copies**, each checked to be stored under its own master ("SHA-512-half of the key form equals the reference") and to have keys the rules allow; refused copies remembered; the message that missed is dropped, uncharged, not relayed; a reference still unknown after that ledger is in a negative cache (4,096). It **never reads the reference's own keylet**: "the reference of an untrusted validator causes no read at its own keylet and no key expansion" | `PeerImp.cpp:2088-2105`; `ManifestLookup.cpp:34-193`; `ManifestLookup.h:22-65` |
| An unknown signing key | a validation whose signing key maps to no master, with OnChainManifests in the open ledger: one read of `keylet::manifest(signingKey)` per key per ledger (the signing copy holds the whole manifest), applied `Capped`; the probe map cleared at 4,096 | `RCLValidations.cpp:176-181`; `Manifest.cpp:596-648` |
| Rebuilding | `Sequence`, `PublicKey`, `MasterSignature`, then `SigningPubKey`, `Signature`, `Domain`, `Version` when present, serialized canonically: "a lossless mirror … byte-identical to the blob the master key signed" | `manifestFromLedgerEntry`, `Manifest.cpp:547-568`; `STObject::add` via `Manifest.h:460-469` |
| Numbers | AUF: entry `0x021A`, space `'&'`, `ManifestID` UInt256 239. Q: `0x004D`, `'M'`, 43. A UOV key is stored under its `F2` | `ledger_entries.macro:633` (Q `:643`); `Indexes.cpp:119`, `:131-136`, `:599-603`; `sfields.macro:226` |
| Q's differences | the round read also covers the masters the cache holds (`Capped`), checks each copy names the master it is stored under, remembers refusals, and counts a held manifest newer than the ledger's (which it then publishes); an unknown signing key is read in the last validated ledger; a gossiped manifest is checked against the ledger's copy first | Q `Manifest.cpp:462-582`; Q `RCLValidations.cpp:163-182` |
| Bootstrap | AUF has none: with no validated ledger nothing is read, so a node with gossip off and no manifest cannot count UOV validations. `xrplf/uov` @`1166ef1520` adds `readManifestsBelowQuorum`: once the last validated ledger is a minute old (or there is none), read the trusted masters' copies from a complete ledger that lacks quorum, "each one carries the signatures of its master key" | lab spec E5; `xrplf/uov` `LedgerMaster.cpp:969-989`, `:1021-1025`, `LedgerMaster.h:825-840` |

## 3. What the engine does now (feature `pq`)

### The cache: `src/manifests.rs` (new)

`ManifestCache` is xrpld's `ManifestCache` and the ledger lookups around it, and one process-wide instance serves the engine.

| Piece | What |
|---|---|
| `apply(bytes, cap, source)` | `applyManifest`'s order and dispositions exactly (`Accepted`, `Stale`, `BadMasterKey`, `BadEphemeralKey`, `Invalid`, `UntrustedCapacity`). Signatures through the new `unl_verify::verify_manifest_or_revocation`: `verify_manifest`'s checks under the same amendments, plus a revocation on its master signature alone (no signing key, no ephemeral signature, `Manifest.cpp:163-172`), version 0 only, signing key ≠ master (`:133-135`, `:191-193`) |
| Names | `name_of`: a UOV key form by its `F2`, any other key by itself (`manifest_key_name`) |
| `Source` | `List`, `Ledger`, `Gossip`, `Local`: recorded for each held manifest, used for nothing (xrpld has no precedence by source) |
| `apply_list` | a list's manifests whose master the list names, `Uncapped` |
| `apply_gossip` | `onManifests`: the gossip switch, the bound (`pq::max_manifest_bytes`, new), `keys_enabled` (xrpld's `validatorKeysEnabled`), `Uncapped` for a trusted master, 300 untrusted a message |
| `keylet`, `manifest_from_entry` | the profile's space and entry type; the rebuild (canonical order: `Version`, `Sequence`, `PublicKey`, `SigningPubKey`, `Signature`, `Domain`, `MasterSignature`) |
| `apply_ledger(read, trusted, seq)` | the round-start read and `ManifestLookup`'s job in one: for each trusted master (Q: and each master held, `Capped`) the copy at its keylet; revoked or not newer: skipped; a copy refused at that sequence: skipped; else refused if it does not rebuild, names another master, or has keys the rules refuse; else applied. Nothing unless OnChainManifests |
| `lookup_reference` | `keyFromLedger`, AlphaNet's rules only: needs a validated ledger, OnChainManifests and QuantumUOV; one `apply_ledger` per validated ledger; the message that missed stays unresolved; the negative cache |
| `lookup_signing_key` | `applyLedgerSigningKey`: one read of `keylet::manifest(name of the key)` per key per ledger, applied `Capped` |
| `publish` | the reference map (`pq::set_validator_references`) is made from the cache's current signing keys after every accepted manifest, so `sig_verify` resolves `F2` exactly as the cache says |
| `note_list`, `note_entries`, `on_gossip`, `on_validated_ledger`, `master_of`, `supersedes`, `revoked` | the process-wide entry points; `XRPL_MANIFEST_GOSSIP=0` stands for `[manifest_gossip] 0` |

### Where it is wired

| File | Change |
|---|---|
| `src/unl_verify.rs` | `VerifiedUnl::manifests` (the listed manifests that verified and name their entry), `verify_manifest_or_revocation` |
| `src/unl_fetch.rs` | each verified list (start, refresh, the stored last-good list) goes to `manifests::note_list`: its masters become the trusted ones, its manifests are applied `Uncapped` |
| `src/unl_refresh.rs`, `src/bin/live_viewer.rs` | the reference map comes from the cache (`note_entries`; from the entries' own keys only when the cache is empty, i.e. the unverified fallback parse) |
| `src/bin/live_viewer.rs` | every `TMManifests` from a peer → `manifests::on_gossip` (nothing is relayed) |
| `src/ws_sync.rs` | each validated ledger the engine takes → `manifests::on_validated_ledger`, reading the RocksDB state the engine holds; nothing is read unless OnChainManifests is enabled, so mainnet reads nothing |
| `src/own_validated.rs` | the tally's master for a signing key: the cache's first (xrpld's `getMasterKey`), so a validator that rotated counts under its new key and its old key counts for nothing; a key the cache does not know falls back to the list's pairing, as before; a revoked master counts for nothing and leaves the quorum |
| `src/pq.rs` | the profiles' `manifest_entry`, `manifest_space`, `manifest_id`; `max_manifest_bytes` |
| `examples/pq_peer_listen.rs` | `--trusted FILE` (master names, as `[validators]`), `--gossip on\|off`, `--ledger-manifests on` (local networks only), `--bootstrap-after S`, `--ledger-read-every N`, `--expect-source`; `--manifests` now goes into the cache as `Local` (§5) |

Commits: `82caad2c` (the handshake's `Crawl` switch, for the AlphaNet run), `65bd1cec` (the cache and its wiring), `4c54c9b1` (the tests and vectors), `e919f788` (the listener), `15470ac9` (the AlphaNet test), and this log.

### Where this differs from xrpld, and why

| | xrpld | Engine | Why |
|---|---|---|---|
| Which ledger | the previous ledger at round start; the last validated in `ManifestLookup`; the open ledger for an unknown signing key (Q: the last validated) | the newest validated ledger the engine holds, for all three | the engine holds no open or closed-but-unvalidated ledger |
| AUF's round-start read | applies a trusted master's copy without checking its master or its keys | checks both, as AUF's own `ManifestLookup` and Q's round read do | a copy that fails names another master or keys the rules refuse: nothing it could resolve is lost |
| An unknown `F2` | the trusted masters' copies, never the reference's keylet | the same | **the brief said to read `keylet::manifest(reference)`; AUF deliberately does not** (`ManifestLookup.h:37-42`). A full signing key is read at its own keylet (`applyLedgerSigningKey`) |
| Bootstrap | AUF: none | the listener, with no validated ledger for `--bootstrap-after` seconds, reads the trusted masters' copies from the newest ledger any validation names, every node proven to that ledger's hash and state root (`xrplf/uov`'s `readManifestsBelowQuorum`) | without it a listener with gossip off could never start, exactly like an AUF node; each manifest still needs its trusted master's signature |
| Publishing | a node submits a newer held manifest as a `SetManifest` (`publishNewerManifests`) | nothing is submitted | the engine is listen-only here |
| Relay, persistence | accepted gossip is relayed and a trusted one written to the wallet database | neither | listen-only; the ledger is the persistent store |

## 4. Tests

### Red, then green

The tests were first run against a tree with the new module's helpers but its sites stubbed (`apply`, `apply_gossip`, `apply_ledger`, `lookup_reference`, `lookup_signing_key`, `manifest_from_entry` doing nothing) and the tally as at `93eb065a`: **all 10 `pq_manifests` tests failed** at the sites ("red: not built", nothing read, nothing accepted). With the sites: **10 of 10 pass**. The 11th, on the live run's rotation and revocation, was written after that run, and run red the same way: it failed at the sites (the setup copies' read applied 0 of 3), then passed: **11 of 11**. The first test of the real ledger data passed its first step in red, as it must: with no manifest held, all 60 real messages are `Unsupported` and never `Invalid`.

### `tests/pq_manifests.rs` (feature `pq`), 11 tests

| Test | Data | Checks |
|---|---|---|
| `the_ledger_entries_rebuild_to_the_signed_manifests` | **real**: the six `Manifest` entries xrpld wrote on the lab's UOV network (rebuilt from its own `SetManifest` metadata) | each at the engine's keylet (space `'&'`, a UOV key by its `F2`); each rebuilds to **exactly the manifest its validator signed** (SHA-256 of the lab's key record); each verifies; before QuantumUOV refused; under the develop profile no Manifest entry |
| `the_ledger_alone_resolves_every_uov_validator` | **real**: the entries, and the 30 validations + 30 proposals those validators sent the engine | before: 60 `Unsupported`, tally empty; OnChainManifests off: nothing read; QuantumUOV off: all 3 copies refused, and not parsed again; then one read: 3 applied, **60 `Valid`, the tally on all 10 ledgers with all 3 validators**; read again: nothing newer; a flipped signature byte `Invalid`, a flipped reference byte `Unsupported` |
| `an_unknown_reference_reads_the_trusted_copies_once_per_ledger` | **real** | `ManifestLookup`: nothing without a validated ledger, QuantumUOV or the AlphaNet profile; one read of exactly the trusted masters' keylets, **never the reference's**; then found; an unnamed reference cached as a miss for that ledger, read again only for a newer one |
| `an_unknown_signing_key_reads_its_own_keylet` | **real** (n2's signing copy) | `applyLedgerSigningKey`: one read at the key's own keylet, the copy applied `Capped`, the master found; one read per key per ledger; none with OnChainManifests off |
| `gossip_is_kept_as_xrpld_keeps_it` | **real** (the manifests as the `SetManifest` envelopes carried them) + made here | gossip off drops them; before QuantumUOV over 358 / 7,616 bytes, never read; forgeries `Invalid`; then all 60 real messages `Valid`, the tally on all 10 ledgers; again: `Stale`; 301 untrusted masters: 300 processed, the 301st skipped, then `UntrustedCapacity`; a listed master and an update still pass |
| `a_real_rotation_and_revocation_read_from_the_ledger` | **real**: the live run's (§5) n2 sequence-2 copies and n3 revocation, as xrpld's `ledger_entry` gave them, the old signing copies gone; validations before and after | after the setup copies: n2's old reference and n3 `Valid`, n2's new one `Unsupported`; after the rotation and revocation copies: 2 applied (n2 to sequence 2, n3 revoked), n2's old reference and n3 `Unsupported`, the new one `Valid`; the tally at quorum (2 of 2) with n1 and n2 on the five ledgers |
| `the_highest_sequence_wins_whatever_the_source` | made here | list seq 1 < gossip seq 2 < ledger seq 3; the ledger's older copy, the list again, gossip at an equal sequence: never applied; the old signing key stops counting in the tally though the list paired it; a revocation is final and leaves the quorum |
| `rotations_and_revocations_on_the_ledger` | made here (UOV signing keys, the copies as `SetManifest` stores them) | rotation: the old reference `Unsupported` at once, the new one `Valid` and counted, the old signing copy gone; revocation: neither resolves, quorum over 2; the seq-2 copies put back: no rollback |
| `ledger_copies_that_are_refused` | made here | a copy stored under another master; a forged one (both refused and remembered, not verified again); another entry type at the keylet ignored; `BadMasterKey`, `BadEphemeralKey` (a signing key in use, a master as a signing key) |
| `the_quantum_profile_reads_develops_keylets` | made here | space `'M'`, `0x004D`, `ManifestID` 43; the held master read too; a held newer manifest counted; neither profile reads the other's entries |
| `the_list_feeds_the_same_cache` | made here | `note_list`: trusted masters, the list's manifests as `List`; a newer manifest from the ledger is not undone when the list loads again |

Unit test (lib): `manifests::tests::vl_prefixes_and_field_headers`.

**Vectors:** `tests/vectors/pq_manifests_2026-12-08.json` (754 KB): the six entries, each rebuilt as stored from xrpld's metadata of the three `SetManifest` 253 transactions (the `CreatedNode`'s `NewFields`, with `LedgerEntryType`, `Flags` 0 and the threading fields metadata does not list). The live run (§5) read the same entries from the network: n1's, which no later transaction touched, are byte for byte the ones rebuilt here (§5).

### Counts

Every run on the build machine, from a copy checked byte for byte against the local tree (`rsync --checksum --dry-run` printing nothing), each command under the shared build lock and the RAM and disk guard. The counts cover both of today's jobs (this one and `alphanet-live-2026-12-08.md`).

| Run | Before (`93eb065a`) | After |
|---|---|---|
| `--features pq --test pq_manifests` | — | **11** |
| `--features pq --test pq_alphanet` | — | **1** (+1 ignored: the whole AlphaNet capture, run separately: passed) |
| `--features pq --test pq_uov` / `pq_verify` / `pq_falcon` | 10 / 17 / 11 | 10 / 17 / 11 |
| `--features pq --lib` | 393 (+1 ignored) | **394** (+1 `manifests` unit test) |
| `--lib` (default) + `--test pq_drop_or_log` | 375 + 6 | 375 + 6 |
| full suite `--features pq` (`--lib --bins --tests`) | 1,940 | **1,953** (+13) |
| full suite, default | 1,890 | **1,890** |
| failures, both builds | 502 | 502: the same five SDK-snapshot files with the same counts (`campaign27_vector` 141, `campaign28_vector` 278, `vault_vector` 52, `loan_broker_vector` 16, `loan_vector` 15), as on `main` |
| `live_viewer` with and without `pq`; `pq_peer_listen` | build | build |

The default build's counts do not move: the module, its wiring and the tally's new lookup are all `pq`-only, and the handshake's `Crawl` switch changes nothing unless called.

## 5. The live proof: a UOV private network, the listener given no manifest file

The lab's `privnet/uov-learn.sh` and its write-up `privnet/uov-learn-2026-12-08.md` (in [ilubxrp589/xrpl-pq-lab](https://github.com/ilubxrp589/xrpl-pq-lab), local commit) have every detail. The network is `uov.sh`'s: three xrpld of AUF @`8b755aec22` (sha256 `e9f62ece…f05f`), localhost only, network ID 24199, `--quorum 2`, the same validator tokens (n1 a UOV master + UOV signing key, named by its `F2`; n2 Ed25519 + UOV; n3 secp256k1 + UOV), QuantumUOV and OnChainManifests in genesis, `[features] QuantumUOV`. The engine is `examples/pq_peer_listen.rs --algo uov --on-chain-manifests on --trusted trusted.hex`: it trusts the three masters by name, as xrpld's `[validators]` names them, and is given **no manifest file**. The shared build lock was held for the whole run; every socket was on 127.0.0.1; no xrpld was left running.

| Phase | What the engine had to do | Result (final run, 22:59 UTC) |
|---|---|---|
| **L2** gossip only (`--gossip on`), the ledger holding no manifest yet, 60 s | learn the three UOV manifests from n1's `TMManifests` (xrpld sends its whole cache to a new peer, `PeerImp.cpp:975`) | **PASS**: 3 accepted from the message on connect (n1's own and its two peers'); every validator resolved within 2.0 s; **119 messages, all `Valid`**, none before its manifest; the tally at quorum (3 of 3) on all 20 ledgers |
| **L3** the manifests on the ledger | `uov_onchain.py`: 3 fundings and 3 `SetManifest` 253 | 6 of 6 `tesSUCCESS`; the six entries at the keylets the engine computes. The same six transaction IDs as on 12-08 19:57 UTC: same keys, same genesis, and a canonical envelope has one ID per manifest and fee |
| **L4** the ledger only (`--gossip off --ledger-manifests on`), 90 s | the peer's `TMManifests` dropped (`[manifest_gossip] 0`); with no validated ledger after 15 s, read the trusted masters' copies from the newest ledger the validations name, each node proven to that ledger's hash and state root (`xrplf/uov`'s rule) | **PASS**: ledger 33 read at 15 s (header + 3 levels of state, 4 requests, 105 ms): **3 applied, from the ledger**; every validator resolved by 17.8 s; **32 messages before their manifest `Unsupported`** (xrpld drops those uncharged), **151 after, all `Valid`**, none `Invalid`; the tally at quorum on all 25 ledgers after; a read every 4 validated ledgers afterwards, nothing newer |
| **L5** a rotation and a revocation, both sources on, the listener running throughout | n2 restarted with a new token: a manifest at **sequence 2** naming a new UOV signing key. n3's master key **revoked** on the ledger (`submit {"manifest"}` of a revocation) | n2's sequence-2 manifest reached the engine **by gossip 42 s in** (n1 relayed it as n2 came back), and the validators **put it on the ledger themselves** (xrpld's `publishNewerManifests`, ledger 74) without being asked. n2's old reference: `Valid` on ledgers 59-71, never after; its new one `Valid` from ledger 75. The revocation was validated in ledger 86; from then n1 relayed nothing of n3's (xrpld drops a revoked validator's messages), so the engine's tally (3 trusted, quorum 3) fell short on ledgers 86-105, as it must until it learns of the revocation; **after 60 s without a validated ledger it read ledger 105 below quorum and applied the revocation**, the quorum became 2 of 2, and ledger 106 validated with n1 and n2. At the end the engine held n1 at sequence 1, n2 at **2**, n3 **revoked (from the ledger)**: exactly what xrpld held (n1 trusts n1 and n2 only). **245 messages, all `Valid`**, none `Invalid` |

**The ledger copies, read three ways, agree.** xrpld's `ledger_entry` binary of the six setup entries (22:59 UTC run) is byte for byte what the test vectors rebuild from xrpld's metadata of the 19:57 UTC run's transactions, once the threading fields are put in. After L5, the n2 and n3 signing copies of sequence 1 are gone (`entryNotFound`), n2's sequence-2 copies are 46,943 bytes each, and n3's revocation is a 182-byte master copy alone. Those three entries and ten validations from either side of each change are now vectors (`live_rotation`, test `a_real_rotation_and_revocation_read_from_the_ledger`).

**Two runs before it.** The first attempt (22:43 UTC) stopped in L5: `uov-learn.sh` restarted n2 with `start_node 2`, whose `$2` was unset under `set -u`; the error happened inside the background subshell that starts the node, and that subshell ran the script's `EXIT` trap, which stopped every node. L2-L4 had passed. The second (22:52 UTC) passed L2-L4 and the rotation, but **the engine never saw the revocation**: its tally stalled at quorum 3 once n1 stopped relaying n3, its ledger reads followed validated ledgers only, and the below-quorum read was allowed only while some reference was unresolved, which none was. The listener now reads below quorum whenever the last validated ledger is `--bootstrap-after` seconds old, which is `xrplf/uov`'s own condition (`LedgerMaster.cpp:973`); the third run (above) passed. Every transaction of all three runs is in the lab's transaction log.

## 6. Lessons

- **The highest sequence wins, from anywhere.** xrpld has no precedence between the list, the ledger and peers; the cache's sequence rule is the whole precedence, and a revocation ends it. Building one cache made every other rule fall out of it, the tally's included.
- **A revoked validator disappears quietly.** Its peers drop its messages, so a listener sees fewer validations, not a revocation. A tally that still counts the validator as trusted stalls, and a listener that reads only validated ledgers cannot learn why. xrpld avoids it by reading the previous (closed, not validated) ledger every round; the engine needs the below-quorum read (`xrplf/uov`'s), unconditionally.
- **The canonical `SetManifest` gives the same transaction ID on every network** with the same base fee and network ID. Three fresh private networks with the same keys produced the same six setup IDs and the same revocation ID; the lab's transaction log now tells a resend (the same ledger) from the same transaction on another ledger.
- **Rotations reach the ledger by themselves.** Once a validator's manifest is on the ledger, every node that hears a newer one submits it (`publishNewerManifests`); n2's rotation was on the ledger one ledger after it was gossiped.
- **A background subshell inherits the `EXIT` trap.** Under `set -u`, an unset `$2` in `"$XRPLD" … $2 &` killed every node through the trap: a script that starts nodes in the background must not let an expansion fail there.
- **Read the reference's keylet or not.** The brief said to look up `keylet::manifest(reference)` for an unknown `F2`; AUF deliberately reads only the trusted masters' copies (an untrusted reference costs no read). The engine follows xrpld; a full signing key is read at its own keylet.

## 7. Still open

- **`live_viewer` itself has not run on a UOV network**: it follows mainnet only. Its wiring (list, gossip, the ledger read in `ws_sync`, the tally) is the same code the listener and the tests drive, but the live proof is the listener's.
- **The engine reads validated ledgers only.** xrpld reads the previous ledger at round start; the listener's below-quorum read covers the gap, but `live_viewer` has no below-quorum read (it holds no ledger its tally has not validated, and `ws_sync` lands validated ledgers).
- **Applying `SetManifest`** (item 4) is still not built: the engine reads the entries xrpld wrote. On a network that uses OnChainManifests, a validating engine must write them itself, byte for byte.
- **Q's `applyGossip`** (a gossiped manifest checked against the ledger's copy first, Q `Manifest.cpp:543-582`) is not followed under the develop profile: gossip is applied as AUF applies it.
- **No relay, no `publishNewerManifests`, no persistence** of gossiped manifests (the engine is listen-only; the ledger is the store).
- `peer_state_sync` and `peer_fetch_probe` still do not feed the cache (catch-up 2 §6).

## 8. How to reproduce

```sh
# Sibling checkouts as in uov-2026-12-08.md §14.
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
cargo test -p xrpl-node --features pq --test pq_manifests -- --nocapture --test-threads 1
cargo build -p xrpl-node --features pq --example pq_peer_listen
# with the lab's private network up (privnet/uov-learn.sh learn does all of it, under the shared lock):
target/debug/examples/pq_peer_listen --peer 127.0.0.1:15911 --network-id 24199 --algo uov --on-chain-manifests on \
  --trusted trusted.hex --gossip off --ledger-manifests on --bootstrap-after 15 --expect-source ledger --secs 90 --out capture.json
```
