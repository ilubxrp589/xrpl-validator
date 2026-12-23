# The open ledger: L9 (2026-12-15): the design, option A, and a back-to-back drill

The documented limit reads: "the state is the last validated ledger the engine read, not xrpld's open ledger". This
note covers four things:
- what that gap is;
- which of the engine's answers it changes;
- the ways to close it, with their size and risk;
- which one I recommend.

§1-§4 are the design, written for a decision before any code. The decision was option A, then a measurement, not B
yet. §5 is option A as built, §6 the back-to-back drill's expected verdicts (written before its first submission) and
§7 its results. §8 and §9 are option B for who may sign. §10 is its Lether half as built (2026-12-22), and §11 the drill
it still needs.

## 1. What xrpld's open ledger holds that the engine lacks

xrpld judges a new transaction against its **open ledger**. That ledger is a view over the last *closed* ledger plus
every transaction this server has applied since, in the order they arrived (`OpenLedger.cpp`, `NetworkOPs.cpp`,
`apply.cpp`).

At each close the ledger is rebuilt:
1. Consensus decides the set.
2. The next closed ledger applies that set in canonical order.
3. The open ledger is rebuilt on top of it, from the retried transactions, this server's own transactions and the
   queue (`TxQ.cpp`).

The queue also sets the open ledger's fee. Once the ledger holds more transactions than expected, a new one pays an
escalated fee or waits in the queue (`terQUEUED`).

The engine holds the newest **validated** ledger:
- in the node, the native shadow's;
- in `pq_mempool_check`, the ledger it pins.

That ledger is one or more ledgers behind xrpld's last closed ledger. The engine has none of the following:
- the transactions applied since;
- the closed-but-unvalidated ledger;
- the queue;
- the load.

## 2. Which answers it changes

