# Who may sign: xrpld 5f17c29's signing-authority checks in the engine's mempool (L8, 2026-12-15)

**Approved 2026-12-15.** Until now the engine's mempool verified every signature a transaction carries, but not
whether that key may sign for the account. The documented limit read: "the engine verifies signatures, not who may
sign". A transaction signed by a random key, or by a disabled master key, was `Valid` to the engine; xrpld refuses it
with a `tef` code in preclaim. L8 ports that half of xrpld 5f17c29's `Transactor::checkSign`.

Citations are `file:line` in xrpld 5f17c29. `T` is `src/libxrpl/tx/Transactor.cpp`.

## 0. Decisions (before code)

1. **Behind `pq` and behind a switch.** The code is in `crates/xrpl-node/src/mempool/authority.rs`, compiled only with
   the `pq` feature. The default build does not change: its suite stays at 2429 tests. Even with `pq`, the check is
   off until `set_signing_authority(true)` turns it on. Only `pq_mempool_check --signing-authority on` turns it on. The
   node's own mempool does not.
2. **Unknown, never a guess.** Where the engine cannot decide who may sign, it refuses nothing. It records why
   (`authority_note()`; the checker writes it as `"authority_note"`). A predicted result for a confidential
   transaction becomes `Unknown("who may sign: …")`.
3. **The classic half is a candidate for production.** The RegularKey, master-key and multi-signing checks apply to
   every account on any network, so the mainnet mempool could use them too. Whether and when to do that is James's
   decision. L8 does not make it.

## 1. What xrpld 5f17c29 checks, and in what order

`invokePreclaim` (`src/libxrpl/tx/applySteps.cpp:181-209`) runs these checks, in this order, before the fee:
1. `checkSeqProxy`
2. `checkPriorTxAndLastLedger`
3. `checkSponsor`
4. `invokeCheckPermission`
5. `checkSign`
6. `checkFirewall`

After that come `calculateBaseFee` and `checkFee`.

**`checkSign(PreclaimContext)` (`T:1296-1310`).** It works in these steps:
1. A `SetManifest` passes when OnChainManifests is on.
2. Outside a batch, `checkPQKeyReferences` runs first. The engine already had this rule: an unresolved reference
   gives `terNO_PQ_KEY`.
3. The account to check is the `Delegate` when there is one; otherwise it is the `Account`.

**`checkSign(view, …, idAccount, sigObject, …)` (`T:1197-1293`).** It checks, in order:
1. **A pseudo-account cannot sign.** This applies once LendingProtocol, BatchV1_1 or fixCleanup3_3_0 is on. A
   pseudo-account is a root with AMMID, VaultID, LoanBrokerID, LoanID, PerpExchangeID, ContractID, VaultManagerID or
   OptionPairID. The result is `tefBAD_AUTH`. A contract's own inner transaction is the one exception.
2. **The sponsor's signature, if present.** With `SponsorSignature`, the same check runs first on the sponsor's
   account.
3. **Multi-signing.** With `Signers`, `checkMultiSign` decides.
4. **Single signing.** Otherwise the signer is `signingKeyAccountID(SigningPubKey)` (`pq::signingKeyAccountID`):
   - for a key of an enabled type, `calcAccountID` of its bytes. This covers a post-quantum key exactly like a classic
     one;
   - for a PQ account reference (`F1` ‖ account ID), the account it names;
   - for anything else, no signer, and the result is `tefBAD_AUTH`.
5. **No account root yet.** This is `terNO_ACCOUNT`, unless an uncreated account is allowed (a BatchSigner). Then only
   the account's own key may sign; any other key gives `tefBAD_AUTH`.

**`checkSingleSign` (`T:1656-1722`), in order:**
1. The signer is the RegularKey: passes.
2. The signer is the account and the master key is enabled: passes.
3. The signer is the account and `lsfDisableMaster` is set: `tefMASTER_DISABLED`.
4. Beneficiary is on and the account's Beneficiary entry names the signer: passes once the account has been silent
   for the time lock; otherwise `tefBAD_AUTH`.
5. The account's PasskeyList holds a passkey whose `calcAccountID(PublicKey)` is the signer: passes. This step reads
   the entry and is not gated by the Passkey amendment.
6. Otherwise: `tefBAD_AUTH`.

