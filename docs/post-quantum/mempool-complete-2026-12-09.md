# The mempool, complete against xrpld: every signature, the preflight and preclaim subsets, the fee floor (branch `pq/algorithms`) — 2026-12-09

**Branch:** `pq/algorithms`, from `38bb3f31`. **Status:** a test branch: not merged, not deployed, not pushed.
**Commits:** `b9da35c1` (the code and the tests) and this log. The lab's run: `privnet/mempool-drill-2026-12-09.md` ([ilubxrp589/xrpl-pq-lab](https://github.com/ilubxrp589/xrpl-pq-lab), local commit `1c76288`).

**Why.** The mempool drill of 8 December ([`mempool-drill-2026-12-08.md`](mempool-drill-2026-12-08.md)) ran every
transaction of a private network of XRPLF `xrpld` through the engine's mempool and compared the verdicts: 58 of 68
agreed and 10 differed, every one a known gap. The mempool checked a transaction's own signature and the post-quantum
rules; it verified no multi-signature and no role signature, ran no preflight, no fee floor and no account check, and
refused fees above 10 XRP. This job closes those gaps, so the mempool agrees with xrpld on every transaction, not only on
the checks it had.

**The rules followed** are xrpld's, in xrpld's order: XRPLF `xrplf/alphanet-uov-falcon` @`8b755aec22` ("AUF", what
AlphaNet runs) under the engine's AlphaNet profile, `xrplf/quantum` @`683bd971f0` ("Q") under the other one, and rippled
**3.5.0** (tag `3.5.0`, the mainnet release) for classic keys without feature `pq`. Every citation is a `file:line` in
AUF unless it says otherwise. 3.5.0 was read for every rule used here (`STTx.cpp`, `Sign.cpp`, `Batch.h`, `HashPrefix.h`,
`apply.cpp`, `Transactor.cpp`, `applySteps.cpp`, `Batch.cpp`, `PaymentChannelClaim.cpp`, `TxFlags.h`, `TER.h`,
`features.macro`, `transactions.macro`, `sfields.macro`): `Sign.cpp`, `Batch.h` and `HashPrefix.h` are identical to AUF's;
`STTx.cpp` differs only by the key lookup that verifies post-quantum references; the result codes are the same numbers.

## 1. The ten differences, and what each became

| Row (8 Dec) | xrpld | Engine then | Engine now | Became |
|---|---|---|---|---|
| M3: a forged Falcon multi-signer | `invalidTransaction` "Invalid signature on account …" | `Valid` | `Invalid` "Invalid signature on account …" | **fixed**: every multi-signer verified (§3) |
| Bt2: a forged ML-DSA-44 `BatchSigner` | `invalidTransaction` "Invalid signature." | `Valid` | `Invalid` "Invalid signature." | **fixed**: every batch signer verified (§3) |
| C2: a forged Falcon channel-claim signature | `temBAD_SIGNATURE` | `Valid` | `Invalid` "temBAD_SIGNATURE: …" | **fixed**: the claim's preflight (§4) |
| O5: a secp256k1-signed `PQKeySet` before QuantumUOV | `temDISABLED` | `Valid` | `Invalid` "temDISABLED: …" | **fixed**: the type's amendment (§4) |
| U1, F1, F2: one drop under the fee | `telINSUF_FEE_P` | `Valid` | `Held` "telINSUF_FEE_P: Fee insufficient." | **fixed**: the fee floor at the base load (§5) |
| F7: a `SetManifest` whose master has no account | `terNO_ACCOUNT` | `Valid` | `Held` "terNO_ACCOUNT: …" | **fixed**: the account check (§5) |
| U10: a key published in xrpld's open ledger only | applied | `Held` (`terNO_PQ_KEY`) | the same | **documented**: the engine has no open ledger (§8) |
| F3: a fee of 10.000001 XRP | applied | `Invalid` "fee too high" | the same, the reason naming the policy | **documented local policy**, now configurable (§7) |

**The drill, run again** (§11) on the same two private networks with the same transactions and 41 more: **107 of 109
compared agree, 2 documented (U10, F3), 0 mismatches.**

## 2. xrpld's order, and the mempool's

A transaction submitted to xrpld (`submit`, `Submit.cpp`) or relayed by a peer (`PeerImp::handleTransaction`) goes
through the same steps; the mempool runs them in the same order, each refusal answered as xrpld answers it (§6).