| What the engine reads | Changed in the open ledger by | The engine today | The effect |
|---|---|---|---|
| the account's Sequence | an earlier transaction from the account | `tefPAST_SEQ` below the validated Sequence; anything above it passes | a second transaction with the same sequence: the engine says `Valid`, xrpld `tefPAST_SEQ`; a gap: the engine says `Valid`, xrpld `terPRE_SEQ` or queues it |
| the fee floor | the queue and the escalated open-ledger fee | the base fee at the base load | the engine says `Valid` where xrpld says `telCAN_NOT_QUEUE_FEE` or queues; documented since 2026-12-09 |
| the account root, the XRP balance | funding, payments | `Held` (`terNO_ACCOUNT`, `terINSUF_FEE_B`) | held, never refused: safe, late |
| a PQ key (PQKeySet) | a key published a moment ago | `Held` (`terNO_PQ_KEY`) | documented (U10): safe, late |
| **who may sign (L8)** | `SetRegularKey`, `SignerListSet`, `asfDisableMaster`, a PasskeyList | `Invalid` with a `tef` code | **not safe**: the engine refuses for good a transaction signed by a key set a moment ago, which xrpld applies; or relays one signed by a key just removed |
| **Lether: `ConfidentialAdds`** | each Convert, Send (the sender's and the destination's) and ConvertBack steps it; a refreshing MergeInbox starts it again | `tecLIMIT_EXCEEDED` at 23 | the prediction is wrong once steps in the open ledger reach 23, or after an open-ledger refresh |
| **Lether: `ConfidentialBalanceVersion`** | each Send, MergeInbox, ConvertBack of the holder | in every proof's context | a proof built on the open ledger (the newer version) fails the engine's check: the engine predicts `tecBAD_PROOF` and xrpld applies it, or the reverse for a stale proof |
| **Lether: spending balance and inbox** | Sends in, MergeInbox, ConvertBack, Clawback | the statement of the Send, ConvertBack and Clawback proofs | as for the version |
| **Lether: encryption keys** | Convert with a key (holder), IssuanceSet (issuer) | missing key: the type's `tec` | the engine predicts a `tec` where xrpld applies |
| **credentials** (L7) | CredentialCreate, CredentialAccept or CredentialDelete; a `tecEXPIRED` Send that deletes one | `tecBAD_CREDENTIALS`, `tecEXPIRED` | the prediction can be either way |
| DepositPreauth, DepositAuth | DepositPreauth, AccountSet | `tecNO_PERMISSION` | the prediction can be either way |
| the parent close time (L7) | each close | the pinned ledger's close time | exact for the next ledger; `pq_mempool_check`'s "current" column has none (its open-ledger header gives no parent close time), so it predicts `Unknown` there (L7's Q11) |

For the confidential types the verdict is `Valid` either way, because `tec` applies. Only the predicted code is
wrong. For the classic checks, two cases get the verdict itself wrong:
- the sequence;
- L8's `tef` codes.

**What our drills measured.** The 20 lab records of 2026-12-14 and 2026-12-15 judge 885 rows against both the
validated ledger and xrpld's open ledger. Only one answer differs: L7's Q11, and only because of the parent close
time.

The drills submit one row and wait for it to be validated before the next. So they **never exercise the gap**; their
agreement says nothing about it.

## 3. Options

**A. Validated state, plus a note of what is in flight.**
- *How it works.* The engine records the transactions it has judged `Valid` since the last validated ledger, and the
  ledger entries each would write. These are named from the transaction's own fields:
  - the account root;
  - the SignerList and PasskeyList;
  - for a confidential transaction, the sender's and destination's MPToken and the issuance;
  - the credential and DepositPreauth keys.
- *What changes.* A new transaction that reads one of those entries gets:
  - a prediction of `Unknown("an earlier transaction in flight changes …")`;
  - for L8, `Held` in place of `Invalid` when the account's keys or lists are in flight;
  - for the sequence, acceptance of N + k when k earlier transactions from the account are in flight.
- *Clean-up.* Each validated ledger clears what it holds.
- **Size:** about 300-400 lines and their tests, and one drill that sends two to five transactions per account
  inside one ledger.
- **Risk: low.** It never adds a refusal; it only lowers confidence or finality. It cannot see transactions the engine
  never judged, but the node judges what its peers relay.

**B. An engine-side open view.** This is the validated state plus the `doApply` effects of the transactions the
engine has judged `Valid` in this open ledger. It is rebased at each validated ledger: drop what was validated, then
apply the rest again in arrival order.
- **Classic effects.** These could come from the engine's native transactors. `xrpl-ledger`'s `apply_on_sandbox`
  covers Payment, AccountSet, SetRegularKey, SignerListSet, DepositPreauth, the Credential types, the MPT types and
  more. Two gaps:
  - it keeps JSON entries while the mempool reads binary ones, so each overlay entry needs re-encoding under the
    network's numbering;
  - it has no confidential types and no PQKeySet.
- **Confidential effects.** These need a new port of the `doApply` of Convert, Send, MergeInbox, ConvertBack,
  Clawback and IssuanceSet:
  - lattice ciphertext additions (inbox and issuer mirror);
  - the spending balance replaced;
  - the version and `ConfidentialAdds` steps;
  - key registration;
  - the credential clean-up.
- **Size:** large. About 1,500-2,500 lines with tests, the confidential `doApply` alone about 800, and a drill.
  `pq_mempool_check` already reads xrpld's open ledger beside the validated one, so every overlay read has an oracle.
- **Risk: medium to high.** Three reasons:
  - arrival order is not canonical order, and it differs between servers;
  - xrpld applies transactions the engine never saw;
  - every wrong effect gives a *confident* wrong answer, which is worse than `Unknown`.

  It also adds memory and CPU on a validator.

**C. Ask xrpld.** `pq_mempool_check` already judges against xrpld's open ledger ("current"). That serves the
drills, at no cost, but not the node. The node's mempool has no xrpld to ask, which is the point of the independence
work.

**D. Follow the closed ledger, not the validated one.** This narrows the gap by the validation delay but not by the
open ledger, and the engine's feed is validated ledgers. It is not worth it alone.

## 4. Recommendation

1. **A first.** It is small and cannot make an answer wrong. It also makes L8 safe enough to consider for
   production: no `tef` refusal while the account's keys are in flight.
2. **Measure before B.** Run one back-to-back drill: chains of two to five transactions per account inside one ledger
   (Convert, then Merge, then Send; SetRegularKey, then a payment by the new key; sequences N, N + 1, N + 2). Record
   the validated and open-ledger answers side by side. That gives the gap's real size for our transaction mix.
3. **Then B, only where the measurement says it pays,** starting with the classic effects the native transactors
   already have (sequence, XRP balance, regular key, signer list). The Lether version, inbox and counter chain comes
   next, because a wallet that converts, merges and sends in quick succession meets it first.
4. **Keep C** as the drills' oracle.

The decision is the coordinator's and James's. Nothing here is built until the go.

## 5. Option A, as built (feature `pq`, off unless switched on)

`crates/xrpl-node/src/mempool/in_flight.rs`; the switch is `set_in_flight(true)`, or `pq_mempool_check --in-flight on`.
The default build has none of it.

**The record.** The engine keeps the transactions it judged `Valid` or `Held` that no validated ledger holds yet (in
`pq_mempool_check`: each request judged against the validated ledger). A held one is kept too: xrpld may still apply
it, and keeping it only makes later answers more careful. For each, the entries it writes, named from its own fields,
the most telling first:

| Written by | Entry | The note says it changes |
|---|---|---|
| SetRegularKey; AccountSet setting or clearing `asfDisableMaster` (4) | the account root | who may sign |
| since 2026-12-23: FirewallSet with a `Counterparty`, FirewallDelete; DelegateSet; LoanTransfer | the Firewall; the Delegate; the Loan | who may sign: whose second signature a later transaction needs (`second-signer-2026-12-23.md`) |
| since 2026-12-23: any FirewallSet; WithdrawPreauth; FirewallLimitSet; TrustSet; PaymentChannelCreate | the Firewall; the WithdrawPreauth; the root, line or MPToken with the limit; the line; the channel | what an account's firewall lets out: its refusal is held (`firewall-and-delegates-2026-12-23.md`) |
| SignerListSet | the SignerList | who may sign |
| PasskeyListSet | the PasskeyList (`0x0047` ‖ account ‖ 0) | who may sign |
| PQKeySet | the key entry it publishes, or the one its PQKeyID deletes (`PQKeySet.cpp:160-204`) | a PQ key that signatures reference |
| any MPT transaction: `MPTokenIssuanceID`, and since 2026-12-22 a token named in any amount or issue (Amount, SendMax, DeliverMin, TakerPays, TakerGets, …) | the MPToken of the account, the Destination and the Holder; the issuance | an MPToken (its confidential counter, version, balances or key); the issuance |
| MPTokenIssuanceCreate (since 2026-12-22) | the issuance its sequence or ticket makes | the issuance |
| a Batch (since 2026-12-22) | what each inner transaction may write among the entries a confidential prediction reads | as for that transaction |
| CredentialCreate, CredentialAccept, CredentialDelete; any CredentialIDs | the credential | a credential |
| DepositPreauth | by account (Authorize, Unauthorize) or by credentials (sorted, as `keylet::depositPreauth`) | a DepositPreauth |
| another AccountSet | the account root | the account's flags |
| a Destination | its account root | the destination's account |
| every transaction | its own account root | the account's sequence and balance |

A PQKeySet does not change who may sign: `checkSingleSign` compares the account the key signs for. A reference to a key
not yet published is already held (`terNO_PQ_KEY`); one to a key being deleted gets the note.

**What a check does with it.** `validate_transaction_predicted` records every entry the checks read. Then, when an
in-flight transaction (not the one judged) writes one of them:
- a refusal **from the signing-authority check** (`tefBAD_AUTH`, `tefMASTER_DISABLED`, `tefBAD_QUORUM`,
  `tefNOT_MULTI_SIGNING`, `tefBAD_SIGNATURE`) becomes `Held`, its reason followed by "(not final: in flight: …)", if
  the entry's writer changes who may sign. Any other refusal (`tefPAST_SEQ`, a signature that does not verify, a
  malformed field) stays final;
- a predicted code becomes `Unknown("in flight: <type> <hash>… from <account> (not yet in a validated ledger) changes
  …")`;
