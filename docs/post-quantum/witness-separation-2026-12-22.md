# WitnessSeparation: transactions stored without their signatures, 2026-12-22

XRPLF's `xrplf/quantum` (@36d57223e9) has an amendment under which a closed ledger keeps each transaction without its
top-level signing fields, under the ID of the full transaction (`Ledger.cpp:581-612`). It is on no public network:
AlphaNet does not list it (read 2026-12-22).

## What is here (feature `pq`)
- `xrpl_ledger::shamap::tx_tree::compute_stored_tx_tree_root`: the transaction tree's root with each leaf's key given.
- `xrpl_node::witness_separation`: whether a ledger is built under the rule (its parent's amendments decide), a transaction's stored
  form, the check of a closed ledger against its header, and whether a signed transaction the engine holds is the one a
  ledger stores.

Checked against 20 ledgers that an xrpld of that branch closed with the amendment on: each root is rebuilt, and each of
the signed transactions sent to that server has exactly the stored form its ledger holds. Each of those ledgers holds one
transaction, so trees with several stored transactions are covered only by the shared tree code's older tests.

## What is not here: the live engine does not call it
On a network with the amendment on, today's engine would refuse every ledger that holds a signed transaction. That is
safe (it stops, it does not follow a wrong ledger), and it is not support. Wiring it in means:
1. **The ID travels with the bytes.** The engine passes `(transaction, metadata)` pairs and recomputes each ID from the
   bytes: `peer_source` (assembling a ledger from peers), `peer_fetch`, `ws_sync`'s transaction gate, `meta_check`,
   `native_meta`, and the tree code that reads leaves from peers. Each has to carry the leaf's key.
2. **The ledger the engine builds itself** has to store the separated form when its parent's amendments say so, or its
   own hash differs from the network's.
3. **Its own proof of a stored transaction.** With no signature stored, the engine can check a transaction only when it
   saw it signed (`is_stored_as`); otherwise it trusts the validated header.
4. **Applying from a stored ledger**: signature checks must be skipped for a transaction read from one, never for one
   that arrives from a peer or a client.
5. **A soak** on a network that has it.

Items 1 and 2 change the paths the mainnet validator signs from, so they wait for the decision to bring this branch to
production.

## Tests
xrpl-node `--lib --bins --tests`: with `pq` 2,686 passed, 0 failed, 7 ignored (3 new); default 2,503, 0, 6, as before.
xrpl-ledger `--lib`: 1,168 passed, 0 failed, 6 ignored.