| # | xrpld | Where | The mempool | Module |
|---|---|---|---|---|
| 0 | build the `STTx`: size, the template, a Batch's inner transactions (at most 8, none a Batch) | `STTx.cpp:79-94`, `:839-877` | the codec decodes it (or, for `PQKeySet` and `SetManifest`, the field reader); duplicate fields; the role fields' placement and a Batch's shape | `validate.rs`, `stobject.rs`, `preflight::structure` |
| 1 | an inner Batch transaction alone: never valid | `checkValidity`, `apply.cpp:127-135` | the same, first | `preflight::is_inner_batch_txn` |
| 2 | a `SetManifest` envelope before its amendments: refused for now | `apply.cpp:137-143` | unchanged (`Held`) | `pq_tx.rs` |
| 3 | the amendment gates: ML-DSA-44 before Quantum, Falcon before QuantumFalcon, a UOV reference before QuantumUOV | `apply.cpp:145-186` | unchanged | `validate.rs`, `pq_tx.rs` |
| 4 | **`STTx::checkSign`**: the transaction (single or multi), `CounterpartySignature`, `SponsorSignature`, the `BatchSigners`; an unresolved reference deferred | `STTx.cpp:250-386`, `:623-837` | **all of it**, every key type; before: the transaction's single signature only | `sign.rs` (+ the codec path in `validate.rs`) |
| 5 | `passesLocalChecks`: memos, empty account fields, pseudo transactions, MPT amounts, a Batch's inner transactions | `STTx.cpp:926-1120` | **all but the MPT-amount rule** | `preflight::local_checks` |
| 6 | **preflight** (`invokePreflight`): the type's amendment, `checkExtraFeatures`, `preflight1`/`preflight0`, `preflightUniversal`, the type's `preflight`, `preflight2`, `preflightSigValidated` | `Transactor.h:687-714`; `Transactor.cpp:68-346` | **the subset in §4** | `preflight.rs`, `pq_tx.rs` |
| 7 | **preclaim**: `checkSeqProxy`, `checkPriorTxAndLastLedger`, `checkSponsor`, `checkPermission`, `checkSign` (signer lists, references: `terNO_PQ_KEY`), `calculateBaseFee` + `checkFee`, the type's `preclaim` | `applySteps.cpp:157-213`; `Transactor.cpp:455-1173` | **the subset in §5**: the account, a used sequence, an unresolved reference, the fee floor, the balance | `preclaim.rs` |
| 8 | the open ledger: `TxQ` (queue, fee escalation), `doApply` | `TxQ.cpp`, `apply.cpp` | not run: no open ledger, no consensus (§8) | — |

## 3. Signatures: every signature object, every key type

`sign::check_sign` is `STTx::checkSign` (`STTx.cpp:277-330`) on the transaction's bytes: the field reader
(`stobject.rs`, now in every build, extended from `pq_tx`'s to every serialized type xrpld has: PathSet, Issue,
XChainBridge, the wide integers) builds exactly the bytes xrpld signs, whatever fields the codec knows.

| Object | Signing data | xrpld |
|---|---|---|
| the transaction, single | `STX\0` ‖ the signed fields | `checkSingleSign`, `STTx.cpp:659-670` |
| the transaction, multi | `SMT\0` ‖ the signed fields ‖ the signer's account | `checkMultiSign`, `:805-837`; `startMultiSigningData` / `finishMultiSigningData`, `Sign.cpp:140-147`, `Sign.h:127-131` |
| `CounterpartySignature` | the same data with `CPT\0` / `CPM\0` once **fixCleanup3_4_0** is enabled, `STX\0` / `SMT\0` before | `:304-311`; `signingPrefix`, `Sign.cpp:53-73` |
| `SponsorSignature` | `SPN\0` / `SPM\0` once fixCleanup3_4_0 is enabled, `STX\0` / `SMT\0` before | `:313-320` |
| a `BatchSigner`, single | `BCH\0` ‖ the outer account ‖ the outer sequence (or ticket) ‖ the flags ‖ the number of inner transactions ‖ their IDs ‖ the batch signer's account | `checkBatchSingleSign`, `:673-687`; `serializeBatch`, `Batch.h:14-28` |
| a `BatchSigner`, multi | the same ‖ each signer's account | `checkBatchMultiSign`, `:773-802` |

The signed fields are the top-level fields less `kNotSigning` (TxnSignature, Signature, MasterSignature,
CounterpartySignature, SponsorSignature, Signers, BatchSigners, and the profile's PQKeySignature), sorted by type and
field. A multi-signature follows `multiSignHelper` (`:689-770`): 1 to 32 signers, sorted by account, no repeat, none of
them the transaction's initiator (its `Delegate` when it has one, `getInitiator`, `:901-913`), each verified; the
messages are xrpld's ("Invalid signature on account r….", "PQ key reference does not match key. Account r….",
"Unsorted Signers array.", "Duplicate Signers not allowed.", "Invalid multisigner.", "Invalid Signers array size.",
"Empty SigningPubKey.", "Cannot both single- and multi-sign."), role ones prefixed "Counterparty: " or "Sponsor: " as
xrpld prefixes them. At most 24 batch signers are read (`kMaxBatchSigners`, `Protocol.h:487`), before any is verified.