- a `Valid` verdict stays `Valid`, with the note (`in_flight_note()`; the checker's `"in_flight_note"`).

**A correction (2026-12-22).** From the first version (L9, 2026-12-15) until 2026-12-22 the record named a token by
`MPTokenIssuanceID` alone. A pending Payment, offer, check or Clawback names it inside an amount, and an escrow finished, a
channel claimed or a vault's transaction may not name it at all. While one of those was pending, a prediction that read
the token's entries stayed a confident code, although this section said it would be `Unknown`. The verdicts were not
affected, and neither were the drills of §7 and §9: they had no such transaction in flight when another was judged. Now:
- a token named in an amount or an issue is recorded. A plain Payment of it between two holders leaves the issuance
  out: the outstanding amount does not change;
- while a transaction whose fields do not name every entry it writes is in the record, every confidential or ballot
  prediction is `Unknown`, naming it.

Both come from one function, `ledger_overlay::touched`, which the overlay of §10 uses too.

**Who may sign, changed inside a Batch (2026-12-22).** Until then a SetRegularKey, SignerListSet, PasskeyListSet or
master-key change that was an inner transaction of a pending Batch was not recorded as one, here or in §8's overlay: a
transaction signed by the new key was `Invalid`, for good. Now it is recorded for the inner transaction's own account (a
QuantumRecover's for its Owner), and such a refusal is `Held`, naming the Batch.

It is `Held` with the overlay on too, never passed on the strength of the inner change, because no open ledger has it:
- xrpld runs the inner transactions only when it builds a closed ledger (`applyBatchTransactions`, `apply.cpp:447-509`,
  reached from `BuildLedger.cpp:141` and `:258`). The open ledger applies the outer transaction alone
  (`OpenLedger::applyOne`, `OpenLedger.cpp:172-189`);
- then one may still not apply. AllOrNothing undoes all of them when one is not `tesSUCCESS`, UntilFailure stops
  there, OnlyOne stops at the first `tesSUCCESS`, and Independent runs each on its own.

A transaction signed by a key that a Batch may take away stays `Valid`, with the note: nothing new is refused. While
such a Batch is pending, any refusal that reads what it may change is held, also for a key that no inner
transaction names.

It never adds a refusal. It works by entry, not by field: an in-flight transaction from the same account changes its
sequence and balance, so every later prediction that reads that account's root names it. That is coarse, and the drill
counts what it costs.

**The sequence.** The engine already accepts any sequence at or above the validated one and refuses one below
(`tefPAST_SEQ`), so N + 1, N + 2 pass. A second transaction with the sequence of one in flight passes too, with the
note; xrpld refuses it (`tefPAST_SEQ`). Option A does not add that refusal.

**Clean-up** (`prune_in_flight`, at each check against a validated ledger): a transaction leaves the record once its
account's sequence in that ledger has passed its own (applied, or the sequence used by another), or once the ledger is
past its LastLedgerSequence. A ticketed one (Sequence 0) leaves once that ledger has used its ticket: the account's
sequence is past the ticket's number and the ledger does not hold the ticket (xrpld's `tefNO_TICKET`). (Corrected
2026-12-23: before, it left only by its LastLedgerSequence, so a QuantumRecover on a ticket that a ledger already held
made the next predictions on that account `Unknown` for about 20 ledgers: the GPU seed-proof drill, rows R2 and R4.)

**`pq_mempool_check`.** With `--in-flight on`, a request judged `Valid` or `Held` against the validated ledger is noted
(`"in_flight_noted"`). Checks against a closed ledger consult the record. Checks against xrpld's open ledger
("current") do not: that ledger already holds what is in flight. Each check reports `"in_flight"` (how many) and
`"in_flight_note"`.

**Tests** (`tests/mempool_in_flight.rs`: two tables of 11 and 7 rows, each row judged with the record on and off, off
being exactly what it was before L9; and two more tests):
- who may sign (11 rows): SetRegularKey then the new key (`Held tefBAD_AUTH`); the master key disabled then
  master-signed (`Valid`, the note); enabled again then master-signed (`Held tefMASTER_DISABLED`); SignerListSet then
  multi-signed with no list yet, below the old quorum, or by a signer the new list adds (`Held tefNOT_MULTI_SIGNING`,
  `tefBAD_QUORUM`, `tefBAD_SIGNATURE`); PasskeyListSet then the passkey (`Held tefBAD_AUTH`). What stays final: a
  payment in flight then a random key (`Invalid tefBAD_AUTH`, the note), another account's SetRegularKey (no note), a
  used sequence (`Invalid tefPAST_SEQ`), and the in-flight transaction judged again (`Valid`, no note);
- predictions (7 rows, junk proofs, so a Send that passes everything else predicts `tecBAD_PROOF`): two Sends in a
  row; MergeInbox then a Send; CredentialAccept then a Send with it (`tecBAD_CREDENTIALS` without the record);
  DepositPreauth then a Send and AccountSet `asfDepositAuth` then a Send (`tecNO_PERMISSION` without it): each
  `Unknown`, naming the in-flight transaction. An unrelated Payment changes nothing; a Payment to the destination
  makes the Send's prediction `Unknown` (coarse: the root, not its flags);
- the open ledger and the clean-up: a check against the open ledger does not consult the record; a validated ledger
  whose account has used the sequence, or that is past the LastLedgerSequence, settles a transaction;
- a used ticket (2026-12-23): it settles its transaction; a ticket still there, one not created yet and a state that
  cannot be read do not.

## 6. The back-to-back drill: expected verdicts (written before its first submission)

One private network of xrpld 5f17c29 (three classic validators, MPTokensV1, Credentials, ConfidentialTransfer and
ConfidentialTransferLattice at genesis), the lab's `three.sh ol-on`. Every proof is our SDK's prover's (as in L6-L8).

**The pairs.** In each pair the first transaction is submitted without waiting. The second is then made and submitted
at once, before the first is in a validated ledger, so xrpld judges it against its open ledger, which holds the first.
A lattice second's proof is made from xrpld's open-ledger entries (`ledger_entry` "current"), as a wallet sending
twice in a row would make it. Each pair is followed to both final results before the next.

**Three engine answers per row**, all from the L9 checker with `--signing-authority on`:
- *with the record*: against the validated ledger, `--in-flight on` (option A). This is the row's expected verdict;
- *without it*: a second instance with `--in-flight off`, the same validated ledger (what L8 said);
- *the open ledger*: the first instance against xrpld's open ledger ("current"), the record not consulted. This is
  what option B could at best say, if its own apply matched xrpld's exactly.

An answer is **xrpld's** when:
- for an applied row: it says `Valid` and predicts nothing, or predicts xrpld's code;
- for a refused row: it says `Invalid`;
- for a held row: it says `Held`.

A `Held` verdict or an `Unknown` prediction is no answer. **Option B would have predicted better** on a row where the
open-ledger answer is xrpld's and the answer with the record is not.