**`checkMultiSign` (`T:1725-1884`):**
1. The account has no SignerList (`keylet::signerList`): `tefNOT_MULTI_SIGNING`.
2. The transaction's Signers are walked against the list's entries, both in account order. A signer not in the list
   gives `tefBAD_SIGNATURE`.
3. Each signer's key is checked:
   - an empty key, or a key whose `signingKeyAccountID` is the signer's own account, must not be a disabled master key
     (`tefMASTER_DISABLED`). A phantom signer with no account root passes;
   - any other key must be the signer's RegularKey. A missing root, a missing RegularKey or a different one gives
     `tefBAD_SIGNATURE`.
4. The weights are summed. Below `SignerQuorum`: `tefBAD_QUORUM`.

**A Batch (`Batch.cpp:569-622`).** After its own check, each `BatchSigner` passes the same `checkSign` for its own
account, with an uncreated account allowed.

**Post-quantum keys.** 5f17c29 has no PQKeySet-specific branch here. A PQ key works as a RegularKey exactly like a
classic key: the RegularKey is the key's account ID. The migration path is therefore:
1. `SetRegularKey` to a PQ key's account.
2. Disable the master key.
3. Sign with the PQ key.

A PQ account reference resolves to the account it names, and the same rules apply to that account:
- a reference to the account's own published key is its master;
- with the master disabled, that is `tefMASTER_DISABLED`;
- a reference to the RegularKey's account passes.

**`tefBAD_AUTH_MASTER`** is not a `checkSign` code at 5f17c29; SetRegularKey and AccountSet return it. Nothing here
returns it.

## 2. The engine

