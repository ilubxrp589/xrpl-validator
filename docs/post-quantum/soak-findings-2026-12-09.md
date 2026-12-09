# The AlphaNet soak's findings, acted on (branch `pq/algorithms`) — 2026-12-09

**Branch:** `pq/algorithms`, from `c66c58d2`. **Status:** a test branch: not merged, not deployed, not pushed.
**Commits:** `5815678c` (the merge of `pq/alphanet-live`), `55ef187d` (the listener's counting), `d7286d7e` (the
findings), and this log with the drill's transaction builder (`examples/pq_batch_pq_key_set.rs`). The lab's run: `privnet/soak-findings-drill-2026-12-09.md`
([ilubxrp589/xrpl-pq-lab](https://github.com/ilubxrp589/xrpl-pq-lab), local commit).

**Why.** The eight-hour AlphaNet soak ([`alphanet-soak-2026-12-09.md`](alphanet-soak-2026-12-09.md), branch
`pq/alphanet-live`) held the engine's mempool against what AlphaNet did with its real transactions and found four places
where they differed, all in how the mempool decodes a transaction: (1) an `MPTokenIssuanceCreate` with a
`MaximumAmount` refused; (2) a field the codec does not know skipped, so a genuine signature "failed"; (3) rippled 3.5.0's
`VaultCreate` fields undecodable; (4, post-quantum) a `Batch` holding a `PQKeySet` called forged. It also left the
listener's counting gap that `live_viewer` closed in `78c20b75`. This job folds the soak's branch into this one and acts
on each.

## Results at a glance

| | Result |
|---|---|
| The merge | `pq/alphanet-live` into `pq/algorithms`, a merge commit. **No file conflict** (disjoint files). **One semantic conflict**: the soak ran `38bb3f31`'s mempool and `b9da35c1`'s refuses 14 of its vectors earlier (12 of types the branch does not have, 2 with a `CounterpartySignature` outside `LoanSet`, all AlphaNet feature-branch types); the soak's test names each change instead of pinning the old verdicts (§1) |
| The listener | `examples/pq_peer_listen.rs` counts a validation from the **first copy checked `Valid`**, not the first copy heard; on the UOV network's real data, 30 of 30 validations heard before their manifests are counted from their later copies (the old rule: 0) (§2) |
| Finding 1 | **Fixed.** The transaction's own signature is checked over its **bytes** (as xrpld builds the signing data), not over the codec's re-encoding; `MaximumAmount` (7 and 16 digits) `Valid`, as AlphaNet applied it |
| Finding 2 | **Refused as xrpld refuses it.** A field the engine cannot read is `invalidTransaction: Unknown field (type T, field F)`, before any signature, as xrpld's `STObject::set` throws "Unknown field"; RPC `submit` answers `invalidTransaction` as xrpld's does. The engine and AlphaNet still disagree on such a transaction (the codec is behind), but the engine now says why |
| Finding 3 | Now the same refusal, at `SubscriptionDate` (the first unknown field in canonical order) |
| Finding 4 | **Fixed** (post-quantum). The outer signature over the bytes, and each inner `PQKeySet` through its own preflight and its `PQKeySignature` check inside the `Batch`'s preflight, per profile, as xrpld runs them: the five AlphaNet transactions `Valid` at their 46,633-drop floor; a forged, missing, short or other key's `PQKeySignature` `temINVALID_INNER_BATCH` |
| The codec switch | **Not done.** Switching `xrpl-core` to the SDK's 0.9.0 core compiles after a mechanical port, and 382 of the 502 snapshot failures would pass, but **84 tests that pass today fail**, in seven clusters, one of which **writes wrong MPT amounts into ledger state silently**: well beyond half a day, and in the ledger engine `main` shares (§4) |
| `main` | Findings 1-3 affect `main` (the same codec and the same signature path); finding 4 does not (no `pq`). Mainnet impact: RPC `submit` answers `temMALFORMED`, `live_viewer`'s feed shows `sig=FAIL` and counts it in `sig_fail`; no peer is charged, nothing is relayed, no ledger state is touched (§5) |
| Tests | Full suites, `--features pq`: **2,020 → 2,030** passed, 7 ignored; default: **1,912 → 1,914**, 6 ignored; failures **502 → 502**, the same five SDK-snapshot targets with the same counts. `pq_alphanet_mempool` 7 of 7, every judged vector now agreeing with AlphaNet; the listener's 2 example tests (§6) |
| The drill | AUF's code, a private network, 27 transactions each also judged by the engine's mempool: **23 agree, 2 documented, 0 mismatches**, all 27 as written before the run. `MaximumAmount` (7 and 16 digits, signed with secp256k1, Falcon-512, ML-DSA-44 and a UOV reference) `Valid` and applied; `IssuerEncryptionKey` and the closed-ended `VaultCreate` applied by xrpld and refused by the engine as an unknown field (the 2 documented); a `Batch` holding a UOV `PQKeySet` `Valid` and applied at 46,633 drops, its key then signing; one drop under, no, another key's, a flipped or a short `PQKeySignature`, and a flipped outer signature refused by both with the same codes (§7) |

## 1. The merge

`pq/alphanet-live` (`e1cc1000`, `db18c3d1`, `a897dc89` on `38bb3f31`) adds the soak listener's options
(`examples/pq_peer_listen.rs`), `tests/pq_alphanet_mempool.rs` with 194 real AlphaNet transactions, and its log.
`pq/algorithms` has four commits it lacks (`b9da35c1`, `8229f010`: the mempool against xrpld; `78c20b75`, `c66c58d2`:
the re-parse and the manifest tiers). The two touch disjoint files: **no textual conflict**.

**The semantic conflict.** The soak's test pinned the verdict `38bb3f31`'s mempool gave each vector live. `b9da35c1`'s
mempool refuses 14 of them earlier, as xrpld refuses them when it builds the transaction: 12 of types the branch does not
have ("Invalid transaction type N", AUF `STTx.cpp:57-69`; live, every field known, they were `Valid`) and 2 carrying a
`CounterpartySignature` on a type other than `LoanSet` (the template). All 14 are AlphaNet feature-branch types, in AUF
neither. Resolved in the merge commit: the test names each change on purpose (`changed_since_live`) and asserts their
counts; every judged vector's verdict was unchanged.

## 2. `examples/pq_peer_listen.rs`: counted from the first copy checked `Valid`

The listener checks every copy of a validation, but voted in its tally only the first time the bytes arrived
(`if seen.insert(…) { … tally.vote(…) }`), and that copy may have been `Unsupported`: a validator reference that named
no key yet. A later copy, after the manifest, resolved and was never counted: the gap `live_viewer` closed in `78c20b75`
(xrplf/quantum `a5c67f8`, `HashRouterFlags::UNRESOLVED`).

`SeenMessages` (`src/peer/seen.rs`) does not fit: it exists to **skip** copies and hand back the ones xrpld would parse
again, and this listener never skips a copy. So it votes through a second set (`counts_in_tally`: the first copy checked
`Valid`, once). The record still lists each validation once, under its first outcome; `validations_counted`,
`validations_counted_from_a_later_copy` and `v_later` events say how it was counted.

Tests (`cargo test -p xrpl-node --features pq --example pq_peer_listen`, 2): the UOV private network's 30 validations
(`pq_uov_2026-12-08.json`) heard before the manifests (`Unsupported`, listed, not counted), the three manifests by gossip,
the copies again: all `Valid`, **30 counted, each from its later copy**, all three validators on all ten ledgers; a
third copy not counted again; the old rule counts **0**. And the rule itself: only a `Valid` copy votes, once.

## 3. The findings

| # | What | Live (`38bb3f31`) | Now | xrpld | Became |
|---|---|---|---|---|---|
| 1 | `MPTokenIssuanceCreate` with `MaximumAmount` | `Invalid` ("encode_for_signing failed: invalid hex" for 7 digits; "signature verification failed" for 16) | `Valid` | applied | **fixed** |
| 2 | a field the codec does not know (`IssuerEncryptionKey`, Blob 35) | `Invalid("signature verification failed")` | `Invalid("invalidTransaction: Unknown field (type 7, field 35)")` | AUF knows it: applied. An xrpld without it: "Unknown field" | **refused as xrpld refuses it**; still a difference, documented (the codec is behind) |
| 3 | `VaultCreate` with `VaultKind`, `SubscriptionDate`, `RedemptionDate` | `Invalid("decode failed: …")` | `Invalid("invalidTransaction: Unknown field (type 2, field 75)")` | the same as 2 | as 2 |
| 4 | a `Batch` holding a `PQKeySet` | `Invalid("signature verification failed")` | `Valid`; forged inner `PQKeySignature` `temINVALID_INNER_BATCH` | applied; forged `temINVALID_INNER_BATCH` | **fixed** |

### Finding 1: the signing data from the bytes

`mempool/validate.rs` checked the transaction's own single signature over `encode_transaction_json(decode(blob), true)`.
The codec (`../XRPL Rust SDK`, 0.8.1) reads `MaximumAmount` base 10 (`decode.rs:289-298`, as rippled renders it) and
writes every UInt64 as hex (`encode.rs:182-193`): 1,000,000 cannot be written back, 1,000,000,000,000,000 is written as
another number. Now the signing data is `STX\0` ‖ the top-level fields less the not-signing ones, in canonical order,
**from the transaction's bytes** (`stobject::signed_fields`), as xrpld's `STTx::getSigningData` builds it and as the
multi-signer, role and batch-signer checks here already built theirs. The mempool no longer uses the codec's encoder at
all; the codec still decodes (for the gates and the fields it reports). Key-type dispatch, messages and the reference
handling are unchanged.

### Finding 2: a field the engine cannot read, refused as xrpld refuses it

xrpld deserializes a transaction before anything else and throws "Unknown field" at the first field it does not know
(`STObject::set`, AUF `STObject.cpp:246-251`; rippled 3.5.0 the same), before `getTxFormat`'s "Invalid transaction type"
(`STTx::readFields`, `STTx.cpp:98-110`); its `submit` answers `invalidTransaction` with the exception
(`Submit.cpp:141-153`). The engine's codec skipped such a field when it could size it and kept going, so the signature
was checked over the transaction without it and a genuine one was called forged.

Now, first (after the size checks): the transaction's fields are walked from its bytes at every depth (objects, arrays
and their members' headers), and the first field the engine cannot read refuses it:
`Invalid("invalidTransaction: Unknown field (type T, field F)")`, with no fields reported (`live_viewer` shows it
"undecoded", not `sig=FAIL`). "Can read" means: in the codec's definitions (`lookup_field_def_by_id`), or, with `pq`, one
of the profile's post-quantum fields (`PQPublicKeyType`, `PQPublicKeyData`, `PQPublicKey`, `PQKeySignature`, `PQKeyID`,
`Manifest`, `ManifestID`), which the engine reads itself. Bytes the walker cannot read at all still go to the codec, which
says why ("decode failed"). The RPC `submit` answers a reason that starts `invalidTransaction: ` as xrpld's does:
`{"error": "invalidTransaction", "error_exception": "Unknown field (type 7, field 35)"}` (before: `temMALFORMED`).

The engine and AUF still disagree on such a transaction: AUF knows `IssuerEncryptionKey` and applies it; the engine,
whose codec is behind rippled 3.5.0, refuses it as an xrpld without the field would. That is the honest answer for an
engine that cannot read the field; the fix for the disagreement itself is a newer codec (§4).

One existing answer changed with it: an AlphaNet `PQKeySet` judged under the quantum profile is now "Unknown field
(type 7, field 246)" (its `PQPublicKey` on AlphaNet's numbers is no field there), which is what `xrplf/quantum`'s xrpld
throws first; `b9da35c1` said "Invalid transaction type 242" (`tests/pq_uov.rs`).

### Finding 3

`VaultCreate`'s three fields of rippled 3.5.0 are unknown to the codec; the first in canonical order is
`SubscriptionDate` (UInt32 75), so such a transaction is now refused there, as finding 2, instead of "decode failed" when
the codec stopped at `VaultKind` (UInt8, which it cannot size).

### Finding 4: a `PQKeySet` inside a `Batch` (post-quantum)

xrpld lets a `Batch` hold a `PQKeySet` (only `SetManifest`, and before LendingProtocolV1_2 the vault and lending types,
are refused as inner transactions: AUF `Batch.cpp:320-336`, `xrplf/quantum` `Batch.cpp:326-343`), and `Batch::preflight`
runs each inner transaction's whole preflight (`xrpl::preflight`, AUF `Batch.cpp:375-391`); any failure makes the Batch
`temINVALID_INNER_BATCH`. For an inner `PQKeySet` that is `PQKeySet::preflight` (a key form of the profile's algorithm, a
`PQKeySignature` of its length, or else the key's own reference as the signer, which an inner transaction with its empty
`SigningPubKey` cannot be) and `PQKeySet::preflightSigValidated`, which verifies the `PQKeySignature` (the published key
over `SMT\0` ‖ the inner transaction's signed fields ‖ its `Account`): AUF for every `PQKeySet` (`PQKeySet.cpp:112-128`),
`xrplf/quantum` for an inner one only (`PQKeySet.cpp:114-131`: its top-level ones are verified in `STTx::checkSign`).

The engine read a `PQKeySet` from its bytes only at the top level (`pq_tx`); inside a `Batch` the codec skipped its
`PQPublicKey` and `PQKeySignature`, so the outer signature failed. Now: the outer signature is checked over the bytes
(finding 1's change), and the codec path's preflight takes `pq_tx::type_preflight` as its type hook (it passed a no-op),
which runs `PQKeySet::preflight` for an inner `PQKeySet` and, for one carrying the inner flag, verifies its
`PQKeySignature` (`tefBAD_SIGNATURE`, which the Batch's preflight turns into `temINVALID_INNER_BATCH`), under either
profile. The fee floor already counted the inner key's bytes: 10 + 10 + (10 + 46,593) + 10 = **46,633 drops** at base 10
for a UOV key, exactly what each of AlphaNet's five paid.

## 4. The codec: the SDK's 0.9.0 core, assessed and not switched

> **Done later the same day** (2026-12-09): the branch now builds on the SDK's own codec, one numbering per profile,
> with every group below fixed in the engine; findings 2 and 3 are read as xrpld reads them and agree. See
> [`codec-switch-2026-12-09.md`](codec-switch-2026-12-09.md). This section is kept as it was written.

The question: switch the root `xrpl-core` dependency from `../XRPL Rust SDK/crates/xrpl-core` (0.8.1) to
`{ path = "../wt-sdk-algos/crates/xrpl-core", package = "halcyon-xrpl-core" }` (0.9.0 and the post-quantum work,
`pq/algorithms` @`dbda0fb`), which knows rippled 3.5.0's fields (findings 2 and 3) and writes the base-10 UInt64 fields
back (finding 1), if the API differences are contained.

**What was done** (on the build machine, then reverted; nothing of it is committed):
- the port, by script: the 95 calls `encode_transaction_json(x, bool)` (0.9.0: `encode_transaction_json(x)` and
  `encode_for_signing(x)`), the secret of `derive_keypair` (`Zeroizing<Vec<u8>>`) in 23 test sites, `Seed`'s and
  `Keypair`'s now-private fields (`Seed::from_bytes`, `as_bytes()`, `public_key()`) in `peer/identity.rs`, `paths.rs` and a
  test; then **3 compile errors**: `Keypair::sign`/`verify` are gone. 0.9.0's `sign_message` hashes a secp256k1 message
  itself, while the old `sign` took the message **as the digest** (the callers pass SHA-512Half of the signing data):
  mapping one onto the other would have double-hashed every handshake and validation signature, so the curves were called
  directly. Then both builds compiled (`xrpl-ledger` unchanged). That part is contained;
- both full suites. `--features pq`: **2,335 passed, 198 failed** (against 2,030 / 502): **382 of the 502 snapshot
  failures pass** (`loan_vector` whole, most of `vault`, `loan_broker`, `campaign27`, `campaign28`), and **84 tests that
  pass today fail**. Default: 2,232 / 184, the same picture.

**What blocks it: the 84, in seven clusters, none an API difference**

| # | Cluster | Tests | Where |
|---|---|---|---|
| 1 | **`canon_for_encode` writes `MaximumAmount`, `OutstandingAmount`, `MPTAmount` and `LockedAmount` as 16 hex digits** (a workaround for 0.8.1's encoder, `crates/xrpl-ledger/src/ledger/canon.rs:25`, `:55-62`). 0.9.0 reads those four base 10: an error where the hex has a letter, and **a different number, silently, where it has none** (one inspected: `MaximumAmount` 100 written `…0064`, read back as 64: `0x40` in the post-state bytes) | 45: 33 errors, 12 post-state byte mismatches (`campaign18` 27, `campaign25` 9, `escrow_create` 6, `campaign20`, `campaign23`, `large330` 1 each) | the ledger engine: every MPT object it re-encodes |
| 2 | **An unknown name is refused.** 0.8.1's encoder skipped a JSON key that is no field; 0.9.0 answers `UnknownField`: the engine's JSON carries `Accepted` | 8 (`campaign23` 4, `campaign26` 2, `campaign20`, `credential` 1 each) | the ledger engine's object JSON |
| 3 | **A ledger record's `TransactionResult` is not found** after 0.9.0's decode | 5 lib tests (`peer_fetch`, `peer_ledgers`, `peer_source`) | the peer ledger path |
| 4 | **`secp256k1::sign` refuses a digest that is not 32 bytes** (0.8.1 signed what it was given) | 1 lib test (`peer::identity`) | the node identity |
| 5 | **`encode_for_signing` returns `STX\0` ‖ the fields**; 0.8.1's `encode_transaction_json(x, true)` returned the fields alone: every caller that adds a prefix (single, `SMT\0`, batch data) double-prefixes | 13 (`mempool_checks` 9, `mempool_pq` 3, `pq_verify` 1) | the tests' signing data (the mempool itself no longer encodes) |
| 6 | **Numbering by profile.** 0.9.0 refuses an AlphaNet transaction (`NetworkID` 24100) under the develop definitions, decode included, and AlphaNet's post-quantum fields (VL 245-247, …) are unknown there; the engine would need `Definitions::alphanet()` under its AlphaNet profile (also for private networks of AUF's code, such as 24199, which `NetworkID` alone does not name) in the mempool, `live_viewer`'s feed and every test that decodes AlphaNet blobs. And develop's definitions include `xrplf/quantum`'s post-quantum fields, which rippled 3.5.0 does not know: the unknown-field rule (§3) would have to leave them out without `pq` | 11 with `pq` (`pq_alphanet_mempool` 7, `pq_uov` 2, `pq_verify`, `mempool_pq` 1 each); 1 more without (`pq_drop_or_log`) | the mempool, the feed, the tests |
| 7 | A test that pins 0.8.1's codec on purpose (the base-10 field written back) | 1 (`mempool_checks`) | expected to flip |

Clusters 1-3 are in the ledger engine, which computes and hashes state, and which `main` shares. Each needs its own
investigation against the replay vectors (cluster 1 is a one-line change of the table, but the silent case shows that
every 0.8.1 quirk the engine compensates for has to be found first), and cluster 6 is a design change of how the engine
chooses numberings. That is well beyond half a day, so the dependency stays on `../XRPL Rust SDK`, and findings 2 and 3
stay documented differences until the codec is switched. The scripted port (a patch) and the full
lists are kept with the lab's git-ignored evidence of this job.

## 5. For the owner of `main` (the live validator)

`main` (@`06e348b8`) builds the same codec (`../XRPL Rust SDK`, root `Cargo.toml:12`) and checks a transaction's own
signature the same way (`mempool/validate.rs:43`, `:117`: decode, then re-encode for signing). Nothing here changes
`main`.

| Finding | On `main`? | Mainnet impact |
|---|---|---|
| 1 `MPTokenIssuanceCreate` + `MaximumAmount` | **yes, today**: `MPTokensV1` is enabled on mainnet | Such a transaction submitted to the engine's RPC is answered `temMALFORMED` (`rpc/handlers.rs:88`); relayed by a peer, `live_viewer`'s feed shows `sig=FAIL` (`bin/live_viewer.rs:2930`) and counts it in `sig_fail` (`:1384`). Nothing else: peers' transactions are not relayed, no peer is charged, and the mempool's verdict touches no ledger state (the ledger engine re-encodes MPT objects through `canon_for_encode`, which writes these fields as 0.8.1 needs) |
| 2 a field newer than the codec | **yes, from the day such a field appears on mainnet** (`IssuerEncryptionKey` with ConfidentialTransfer, `Sponsor`/`SponsorFlags` with Sponsor, …) | the same: `temMALFORMED`, `sig=FAIL` (a genuine signature reported as failed) |
| 3 `VaultCreate` with 3.5.0's fields | **yes, once LendingProtocolV1_1 is enabled on mainnet** | the same, "decode failed" |
| 4 `PQKeySet` inside a `Batch` | no: `main` has no `pq`, and `PQKeySet` is no mainnet type | none |

The fix for 1 and 4 is this branch's: check the signature over the transaction's bytes (`d7286d7e`, `mempool/validate.rs`,
a few lines, no codec change), and the unknown-field refusal for 2 and 3. A switch to a codec that knows rippled
3.5.0's fields is the fix for 2 and 3 themselves, with §4's clusters to work through first.

## 6. Tests

All builds and tests ran on the separate build machine, from a copy synced without `--delete` and checked against the
local tree (a dry run listing no file), each cargo command under the shared build lock and the RAM and disk guard.

| Test | Checks |
|---|---|
| `pq_alphanet_mempool` (pq, 7; merged) | every vector against the verdict it got live, each change on purpose named and counted (12 types `b9da35c1` refuses, 10 finding 1 now `Valid`, 1 finding 4 now `Valid`, 70 now an unknown field); **every judged vector agrees with AlphaNet**; every post-quantum-signed one (findings 1 and 4 included) `Valid`, its forgery refused, refused before its amendment, a UOV one with no entry held; finding 1 (7 and 16 digits, every key type) `Valid` while the codec still cannot write the field back; finding 2 the unknown field (7, 35); finding 3 the unknown field (2, 75); finding 4 on **all five live Batches** (four added in `pq_alphanet_batch_pq_key_set_2026-12-09.json`): `Valid` with no ledger entry, `Valid` at the 46,633-drop floor and held at base 11, outer or inner signature flipped refused, QuantumUOV off `temINVALID_INNER_BATCH`, the quantum profile an unknown field. A vector whose live check failed before it read its key's entry gets the `PQPublicKey` entry a later vector read, when that entry's `PreviousTxnLgrSeq` is at or below the vector's ledger (unchanged since) |
| `mempool_pq::a_pq_key_set_inside_a_batch_under_both_profiles` (pq) | made with real keys, both profiles: a UOV (AlphaNet) and an ML-DSA-44 (quantum) `PQKeySet` inside a Batch `Valid` at the floor, one drop under held; a forged, missing, 134-byte or other key's `PQKeySignature` `temINVALID_INNER_BATCH`; the outer signature forged refused; before QuantumUOV `temINVALID_INNER_BATCH`; a UOV key form under the quantum profile `temINVALID_INNER_BATCH` |
| `mempool_checks::the_signature_covers_the_bytes_and_an_unknown_field_is_refused` (both builds) | the default build (the codec `main` builds with): `MaximumAmount` 1,000,000 and 1,000,000,000,000,000 `Valid`, a flipped byte refused; an unknown field at the top and inside a `Memo` refused as `invalidTransaction: Unknown field`, no fields reported; the same Payment without it `Valid` |
| `stobject` lib test (both builds) | the walk finds the first unknown field at any depth, array members' headers included |
| `pq_peer_listen` example tests (pq, 2) | §2 |

**An existing answer changed on purpose:** `pq_uov::referee_uov_transactions_from_xrpld`, an AlphaNet `PQKeySet` under
the quantum profile: "Invalid transaction type 242" → "Unknown field (type 7, field 246)" (§3, finding 2).

| Run | Before (`c66c58d2`) | After (`d7286d7e`) |
|---|---|---|
| full suite, `--features pq` (`--lib --bins --tests`) | 2,020 passed, 502 failed, 7 ignored | **2,030** passed (+10: `pq_alphanet_mempool` 7, `mempool_pq` 1, `mempool_checks` 1, lib 1), 502 failed, 7 ignored |
| full suite, default | 1,912 passed, 502 failed, 6 ignored | **1,914** passed (+2: `mempool_checks` 1, lib 1), 502 failed, 6 ignored |
| failures | `campaign27_vector` 141, `campaign28_vector` 278, `vault_vector` 52, `loan_broker_vector` 16, `loan_vector` 15 | the same five, the same counts |
| `pq_peer_listen` example tests | — | 2 |
| `live_viewer` both builds; every example (`pq_batch_pq_key_set` new) | build | build |

The "before" is a run in this session on the build copy at `c66c58d2` (checked against the commit). **Red, then green:**
at the merge commit the soak test passed with the findings pinned as they were live (findings 1 and 4 refused, 7 of 7);
after `d7286d7e` its old finding assertions failed (6 of 7) and were rewritten to the new behaviour. The counts of
changed verdicts it asserts (12, 10, 1, 70) were read from a diagnostic run over every vector before they were written
in; `pq_uov`'s changed expectation was found by the full suite. The new tests passed on their first run.

## 7. The drill

Lab write-up: `privnet/soak-findings-drill-2026-12-09.md` in the post-quantum lab repository (driver
`soak_findings_drill.py`, network `soak-findings.sh`, the records, the console, and the transactions in its tx-log, each
with its screenshot). In short:

- **Network.** XRPLF `xrpld` of `xrplf/alphanet-uov-falcon` @8b755aec22 (AlphaNet's code), the mempool drill's network
  (three validators on UOV signing keys, network 24199, 127.0.0.1 only, the shared lock held throughout, every `xrpld`
  stopped by its PID), with MPTokensV1, SingleAssetVault, LendingProtocol, LendingProtocolV1_1 and ConfidentialTransfer
  also in genesis.
- **Engine.** `pq_mempool_check` built from `d7286d7e` (debug, feature `pq`), the check of each transaction against the
  validated ledger before it went to xrpld; the `Batch`es built by `examples/pq_batch_pq_key_set.rs` (this commit: the
  SDK's tool signs a `PQKeySet` only at the top level). Every expected result, xrpld's and the engine's, was written in
  the driver before the run.
- **Result: 27 rows (25 compared, the other 2 the Batch's inner transactions), 23 agree, 2 documented, 0 mismatches,
  27 of 27 as expected.**

| Rows | xrpld | Engine | |
|---|---|---|---|
| M1-M5: `MPTokenIssuanceCreate`, `MaximumAmount` 1,000,000 / 1,000,000,000,000,000 / 1,234,567, signed with secp256k1, Falcon-512, ML-DSA-44, a UOV reference | `tesSUCCESS` | `Valid` | agree (live: `Invalid`) |
| M6: one of them forged | `invalidTransaction` | "signature verification failed" | agree |
| F1: `MPTokenIssuanceSet` with `IssuerEncryptionKey` (on an issuance that can hold confidential balances, F0) | `tesSUCCESS` | `invalidTransaction: Unknown field (type 7, field 35)` | **documented**: the codec does not know the field |
| F2: F1 forged | `invalidTransaction` (the signature) | the unknown field | agree |
| V2: `VaultCreate`, open-ended, none of the new fields | `tesSUCCESS` | `Valid` | agree |
| V1: `VaultCreate`, closed-ended (`VaultKind` 1, the two dates) | `tesSUCCESS` | `invalidTransaction: Unknown field (type 2, field 75)` | **documented** |
| V3: V1 forged | `invalidTransaction` | the unknown field | agree |
| B1: `Batch` by a secp256k1 account holding a UOV `PQKeySet` (with its 135-byte `PQKeySignature`) and a `SetRegularKey`, 46,633 drops; its two inner transactions applied | `tesSUCCESS` | `Valid` | agree (live: "signature verification failed") |
| B8: the key B1 published signs a Payment as the account's regular key | `tesSUCCESS` | `Valid` | agree |
| B2: B1 at 46,632 drops | `telINSUF_FEE_P` | `Held: telINSUF_FEE_P` | agree |
| B3-B6: the inner `PQKeySignature` missing, by another UOV key, one byte flipped, 134 bytes (the outer signed over each) | `temINVALID_INNER_BATCH` | `Invalid: temINVALID_INNER_BATCH` | agree, the same code |
| B7: B1's outer signature flipped | `invalidTransaction` | "signature verification failed" | agree |
| A1-A4, P1: fundings, a UOV key published | `tesSUCCESS` | `Valid` | agree |

The SDK decoded the example's `Batch` and wrote back the same bytes and ID, and verified its outer signature, before it
was sent. One label in the record was corrected after the run (B1-B7 were marked signed by the SDK's tool; they were
built by the engine's example): noted in the record.

## What is left

- **The codec** (§4): findings 2 and 3 stay documented differences until the engine builds with a codec that knows rippled
  3.5.0's fields; §4 lists what that switch must work through first. Since done:
  [`codec-switch-2026-12-09.md`](codec-switch-2026-12-09.md).
- **A `Batch` holding a `SetManifest`** under OnChainManifests is refused as xrpld refuses it; before OnChainManifests the
  inner envelope's own preflight refuses it too. Not drilled.
- **`fitsTemplate`** for transactions (the full template of each type) is still not run; the unknown-field rule is the
  part of deserialization that decides findings 2 and 3.
- The listener's record lists a validation under its first outcome; a consumer that wants every outcome reads the
  `v_later` events.

## How to reproduce

```sh
# Sibling checkouts as in uov-2026-12-08.md §14.
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0
cargo test -p xrpl-node --features pq --test pq_alphanet_mempool --test mempool_pq --test mempool_checks -- --test-threads 1
cargo test -p xrpl-node --test mempool_checks
cargo test -p xrpl-node --features pq --example pq_peer_listen
cargo build -p xrpl-node --features pq --example pq_mempool_check --example pq_batch_pq_key_set
# the drill (the lab's privnet/soak-findings.sh, with both binaries in its bin folder), under the shared lock
DATE=2026-12-09 bash privnet/soak-findings.sh
```
