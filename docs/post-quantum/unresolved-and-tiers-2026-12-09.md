# Catch-up 3: a validation before its manifest, and the untrusted manifest tiers (2026-12-09)

**What this is.** XRPLF merged rippled 3.5.0 into `xrplf/quantum` (@`ab285170bf`, "Q5" below). Reading that merge for
our post-quantum code found two places where the engine (branch `pq/algorithms`) did less than xrpld now does:

1. **A validation whose validator reference names no key yet is parsed again when a copy arrives** (Q5 commit
   `a5c67f8`). `live_viewer` remembered every message for up to 30 s before looking at it, so a validation that came a
   moment before its validator's manifest was never counted. Size: tiny-small.
2. **Manifests of validators no list names are kept in two tiers** (rippled 3.5.0: `3d0dfea`, `1d952bd`, with
   `a41c067`, `2628ee6`, `fbbad31` for lists). The engine modelled only the old rule: at most 300 such masters, the
   301st refused. Size: small-medium; it matters only for validators the engine does not trust.

Both are now modelled, tested (xrpld's own tier tests ported one for one), and drilled on a private network of
AlphaNet's code with real transactions.

Sources read: Q5's `PeerImp.cpp`, `HashRouter.h`, `Manifest.h`, `Manifest.cpp`, `OverlayImpl.cpp`,
`RCLValidations.cpp`, `ValidatorList.cpp` and its tier tests (`src/tests/libxrpl/server/ManifestCache.cpp`); AlphaNet's
code `xrplf/alphanet-uov-falcon` @`8b755aec22` ("AUF") for the same paths; the five later fixes on
`xrplf/onchain-manifests` (`0bc4d41`, `826eaef`, `195e904`, `2162f94`, `4fe48d6`), from XRPLF's public patches.
Line numbers are Q5's unless marked.

## Results at a glance

| | Result |
|---|---|
| Gap 1, the re-parse | **Modelled.** A validation whose `F2` names no key yet is handed back to `live_viewer`'s duplicate filter, so its next copy is checked; as Q5 (`UNRESOLVED`) under the quantum profile, as AUF (checks before the duplicate filter) under AlphaNet's; a proposal that could not be checked, under both |
| Gap 2, the tiers | **Modelled**, by Q5's code: live and probation tiers, unknown signers remembered, the liveness window, the sweep, the update throttle, eviction that erases the reference, `AcceptedProbation` and `UntrustedThrottled`, `promoteToTrusted`, `noteKeyUse` from `live_viewer`, the gossip message ended at its first `Invalid` manifest. Quantum profile: the tiers; AlphaNet's profile: AUF's 300 cap, unchanged |
| Tests | xrpld's own tier suite ported case for case (its 34 tests in 33: its two checks of names and constants in one) plus 5 around it (`pq_manifest_tiers`, 38); the re-parse on the real UOV network's 30 validations and 30 proposals and on made ML-DSA-44 references (`pq_unresolved`, 3); `SeenMessages` (1). Full suites, `--features pq`: **1,978 → 2,020** passed; default: **1,911 → 1,912**; failures **502 → 502**, the same five SDK-snapshot targets |
| The drill | AlphaNet's code (`xrpld` @8b755aec22), three UOV validators, our listener on two paths (one 12 s late) and 6 real transactions: **12 validations and 12 proposals came before their manifests; all 12 validations were counted from their later copies, all 12 proposals checked `Valid`**. The filter as it was would have counted **0 of the 12**: ledgers 6 to 9, among them **ledgers 7 and 8 that hold our 6 transactions, reached quorum in the engine's tally only through the re-parse** (33 ledgers at quorum, against 29 with the old filter; every one the network's validated ledger). The untrusted validator's manifest came in **`AcceptedProbation`** and its first valid validation made it **live** 2.3 s later |
| Commits | engine `78c20b75` (code, tests, the drill's listener), this document; lab: the drill's write-up, records, logs and tx-log rows |


## 1. A validation before its manifest

### What xrpld does

| | Q5 (`xrplf/quantum` @ab285170bf) | AUF (AlphaNet's code) |
|---|---|---|
| Validation: where the duplicate check is | **before any parse** (`PeerImp.cpp:3233-3243`, rippled 3.5.0 `d58e19e`) | after the checks (`PeerImp.cpp:2669-2671`) |
| A reference (`F2`) that names no key | flagged `HashRouterFlags::UNRESOLVED` (`HashRouter.h:27-28`; `PeerImp.cpp:3343`), dropped without a charge, not relayed; a copy **with that flag is parsed again** (`:3239`); the flag is cleared once it resolves (`:3252`) | dropped without a charge before the duplicate check (`:2624-2631`): never suppressed, so a copy is parsed again |
| A key the rules do not allow yet (ML-DSA-44 before Quantum; UOV before QuantumUOV; Falcon before QuantumFalcon) | checked after the parse (`:3256-3265`): the first copy suppressed it, a copy is a duplicate | checked before the duplicate check (`:2613-2637`): a copy is parsed again |
| Proposal | the reference resolved and the key checked **before** the suppression (`:2611-2636`, suppression `:2672-2675`): one it cannot check is never suppressed | the same order (`:1974-2005`) |
| Xrpld's own test | "A copy of a validation that came before the manifest is parsed again and relayed" (`QuantumPeerGate_test.cpp`, `a5c67f8`) | |

### What the engine did, and does now

`live_viewer` hashed every message's protobuf bytes and dropped any it had seen in the last 30 s, **before** checking
it. A validation whose `F2` had no manifest yet was `Unsupported` (dropped uncharged, like xrpld), but its hash stayed
in the set: the copies from other peers, which would have resolved a moment later, were all dropped as duplicates.

Now (`crates/xrpl-node/src/peer/seen.rs`, `consensus/sig_verify.rs`, `bin/live_viewer.rs`):
- the filter is a small library type, `SeenMessages` (`first_copy`, one atomic insert; `parse_again`; `clear`);
- `sig_verify::check_validation_blob` returns the outcome **and** whether the signer was a reference that named no key,
  judged in the same pass (a manifest that arrives a moment later cannot make them disagree);
- `ValidationCheck::copy_parsed_again` says which ones xrpld parses again: under the quantum profile only an unresolved
  reference (Q5); under AlphaNet's profile every `Unsupported` one (AUF checks before it suppresses); never without
  `pq`; `proposal_copy_parsed_again`: every `Unsupported` proposal, under both;
- `SeenMessages::check_validation` / `after_proposal` check and hand such a message back, so its next copy is
  checked. `live_viewer` calls exactly these, and so do the tests and the drill's listener;
- an `Invalid` message, a valid one, and every other message type stay remembered, as before.

The 30 s clear stays (xrpld keeps its suppressions longer; the engine never relays, so a later duplicate only costs a
check).

### `examples/pq_peer_listen.rs` (not changed here)

It has the same gap in another form. It checks every copy, but counts a validation in its tally (and in its record)
only the first time its bytes are seen: `if seen.insert(v.validation.clone()) { … tally.vote(…) }`
(`pq_peer_listen.rs:845-870`), and the set is never cleared. A validation whose first copy was `Unsupported` (an
unresolved reference) is inserted all the same, so a later, resolvable copy of it is never counted. With its one peer
it hears each validation once, so it has not mattered so far (the L4 run of 8 December heard 32 messages before their
manifest, each once). The change, when its owner takes it: count a validation in the tally the first time it is
checked `Valid`, not the first time its bytes are seen, i.e. keep the record's `seen` set as it is and vote through a
second set, `if o == SigOutcome::Valid && counted.insert(v.validation.clone()) { … tally.vote(…) }`; proposals need
nothing (they are not tallied). It is left alone here because another session's AlphaNet soak runs that example from
its own copy.

**Later the same day:** done, as described, once that soak had ended: `55ef187d` (a second set, `counts_in_tally`;
[`soak-findings-2026-12-09.md`](soak-findings-2026-12-09.md) §2).

## 2. The untrusted manifest tiers

### What Q5 does, and what the engine now models

| Rule (Q5) | Where | The engine (`manifests.rs`) |
|---|---|---|
| **Two tiers** for a master no list names (`Capped`): **live** (300, relayed and sent to new peers) and **probation** (4 × 300 = 1,200, held locally only) | `Manifest.h:257-287`, `:471-478` | `Tier`, `UntrustedRules::Tiers`; `MAX_UNTRUSTED`, `PROBATION_MULTIPLIER` |
| A new `Capped` master enters probation (`AcceptedProbation`, not counted in `seq_`), or the live tier (`Accepted`) if its signing key signed a valid validation within the **liveness window** (1 h) before the manifest came and a live slot is free | `Manifest.cpp:943-1006` | `apply` |
| Probation full: a new master that has not validated is refused **before the signature check** (`UntrustedCapacity`), a revocation of an unknown master too (it names no signing key) | `:830-838` | `apply` |
| A new master that has validated, at a full probation tier: admitted, and the **oldest probation master is evicted**: manifest, signing key **and reference** | `:1321-1345`, `:1289-1304` | `trim_probation`, `erase_manifest` (the reference map follows the cache at the next `publish`) |
| **Unknown signers remembered**: a valid validation from a key no held manifest names, LRU, 10 × 300 | `:1259-1287` | `note_unknown_signer`, `recently_validated` |
| **noteKeyUse** on every valid validation of an unlisted validator: a live master's liveness refreshed; a probation master promoted to live when a slot is free (its manifest relayed once); a probation master's place refreshed at most once per 10 s | `:1104-1240`; called from `RCLValidations.cpp:205-226` | `note_key_use`; `manifests::on_valid_validation`, called by `live_viewer` for each `Valid` validation |
| **Sweep** at most every 10 s, also with slots free: live masters silent for 1 h go back to probation at their last-use place, oldest first | `:1347-1439` | `live_slot_available`, `sweep_live` |
| **Throttle**: an update of a tiered master within 60 s of the last relayed one is stored (it resolves) but not relayed (`UntrustedThrottled`); a live one is relayed by the first validation after the interval; revocations never throttled; probation order not refreshed by an update | `:1008-1101`, `:1110-1114` | `apply`, `note_key_use` |
| An `Uncapped` update (a listed master) takes a master out of the tiers | `:1008-1015` | `apply` |
| A master that becomes **listed** leaves the tiers (`promoteToTrusted`) | `Manifest.cpp:1242-1257`; `ValidatorList.cpp:1082` | `promote_to_trusted`, called by `manifests::set_trusted` (every list load and `--trusted`) |
| A ledger copy the tiers store (`AcceptedProbation`, `UntrustedThrottled`) counts as accepted, not declined | `Manifest.cpp:684-697` | `apply_ledger` (`Disposition::stored`) |
| `TMManifests`: stored manifests published; only `Accepted` relayed; the **first `Invalid` manifest ends the message** (the sender charged) | `OverlayImpl.cpp:1005-1060` (`1d952bd`) | `apply_gossip`; `GossipReport::{relayed, probation, throttled, stopped_after_invalid}` |
| Probation manifests not sent to a new peer | `OverlayImpl.cpp:1640-1652` | n/a: the engine sends no manifests |

**Which rules, when.** AUF has none of this (no tiers, no `noteKeyUse`, no stop at an invalid manifest: checked in its
`Manifest.h` and `OverlayImpl.cpp`), and Q @683bd97 neither. So `UntrustedRules::for_profile` keeps AUF's 300 cap under
AlphaNet's profile and uses the tiers under the quantum profile (Q5; also rippled 3.5.0, mainnet); a tool can set the
rules by hand (`ManifestCache::set_rules`), as the drill's listener does to run the tiers on AlphaNet's code.

**Clock.** The tiers run on a steady clock (`Clock::Steady`); the tests use a `ManualClock`, as xrpld's tests use a
`TestStopwatch`. Times are kept in milliseconds.

**One cache, as before.** The trusted (listed or `--trusted`) masters stay `Uncapped` and have no tier; the list's, the
ledger's and peers' manifests still go through the same `apply`; a probation manifest resolves its reference like any
other (Q5 keeps it in `referenceToSigningKey_`).

### Where `xrplf/onchain-manifests` differs (would change if quantum takes the fixes)

OM fixed five things on 8 December after the same merge; none is in Q5, so the engine follows Q5:

| OM fix | Q5 (and the engine now) | Would change |
|---|---|---|
| `0bc4d41` count a ledger manifest the tiers store as accepted (`applyLedger`) | Q5 already does (`Manifest.cpp:687-691`) | nothing: the engine counts it too |
| `4fe48d6` keep a peer's older manifest out when the tiers store the ledger's copy (`applyGossip`) | Q5 returns `Stale` only for `Accepted`/`Stale` (`:733-736`) | nothing yet: the engine does not read the ledger before applying gossip (`applyGossip`'s read is not modelled, §4) |
| `826eaef` resolve a signing key from the ledger at a full probation tier (note the validated signer, apply again) | `applyLedgerSigningKey` applies `Capped` once; at a full probation tier an unvalidated signer's copy is `UntrustedCapacity` (`:792-796`) | `lookup_signing_key` would note the signer and apply again on `UntrustedCapacity` |
| `195e904`, `2162f94` a listed master that a validation resolves from the ledger leaves the tiers | the master stays `Capped` in the tiers and can be evicted (`RCLValidations.cpp:176-191`) | the caller of `lookup_signing_key` would call `promote_to_trusted` when the master it returns is listed |

## 3. Tests

All builds and tests ran on the separate build machine, from a copy synced without `--delete` and checked against the
local tree (a dry run listing no file), each cargo command under the shared build lock and the RAM and disk guard.

### The new tests

| Test | What it checks |
|---|---|
| `tests/pq_manifest_tiers.rs` (pq, 38) | **xrpld's own tier suite** (Q5 `src/tests/libxrpl/server/ManifestCache.cpp`: `ManifestCacheTiers` and its two checks of names and constants), all 34 in 33 tests, in its order, with its bound (3 live, 12 probation, 30 remembered signers), its keys (an Ed25519 master, a secp256k1 signing key, a new one at each rotation), its steps on a manual clock and its expectations (dispositions, tiers, `seq_`, what resolves, what is relayed): first sight in probation or live, the liveness window, probation full (a flood refused before the signature check, a validated newcomer evicting the oldest, an unknown revocation refused, a forged manifest naming a validated key `Invalid`), the throttle in both tiers and its release, revocations and uncapped updates never throttled, `promoteToTrusted`, `noteKeyUse`, the unknown-signer bound, the sweep (deferred within 10 s, run with slots free, keeping active masters), demotion at the last-use place among interleaved probation masters, the probation refresh once per interval, a displaced master returning live. Then 5 of our own: the gossip report and the stop at the first `Invalid` manifest (and AUF reading on); the rules by profile; a ledger copy stored `UntrustedThrottled` counted as accepted; the process's hooks (`set_trusted`, `on_valid_validation`, an unknown signer's manifest going live); an ML-DSA-44 reference resolving from probation and **no longer resolving once its manifest is evicted** |
| `tests/pq_unresolved.rs` (pq, 3) | **The test xrpld's a5c67f8 adds, on real data**: the UOV network's 30 validations and 30 proposals each arrive before the manifests (`Unsupported`, unresolved, handed back), then the three manifests by gossip, then the same messages again: all `Valid`, 30 validations counted, all three validators on all ten ledgers; a third copy is a duplicate; the filter as it was counts none. Which copies are parsed again under each profile (Q5: only an unresolved reference; AUF: any `Unsupported` one; proposals: any `Unsupported` one; never an `Invalid` one). The quantum profile with made ML-DSA-44 references: counted from a later copy, the unlisted one's manifest in probation still resolving, then promoted by its first valid validation |
| `peer::seen` (lib, both builds) | `SeenMessages`: a copy skipped, a handed-back message checked again, the clear |

### An existing test whose answer changed on purpose

| Test | Before | Now | Why |
|---|---|---|---|
| `pq_manifests::the_quantum_profile_reads_develops_keylets` | a capped manifest under the quantum profile `Accepted` | `AcceptedProbation` (its ledger update then `UntrustedThrottled`, still counted as accepted) | Q5's tiers |

### Counts

| Run | Before (`8229f010`) | After (`78c20b75`) |
|---|---|---|
| lib, `--features pq` | 405 | **406** (+1) |
| lib, default | 387 | **388** (+1) |
| `pq_manifest_tiers` / `pq_unresolved` (pq) | — | 38 / 3 |
| `pq_manifests` (pq) | 11 | 11 (one answer changed, above) |
| full suite, `--features pq` (`--lib --bins --tests`) | 1,978 passed, 7 ignored | **2,020** passed (+42), 7 ignored |
| full suite, default | 1,911 passed, 6 ignored | **1,912** passed (+1), 6 ignored |
| failures, both builds | 502 | 502: the same five SDK-snapshot targets (`campaign27_vector`, `campaign28_vector`, `vault_vector`, `loan_broker_vector`, `loan_vector`) |
| `live_viewer` both builds; every example (`pq_unresolved_listen` new) | build | build |

The new tests passed on their first run. The "before" run with `--features pq` finished while I took a second, queued
job of mine off the lock's queue: I stopped its guard process in the run's last seconds (the run had already printed
its counts). The other runs had their guard throughout.

There is no red run against the old code for the new tests: they call entry points the old code does not have
(`SeenMessages`, `check_validation_blob`, the tiers). Instead `pq_unresolved` runs the old filter's rule on the same
messages beside the new one (0 counted against 30), and the drill does the same live (§5).


## 4. What is still not modelled

- **`fitsTemplate`** (Q5 `Manifest.cpp:74-190`, called by `deserializeManifest`): xrpld refuses, before building the
  object, bytes with an unknown or repeated field, a 3-byte VL length, a required field missing, or `sfVersion` written
  out at its default 0; and after it, a version other than 0, a malformed domain, or a signing key equal to the master.
  The engine's `split_manifest` is more lenient on all of these: a manifest only its own key holder could sign that way
  would be taken by the engine and refused by Q5. Small; not done here.
- **`applyGossip`'s ledger read** (Q5 `Manifest.cpp:703-742`): before applying a peer's newer manifest, Q5 reads the
  master's `Manifest` entry and applies the ledger's copy first when it is at least as new. The engine applies gossip
  without that read (the ledger's copy still wins at the next ledger read: the highest sequence wins).
- **Relaying and serving**: the engine relays and serves no manifest, so the "relayed", "not sent to new peers" and
  "deferred relay" parts are counted (`GossipReport::relayed`, `note_key_use`'s return), not acted on; `[overlay]
  max_untrusted_count` is fixed at 300; the peer charges are not modelled.
- **xrpld's concurrency shortcuts** (the shared-lock gating in `noteKeyUse`) are modelled for their effect only (the
  engine's cache is behind one lock); `sweepLive`'s order among masters with equal last use is by master bytes here,
  unspecified in xrpld.
- **`getListedKey`**: xrpld skips `noteKeyUse` for a listed but untrusted master too; the engine knows only one set
  (trusted = listed).
- **The OM fixes** above, until quantum takes them.
- **`pq_peer_listen.rs`** kept the gap of §1 here; closed later the same day (`55ef187d`, see §1).
- **The 30 s clear** in `live_viewer`: kept. A copy arriving after a clear is checked again (the drill counted 33 such),
  which costs a check and never double-counts (the tally keeps one vote per validator and ledger).


## 5. The drill

Lab write-up: `privnet/uov-unresolved-2026-12-09.md` in the post-quantum lab repository (script `uov-unresolved.sh`,
records, logs, and the transactions in its tx-log). In short:

- **Network.** XRPLF `xrpld` of `xrplf/alphanet-uov-falcon` @8b755aec22 (AlphaNet's code), three validators whose
  signing keys are UOV (every validation names its key by a 33-byte `F2`), QuantumUOV and OnChainManifests in genesis,
  network 24199, 127.0.0.1 only, the shared lock held throughout. AUF has neither `UNRESOLVED` nor the tiers; the
  listener ran the engine's Q5 tiers on it (`--rules tiers`).
- **Listener.** `examples/pq_unresolved_listen.rs`: n1 heard at once with its `TMManifests` held back, n2 heard 12 s
  late; trusted n1 and n2 (quorum 2 of 2), n3 left untrusted for the tiers; the same calls as `live_viewer`; a shadow of
  the old filter on the same frames.
- **Transactions.** The setup's six (three fundings, three `SetManifest` 253), sent as the listener started: all
  `tesSUCCESS`, in ledgers 7 and 8.
- **Result (the final run, 04:33 UTC, 9 of 9 checks).** n2's manifests came at 12.0 s: n1's and n2's `Accepted`, n3's
  `AcceptedProbation`. Before them, 12 validations (ledgers 6-9, three validators each) and 12 proposals were
  `Unsupported`, their reference unresolved, and handed back; their copies from n2 were checked again: **12 of 12
  validations counted, 12 of 12 proposals `Valid`**; none `Invalid`; none checked `Valid` twice between two clears.
  The old filter: **0 of the 12**. The engine's tally reached quorum on **33 ledgers, every one the network's
  validated ledger; with the old filter 29**: ledgers 6 to 9 missing, **among them 7 and 8, which hold the six
  transactions**. n3's first valid validation (a re-parsed copy, 14.3 s) promoted its manifest to the live tier.
- **First attempt (04:29 UTC).** The same results, but the listener failed one of its own checks: it called a
  validation "counted twice" when its second copy came after the filter's 30 s clear and was checked again (33 such),
  which `live_viewer` does too; the tally is per validator and ledger, so nothing was counted twice. The check now
  counts only two `Valid` checks between the same two clears, and a ledger counted with more validators than are
  trusted. Its six transactions are in the tx-log as their own run.