`authority::check` runs in `preclaim` (`mempool/preclaim.rs`) where xrpld runs `checkSign`: after the account, the
sequence and the reference rule, before the fee floor and the balance. It reads only the state the engine already
reads:
- the AccountRoot: Flags and RegularKey (ACCOUNT 8), and the eight pseudo-account fields;
- the SignerList (`keylet::signers`: SignerQuorum, SignerEntries);
- the PasskeyList (namespace `G`: Passkeys' PublicKey).

Each read is typed: an entry of another type at that key counts as none. A refusal is `Invalid` with xrpld's code
and words (`tef…` is final, as for every other `tef`).

**Not decided (a note, no refusal):**

| Case | Why |
|---|---|
| a `Delegate`, on `xrplf/quantum`'s profile | what it may do was read in AlphaNet's code only |
| more than is left of a firewall limit's period, and the parent close time is unknown | the next period may have begun (`firewall-and-delegates-2026-12-23.md`) |
| the account's beneficiary signs, and the parent close time (or whether Beneficiary is on) is unknown | the rule needs both |
| a pseudo-account signs while the three gating amendments are unknown | the engine does not know whether xrpld refuses it |
| a `SetManifest` without OnChainManifests | not a case xrpld's mempool sees on AlphaNet's rules |
| a SignerList entry without its Account or weight, or with no entries | malformed in a way `SignerEntries::deserialize` would answer for |

**Decided since 2026-12-23** (the drill of every place a signature goes, `places_drill.py`, found xrpld refusing with
`tefBAD_AUTH` what the engine called `Valid`; ported from the code of our merge with AlphaNet `c755b98`):

| Case | The rule |
|---|---|
| a `Sponsor` | `checkSponsor`: its account exists (`terNO_ACCOUNT`, held); without a `SponsorSignature`, a Sponsorship between the two exists and does not want a signature for what is sponsored (`terNO_PERMISSION`, held) |
| a `SponsorSignature` | the same check as the sender's, on the sponsor's account, before the sender's |
| Beneficiary on | the beneficiary may sign once the account has been silent for the TimeLock (`LastInteraction`, the parent close time), else `tefBAD_AUTH`. Before, **no** foreign key was refused while the amendment was on, the sender's own included: it is `Supported::Yes` since `c755b98`, and this check still treated it as 5f17c29 did |
| a LoanSet's `CounterpartySignature` | the same check, after the sender's, on the `Counterparty`, or on the LoanBroker's Owner when none is named (`temBAD_SIGNER` with no such broker, held: it may be in the open ledger; `terNO_ACCOUNT`, held, with no account) |
| the `CounterpartySignature` of the eight other types AlphaNet lets carry one | `second-signer-2026-12-23.md` |
| a `Delegate`, on AlphaNet's profile: what it may do, then its own signature | `firewall-and-delegates-2026-12-23.md` |
| what the account's firewall lets out | the same |

Who pays a sponsored transaction's fee is judged in `preclaim.rs` (`fee_funds`: `getFeePayer`, `checkFee`), with this check
on or off: a Sponsorship's FeeAmount, at most its MaxFee, even when the sponsor signed; without one the sponsor's XRP above
its reserve; the sender when only the reserve is sponsored. Too little is `terINSUF_FEE_B`, held.

**Not applicable.** A batch's inner transaction (xrpld skips its signatures; the mempool refuses one alone at ingress)
and a dry run (`simulate`).

**What the engine reads is the last validated ledger.** A `SetRegularKey`, `SignerListSet` or `asfDisableMaster`
that xrpld has applied in its open ledger but that is not yet validated changes xrpld's answer and not the engine's.
This matters more than for the earlier checks. A `tef` here is `Invalid`, so the engine would not relay a transaction
signed by a key that was set a moment ago. xrpld would apply it. That is one more reason the check stays behind its
switch. L9 covers this (`open-ledger-2026-12-15.md`).

## 3. Tests (red, then green)

`tests/mempool_authority.rs` (feature `pq`) has 28 rows. Each is judged with the check on and off. Off, every row is
`Valid`, as before L8. On, each gives the code below.

| Rows | What | On |
|---|---|---|
| S1, S2, S2b, S3 | the master key; the regular key (secp256k1); the master with a regular key set; the regular key with the master disabled | `Valid` |
| S4 | the master key, disabled | `tefMASTER_DISABLED` |
| S5, S6 | a random key (master disabled; no regular key) | `tefBAD_AUTH` |
| S7 | an SLH-DSA regular key, master disabled | `Valid` |
| S8 | an SLH-DSA key that is not the regular key | `tefBAD_AUTH` |
| S9 | a key in the PasskeyList | `Valid` |
| S10 | a key not in the PasskeyList | `tefBAD_AUTH` |
| S11 | a pseudo-account (AMMID) signing, with BatchV1_1 on | `tefBAD_AUTH` |
| S12 | a pseudo-account signing, with every gate off | `Valid` |
| S13 | a pseudo-account signing, with the gates unknown | `Valid` with a note |
| M1, M9 | multi-signing at the quorum, with weights 1 + 1 and 2 + 1 | `Valid` |
| M2, M10 | multi-signing below the quorum | `tefBAD_QUORUM` |
| M3 | an unlisted signer | `tefBAD_SIGNATURE` |
| M4 | no SignerList | `tefNOT_MULTI_SIGNING` |
| M5 | a signer's regular key | `Valid` |
| M6 | a key that is not the signer's | `tefBAD_SIGNATURE` |
| M7 | a signer's disabled master key | `tefMASTER_DISABLED` |
| M8 | a phantom signer's own key | `Valid` |
| B1, B3 | a BatchSigner's own key; an uncreated BatchSigner's own key | `Valid` |
| B2, B4 | a BatchSigner signed by another key; an uncreated one signed by another key | `tefBAD_AUTH` |

A `Delegate` transaction got the same verdict with the check on and off, with a note when it was `Valid`, until 2026-12-23.

Red (commit ce29ecc6, the check a stub): 13 of the 24 single and multi rows differ (S4, S5, S6, S8, S10, S11, S13;
M2, M3, M4, M6, M7, M10). The batch test stops before its table, at the Delegate check: the stub writes no note.
Green (commit f1fd2147): all 28 rows as expected; `mempool_lattice`, `pq_lattice_record` and `mempool_passkey` still
pass.

**The suites, on the build machine.**

| Suite | Before (L7's run, same code as L8's starting point) | After |
|---|---|---|
| `pq` (`--lib --bins --tests`) | 2582 passed, 0 failed, 7 ignored | 2585, 0, 7 |
| default | 2429, 0, 6 | 2429, 0, 6 |

- The three new `pq` tests account for the change from 2582 to 2585.
- Clippy reports nothing in the files L8 touched. It still stops at the error in `incremental_sync.rs:189` that was
  already there before L8.

## 4. The drill: expected verdicts (written and committed before the first submission)

**The network.** A private network of xrpld 5f17c29 (AlphaNet's build, built here) with three classic validators.
The amendments at genesis are:
- MPTokensV1
- Credentials
- ConfidentialTransfer
- ConfidentialTransferLattice
- QuantumMLDSA65

BatchV1_1, LendingProtocol and fixCleanup3_3_0 are off.

**The check.** The engine's checker is `pq_mempool_check` built from the L8 code and run with
`--signing-authority on`.

**The tools.**
- The lab's `three_drill.py run --mode sa-on` drives the drill. `three.sh sa-on` starts the network.
- Our SDK signs:
  - `sign-as` and `multisign` for secp256k1;
  - the three-algorithm referee for ML-DSA-65;
  - `pq_referee lattice-*` for the lattice transactions, with proofs by our prover.

**The keys.**
- SA, SB, SC, SD, SM, SQ and SI are funded secp256k1 accounts.
- RK (secp256k1), X (secp256k1) and KQ (ML-DSA-65) are keys with no account of their own.

**The columns.** xrpld's preliminary result → its final result; the engine's verdict on the validated ledger; the
engine's predicted result (confidential types only). Rows run in this order, after the seven fundings, which are
expected `tesSUCCESS` / `Valid`.

| Row | What | xrpld | engine | predicted |
|---|---|---|---|---|
| R1 | SetRegularKey: SA sets RK (a secp256k1 key with no account of its own) | tesSUCCESS → tesSUCCESS | `Valid` | — |
| R2 | Payment SA → SB 1 XRP signed by RK, SA's regular key | tesSUCCESS → tesSUCCESS | `Valid` | — |
| R3 | Payment SA → SB 1 XRP signed by SA's master key (enabled; a regular key set) | tesSUCCESS → tesSUCCESS | `Valid` | — |
| R4 | Payment SA → SB 1 XRP signed by X, a random secp256k1 key (no account, nobody's regular key) | tefBAD_AUTH | `Invalid:tefBAD_AUTH` | — |
| Q1 | SetRegularKey: SQ sets KQ's account (an ML-DSA-65 key with no account of its own) | tesSUCCESS → tesSUCCESS | `Valid` | — |
| Q2 | AccountSet SQ asfDisableMaster, signed by SQ's master key | tesSUCCESS → tesSUCCESS | `Valid` | — |
| Q3 | Payment SQ → SB 1 XRP signed by KQ (ML-DSA-65), SQ's regular key, master disabled: the migration path | tesSUCCESS → tesSUCCESS | `Valid` | — |
| Q4 | Payment SQ → SB 1 XRP signed by SQ's master key, disabled | tefMASTER_DISABLED | `Invalid:tefMASTER_DISABLED` | — |
| Q5 | Payment SB → SA 1 XRP signed by KQ (ML-DSA-65; SQ's regular key, nothing to SB) | tefBAD_AUTH | `Invalid:tefBAD_AUTH` | — |
| M1 | SignerListSet on SM: SB, SC, SD weight 1 each, quorum 2 | tesSUCCESS → tesSUCCESS | `Valid` | — |
| M2 | Payment SM → SA 1 XRP multi-signed by SB and SC (2 of quorum 2) | tesSUCCESS → tesSUCCESS | `Valid` | — |
| M3 | Payment SM → SA 1 XRP multi-signed by SB alone (1, below quorum 2) | tefBAD_QUORUM | `Invalid:tefBAD_QUORUM` | — |
| M4 | Payment SM → SA 1 XRP multi-signed by SB and SA (SA is not in SM's list) | tefBAD_SIGNATURE | `Invalid:tefBAD_SIGNATURE` | — |
| M5 | Payment SA → SB 1 XRP multi-signed by SB and SC (SA has no SignerList) | tefNOT_MULTI_SIGNING | `Invalid:tefNOT_MULTI_SIGNING` | — |
| L1 | SI creates the issuance: CanLock, CanTransfer, CanClawback, CanHoldConfidentialBalance | tesSUCCESS → tesSUCCESS | `Valid` | — |
| L2 | SA authorizes it | tesSUCCESS → tesSUCCESS | `Valid` | — |
| L3 | SB authorizes it | tesSUCCESS → tesSUCCESS | `Valid` | — |
| L4 | SI pays SA 1,000 | tesSUCCESS → tesSUCCESS | `Valid` | — |
| L5 | IssuanceSet SI: SI's key and its register proof (our prover) | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS |
| L6 | Convert SA 500 with SA's key and register proof, signed by RK (SA's regular key) | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS |
| L7 | Convert SB 0 with SB's key | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS |
| L8 | MergeInbox SA, signed by RK | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS |
| D1 | Send SA → SB 10, our prover's proof, signed by X (a random key): refused before the proof | tefBAD_AUTH | `Invalid:tefBAD_AUTH` | — |
| D2 | Send SA → SB 10, our prover's proof, signed by RK (SA's regular key): applies | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS |

Before L8, the engine said `Valid` for all seven refused rows: R4, Q4, Q5, M3, M4, M5 and D1. With L8 it should name
xrpld's code for each. No row is expected to carry an authority note.

The records go in the lab: `privnet/drill-{transactions,ledgers}-2026-12-15-signing-authority.json`.

## 5. Results (2026-12-15, after §4 was committed)

**The run.**
- The network formed with xrpld 0.0.0-dev+5f17c29. The amendments were as §4 sets them: BatchV1_1, QuantumSphincs and
  Passkey were off.
- The checker was `pq_mempool_check` from commit f1fd2147 (sha256 `bebe84e8…`), run with `--signing-authority on`.
- Our prover came from the L6 lattice referee (`96ee7908…`), and ML-DSA-65 signing from the three-algorithm referee
  (`05b76edc…`).

**The tally.** There were 31 rows: the 7 fundings and the 24 of §4.
- **30 of 31 came out as the table expected.**
- **The engine agreed with xrpld on all 31**, with the same class and, for every refusal, the same code.

| | Rows | xrpld | The engine |
|---|---|---|---|
| refused for who signed | R4, Q5, D1 | `tefBAD_AUTH` | `Invalid` `tefBAD_AUTH` |
| | Q4 | `tefMASTER_DISABLED` | `Invalid` `tefMASTER_DISABLED` |
| | M3 | `tefBAD_QUORUM` | `Invalid` `tefBAD_QUORUM` |
| | M4 | `tefBAD_SIGNATURE` | `Invalid` `tefBAD_SIGNATURE` |
| | M5 | `tefNOT_MULTI_SIGNING` | `Invalid` `tefNOT_MULTI_SIGNING` |
| applied | the fundings; R1-R3, Q1-Q3, M1, M2, L1-L8 | `tesSUCCESS` | `Valid` |
| applied | D2 | `tecNO_PERMISSION` | `Valid`, predicted `tecNO_PERMISSION` |

- **The seven refused rows.** Before L8 the engine would have called all seven `Valid`. Each one is now xrpld's code.
- **The regular keys.**
  - Q3 is the migration path: an ML-DSA-65 key as the RegularKey of an account whose master is disabled. xrpld and
    the engine both accept it.
  - Q5 uses the same ML-DSA-65 key for another account. Both refuse it.
- **Predictions.** There were five (L5-L8 and D2), and all five equal xrpld's result. None was `Unknown`, and no row
  carried an authority note.
- **The open ledger.** The engine's check against xrpld's open ledger (the "current" column) gave the same answer as
  the validated ledger on every row.

**The one row not as expected: D2, and the error was in my table, not in the engine.**
- A lattice `ConfidentialMPTSend` needs a destination under DepositAuth (L2 §5). xrpld applied D2 with
  `tecNO_PERMISSION`, and the engine predicted exactly that: "a lattice destination needs DepositAuth".
- L7's drill set `asfDepositAuth` on its destinations; this drill's setup left it out, and §4 wrongly expected
  `tesSUCCESS`.
- Who signed was still judged. D2 was signed by RK, SA's regular key, and passed `checkSign` in both xrpld and the
  engine; otherwise it would have been refused with a `tef` before preclaim reached the DepositAuth rule.
- The other confidential transactions signed by RK applied with `tesSUCCESS` as predicted: L6 (a Convert with a
  register proof) and L8 (a MergeInbox).
- Following the one-drill rule, D2 was not run again with DepositAuth set.

**The records.** The lab holds `privnet/drill-{transactions,ledgers}-2026-12-15-signing-authority.json`. They contain
no seed and no secret; the checks found only public keys and ledger keys.
