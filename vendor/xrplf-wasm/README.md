# The machine that runs escrow code and contracts on AlphaNet

These three crates are XRPLF's, not ours: `crates/xrpl-wasm-vm`, `crates/xrpl-host-functions` and
`crates/xrpl-host-functions-macros` of [XRPLF/rippled](https://github.com/XRPLF/rippled), branch `alphanet`, commit
`a867de5e66d72f8fd404f32614f850d9ff4a14fc`, unchanged, with their tests. Their licence is in `LICENSE.md` (ISC, the XRP Ledger
developers). Only `Cargo.toml` in this folder is ours: their workspace without the members that connect it to C++.

Our engine must give the same result and use the same fuel as xrpld, to the unit, so it runs the same machine (on
[wasmi](https://github.com/wasmi-labs/wasmi) 2.0.0, the version they pin). That version has since been yanked: 2.0.1 to 2.0.6 fix
faults in it, and 2.0.1 counts fuel differently, so a newer one would not give the results of AlphaNet's servers. The workspace
takes 2.0.0 from wasmi's repository at its tag. When AlphaNet moves, this moves; nothing but this test branch should use it. What the machine asks the ledger is answered by
`crates/xrpl-ledger/src/tx/alphanet/code.rs`. It is built with feature `pq` only.

To take a newer version: copy the three folders again, compare the pinned versions, and sit the exam
(`docs/post-quantum/alphanet-apply-2026-12-23.md`).
