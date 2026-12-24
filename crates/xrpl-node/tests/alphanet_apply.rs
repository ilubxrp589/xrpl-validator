//! Feature `pq`: the exam. The engine applies ledgers of XRPLF's code for AlphaNet (`vectors/alphanet_exam`) and leaves every entry as that
//! code left it, byte for byte; where code ran, it used the same fuel. `docs/post-quantum/alphanet-apply-2026-12-23.md`.
//!
//! Nine private networks of 23 December 2026, and one server alone for: what code may ask (`CO`), vaults and loans (`VA`), loans in trouble
//! (`LT`), the same on vaults of before (`LO`), trades through every kind of pool and through books (`PO`, `PB`), the same with tokens (`TK`,
//! `TP`, `TQ`), who pays for whom (`SP`), firewalls (`FW`), proposals (`PP`), manifests (`MF`), balances that nobody can read (`IA`, `IB`),
//! secret ballots (`VO`, `VB`), leased accounts (`LS`), a vote on the fees (`FE`) and interest by the second (`EN`). `CE` and `CF` are of XRPLF's
//! released 3.5.0, on the main network's rules and what it could vote in next: balances encrypted on the elliptic curve. In `SP`, `FW`, `PP` and `MF` some go
//! by ticket, in a batch, by a delegate or with a sponsor's fee.
//!   cargo test -p xrpl-node --features pq --test alphanet_apply -- --nocapture
#![cfg(feature = "pq")]

use xrpl_node::alphanet_exam::sit_from_sets;

/// The ledgers that have transactions.
const SETS: usize = 4650;

#[test]
fn as_xrpld_left_them() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/alphanet_exam");
    let mut paths: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    paths.sort();
    let r = sit_from_sets(&paths, 40);
    println!("{} of {} ledgers the same to the byte", r.same, r.ledgers);
    let bad = |(kind, m): (&String, &xrpl_node::alphanet_exam::Mark)| (m.code != m.all || m.entries != m.all).then(|| kind.clone());
    let bad: Vec<String> = r.marks.iter().filter_map(bad).collect();
    let of_bytes: Vec<&String> = r.said.iter().filter(|s| !s.contains("from the set alone")).collect();
    assert!(bad.is_empty() && r.same == r.ledgers, "{bad:?}\n{of_bytes:#?}");
    // From each ledger's set alone the engine finds the order and the results too. In five (`PB`, `PO`, `TP`) the set also held a transaction that
    // came to nothing: the hash of the whole set salts the order, and those recordings do not have it.
    assert_eq!((r.sets, r.sets - r.ordered), (SETS, 5));
    // Every ledger and every transaction was there to be sat for.
    assert_eq!((r.ledgers, r.marks.values().map(|m| m.all).sum::<usize>()), (9215, 9266));
}

/// `QuantumRecover` and `ConfidentialMPTMigrate`, which are off on AlphaNet, from two private networks of 23 December. The proofs in them are real, made
/// with XRPLF's two programs as we built them, so their program IDs are ours: a lab build (feature `lab-image-ids`) takes them, a normal one only
/// XRPLF's. In `MG3` and `QR1` a byte of the proof was changed; `MG2` moves the issuer's key.
#[test]
fn proofs_of_another_program_prove_nothing() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/alphanet_own_ids");
    let sit = |names: &[&str]| sit_from_sets(&names.iter().map(|n| dir.join(format!("{n}.json.gz"))).collect::<Vec<_>>(), 40);
    #[cfg(feature = "lab-image-ids")]
    {
        const OURS: [&str; 2] = ["4f69bda4676547eb5be2fe5d399fc78b4636eed5452b36c626e4496198816d52", "e59c8e54cbbd0641a0d0927504ad2287462f588396fb77208ef501b57afa4d45"];
        let id = |h: &str| hex::decode(h).unwrap().try_into().ok();
        xrpl_node::mempool::set_lab_image_ids(id(OURS[0]), id(OURS[1]));
        let r = sit(&["MG2", "MG3", "MG4", "QR1", "QR2", "QR3"]);
        assert_eq!((r.same, r.ledgers, r.ordered), (6, 6, 6), "{:#?}", r.said);
    }
    #[cfg(not(feature = "lab-image-ids"))]
    {
        let r = sit(&["MG2", "MG3", "QR1"]);
        assert_eq!((r.same, r.ledgers), (3, 3), "{:#?}", r.said);
        let r = sit(&["MG4", "QR2", "QR3"]);
        let refused = r.said.iter().filter(|s| s.contains("ours tecBAD_PROOF, theirs tesSUCCESS")).count();
        assert_eq!((r.same, refused), (0, 3), "{:#?}", r.said);
    }
}
