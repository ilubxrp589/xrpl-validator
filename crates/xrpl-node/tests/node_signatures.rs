//! The node's own signatures, byte for byte the old codec's (2026-12-09: the codec switch to the SDK's 0.9 core).
//!
//! The vectors below are what the engine at `faffe5e` (the 0.1 codec, the deployed `main`) produced for three fixed
//! seeds: the node's secp256k1 key and Ed25519 master key, its signature over three 32-byte digests (as the peer
//! handshake signs its shared value and a validation its signing hash: rippled's `signDigest`), its master key's
//! signature over a message, and its whole manifest (both signatures, `build_manifest`, default domain). secp256k1
//! signs with an RFC 6979 nonce and Ed25519 deterministically, so the same key and the same data must give the same
//! bytes: the switch changes nothing a peer or a validator list sees. Each signature must also verify.
//!
//! Ported from production's branch `codec/halcyon-0.9` (4824728; not merged here). This branch's identity, validation
//! and manifest code is its base's (06e348b), the same files as `faffe5e`'s, so the vectors are the same; they were
//! also captured from this branch's own tree before the switch (900ca9ef, its forked 0.1 codec): the same 21 values.
use xrpl_core::address::KeyType;
use xrpl_core::crypto::signing::{sha512_half, Seed};
use xrpl_node::peer::identity::NodeIdentity;

struct Vector {
    seed: u8,
    public_key: &'static str,
    master_public_key: &'static str,
    /// (message, signature over SHA-512Half of the message)
    signs: [(&'static [u8], &'static str); 3],
    /// the master key's signature over b"MAN\0test"
    master_sign: &'static str,
    manifest: &'static str,
}