**Expected** (the drill's `ol-table`). The engine column is the verdict with the record. "Note names" is a word the
in-flight note must hold; a row without one may have a note or not.

| Row | What | xrpld | engine (validated + in flight) | predicted | note names |
|---|---|---|---|---|---|
| S1 | SI creates the issuance: CanLock, CanTransfer, CanClawback, CanHoldConfidentialBalance | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| S2 | SA authorizes it | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| S3 | SB authorizes it | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| S4 | SD authorizes it | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| S5 | SI pays SA 1,000 | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| S6 | SA sets asfDepositAuth | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| S7 | SB sets asfDepositAuth | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| S8 | SD sets asfDepositAuth | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| S9 | SB preauthorizes SA (DepositPreauth Authorize) | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| S10 | SA preauthorizes SB | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| S11 | SI issues SA a LETHER credential (CredentialCreate); not accepted yet | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| S12 | SD preauthorizes the credential (SI, LETHER) (DepositPreauth AuthorizeCredentials) | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| S13 | IssuanceSet SI: SI's key and its register proof (our prover) | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | — |
| S14 | Convert SA 500 with SA's key and register proof | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | — |
| S15 | Convert SB 0 with SB's key | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | — |
| S16 | Convert SD 0 with SD's key | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | — |
| S17 | MergeInbox SA, plain (SA's spending 500) | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | — |
| K1a | SetRegularKey: SK sets RK (a secp256k1 key with no account) | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| K1b | Payment SK → SB 1 XRP signed by RK, made and submitted at once (K1a not yet validated) | tesSUCCESS → tesSUCCESS | `Held:tefBAD_AUTH` | — | SetRegularKey |
| K2a | AccountSet SK asfDisableMaster, signed by SK's master key | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| K2b | Payment SK → SB 1 XRP signed by SK's master key, at once: the open ledger's master key is disabled | tefMASTER_DISABLED | `Valid` | — | AccountSet |
| K3a | AccountSet SK clears asfDisableMaster, signed by RK | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| K3b | Payment SK → SB 1 XRP signed by SK's master key, at once (K3a not yet validated) | tesSUCCESS → tesSUCCESS | `Held:tefMASTER_DISABLED` | — | AccountSet |
| M1a | SignerListSet on SM: SC and SE, weight 1 each, quorum 2 | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| M1b | Payment SM → SB 1 XRP multi-signed by SC and SE, at once (M1a not yet validated) | tesSUCCESS → tesSUCCESS | `Held:tefNOT_MULTI_SIGNING` | — | SignerListSet |
| L1a | Send SA → SB 10 (our prover's proof) | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | — |
| L1b | Send SA → SB 10, its proof made from the open ledger's entries (after L1a), at once | tesSUCCESS → tesSUCCESS | `Valid` | unknown:in flight | ConfidentialMPTSend |
| L2a | MergeInbox SB (its inbox 20), plain | tesSUCCESS → tesSUCCESS | `Valid` | code:tesSUCCESS | — |
| L2b | Send SB → SA 5, its proof made from the open ledger's entries (SB's spending is 20 only after L2a), at once | tesSUCCESS → tesSUCCESS | `Valid` | unknown:in flight | ConfidentialMPTMergeInbox |
| L3a | CredentialAccept: SA accepts SI's LETHER credential | tesSUCCESS → tesSUCCESS | `Valid` | — | — |
| L3b | Send SA → SD 10, CredentialIDs [SA's LETHER] (SD preauthorizes (SI, LETHER)), at once (L3a not yet validated) | tesSUCCESS → tesSUCCESS | `Valid` | unknown:in flight | CredentialAccept |

The setup rows run one at a time, each waited for; so do the fundings, which go back to back from the genesis account
(their notes name the fundings before them).

**Expected count: option B better on 7 rows** (K1b, K2b, K3b, M1b, L1b, L2b, L3b), the 7 second rows. On each, the
open ledger holds what decides the answer:
- K1b, K3b and M1b: with the record, `Held`; xrpld applies them;
- K2b: with the record, `Valid` with the note; xrpld refuses it (`tefMASTER_DISABLED`). Option A adds no refusal;
- L1b, L2b and L3b: with the record, `Unknown`; xrpld applies them.

**Without the record**, the expectation is:
- K1b, K3b and M1b: `Invalid` (L8 refuses for good what xrpld applies);
- K2b: `Valid`;
- L1b and L2b: a proof made on the open ledger fails against the validated one, so the prediction is `tecBAD_PROOF`
  (for L2b, SB's validated spending is 0);
- L3b: `tecBAD_CREDENTIALS` (the credential is not accepted in the validated ledger).

These are recorded, not part of the pass mark. A pair whose first transaction was already validated when the second
was checked does not exercise the gap: the record says so per pair (`first_in_flight_at_second_check`).

## 7. The back-to-back drill: results (2026-12-15, 18:27-18:30 UTC)

xrpld `0.0.0-dev+5f17c29`, three validators, the four amendments as §6 says. The checker is `pq_mempool_check` from the
L9 code (sha256 `cec0585a…`); the prover is the L6-L8 referee (`96ee7908…`). The expected verdicts (§6) were written
at 18:25 UTC, before the first submission.

**Tally.**
- 39 rows: 8 fundings, 17 setup rows, 7 pairs. **36 of 39 as expected.**
- The 3 others (K1b, K3b, M1b) are the table's error, not the engine's: the engine's answers on them are as expected.
  The table said xrpld would apply them with `tesSUCCESS`; it applied them with `tecNO_PERMISSION`. Their destination,
  SB, has DepositAuth (S7) and preauthorizes only SA (S9), so a payment from SK or SM is not permitted. A `tec` is
  applied (fee and sequence taken) only after `checkSign` passed, so the rows still show what they were for: xrpld
  accepted the signature against its open ledger. The same slip as L8's D2 (a destination's DepositAuth). Not re-run.
- xrpld against the engine with the record: 35 agree, 4 documented (K1b, K3b and M1b held while xrpld applies; K2b
  `Valid` while xrpld refuses). No mismatch.

**Every pair exercised the gap.** When the second was checked, all 7 firsts were still out of the validated ledger.
The validated ledger was one ledger behind the first's for every pair but L1, which was two behind. Four pairs landed in the same ledger;
L2, L3 and K2 did not. The time between the two submissions:
- 0.045-0.052 s for the signing pairs;
- 0.56-0.76 s for the lattice pairs, where the second's proof is made from the open ledger.

**The second rows.**

| Row | xrpld | with the record (option A) | without it (L8) | xrpld's open ledger (option B at best) |
|---|---|---|---|---|
| K1b SetRegularKey, then the new key | applied (`tecNO_PERMISSION`) | `Held tefBAD_AUTH`, the note names K1a | `Invalid tefBAD_AUTH` | `Valid` |
| K2b master disabled, then master-signed | `tefMASTER_DISABLED`, never in a ledger | `Valid`, the note names K2a | `Valid` | `Invalid tefMASTER_DISABLED` |
| K3b master enabled, then master-signed | applied (`tecNO_PERMISSION`) | `Held tefMASTER_DISABLED`, names K3a | `Invalid tefMASTER_DISABLED` | `Valid` |
| M1b SignerListSet, then multi-signed | applied (`tecNO_PERMISSION`) | `Held tefNOT_MULTI_SIGNING`, names M1a | `Invalid tefNOT_MULTI_SIGNING` | `Valid` |
| L1b two Sends in a row | `tesSUCCESS` | `Valid`, `Unknown`, names L1a | `Valid`, predicts `tecBAD_PROOF` | `Valid`, predicts `tesSUCCESS` |
| L2b MergeInbox, then a Send | `tesSUCCESS` | `Valid`, `Unknown`, names L2a | `Valid`, predicts `tecBAD_PROOF` | `Valid`, predicts `tesSUCCESS` |
| L3b CredentialAccept, then a Send with it | `tesSUCCESS` | `Valid`, `Unknown`, names L3a | `Valid`, predicts `tecBAD_CREDENTIALS` | `Valid`, predicts `tesSUCCESS` |

Every first row, and every setup row, got the same answer in all three columns, and it was xrpld's.

**The counts.**
- **Option B would have predicted better on 7 rows of 39: all 7 second rows, as §6 expected.** Option A was better on
  none.
- **Without the record, all 7 second rows were wrong:**
  - three final refusals of transactions xrpld applied (K1b, K3b, M1b);
  - one relayed transaction xrpld refuses (K2b);
  - three wrong predictions (L1b, L2b, L3b).
- **With the record:** the three refusals are held, not final, and the three predictions are `Unknown`, each naming
  the in-flight transaction. One wrong answer is left, K2b: option A adds no refusal by design, so a transaction
  signed by a master key that an in-flight AccountSet disables is still `Valid`, with the note.
- Over all 39 rows the validated and open-ledger verdicts differ on 4 (K1b, K2b, K3b, M1b), and the predictions on 3
  (L1b, L2b, L3b).

**Notes on other rows.** 15 rows carry a note:
- the 7 second rows, each naming the expected transaction;
- 7 of the 8 fundings, which go back to back from the genesis account, each naming the funding before it (`Valid`, no
  prediction, so no cost);
- K3a, which names K2b. The engine judged K2b `Valid`; xrpld refused it. It stays in the record until a validated
  ledger shows its sequence used (K3a used it).

The coarse rule (an in-flight transaction from the same account, or to the destination, makes any prediction that
reads that root `Unknown`) cost nothing here: no prediction became `Unknown` except the three expected.

**Timing.** The second Sends' proofs verified in 69 ms against the validated ledger, and failed there, as expected.
L1a's 435 ms includes building the Send relation's tables, the first in the process.

**What the measurement says.**
- The gap is real for any client that sends dependent transactions without waiting. All seven pairs met it, and L8
  alone gets every second row wrong, three of them as final refusals. Option A removes the final refusals and the
  wrong predictions; it does not add the refusal K2b needs.
- B's gain, at best, is the seven answers. Two kinds:
  - the four who-may-sign rows need only the classic effects the native transactors already have (regular key,
    master flag, signer list);
  - the three Lether rows need the confidential `doApply` port.
- These seven are an upper bound, measured by xrpld's own open ledger. An engine-side open view gets them only where
  its apply matches xrpld's and it has seen the same transactions in the same order.

## 8. L10b: option B for who may sign, as built, and the drill's expected verdicts (written before its first submission)

`crates/xrpl-node/src/mempool/in_flight.rs` and `authority.rs`; the switch is `set_in_flight_overlay(true)` with the
record on, or `pq_mempool_check --in-flight overlay`. Feature `pq` only; the default build has none of it.

**What the record keeps now.** Besides the entries each in-flight transaction writes (§5), what it changes in who may
sign, read from its own fields:

| In flight | The overlay says |
|---|---|
| SetRegularKey | the account's RegularKey is its `RegularKey`, or none when the field is absent |
| AccountSet `SetFlag` 4 / `ClearFlag` 4 | the master key is disabled / enabled |
| SignerListSet | the SignerList is its quorum and entries; none at `SignerQuorum` 0 |
| PasskeyListSet | the PasskeyList is its keys (`SetPasskeyList.cpp:81-115` replaces the list in place) |

Later arrivals win. The transaction being judged is never in flight for its own check.

**The check.** The signing-authority check (`checkSingleSign`, `checkMultiSign`, `T:1196-1884`) reads those four
things through the overlay, for the account and for each multi-signer, and its result becomes the verdict:
- **a pass** is `Valid`: what xrpld's open ledger would say;
- **a refusal that depends on an in-flight change** (the check read one, and the validated state alone does not
  refuse) is `Held`, its reason followed by "(not final: in flight: <type> <hash>… from <account> …)": that transaction
  may still fail;
- **a refusal that does not** (it read no in-flight change, or the validated state alone refuses too) stays final;
  since 2026-12-22, unless a pending Batch may change what it read (§5): then it is `Held`.

This replaces §5's rule for who may sign while the overlay is on. The notes and the `Unknown` predictions are as in §5.
The `current` check (`set_in_flight_considered(false)`) and the record-off check never see the overlay.

**The unit table** (`tests/mempool_in_flight.rs`, `who_may_sign_through_the_overlay`, 13 rows; with the record off
every row is what L8 says):
- `Valid`, with the note:
  - O1, SetRegularKey, then signed by the new key;
  - O2, master enabled, then master-signed;
  - O3, SignerListSet, then multi-signed (no list yet);
  - O4, quorum lowered to 1, then one signer;
  - O5, PasskeyListSet, then signed by the passkey.
- `Held`, naming the in-flight transaction:
  - O6 `tefMASTER_DISABLED`, master disabled, then master-signed (L9 said `Valid`);
  - O7 `tefBAD_AUTH`, RegularKey removed, then signed by it;
  - O8 `tefBAD_SIGNATURE`, SignerListSet drops a signer, then signed by it.
- Final, as both views agree:
  - O9 `tefBAD_AUTH`, a random key while a SetRegularKey is in flight (L9 held it);
  - O10, a Payment in flight;
  - O11, another account's SetRegularKey;
  - O12 `tefPAST_SEQ`;
  - O13, the in-flight transaction judged again (`Valid`, no note).

**The drill** (`three.sh ol-b`; records `privnet/drill-{transactions,ledgers}-2026-12-15-open-ledger-b.json`). It runs
§6's 39 rows again, unchanged: the same accounts, setup and pairs. The checker is built from the L10b code and run
with `--signing-authority on --in-flight overlay`. The second checker (`--in-flight off`) is the same build.

Expected changes from §6 (`three_drill.py ol-table-b`):

| Row | xrpld | engine (validated + overlay) | note / reason names |
|---|---|---|---|
| K1b SetRegularKey, then the new key | `tesSUCCESS` → `tecNO_PERMISSION` | `Valid` | SetRegularKey (K1a) |
| K2b master disabled, then master-signed | `tefMASTER_DISABLED` | `Held tefMASTER_DISABLED` | AccountSet (K2a) |
| K3b master enabled, then master-signed | `tesSUCCESS` → `tecNO_PERMISSION` | `Valid` | AccountSet (K3a) |
| M1b SignerListSet, then multi-signed | `tesSUCCESS` → `tecNO_PERMISSION` | `Valid` | SignerListSet (M1a) |

xrpld's finals for K1b, K3b and M1b are `tecNO_PERMISSION`, as §7 found: SB's DepositAuth. Every other row is as §6
says.

Expected tally:
- 39 of 39 as expected.
- 38 agree, 1 documented: K2b, held while xrpld refuses; it is not final, and it names K2a. No mismatch.
- Against L9: the three holds (K1b, K3b, M1b) become `Valid`, and K2b's `Valid` becomes `Held`. The engine then answers
  as xrpld's open ledger on all four who-may-sign rows. K2b is not counted as an answer, since `Held` is not final.
- The validated column still trails the open ledger on K2b (held, not refused) and on L1b, L2b and L3b (`Unknown`;
  option B here covers who may sign only).

## 9. L10b: the drill's results (2026-12-15, 22:01-22:04 UTC)

xrpld `0.0.0-dev+5f17c29`, three validators, the four amendments as before. The checker is `pq_mempool_check` from the
L10b code (sha256 `a1556cb6…`), run with `--in-flight overlay`. The prover is L9's (`96ee7908…`). The expected
verdicts (§8) were committed at 22:01 UTC, before the first submission.

**Tally.**
- 39 rows, the same as L9's: 8 fundings, 17 setup rows, 7 pairs. xrpld's answer on every row was the same as in L9.
- **36 of 39 as the table expects.** The 3 others (K1b, K3b, M1b) are the table's error again. §8 gave xrpld's
  submit result as `tesSUCCESS`; it is `tecNO_PERMISSION`, because the open ledger applies the transaction with that
  code at submission, as the final result shows. On those three, the engine's verdict, prediction and note are each as
  expected. Not re-run.
- xrpld against the engine: **38 agree, 1 documented** (K2b: held, not final, the reason naming K2a). No mismatch.
- Every pair met the gap again: all 7 firsts were out of the validated ledger when their second was checked. Four
  pairs landed in the same ledger. The signing pairs were submitted 0.044-0.052 s apart.

**Against L9, row by row.** The validated verdict changed on four rows, the four who-may-sign seconds, and on no
other:

| Row | xrpld | L9 (option A) | L10b (overlay) | without the record | xrpld's open ledger |
|---|---|---|---|---|---|
| K1b SetRegularKey, then the new key | applied (`tecNO_PERMISSION`) | `Held tefBAD_AUTH` | **`Valid`**, the note names K1a | `Invalid tefBAD_AUTH` | `Valid` |
| K2b master disabled, then master-signed | `tefMASTER_DISABLED` | `Valid` | **`Held tefMASTER_DISABLED`**, "(not final: in flight: AccountSet …)" (K2a) | `Valid` | `Invalid tefMASTER_DISABLED` |
| K3b master enabled, then master-signed | applied (`tecNO_PERMISSION`) | `Held tefMASTER_DISABLED` | **`Valid`**, names K3a | `Invalid tefMASTER_DISABLED` | `Valid` |
| M1b SignerListSet, then multi-signed | applied (`tecNO_PERMISSION`) | `Held tefNOT_MULTI_SIGNING` | **`Valid`**, names M1a | `Invalid tefNOT_MULTI_SIGNING` | `Valid` |

- The three Lether seconds (L1b, L2b, L3b) are as in L9: `Valid`, prediction `Unknown`, each naming its first. The
  overlay covers who may sign only.
- The 35 other rows are unchanged. The same 15 rows carry a note: the 7 seconds, A2-A8, and K3a, which names K2b.
  K2b was held, so it stays in the record until K3a uses its sequence.
- The validated and open-ledger verdicts now differ on one row, K2b, against four in L9. The open ledger
  answers better on K2b, L1b, L2b and L3b; the overlay on none.
- Not final or not xrpld's answer: L9 had 7 rows; the overlay has 4 (K2b held; L1b, L2b and L3b `Unknown`).
  Without the record, all 7 seconds are still wrong.

**What it says.** For who may sign, the classic effects (RegularKey, master flag, SignerList, PasskeyList) are enough
to answer as xrpld's open ledger:
- the three transactions it applied pass;
- the one it refuses is held, naming the cause, rather than passed.

K2b stays `Held` and not `Invalid` by design: AccountSet asfDisableMaster can still fail (for example
`tecNO_ALTERNATIVE_KEY`), and then the master key is not disabled. The rest of B, the three Lether rows, still needs
the confidential `doApply` port.

**Records** (lab, not committed): `privnet/drill-transactions-2026-12-15-open-ledger-b.json` and
`privnet/drill-ledgers-2026-12-15-open-ledger-b.json`. Seeds stayed in the drill's memory. The records hold no seed or
secret: the checks found none, and every 64-hex field in them is a hash, a ledger key or a public id.

## 10. The Lether half of option B, as built (2026-12-22)

`crates/xrpl-node/src/mempool/ledger_overlay.rs` (the overlay) and `confidential/effects.rs` (each type's `doApply`).
Feature `pq`, AlphaNet's profile. The switch is §8's: `set_in_flight_overlay(true)` with the record on, or
`pq_mempool_check --in-flight overlay`. With it off, the record alone and no record behave as §5 and L8 say.

The source is XRPLF's code for AlphaNet with the three branches of `c755b98` merged; the files cite it.

### What a prediction is made on

The validated entries, and on top of them what each pending transaction writes, in the order they arrived here. This
covers the seven types with a lattice prediction: MPTokenIssuanceSet, Convert, MergeInbox, ConvertBack, Send, Clawback
and Migrate. The verdict is made as before, on the validated state (and §8's overlay for who may sign).

- The result is a **prediction**. A refusal that turns on a pending transaction is a predicted `tec`, never `Invalid`.
- The note says so: "through the overlay of pending transactions: …", then the transactions whose entries it read (the
  first four by name, then how many more). A note without those words is the record's (§5): the verdict's own checks
  read an entry a pending transaction changes, and the prediction did not rely on it.
- A pending transaction judged again is judged on what arrived before it.

### What a pending transaction writes

It counts only when all of this holds:
- the engine calls it `Valid`, and the validated state alone lets its signer sign;
- it has a sequence, the next one for its account, and no other pending transaction has the same;
- its LastLedgerSequence is ahead;
- its account can pay its fee after what is pending before it;
- it carries only fields and flags the port knows;
- **its own prediction, on the same overlay, is `tesSUCCESS`.**

| Pending | What the overlay writes |
|---|---|
| MPTokenIssuanceSet of a lattice key | the issuance's key; over an EC key, the auditor's and the rotation's fields removed |
| Convert | MPTAmount, the holder's key, the inbox, the mirror, the counter; at the first, the spending and the version too; the issuance's confidential amount |
| MergeInbox | the spending, the inbox emptied, the version; with a refresh, the mirror and the counter too |
| Send | the sender's spending, mirror, counter and version; the destination's inbox, mirror and counter |
| ConvertBack | MPTAmount, the spending, the mirror, the counter, the version; the issuance's confidential amount |
| Clawback | the three balances emptied, the counter at 0, the version; both outstanding amounts |
| Migrate | the new key, the balance encrypted again, the counter at 1, the version; the EC path's fields removed |
| CredentialCreate, CredentialAccept, CredentialDelete | the credential created, accepted, deleted |
| DepositPreauth (all four forms) | the entry created or deleted |
| AccountSet of asfDepositAuth or asfRequireDest alone, or of nothing | the root's flags |
| a direct XRP Payment | no entry; its sender's sequence, and the least its balance can be |

For the classic types the port includes their own `preflight` and `preclaim`, and the reserve: the balance must cover it
whatever the pending transactions before it cost.

**Not written:** `PreviousTxnID`, `PreviousTxnLgrSeq`, the directory page of a new entry (`OwnerNode`, `IssuerNode`,
`SubjectNode`), and a root's sequence, balance and owner count (the overlay tracks those apart). No confidential
prediction reads them from the entry.

### What stays `Unknown`, and why

A pending transaction that does not count makes every entry it may write unclear. A prediction that reads one is
`Unknown`, and names the transaction and the reason.

| Case | Why |
|---|---|
| a Payment of the token | not ported: it can fail in ways that depend on limits, freezes and authorization. The parties' MPTokens are unclear, and the issuance when the issuer is a party |
| its own prediction is a `tec` or `Unknown` | the engine could be wrong about the refusal, and then its writes would be missing |
| held (a fee below the floor, a key not known, …) | xrpld may still apply it |
| a ticket | its place among the account's other transactions is not known |
| a gap in the account's sequence; two with one sequence; a transaction after one that does not count | which of them the ledger takes, or when, is not known |
| MPTokenAuthorize, a lock, any other MPTokenIssuanceSet, MPTokenIssuanceCreate or Destroy | not ported; the MPToken or the issuance they name is unclear |
| an issuance with a coupon schedule | a Convert or ConvertBack settles it first; not ported |
| a ballot type | the vote lock is not ported; everything about the voter's account is unclear |
| another AccountSet, SetRegularKey, SignerListSet, an offer, … | the account's next transactions are unclear; the entries of others are not |
| an offer or a check in the token | it may reach another holder: everything about the token is unclear |
| a type whose fields do not name what it writes (an escrow finished or canceled, vaults, loans, contracts, AMM pools, AccountDelete, a Payment with Paths, …) | **every** confidential prediction is `Unknown` while it is pending |
| the account may not be able to pay the fee, or the reserve of a new object | the overlay knows only the least the balance can be |
| a Payment to an account that does not exist yet | it may create it |
| the transaction judged has a pending one's sequence, or leaves a gap | xrpld refuses the first (`tefPAST_SEQ`) and holds the second (`terPRE_SEQ`) |
| more is pending than the bounds below | not applied |
| the ballot types and `c755b98`'s other key moves | their predictions are not made through the overlay: §5's rule |

### What it cannot see

- **Transactions the engine never judged.** As in §5.
- **The queue and the load.** xrpld may queue a transaction whose fee is below its open ledger's (`terQUEUED`): it is
  not in the open ledger, and here it counts.
- **Another order.** It is the order of arrival here. Another server's can differ, and so can the canonical order of
  the ledger that closes. For two accounts whose transactions depend on each other the final result can differ from any
  open ledger's. The drill met this in 3 of 26 pairs (§12).
- **An expired credential** that a pending transaction of another account deletes without naming it (a permissioned
  domain's check). xrpld then says `tecBAD_CREDENTIALS`, and the engine `tecEXPIRED`.

### Bounds

- At most 256 pending transactions, and 16 MB of them, are applied. The record keeps at most 4,096 with the overlay on;
  past that every confidential prediction is `Unknown` until the ones left out can no longer apply.
- **A proof is verified once for a statement.** The verdict is kept under the hash of every public input (the proof, its
  context, the keys, the ciphertexts), 4,096 of them. When a transaction is judged and then noted, noting it costs
  no verification.
- The overlay is kept between checks. A new transaction is applied on top. It is built again when a validated ledger
  arrives (`prune_in_flight`), when the parent close time changes, or when an entry it was built on is not what the state
  holds now. No proof is verified again unless its statement changed.
- One check verifies at most 4 proofs for pending transactions (8 when the state changes during it) besides its own. One
  that is left over is unclear until a later check.

Measured in the test build (the lattice crate optimized, the engine not):

| | Time |
|---|---|
| a Send's check with 8 to 17 pending, its proof included | about 100 ms, of them the proof 69 ms (the first in a process also builds its tables) |
| a check without a proof, a few pending | 1.4 ms |
| a check with 256 pending, applied already | 12 ms |
| the same just after a validated ledger: all 256 applied again | 56 ms |

An optimized build was not measured.

### How the entries were checked

The lab's records hold the metadata of every transaction their networks applied, so xrpld's own entries are the
reference, field by field.

- **In the repository** (`tests/mempool_lether_overlay.rs`, the vector `lether_overlay_chains_2026-12-15.json`): two runs
  of a private network of xrpld 5f17c29, 32 transactions with genuine proofs. Every one is judged with all those before
  it still pending, on the ledger before the first, and gets the result it had in xrpld, `tesSUCCESS` for each with a
  prediction. After each, the entries the overlay holds equal those xrpld's metadata gives: **402 fields, 0 differ.**
  - The first run is §6's: three AccountSet, three DepositPreauth, CredentialCreate, IssuanceSet, three Convert,
    MergeInbox, L1a, L1b, L2a, L2b, L3a, L3b. L1b, L2b and L3b are answered as xrpld's open ledger answered them.
  - The second adds MergeInbox with a refresh, ConvertBack and Clawback.
- **Over all the lab's lattice records** (the ignored test `every_lab_record`; the records are not in the repository):
  each ported transaction alone on the ledger before it, each refused one's code, and every run of consecutive ones
  pending together. 234 applied transactions alone (103 Convert,
  28 MergeInbox, 24 Send, 12 ConvertBack, 4 Clawback, 12 IssuanceSet, 17 credential, 17 DepositPreauth, 17 AccountSet),
  131 with a `tec`, each predicted with xrpld's code, and 201 in 29 runs: **3,959 fields, 0 differ.** One more, an
  IssuanceSet of something else than the key, is `Unknown`, as it should be. Two of the records are repeats of a
  drill.
- **Tables:** 22 pairs and chains and 25 `Unknown` cases, each with the overlay, with the record alone and with neither.

Those records are from 5f17c29, and hold no Migrate, no issuer's key move over an EC key, no CredentialDelete and neither
form of DepositPreauth's withdrawal. **The drill of §12 measured those, and every other ported type, on our merge of `c755b98`'s
code.** Not measured: a key move whose issuance has an auditor's key or a rotated one, and an AccountSet of
asfRequireDest.

### Behaviors of the ported code to know

- After an issuer's key moves to a lattice key, a holder that has not migrated cannot be clawed back:
  `ConfidentialMPTClawback.cpp:168-170` gives `tecNO_PERMISSION` for a mirror that is not a lattice ciphertext. This is
  read from the code and was not run.
- A gap in option A that this work found is corrected in §5.

## 11. The drill (planned here before it was run; its results are §12)

One private network of xrpld with `c755b98`'s code and the four amendments of §6 plus ConfidentialMPTMigration. The checker is
built from this code and run with `--signing-authority on --in-flight overlay --overlay-entries on`. In each pair the second
is made and submitted at once, as in §6.

**For every row** the driver also compares `overlay_entries` with `ledger_entry` "current" for the same key, and, once
validated, with the metadata. Expected: every field equal but those listed as not written.

| Row | Pending | Then | xrpld's open ledger | The overlay, expected |
|---|---|---|---|---|
| R1-R39 | §6's 39 rows, unchanged | | as §9 | as §9, and L1b, L2b, L3b `code:tesSUCCESS`, the note naming L1a, L2a, L3a |
| N1 | CredentialDelete by the issuer | a Send with it | tecBAD_CREDENTIALS | `code:tecBAD_CREDENTIALS`, names CredentialDelete |
| N2 | DepositPreauth Unauthorize | a Send | tecNO_PERMISSION | `code:tecNO_PERMISSION`, names DepositPreauth |
| N3 | DepositPreauth UnauthorizeCredentials | a Send with them | tecNO_PERMISSION | `code:tecNO_PERMISSION`, names DepositPreauth |
| N4 | the stale proof: a Send | a second Send whose proof is made from the validated ledger | tecBAD_PROOF | `code:tecBAD_PROOF`, names ConfidentialMPTSend |
| N5 | 22 adds, then a Convert | a Send | tecLIMIT_EXCEEDED | `code:tecLIMIT_EXCEEDED`, names ConfidentialMPTConvert |
| N6 | IssuanceSet: a lattice key over the EC key | a holder's Migrate (a genuine receipt) | tesSUCCESS | `code:tesSUCCESS`, names MPTokenIssuanceSet |
| N7 | that Migrate | its holder's Send | tesSUCCESS | `code:tesSUCCESS`, names ConfidentialMPTMigrate |
| N8 | a Payment of the token | a Convert by its destination | tesSUCCESS | `unknown:in flight: Payment` |
| N9 | a MergeInbox by a ticket | a Send by its account | tesSUCCESS or tecBAD_PROOF, by the proof | `unknown:in flight: ConfidentialMPTMergeInbox` |
| N10 | a Send with a junk proof | a good Send by the same account | tesSUCCESS | `unknown:in flight: ConfidentialMPTSend` |

N6 and N7 need a receipt from the migrate guest. Without one they stay unmeasured.

## 12. The drill's results (2026-12-22, 11:03-14:00 UTC)

Private networks of three validators, every socket on 127.0.0.1. The server is our own merge of XRPLF's public branches
(AlphaNet's published code and the three branches of `c755b98`; `server_definitions` `2E6A6538…`), **not** AlphaNet's
build. AlphaNet's enabled amendments were on, and ConfidentialMPTMigration: a superset of the ones §11 names. The checker is an optimized build of this
code. The expected results were in the driver before each network's first transaction, and none was changed after.

| Network | Rows | As expected | xrpld's open ledger against the overlay's entries | xrpld's metadata against them |
|---|---|---|---|---|
| R: R1-R39, N1-N5, N8-N10 | 55 | **53** | 321 fields, 0 differ | 144 fields, 0 differ |
| X: added after R (below) | 16 | **14** | 174 fields, 0 differ | 72 fields, 7 differ, all of one pair (order, below) |
| M: N6 and N7, with the key move (N6a) and the destination's Convert (N7a) | 4 | **4** | 120 fields, 0 differ | 27 fields, 0 differ |

**R1-R39: 39 of 39.** L1b, L2b and L3b, `Unknown` in §9, are now `tesSUCCESS`, as in xrpld, and each note names the
transaction before it.

**On every second row the overlay either gave the open ledger's answer or gave none.** The checker also judged each row against
xrpld's open ledger itself. Of the 23 second rows of R and X, the overlay's answer is the same on 18. On the other 5 it is not final or
`Unknown`, as the table says: K2b is held, and N8, N9, N10 and X8 are `Unknown`. The validated ledger alone gives
another answer than the open ledger on 19 of the 23. Every pair met the gap: the first was not yet validated when the
second was judged.

**The four rows not as expected**, none by the engine's error:

| Row | Expected | xrpld | The engine | Why |
|---|---|---|---|---|
| N8a, SI pays SA the token | `tesSUCCESS` | `tecNO_PERMISSION` | `Valid`, no prediction | The table's error: SA has DepositAuth (S6) and did not preauthorize SI. X8 is the same row with a payment that applies |
| N2, a Send after SB's Unauthorize | `tecNO_PERMISSION` | open ledger `tecNO_PERMISSION`, final `tesSUCCESS` | `tecNO_PERMISSION` | order |
| XCa, a Clawback, with the holder's Convert after it | `tesSUCCESS` | open ledger `tesSUCCESS`, final `tecBAD_PROOF` | `tesSUCCESS` | order: the Convert was first (transaction 0 of the ledger, the Clawback 1) |
| XC, that Convert | the entries as the overlay held them | both applied, the entries of the other order | `tesSUCCESS` | order: 7 fields differ from the metadata; right after the submission all 18 were equal to the open ledger's |

**The closed ledger's order is not the open ledger's.** Two accounts' transactions in one ledger are applied in
canonical order, not in the order they arrived. N2 (R's record holds no order inside a ledger; all three nodes'
databases have the Send at 0 and the withdrawal at 1 of ledger 46) and X22 (the same pair again: 1 of 4 times) and XCa came out the other way. xrpld's own
open ledger predicted the same as the engine each time, so this is a limit of what an open ledger can say, not of the
overlay's copy of it. Two pairs of one account never came out so: its sequence orders them.

It has a consequence worth knowing, seen once here: a Clawback's proof is about the holder's mirror as it stands. A
Convert by the holder that the ledger takes first changes the mirror, and the Clawback fails with `tecBAD_PROOF`. By the
code a Send to the holder would do the same; that was not run.

**X** was added after R's run, with its own expected results written before its first transaction: N8 with a payment that
applies; N2 four more times (either final result expected); and pairs that start with a refresh, a ConvertBack and a
Clawback, which R has not.

**N6 and N7: the balance move, its four transactions pending together.** An issuer with an EC key and 300 outstanding
sets a lattice key; the holder's ConfidentialMPTMigrate, the destination's Convert (its lattice key) and the holder's Send
from the moved balance follow within 1.1 s, none of the first three validated yet. xrpld applied all four in ledgers
3,340 and 3,341, and the overlay predicted each `tesSUCCESS`. The validated ledger alone says `tecNO_PERMISSION` for the
last three. The receipt is genuine, but of **our build** of XRPLF's guest: this network's server and checker verify our
image ID, not XRPLF's. It took 2 h 9 min to make, before the first of the four was submitted: the binding holds the
issuer's new key, which is known before the ledger holds it.

**Still not checked against xrpld:** AlphaNet's own build; a receipt of XRPLF's own guest; the overlay with other traffic around it; the queue (`terQUEUED`)
and an escalated fee.

**Records** (lab, not committed here): `privnet/drill-transactions-2026-12-22-overlay-{r,x,m}.json`, driver
`privnet/overlay_drill.py`. Seeds stayed in memory. The records hold none: checked by decoding every string that could be
one.
