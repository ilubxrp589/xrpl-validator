# Escrows that a key releases (2026-12-23)

Feature `pq`. Read in XRPLF's public branch `xrplf/escrow-key-condition` (9e1d6a1f12, 16 December 2026). Its amendment,
`EscrowKeyCondition`, is `Supported::No` there and on no public network, AlphaNet included. Not on `main`, not in the live validator.

## 1. What it is

An escrow's `Condition` has been the hash of a secret: whoever learns the secret finishes the escrow. The branch adds a second kind
(crypto-condition type 5), the hash of a **public key**. Only a signature of that key finishes the escrow.

| | Bytes |
|---|---|
| Condition | `A5 len { 80 20 <fingerprint> , 81 len <cost> }`: 39 bytes for a key under 128 bytes, 40 above |
| fingerprint | SHA-256 of `30 len { 80 len <public key> }` |
| cost | the public key's size, a DER integer |
| Fulfillment | `A5 len { 80 len <public key> , 81 len <signature> }`, with no size limit of its own |
| The key signs | `ECD\0` ‖ the network ID (4 bytes, big-endian) ‖ the escrow's ledger key |

- The signature names one escrow of one network. It is of no use for another escrow of the same key.
- The key need not belong to an account, and anybody may send the EscrowFinish.
- The condition names no algorithm. The server looks the key up in its own table of algorithms, so a post-quantum key is a key of this
  kind as soon as the table has it (§5: it is so). `xrplf/quantum` (36d57223e9) puts ML-DSA-44 in the same table; the two branches merge with one
  conflict, in the list of amendments.
- A key named by reference (UOV's, an account reference) is in no such table as a key that verifies by itself.

## 2. What the engine checks (`mempool/escrow_key.rs`)

| Where xrpld checks it | What | Answer |
|---|---|---|
| `EscrowCreate::preflight` | the condition parses; a key's only with the amendment | `temMALFORMED` |
| `EscrowFinish::preflight` | a condition and a fulfillment, or neither | `temMALFORMED` |
| `EscrowFinish::preflightSigValidated`, with fixCleanup3_5_0 | both parse; a key's only with the amendment, and only a key whose algorithm is on | `temMALFORMED` |
| `EscrowFinish::doApply` | the signature, and that the condition is the escrow's | `tecCRYPTOCONDITION_ERROR`: the fee is taken, so the engine says `Valid` and predicts the code |

This includes the preimage conditions rippled has always had: the mempool check read neither field before.

The prediction, for a key condition: `tecNO_TARGET` without the escrow, `tecNO_PERMISSION` outside its times, then the signature. With
SmartEscrow on, or once the signature is good, it says that it does not know the rest. An escrow that a pending transaction makes,
finishes or cancels is in the in-flight record: the prediction is then unknown, naming that transaction.

A weak Ed25519 key (a point of small order) accepts one signature for every message; such a key finishes nothing, as in the branch.

## 3. An escrow nobody can finish

The ledger takes the hash, not the key, so an EscrowCreate can name a key whose algorithm the ledger does not have. That escrow can be made
and not finished (`temMALFORMED`) until the algorithm's amendment is on (rows U1, U2, and network EQ). With a `CancelAfter` the money comes back; without one it waits.

## 4. Tests

`mempool/escrow_key.rs`: the two parsers against the branch's own malformed cases, the message, one escrow of one network, a weak key.
`tests/mempool_escrow_key.rs`: the transactions, by amendment, and the predictions.

## 5. Live

The lab's drill `privnet/escrow_key_drill.py` (`privnet/escrow-key-2026-12-23.md` there): `xrplf/quantum` 36d57223e9 merged with
`xrplf/escrow-key-condition` 9e1d6a1f12, private networks, secp256k1, Ed25519 and ML-DSA-44 keys, by `xrplf/quantum`'s profile.

| Network | Rows | xrpld | The engine |
|---|---|---|---|
| EK: EscrowKeyCondition and Quantum on | 41 | 41 | 41 |
| EN: EscrowKeyCondition off | 7 | 7 | 7 |
| EQ: Quantum off | 6 | 6 | 6 |
| EF: `xrplf/falcon` 91d172e7f1 in place of `xrplf/quantum`, Falcon-512 | 11 | 11 | 11 |

An ML-DSA-44 signature finished five escrows, a Falcon-512 one two. On EK the engine predicted all 18 `tecCRYPTOCONDITION_ERROR`, `tecNO_TARGET` and
`tecNO_PERMISSION` rows by their code. Finishing with ML-DSA-44 costs 2,670 drops: a base fee times 33 and one more for each 16 of the
fulfillment's 3,744 bytes. With Falcon-512, 1,310.