const VECTORS: [Vector; 3] = [
    Vector {
        seed: 0x11,
        public_key: "03B41C770E3DE7B0DB75688B86BC574473CF4801990AB9A3F4EF74C02B56D45F55",
        master_public_key: "EDAAB10A4CF44C6FAA9D5A46580B073709ADD4C72E531719C20485DE52F71EA5BC",
        signs: [
            (b"handshake", concat!(
                "304402201E44D4A74A2904279433108D7E5E14A310363E4EBF8B7E21389AFAE674644AD50220103D766C190AF9591F1B",
                "4A9A52E1F4EFD9D482C0D11B785B206E7CB5191696BF",
            )),
            (b"validation", concat!(
                "304402206301B99E9F9470E96C7805A2318C7E2DBCB08B68C332A4AE2966A97569D0073F02203EB8A7B6E5F32787638D",
                "7D990D6A8F58A22E168EF9A4B79EEA79F22193BDF3C7",
            )),
            (b"\0", concat!(
                "304402203CD165284A149CDD11ACF8982D01B0F536BBC00F99984F03034AE202B671B487022056FA4F4C06ECE08BD3D6",
                "B415611058273E6A1AF63012CB524AB2ABC588D63170",
            )),
        ],
        master_sign: concat!(
            "6BA7FB2018E72B5267B23FC60AA88CD498E2C6EFCA1558D65BD4C43D508012A5A1C45894A3597843961BE721130CB1BA",
            "5E7AA761349CB43FC66C450D37EA9501",
        ),
        manifest: concat!(
            "24000000017121EDAAB10A4CF44C6FAA9D5A46580B073709ADD4C72E531719C20485DE52F71EA5BC732103B41C770E3D",
            "E7B0DB75688B86BC574473CF4801990AB9A3F4EF74C02B56D45F55771068616C63796F6E2D6E616D65732E696F764730",
            "45022100B2E8913EBE23A8DDFB4C22C6DDB5C8588E27ED3FFA1AFB2885A55F519DD00145022059DFA145858510FBA355",
            "0F2D135F7A8232F9D92DA9CD673E8BA5C491FB56B0DD7012402BCA80BB124504C282615D49F6D99F947D116A844BB8F4",
            "5015D767B53B30F08408307E0E9765F7BBC5DE75083C8489960843ACB34F1AEA1E8AC75D38CBC3C10A",
        ),
    },
    Vector {
        seed: 0x5A,
        public_key: "033367669A8B0CDFA8329BF51F7144325F0BFF244F88ED9C302749BB2D9A02D323",
        master_public_key: "EDFADD2884A41AD6FC61443B04E149F75E0368C8957DE442BFC80995CBD0D8D48D",
        signs: [
            (b"handshake", concat!(
                "304402206C481FA78B81562304670CC7DDD0EF08CA59B66033979FE5CA8390F2A44E7F63022018C1B3CA25AB15665126",
                "13D94FA50C5A5DE72727D0C57EBDD3D6923A76635EFB",
            )),
            (b"validation", concat!(
                "304502210093D3B15C26D79CFB321C887D52ED0B248FD91CD7959E922126ED26C6189692A402201961F22021EE8E0547",
                "925B8F8DB07C083086D1D5FC11AFFC9FA72C8AF18299BF",
            )),
            (b"\0", concat!(
                "3045022100C4F6CF7F983CF449533A3DC27DDF51DA5695A703110CEB348CB3F7FC56F5689B02201AA080A67CC3650888",
                "997245F41D715155D61EA03D0277580C7F7C596065D8F8",
            )),
        ],
        master_sign: concat!(
            "8AB4AB74F9BA052A386186AE249BBA66834C43666D5F17BD6C2DE836410F15D65E8F0F048D6EB9302BCD74525B529EDF",
            "EB8787F80CC6F858664A883B1702D405",
        ),
        manifest: concat!(
            "24000000017121EDFADD2884A41AD6FC61443B04E149F75E0368C8957DE442BFC80995CBD0D8D48D7321033367669A8B",
            "0CDFA8329BF51F7144325F0BFF244F88ED9C302749BB2D9A02D323771068616C63796F6E2D6E616D65732E696F764630",
            "4402200B14A89CF56CF33EB4969A81567D145B73F8AA8EE4200E762A367E21D5F998150220165C72531B95A3DB17FD37",
            "4B620A6EBCBC837AA4ECE3A117212395E44DD98F3E701240E0BAD3D6B308C73C6293F39AD38F2B9D28F2B151BED4AD1D",
            "6CB3A61F558983275E3F6C387128E56BBC99601C9E5617C2056C2C954C3347AB0AF5388B76AE530A",
        ),
    },
    Vector {
        seed: 0xC3,
        public_key: "03D2B5C5FBF32AB1E3F712300C8A5DB581605DDE543BAE3C5F683F9C77626FD559",
        master_public_key: "EDF15BE341B614D4275459F28E508D7910BE09A96A344433D786455C480C9636C1",
        signs: [
            (b"handshake", concat!(
                "3045022100BED414904DFB4672C198F8B68B7939FEF4E9A9E6521BF3769B3F83AD93A2370602201E1DCD06B08B202FDB",
                "A83885D425BAFA2DEE79E1BEF17A1845164E0FFF042B73",
            )),
            (b"validation", concat!(
                "304402203AE195A5A00232496AFDC9A093D294D810B5A9B80CBB527E97D6DC728CBDE2EA02203C1170A06D079051C025",
                "7146A7AFDCEF1AF85C97B4154510F015BAFE0EDF5CF4",
            )),
            (b"\0", concat!(
                "3045022100AF1E20E658C469F5A4B13C6B0106C60502FF16FCC30335C4A9220072B45E4A1602202184038B0E1885871F",
                "28E9E0F22764FD122D4CDBA697B590294C6A98577B7772",
            )),
        ],
        master_sign: concat!(
            "92256B4CAAB55E8F2D135968DCA1E54F2A201CD552DE6534E4B9DDAD8AA1947B14C1994AB4173A1C4805F8C870218444",
            "BDD833C29D60B9E2C3FFEEA47FE0CD03",
        ),
        manifest: concat!(
            "24000000017121EDF15BE341B614D4275459F28E508D7910BE09A96A344433D786455C480C9636C1732103D2B5C5FBF3",
            "2AB1E3F712300C8A5DB581605DDE543BAE3C5F683F9C77626FD559771068616C63796F6E2D6E616D65732E696F764730",
            "45022100D0E7E5C97F7CBB90150A57F60C79EAA0109AA88404A3308DB259D4781F064890022000B243D9FE2AEA2B74DC",
            "4ADB6B2235078D75D5225D269B30EF894B47344BF0DB70124006401385E19288DB36803C988B8F58536A239CCB2E97B4",
            "BC1EB9D90BD7492556FECB73AD1F92A047E4776C642B8F5C1D94BB0B14B7F26ECED0D725DACF0EF70C",
        ),
    },
];

#[test]
fn signatures_match_the_old_codec() {
    let _ = rustls::crypto::ring::default_provider().install_default();
    std::env::remove_var("XRPL_DOMAIN");
    for v in &VECTORS {
        let id = NodeIdentity::from_seed(&Seed::from_bytes([v.seed; 16], KeyType::Secp256k1)).expect("identity");
        let b = v.seed;
        assert_eq!(hex::encode_upper(id.public_key()), v.public_key, "{b:02X}: the node key");
        assert_eq!(hex::encode_upper(id.master_public_key()), v.master_public_key, "{b:02X}: the master key");
        for (msg, want) in v.signs {
            let digest = sha512_half(msg);
            let sig = id.sign(&digest).expect("signs");
            assert_eq!(hex::encode_upper(&sig), want, "{b:02X}: the signature over SHA-512Half({msg:?})");
            assert!(id.verify(&digest, &sig).expect("verifies"), "{b:02X}: it verifies");
            assert!(
                xrpl_core::crypto::secp256k1::verify(id.public_key(), &digest, &sig).expect("verifies"),
                "{b:02X}: as a peer verifies it"
            );
        }
        let master = id.master_sign(b"MAN\0test").expect("signs");
        assert_eq!(hex::encode_upper(&master), v.master_sign, "{b:02X}: the master key's signature");
        assert!(xrpl_core::crypto::ed25519::verify(id.master_public_key(), b"MAN\0test", &master).expect("verifies"));
        assert_eq!(
            hex::encode_upper(xrpl_node::validation::build_manifest(&id)),
            v.manifest,
            "{b:02X}: the manifest, both signatures included"
        );
    }
}
