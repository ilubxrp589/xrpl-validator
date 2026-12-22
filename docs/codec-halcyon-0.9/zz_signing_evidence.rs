/// Signing evidence (2026-12-09, not committed): every node signature the engine makes, for fixed test seeds and real
/// mainnet ledgers, written as hex to $EVIDENCE_OUT, so that faffe5e's tree and codec/halcyon-0.9's can be diffed.
/// Identical text in both trees; run alone (`--test-threads 1`): it sets the clock and cookie inputs per validation.
#[cfg(test)]
mod zz_signing_evidence {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;

    /// Test seeds only (never a production key): eight fixed 16-byte values.
    fn seeds() -> Vec<[u8; 16]> {
        let mut v: Vec<[u8; 16]> = vec![[0x01; 16], [0x5A; 16], [0xC3; 16], [0xFF; 16]];
        for i in 0u8..4 {
            let h = xrpl_core::crypto::signing::sha512_half(format!("signing evidence seed {i}").as_bytes());
            let mut s = [0u8; 16];
            s.copy_from_slice(&h[..16]);
            v.push(s);
        }
        v
    }

    /// Real mainnet ledgers from this repository's recorded vectors: each mainnet vector names its parent ledger's
    /// hash and close time (`parent_hash`, `parent_close_time`, `seq` - 1). Sorted by sequence, distinct.
    fn ledgers() -> Vec<(u32, [u8; 32], u32)> {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors");
        let mut out = std::collections::BTreeMap::new();
        for e in std::fs::read_dir(dir).expect("vectors") {
            let p = e.expect("entry").path();
            let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
            if !name.ends_with(".json") || name.contains("testnet") || name.contains("devnet") || !p.is_file() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&p).expect("read")) else { continue };
            let (Some(seq), Some(ph), Some(pct)) = (v["seq"].as_u64(), v["parent_hash"].as_str(), v["parent_close_time"].as_u64()) else {
                continue;
            };
            if seq < 90_000_000 {
                continue;
            }
            let Ok(h) = <[u8; 32]>::try_from(hex::decode(ph).expect("hex").as_slice()) else { continue };
            out.insert(seq as u32 - 1, (h, pct as u32));
        }
        out.into_iter().map(|(s, (h, t))| (s, h, t)).collect()
    }

    #[test]
    fn write_signing_evidence() {
        let Ok(path) = std::env::var("EVIDENCE_OUT") else { return };
        let _ = rustls::crypto::ring::default_provider().install_default();
        std::env::set_var("XRPL_EVIDENCE_COOKIE", "1311768467294899695"); // 0x1234567890ABCDEF
        std::env::remove_var("XRPL_DOMAIN");
        std::env::remove_var("XRPL_VOTE_PENDING_ONLY");
        let mut out = std::io::BufWriter::new(std::fs::File::create(path).expect("out"));
        let dir = std::env::temp_dir().join(format!("zz-signing-evidence-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let ledgers = ledgers();
        assert!(ledgers.len() >= 50, "{} ledgers", ledgers.len());
        let votes = crate::validation::amendment_votes();
        writeln!(out, "ledgers {} voting {} votes {}", ledgers.len(),
                 ledgers.iter().filter(|l| crate::consensus::amendment_vote::is_voting_ledger(l.0)).count(), votes.len()).unwrap();
        // Shared values for the handshake: all zero, all one bits, and SHA-512Half of 0..18.
        let mut shared: Vec<[u8; 32]> = vec![[0u8; 32], [0xFF; 32]];
        for i in 0u32..18 {
            shared.push(xrpl_core::crypto::signing::sha512_half(&i.to_be_bytes()));
        }
        for (n, seed) in seeds().iter().enumerate() {
            // The production path: a seed file (hex, mode 600) read by paths::load_or_create_seed, then from_seed.
            let f = dir.join(format!("seed-{n}.hex"));
            std::fs::write(&f, hex::encode(seed)).expect("seed file");
            std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o600)).expect("mode");
            let (s, created) = crate::paths::load_or_create_seed(f.to_str().expect("path")).expect("seed");
            assert!(!created);
            let id = crate::peer::identity::NodeIdentity::from_seed(&s).expect("identity");
            let tag = hex::encode_upper(seed);
            writeln!(out, "key {tag} node {} master {}", hex::encode_upper(id.public_key()), hex::encode_upper(id.master_public_key())).unwrap();
            writeln!(out, "manifest {tag} {}", hex::encode_upper(crate::validation::build_manifest(&id))).unwrap();
            for sv in &shared {
                // As outbound_handshake builds them: the node key's (secp256k1) signature over the shared value, the
                // Session-Signature header (base64) and the Public-Key header (base58 node public key); then the
                // check outbound_handshake makes of a peer's: the header decoded, secp256k1::verify over the value.
                let sig = id.sign(sv).expect("sign");
                let b64 = base64_encode(&sig);
                let pk = encode_node_public_key(id.public_key());
                let back = base64_decode(&b64).expect("base64");
                let ok = xrpl_core::crypto::secp256k1::verify(id.public_key(), sv, &back).unwrap_or(false);
                writeln!(out, "handshake {tag} {} sig {} Public-Key: {pk} Session-Signature: {b64} verify {ok}",
                         hex::encode_upper(sv), hex::encode_upper(&sig)).unwrap();
                // The engine's Ed25519 signer (the master key, master_sign) over the same value, and the check
                // outbound_handshake makes of an Ed25519 peer's session signature (ed25519::verify over the value).
                let msig = id.master_sign(sv).expect("master sign");
                let mok = xrpl_core::crypto::ed25519::verify(id.master_public_key(), sv, &msig).unwrap_or(false);
                writeln!(out, "ed25519 {tag} {} sig {} b64 {} verify {mok}", hex::encode_upper(sv), hex::encode_upper(&msig),
                         base64_encode(&msig)).unwrap();
            }
            for (seq, hash, close) in &ledgers {
                // SigningTime: the ledger's recorded close time (Ripple epoch) plus 3 s, as the clock would read it.
                std::env::set_var("XRPL_EVIDENCE_NOW_UNIX", (*close as u64 + 946_684_800 + 3).to_string());
                let voting = crate::consensus::amendment_vote::is_voting_ledger(*seq);
                let v = crate::validation::sign_validation(&id, *seq, hash, if voting { Some(&votes[..]) } else { None });
                assert!(!v.is_empty());
                writeln!(out, "validation {tag} {seq} {} {}", hex::encode_upper(hash), hex::encode_upper(&v)).unwrap();
            }
        }
        std::env::remove_var("XRPL_EVIDENCE_NOW_UNIX");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
