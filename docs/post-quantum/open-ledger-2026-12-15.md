# The open ledger: a design for L9 (2026-12-15, design only, nothing implemented)

The documented limit reads: "the state is the last validated ledger the engine read, not xrpld's open ledger". This
note covers four things:
- what that gap is;
- which of the engine's answers it changes;
- the ways to close it, with their size and risk;
- which one I recommend.

It is a design for a decision. No code here changes.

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