**Every key type** (`sign::verify_key` = `verifyAnyKey`, `STTx.cpp:491-537`): secp256k1 (over SHA-512Half of the data)
and Ed25519 in every build; with `pq`, ML-DSA-44 (Quantum), Falcon-512 (QuantumFalcon), and an `F1` account reference
resolved in the state (`pq_tx::verify_any_key`: a UOV key on AlphaNet's rules, an ML-DSA-44 key under Q), a publishing
`PQKeySet`'s own key resolving its own reference in every signature it carries (`:284-297`). A reference the state
cannot resolve is not verified (`PQReferencePolicy::Defer`, `:519-526`) and holds the transaction at preclaim.

**The era of a role signature** is read from the rules (`fixCleanup3_4_0` in the Amendments object). When the rules are
unknown (no ledger read yet), either era's prefix is taken: the mempool never refuses for a rule it cannot see.

**Signer lists are not checked.** xrpld checks a multi-signature's signers against the account's `SignerList`
(`tefBAD_QUORUM`, `tefBAD_SIGNATURE`, `tefNOT_MULTI_SIGNING`), and a single signer against the master or regular key
(`tefBAD_AUTH`, `tefMASTER_DISABLED`), in **preclaim's** `checkSign` (`Transactor.cpp:1121-1330`), a stage after the
signature check; the mempool keeps to the signatures, as the brief asked ("only if xrpld does them at the same stage").

The transaction's own single signature is still verified on the codec path (its JSON re-encoded), as before; the byte
path then checks the rest, so no signature is verified twice. Its failure keeps the reason "signature verification
failed".

## 4. The preflight subset

| Check | xrpld | Result |
|---|---|---|
| The transaction type's amendment (`transactions.macro` `.amendment`; the table per branch: 3.5.0 still gates AMM on `featureAMM` and has XChainBridge, the post-quantum branches do not) | `Transactor.h:693-696` | `temDISABLED` |
| A type the branch does not have (since 2026-12-23 AlphaNet's other types are no longer among them: `second-signer-2026-12-23.md`) | `STTx.cpp:57-69` | `Invalid` ("Invalid transaction type N") |
| `checkExtraFeatures`: `PQKeySet` needs QuantumUOV (AUF); a channel claim's CredentialIDs need Credentials | `PQKeySet.cpp:43-47`; `PaymentChannelClaim.cpp:30-34` | `temDISABLED` |
| `Delegate`: PermissionDelegationV1_1; not the account itself; on AlphaNet's profile since 2026-12-23 only on a type that may be delegated (`firewall-and-delegates-2026-12-23.md`) | `Transactor.cpp:237-254` | `temDISABLED`, `temBAD_SIGNER`, `temINVALID` |
| **`NetworkID`**: at or below 1024 none; above, present and equal | `:77-99` | `telNETWORK_ID_MAKES_TX_NON_CANONICAL`, `telREQUIRES_NETWORK_ID`, `telWRONG_NETWORK` (held) |
| Flags: the universal mask for every type whose transactor defines no mask of its own; `tfBatchMask`, `tfPaymentChannelClaimMask` | `:109-114`; `TxFlags.h:43-46`, `:125-128`, `:197-202` | `temINVALID_FLAG` |
| A zero account; a fee not XRP, negative or above 100 billion XRP | `:259-272` | `temBAD_SRC_ACCOUNT`, `temBAD_FEE` |
| A ticket with AccountTxnID | `:283-284` | `temINVALID` |
| The inner flag without BatchV1_1, or off an inner transaction | `:286-294` | `temINVALID_FLAG`, `temINVALID_INNER_BATCH` |
| **`PaymentChannelClaim`**: positive XRP amounts, the balance within the amount, not close and renew, and **the claim signature** over `CLM\0` ‖ channel ‖ drops with an enabled key (ML-DSA-44, Falcon, never UOV); CredentialIDs 1-8, none zero, no repeat | `PaymentChannelClaim.cpp:42-89`; `CredentialHelpers.cpp:132-165` | `temMALFORMED`, `temBAD_AMOUNT`, `temBAD_SIGNATURE` |
| **`Batch`**: one mode flag; 2 to 8 inner transactions; each a `RawTransaction` (fixBatchV1_2), unique, not a vault or lending type (before LendingProtocolV1_2), not a SetManifest (OnChainManifests), with the inner flag, no TxnSignature, Signers or key (its role objects too), fee 0, passing its own preflight, Sequence xor TicketSequence, no repeated sequence (all-or-nothing, until-failure); then **the batch signers are exactly the inner accounts other than the outer one** (initiators, counterparties, co-signing sponsors), sorted, once each | `Batch.cpp:225-537` | `temINVALID_FLAG`, `temARRAY_EMPTY`, `temARRAY_TOO_LARGE`, `temMALFORMED`, `temREDUNDANT`, `temINVALID_INNER_BATCH`, `temBAD_SIGNATURE`, `temBAD_SIGNER`, `temBAD_REGKEY`, `temBAD_FEE`, `temSEQ_AND_TICKET` |
| `SetRegularKey`: not the account itself | `SetRegularKey.cpp:37-47` | `temBAD_REGKEY` |
| `PQKeySet` (pq): one of key and key id; a PQKeySignature only with a key, of the algorithm's length; a key form of the profile's algorithm; without a PQKeySignature, signed by the key's own reference | AUF `PQKeySet.cpp:62-110`; Q `PQKeySet.cpp:62-104` | `temMALFORMED` |
| `PQKeySignature` (pq): Q at ingress, AUF in `preflightSigValidated` | Q `STTx.cpp:317-324`; AUF `PQKeySet.cpp:112-128` | `Invalid` ("PQKeySignature: Invalid signature.", as before) |
| `SetManifest` (pq) that is not the canonical envelope | `SetManifest.cpp:216-233` | `temMALFORMED` |

**Not run** (each would only refuse more; the mempool never refuses what xrpld accepts by leaving them out): the full
SOTemplate of each type; the per-type preflight of every other type; the flag masks of the 24 other types that define
their own (Payment among them); `preflightUniversal` (fixCleanup3_2_0's amount rule); a Delegate's permission table (AlphaNet's profile has it since 2026-12-23)
(`temINVALID`); the Sponsor fields (the engine's codec cannot decode `Sponsor`, `SponsorFlags` or `SponsorSignature`
today, so such a transaction is refused at decode: §9); the local MPT-amount rule.

**The rules** come from the Amendments object the engine read last (`amendment_guard::enabled`: the native shadow's
ledger, or the ledger `pq_mempool_check` pinned; tests and tools can force a set, `context::force_amendments`). With no
ledger read yet (a build without the native shadow) the rules are unknown and every rule-dependent check is skipped.

## 5. The preclaim subset: the account, the sequence, the fee floor, the balance

In `invokePreclaim`'s order (`applySteps.cpp:157-213`), against the state the mempool reads (§8):

| Check | xrpld | Result |
|---|---|---|
| The account exists | `checkSeqProxy`, `Transactor.cpp:709-716`; for a `SetManifest`, also `SetManifest.cpp:279-286` | `terNO_ACCOUNT` (held) |
| A Sequence and a TicketSequence | `:729-734` | `temSEQ_AND_TICKET` |
| A sequence below the account's | `:744-746` | `tefPAST_SEQ` |
| A reference no entry resolves | `checkPQKeyReferences`, `:988-1025` | `terNO_PQ_KEY` (held, as before) |
| **The fee floor** at the base load: `calculateBaseFee`, unscaled | `checkFee`, `:522-553` | `telINSUF_FEE_P` (held) |
| The fee payer (the initiator: the `Delegate` when there is one) holds the fee | `:555-623` | `terNO_ACCOUNT`, `terINSUF_FEE_B` (held) |

**`calculateBaseFee`**, by type, in drops (base = the ledger's `BaseFeeDrops`, or `BaseFee` before XRPFees):

| Transaction | Floor | xrpld |
|---|---|---|
| any | base × (1 + its Signers + its SponsorSignature's Signers) | `Transactor.cpp:455-480` |
| `AccountDelete`, `AMMCreate`, `LedgerStateFix` | one owner reserve (`ReserveIncrementDrops`), in place of the base fee | `calculateOwnerReserveFee`, `:492-510` |
| `EscrowFinish` with a fulfillment | + base × (32 + bytes / 16) | `EscrowFinish.cpp:162-181` |
| `SetRegularKey` signed by the master key | 0 while `lsfPasswordSpent` is clear | `SetRegularKey.cpp:17-35` |
| `LoanSet` | + base × its counterparty's signatures | `LoanSet.cpp:190-215` |
| `Batch` | base + its own + each inner transaction's + base × each batch signature | `Batch.cpp:65-176` |
| `PQKeySet` (pq) publishing a key | AUF: + 1 drop per key-form byte (46,603 for a UOV key at base 10); Q: + base × bytes / 10 (1,324 for ML-DSA-44) | AUF `PQKeySet.cpp:50-60`; Q `:46-61` |
| `SetManifest` envelope (pq) | pinned to base × (100 + 10 × manifest bytes), held when it differs (as before) | `SetManifest.cpp:183-213`, `:488-508` |

Not modelled: `LoanPay` (its fee depends on the loan entry), `EscrowCreate` with smart-escrow bytecode and
`EscrowFinish`'s gas (SmartEscrow, not supported in AUF), the confidential MPT types: each gets the default floor, which
is lower, so the mempool never refuses one xrpld accepts.

**Load: the floor is xrpld's at the base load, deliberately.** xrpld's minimum is `calculateBaseFee` scaled by the load
factor (`minimumFee`, `Transactor.cpp:513-520`; `scaleFeeLoad`), which is 1 on an idle server; above that, the open
ledger's fee escalation (`TxQ`) decides between applying, queuing (`terQUEUED`, relayed) and refusing. The engine tracks
no load and has no open ledger, and a server's load is its own (two xrpld under different load disagree the same way).
So the mempool refuses only below the base floor, where every xrpld refuses; a transaction above it is `Valid` here even
when a loaded xrpld would queue it (and relay it) or refuse it for now.

**With no `FeeSettings` in the state**, there is no ledger (every ledger since genesis holds one; a busy engine reads as
not found), and these checks are skipped, except that an unresolved reference still holds the transaction.

## 6. The mapping: xrpld's results and the mempool's three verdicts

`mempool/ter.rs` holds the codes the mempool names, with xrpld's numbers and words (`TER.h`, `TER.cpp`; the same in
3.5.0, Q and AUF; only `terNO_PQ_KEY` differs, −80 and −1). A reason in xrpld's terms starts with the code:
`"telINSUF_FEE_P: Fee insufficient."`.

| xrpld | Verdict | Why |
|---|---|---|
| applied (`tes`, `tec`) or queued (`terQUEUED`): relayed | `Valid` | |
| `invalidTransaction` at ingress: a bad signature, the local checks, an inner transaction alone, an amendment gate | `Invalid` | final; xrpld caches it bad (the gates excepted: it caches nothing, and the mempool keeps no verdicts at all) |
| `tem…` (preflight) | `Invalid` | final for these bytes under these rules |
| `tef…` | `Invalid` | final |
| `ter…`: `terNO_ACCOUNT`, `terNO_PQ_KEY`, `terINSUF_FEE_B` | `Held` | not final: the account, the key or the funds may arrive |
| `tel…`: `telINSUF_FEE_P`, the NetworkID codes | `Held` | local, not final; xrpld neither applies nor relays it and caches nothing |
| a `SetManifest` envelope refused for now | `Held` | as before |

Neither `Invalid` nor `Held` is added or relayed. The RPC `submit` now answers a reason that starts with a code with
that code (`engine_result`, `engine_result_code`; a held one `"applied": false`), and anything else as before
(`temMALFORMED`, or "fails local checks"). `ValidationResult::Held` exists in every build now (it was feature `pq`
only).

## 7. The fee cap: a deliberate local policy, now configurable

xrpld has **no equivalent**: it refuses a fee only when it is not XRP, negative or above the legal maximum of 100
billion XRP (`temBAD_FEE`, `preflight1`, `Transactor.cpp:266-272`); its only upper limits apply to fees it fills in
itself (`sign` / `submit` with a secret: `fee_mult_max`, `fee_div_max`, `TransactionSign.cpp`), never to a signed blob
from a client or a peer. The engine's mempool has refused fees above 10 XRP since it was written (commit `604c1c18`,
"fee sanity"). **Kept, as a deliberate local policy**: a guard against relaying a fee its sender almost surely did not
mean. Now:
- `XRPL_MEMPOOL_MAX_FEE_DROPS=<drops>` sets it, `XRPL_MEMPOOL_MAX_FEE_DROPS=off` removes it (then the mempool agrees
  with xrpld on such fees); the default stays 10,000,000 drops (`context::DEFAULT_MAX_FEE_DROPS`);
  `context::set_max_fee_drops` for tests and tools; `pq_mempool_check --max-fee-drops <drops|off>`;
- the reason names the policy: "fee too high: N drops (local policy: the mempool's cap is C drops,
  XRPL_MEMPOOL_MAX_FEE_DROPS)";
- the drill labels such a row **policy**, not a mismatch.

A consequence to know: with the default cap, a UOV + UOV `SetManifest` envelope (93,474-byte manifest) is refused above
a 10-drop base fee (it costs 9,348,400 drops at 10, `uov-2026-12-08.md` §5).

## 8. The open ledger (U10): out of scope, documented

xrpld judges against its **open ledger** (`PeerImp.cpp:3194-3196`, `NetworkOPs.cpp`): the transactions applied since the
last close are visible to the next one. The engine has no open ledger (no consensus, no `TxQ`); its state is the newest
ledger it holds. So:
- what only grows is exact (`tefPAST_SEQ`);
- what may have arrived since is **held, never refused**: an account funded, a key published (U10) or funds received in
  the open ledger are not seen until the next validated ledger (`terNO_ACCOUNT`, `terNO_PQ_KEY`, `terINSUF_FEE_B`);
- a sequence above the account's is not checked at all (xrpld's `terPRE_SEQ` depends on what its open ledger holds).

`examples/pq_mempool_check.rs`'s `"current"` mode reads xrpld's open ledger in place of the validated one: there U10 is
`Valid`, as before, and every new state check reads the same open ledger.

## 9. Without `pq`: behaviour changes, each fixing a mismatch with rippled 3.5.0 for classic keys

| Change | Before | Now | 3.5.0 |
|---|---|---|---|
| Multi-signatures (secp256k1, Ed25519) | not verified | verified, xrpld's rules and words | `STTx.cpp` `checkMultiSign` |
| `CounterpartySignature`, `BatchSigners` | not verified | verified (both eras) | `checkSign`, `checkBatchSign` |
| A transaction with an empty SigningPubKey and no Signers, or both | `Valid` | `Invalid` ("Empty SigningPubKey.", "Cannot both …") | `STTx.cpp` |
| An inner Batch transaction alone | checked as any | `Invalid` | `apply.cpp` `checkValidity` |
| The local checks (memos, empty account field, pseudo transactions) | none | `Invalid` | `passesLocalChecks` |
| The preflight subset (§4) | none | `Invalid` / `Held` | `Transactor.cpp`, `Batch.cpp`, `PaymentChannelClaim.cpp` |
| The account, a used sequence, the fee floor, the balance (§5) | none | `Held` / `Invalid` | `Transactor.cpp`, `applySteps.cpp` |
| `ValidationResult::Held` | feature `pq` only | every build | — |
| The state reader and the network ID (`mempool::context`) | feature `pq` only (`pq::set_state_reader`, `pq::set_network_id`, which now forward) | every build; `live_viewer` installs the reader in both builds | — |
| The RPC `submit` codes | `temMALFORMED` for every refusal | the code the reason names | `Submit.cpp` |
| The fee cap's reason | "fee too high: N drops" | names the policy; configurable | — (local policy) |

The rules (§4) come from the native shadow's ledger; a build without it (no `ffi`) reads none, and every rule-dependent
check is skipped there. `live_viewer` follows mainnet (network 0), so a mainnet transaction carrying a `NetworkID` is
now held (`telNETWORK_ID_MAKES_TX_NON_CANONICAL`), as xrpld holds it.

**Not changed:** a transaction the engine's codec cannot decode is still `Invalid` ("decode failed"): today that
includes every transaction carrying `Sponsor`, `SponsorFlags` or `SponsorSignature` (the Sponsor amendment, not enabled
on mainnet: xrpld refuses them there too, `temDISABLED`), and a `Batch` holding a `PQKeySet` or `SetManifest` (pq).

## 10. Tests

All builds and tests ran on the separate build machine, from a copy synced without `--delete` and checked against the
local branch (`rsync --checksum --dry-run` listing no file), each cargo command under the shared build lock and the RAM
and disk guard.

### The new tests

| Test | What it checks |
|---|---|
| `tests/mempool_drill.rs` (pq) | **The 8 December drill, replayed**: all 68 transactions both networks compared, from the lab's records (`tests/vectors/mempool_drill_2026-12-08.json`: xrpld's answer, the engine's answer then, the answer now and why), against the state each row met (FeeSettings at base 10; every funded account; UA's and K2's `PQPublicKey` entries, not UY's or UX's; no account for F7's master) and each network's amendments. Every row as expected: **58 as on 8 December, 8 gaps fixed, 2 documented** (U10, F3). It uses only what the engine had on 8 December, so it runs against the old code too (the red run below) |
| `tests/mempool_checks.rs` (both builds, 9) | made with real secp256k1 and Ed25519 keys, the signing data built with the engine's codec (apart from the byte reader): multi-signatures (two signers; each forged one named; a signature moved to another signer; unsorted, duplicate, self, empty, both ways, 33 signers); Batch (single and multi-signed batch signers, forged ones, the fee floor, missing, extra and outer signers, inner fee, key, flag, mode count, one inner, duplicates, 9 inners, nesting, sequence and ticket, an inner alone, BatchV1_1 off, batch fields on a Payment); counterparty signatures in both eras and with the rules unknown (single and multi, their fee, forged, LendingProtocol off, on a Payment); the fee floor (Payment, two signers, AccountDelete, EscrowFinish with a fulfillment, SetRegularKey free once); the account, a used sequence, a later one, sequence with ticket, the balance, no ledger; preflight (the three NetworkID codes, the universal flag mask, ticket with AccountTxnID, a regular key or delegate that is the account, a type's amendment off or unknown); a channel claim (good, forged, no key, balance above amount, close with renew, an unknown key type); the local checks (memo size, memo characters, a pseudo transaction); the fee cap (default, off, another cap) |
| `tests/mempool_pq.rs` (pq, 4) | made with real ML-DSA-44, Falcon-512 and UOV keys: multi-signers of the three types (each forged one named; an unpublished UOV key held; another key at its keylet "PQ key reference does not match key."; the fee; the gates first); batch signers of the three types, single and a UOV account multi-signed (forged, unpublished, the fee); counterparty signatures of the three types in both eras, single and multi; `PQKeySet` under both profiles (46,603 drops for a UOV key on AlphaNet's rules, 1,324 for an ML-DSA-44 key under Q, one drop under held; key with key id and a wrong signer `temMALFORMED`; the delete at the base fee; `temDISABLED` before QuantumUOV; the Quantum gate) |
| lib unit tests (+12 in each build; `pq_tx`'s two moved to `stobject`, one kept) | the field reader (objects, arrays, an end marker out of place, Issue, PathSet, XChainBridge, amounts); amendment IDs; the fee cap's reason; xrpld's codes and words and their ranges; the role prefixes; **a `SponsorSignature`** built field by field (the codec cannot encode it) in both eras and with the rules unknown, single and multi-signed; the classic key rule; the flag masks; memo characters; the default fee floor |

### Existing tests whose answers changed on purpose

| Test | Before | Now | Why |
|---|---|---|---|
| `pq_verify::real_dilithium_transactions_verify` | judged at network 0 | each blob at its own `NetworkID` (two carry AlphaNet's 24100) | the NetworkID rule |
| `pq_verify::quantum_gates_every_signature_object` | a counterparty or batch signer object on a Payment; the real multi-signed Payment "passes, multi-signatures not checked" | the object on a LoanSet or a Batch; the real multi-signed Payment `Valid` **with its Dilithium signer verified**, and a flipped byte of it refused naming the signer | template placement; multi-signatures verified |
| `pq_verify::pq_key_set_proofs_verify_from_the_bytes` | a changed key, no entry: held; proof (b) before Quantum: `Valid` | `temMALFORMED`; `temDISABLED` | `PQKeySet::preflight`; the type's amendment |
| `pq_verify::a_multisigned_reference_signer_resolves_or_is_held` | another key at the keylet: "signature verification failed" | "PQ key reference does not match key. Account …"; and a forged signer refused | the multi-signer verified, in xrpld's words |
| `pq_verify::references_count_for_the_quantum_gate_…` | a junk counterparty or batch signer by reference: `Valid` with its entry | refused ("Counterparty: Invalid signature.", "Invalid signature."); still held without the entry | role and batch signatures verified (the made transactions retyped and signed again) |
| `pq_falcon::falcon_gates_every_signature_object` | the multi-signed transaction "passes" | "Invalid multisigner." (its made signer is the account itself) | multi-signatures verified |
| `pq_uov::referee_uov_transactions_from_xrpld` | proof (b) before QuantumUOV `Valid`; a 242 under the quantum profile held; the envelopes priced with no account | `temDISABLED`; "Invalid transaction type 242"; the envelopes' accounts in the state | the type's amendment; Q has no type 242; the account check |
| `pq_uov::uov_gates_every_signature_object_…`, `real_xrpld_uov_proposals_validations_and_manifests` | as above | retyped objects; the envelopes' accounts in the state | template placement; the account check |

### Red, then green

The drill-vector test (`tests/mempool_drill.rs`) uses only what the engine had on 8 December, so it ran first against
`38bb3f31`'s mempool, `pq.rs`, RPC handler, `live_viewer` and example (copied over the build copy, then restored):
**exactly the 8 rows now fixed failed** (U1, M3, F1, Bt2, C2, F2, F7, O5: each `Valid`, as then), the other 60 as
expected ("58 as on 8 December, 0 gaps fixed, 2 documented"). Against `b9da35c1`: "68 rows: 58 as on 8 December, 8 gaps
fixed, 2 documented differences". The synthetic tests target the new entry points (`mempool::context`,
`validate_transaction_with_state` in every build), which the old code does not have, so they have no red run of their
own; their first run on the new code passed, except one existing expectation changed on purpose (`pq_uov`, the 242 under
the quantum profile, above).

### Counts

| Run | Before (`38bb3f31`) | After (`b9da35c1`) |
|---|---|---|
| lib, `--features pq` | 394 | **405** (+11) |
| lib, default | 375 | **387** (+12) |
| `mempool_drill` (pq) | — | 1 |
| `mempool_checks`, `--features pq` / default | — | 9 / 9 |
| `mempool_pq` (pq) | — | 4 |
| `pq_verify` / `pq_uov` / `pq_falcon` | 17 / 10 / 11 | 17 / 10 / 11 (answers changed above, none added) |
| `pq_drop_or_log` (default) | 6 | 6 |
| full suite, `--features pq` (`--lib --bins --tests`) | 1,953 | **1,978** (+25: lib +11, `mempool_checks` 9, `mempool_pq` 4, `mempool_drill` 1) |
| full suite, default | 1,890 | **1,911** (+21: lib +12, `mempool_checks` 9) |
| failures, both builds | 502 | 502: the same five SDK-snapshot files with the same counts (`campaign27_vector` 141, `campaign28_vector` 278, `vault_vector` 52, `loan_broker_vector` 16, `loan_vector` 15), identical on untouched `main` (`dilithium-2026-12-04.md` §4) |
| `live_viewer` both builds; `pq_peer_listen`, `pq_mempool_check` | build | build |

The before counts are the last full run at `15470ac9` (`38bb3f31` adds a document only).


## 11. The drill, run again

The lab's `privnet/mempool-drill-2026-12-09.md` has every transaction. In short: the same three xrpld of AUF
@`8b755aec22` (network 24199, 127.0.0.1 only), the same SDK tool, the engine's `pq_mempool_check` built from
`b9da35c1` (debug, feature `pq`, sha256 `ade11001…5637`, default fee cap), the mapping (version 2: the table in §6, and
each row's expected verdict with its code) written before the run.

| Network | Compared | Agree | Documented | Mismatches |
|---|---|---|---|---|
| amendments on (Quantum, QuantumUOV, QuantumFalcon, OnChainManifests, BatchV1_1; fixCleanup3_4_0 off) | 97 (plus 9 inner transactions) | 95 | 2 (U10, F3) | **0** |
| amendments off | 12 | 12 | 0 | **0** |
| **both** | **109** | **107** | **2** | **0** |

- **The ten of 8 December**: M3, Bt2, C2, O5, U1, F1, F2, F7 agree, each with xrpld's words or code; U10 and F3 are the
  documented ones (§7, §8).
- **41 rows added**, all agree: an account multi-signed by two signers of each key type (secp256k1, Ed25519, ML-DSA-44,
  UOV `F1`, Falcon-512), and each with one signer forged ("Invalid signature on account r…", the same account named by
  both); `Batch`es with batch signers of every key type and each forged; a missing batch signer `temBAD_SIGNER`; one
  drop under a Batch's floor `telINSUF_FEE_P`; an inner fee `temBAD_FEE`; an inner transaction alone; a used sequence
  `tefPAST_SEQ`; an unfunded account `terNO_ACCOUNT`; `telWRONG_NETWORK`, `telREQUIRES_NETWORK_ID`; an oversized memo;
  `temINVALID_FLAG`; `terINSUF_FEE_B`; an `AccountDelete` one drop under its owner-reserve fee and at it; a `Batch`
  before BatchV1_1 `temDISABLED`.
- **The codes agree** wherever both name one: no row agreed in verdict but differed in code.
- One row (BK10) was misjudged by the lab's driver after the run (its end-of-run lookup found the same ID applied inside
  its Batch); the engine and xrpld had agreed at submission. Corrected in the record, the driver fixed (lab write-up).

## Lessons

- **xrpld's order is the spec, not only its rules.** Where the same transaction breaks two rules, the order decides the
  answer (a forged batch signer in a malformed Batch is "Invalid signature.", not `temBAD_SIGNER`; an unfunded
  account with a low fee is `terNO_ACCOUNT`, not `telINSUF_FEE_P`). Each step is placed where xrpld places it (§2).
- **Read the bytes, not the codec, for what a signature covers.** The engine's codec does not know every field
  (`Sponsor`, `SponsorSignature`); the byte reader signs over exactly what xrpld signs, and was proved on xrpld-applied
  multi-signatures and batches (the referee's and the drill's) before any made-up case.
- **"Unknown" must stay unknown.** A rule the engine cannot see (no ledger read) is skipped, never assumed off; and no
  `FeeSettings` means no ledger, not a zero fee. Otherwise a build without the native shadow would refuse every
  amendment-gated type, and a busy engine every transaction.
- **What only grows is exact without an open ledger; what may arrive is held.** That one line decided which preclaim
  checks to take (a used sequence) and which to leave (a future sequence).
- **The two answers that stay different are choices, written down**: the open ledger (§8) and the fee cap (§7).
- **Shared lock, long queues.** The build machine's lock was held by another agent's single-threaded xrpld build for over
  an hour; one session (build, targeted tests) and a second (red run, checker, drill, full suites, binaries: 8.5
  minutes of lock) did the whole job.
- **A drill driver's bookkeeping can lie about the engine.** BK10 was a false mismatch from the driver's own lookup;
  the record keeps both the error and the correction.

## What is left

- **An open ledger** (U10): out of scope for a mempool without consensus (§8).
- **Load**: the floor is the base load's; fee escalation and local load are not modelled (§5).
- **The rest of preflight and preclaim**: the full template of each type, the other types' preflight and flag masks
  (Payment's among them), `preflightUniversal`, a delegate's permissions, signer lists and keys (`tefBAD_AUTH`,
  `tefBAD_QUORUM`), each type's own `preclaim`: none of them refuses here today, so the mempool may call such a
  transaction `Valid` where xrpld refuses it (never the other way).
- **The codec**: transactions carrying `Sponsor` fields, and a `Batch` holding a `PQKeySet` or `SetManifest`, still fail
  to decode (§9); the byte reader could carry them once it knows each type's template.
- **Not drilled live**: role signatures (the lending setup; `SponsorSignature` cannot be decoded) and a multi-signed
  `BatchSigner` (the SDK's tool signs batch signers singly). The tests cover both, with every key type.
- **The rules in a build without the native shadow** stay unknown (no `Amendments` read): reading the object from the
  state reader would give that build its rules too.
