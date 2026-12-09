//! A `Batch` whose inner transaction is a `PQKeySet`, signed, for the soak-findings drill (2026-12-09; the AlphaNet soak's
//! finding 4). Test branch `pq/algorithms`, feature `pq`, AlphaNet's numbers (`PQKeySet` 242, `PQPublicKey` VL 246,
//! `PQKeySignature` VL 247).
//!
//! The SDK's drill tool signs a `PQKeySet` only at the top level: its proof (b) sets the sender's `SigningPubKey` before
//! the `PQKeySignature` is made, while an inner transaction carries an empty one. This builds the transaction the
//! AlphaNet soak heard five times, field by field: a `Batch` (all or nothing) from a secp256k1 account holding
//!   1. a `PQKeySet` from the same account publishing a UOV key form, with the key's `PQKeySignature` over
//!      `SMT\0` ‖ the inner transaction's signed fields ‖ its `Account` (AUF `PQKeySet.cpp:112-128`);
//!   2. a `SetRegularKey` from the same account;
//! both with the inner flag, fee 0, an empty `SigningPubKey` and the network's `NetworkID`; then the outer signature
//! over `STX\0` ‖ the outer signed fields (the inner transactions inside `RawTransactions`). Nothing is sent anywhere:
//! it prints one JSON object.
//!
//!   pq_batch_pq_key_set --outer-seed <16-byte family seed, hex> --uov-seed <16-byte family seed, hex>
//!       --sequence N --fee DROPS --network-id ID --last-ledger L --regular-key <address>
//!       [--pks-seed <hex>|none] [--forge none|outer|inner-pks|short-pks]
//!
//! Keys derive as the SDK derives them: secp256k1 from the family seed (`secp256k1::derive_keypair`), UOV by
//! `xrpl_uov::keypair_from_xrpl_seed` (the 32-byte seed is SHA-512Half of the 16 bytes). `--pks-seed` names the key that
//! signs `PQKeySignature` (default: the published key; `none`: no `PQKeySignature`). `--forge`: `outer` flips a byte of
//! the outer signature; `inner-pks` flips a byte of the `PQKeySignature` and signs the outer over it; `short-pks` cuts
//! the `PQKeySignature` to 134 bytes, outer signed over it. The inner transactions use sequences N+1 and N+2.

use serde_json::json;
use sha2::{Digest, Sha512};
use xrpl_core::crypto::secp256k1;
use xrpl_core::crypto::signing::{public_key_to_account_id, sha512_half};
use xrpl_node::pq;

const TT_BATCH: u16 = 71;
const TT_SET_REGULAR_KEY: u16 = 5;
const TF_ALL_OR_NOTHING: u32 = 0x0001_0000;
const TF_INNER_BATCH_TXN: u32 = 0x4000_0000;

/// A field's header: type and field codes, each in the low nibble or a byte of its own.
fn header(t: u8, f: u8) -> Vec<u8> {
    match (t < 16, f < 16) {
        (true, true) => vec![(t << 4) | f],
        (false, true) => vec![f, t],
        (true, false) => vec![t << 4, f],
        (false, false) => vec![0, t, f],
    }
}

/// A length prefix (`encodeVL`).
fn vl(b: &[u8]) -> Vec<u8> {
    let n = b.len();
    let mut out = if n <= 192 {
        vec![n as u8]
    } else if n <= 12_480 {
        let a = n - 193;
        vec![(193 + (a >> 8)) as u8, (a & 0xFF) as u8]
    } else {
        let a = n - 12_481;
        vec![(241 + (a >> 16)) as u8, ((a >> 8) & 0xFF) as u8, (a & 0xFF) as u8]
    };
    out.extend_from_slice(b);
    out
}

fn drops(d: u64) -> Vec<u8> {
    (0x4000_0000_0000_0000u64 | d).to_be_bytes().to_vec()
}

/// Fields in canonical order (by type, then field), each header then value.
fn assemble(mut fields: Vec<(u8, u8, Vec<u8>)>) -> Vec<u8> {
    fields.sort_by_key(|x| (x.0, x.1));
    fields.into_iter().flat_map(|(t, f, v)| [header(t, f), v].concat()).collect()
}

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn need(args: &[String], name: &str) -> Result<String, String> {
    arg(args, name).ok_or_else(|| format!("missing {name}"))
}

fn seed16(hex_seed: &str) -> Result<[u8; 16], String> {
    hex::decode(hex_seed).map_err(|e| e.to_string())?.try_into().map_err(|_| "a family seed is 16 bytes".to_string())
}

/// A UOV key from a family seed, as the SDK derives it: its secret and its key form.
fn uov_key(seed: &[u8; 16]) -> Result<(xrpl_uov::SecretKey, Vec<u8>), String> {
    let (seed32, _) = xrpl_uov::keypair_from_xrpl_seed(seed);
    let (pk, secret) = xrpl_uov::keypair(&seed32);
    let form = xrpl_uov::key_form(&pk).map_err(|e| format!("{e:?}"))?;
    Ok((secret, form))
}

/// A UOV signature with a salt drawn from the message (a test tool: any salt makes a valid signature).
fn uov_sign(secret: &xrpl_uov::SecretKey, msg: &[u8]) -> Result<Vec<u8>, String> {
    let h = Sha512::digest([b"soak-findings drill salt ".as_slice(), msg].concat());
    let salt: [u8; 16] = h[..16].try_into().expect("16 bytes");
    secret.sign_with_salt(msg, &salt).map_err(|e| format!("{e:?}"))
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    pq::force_profile(Some(pq::Profile::AlphaNet));
    let n = pq::numbers();
    let outer_seed = seed16(&need(&args, "--outer-seed")?)?;
    let uov_seed = seed16(&need(&args, "--uov-seed")?)?;
    let pks_seed = arg(&args, "--pks-seed").unwrap_or_else(|| hex::encode(uov_seed));
    let sequence: u32 = need(&args, "--sequence")?.parse().map_err(|e| format!("--sequence: {e}"))?;
    let fee: u64 = need(&args, "--fee")?.parse().map_err(|e| format!("--fee: {e}"))?;
    let network_id: u32 = need(&args, "--network-id")?.parse().map_err(|e| format!("--network-id: {e}"))?;
    let last_ledger: u32 = need(&args, "--last-ledger")?.parse().map_err(|e| format!("--last-ledger: {e}"))?;
    let regular_key = xrpl_core::address::decode_account_id(&need(&args, "--regular-key")?).map_err(|e| e.to_string())?;
    let forge = arg(&args, "--forge").unwrap_or_else(|| "none".into());
    if !["none", "outer", "inner-pks", "short-pks"].contains(&forge.as_str()) {
        return Err(format!("--forge: none, outer, inner-pks or short-pks, not {forge}"));
    }

    let (sk, pk) = secp256k1::derive_keypair(&outer_seed).map_err(|e| e.to_string())?;
    let account = public_key_to_account_id(&pk);
    let (_, form) = uov_key(&uov_seed)?;
    let key_id = pq::uov_key_id(&form);
    let inner_flags = TF_INNER_BATCH_TXN.to_be_bytes().to_vec();
    let net = network_id.to_be_bytes().to_vec();

    // 1. The PQKeySet: the key form, and its PQKeySignature over SMT\0 ‖ the signed fields ‖ Account.
    let mut set = vec![
        (1, 2, n.pq_key_set.to_be_bytes().to_vec()),
        (2, 1, net.clone()),
        (2, 2, inner_flags.clone()),
        (2, 4, (sequence + 1).to_be_bytes().to_vec()),
        (6, 8, drops(0)),
        (7, 3, vl(&[])),
        (8, 1, vl(&account)),
        (n.pq_public_key.0, n.pq_public_key.1, vl(&form)),
    ];
    let mut pks_len = 0;
    if pks_seed != "none" {
        let (pks_secret, _) = uov_key(&seed16(&pks_seed)?)?;
        let mut pks = uov_sign(&pks_secret, &[&b"SMT\0"[..], &assemble(set.clone()), &account[..]].concat())?;
        match forge.as_str() {
            "inner-pks" => pks[40] ^= 1,
            "short-pks" => pks.truncate(pks.len() - 1),
            _ => {}
        }
        pks_len = pks.len();
        set.push((n.pq_key_signature.0, n.pq_key_signature.1, vl(&pks)));
    }
    // 2. The SetRegularKey.
    let regular = vec![
        (1, 2, TT_SET_REGULAR_KEY.to_be_bytes().to_vec()),
        (2, 1, net.clone()),
        (2, 2, inner_flags),
        (2, 4, (sequence + 2).to_be_bytes().to_vec()),
        (6, 8, drops(0)),
        (7, 3, vl(&[])),
        (8, 1, vl(&account)),
        (8, 8, vl(&regular_key)),
    ];
    let inners = [assemble(set), assemble(regular)];
    // RawTransactions (15,30): each RawTransaction (14,34) object, ended by E1; the array by F1.
    let mut raw = header(15, 30);
    for i in &inners {
        raw.extend(header(14, 34));
        raw.extend_from_slice(i);
        raw.push(0xE1);
    }
    raw.push(0xF1);

    // The outer Batch, signed over STX\0 ‖ its signed fields (RawTransactions sorts after every other field here).
    let mut outer = vec![
        (1, 2, TT_BATCH.to_be_bytes().to_vec()),
        (2, 1, net),
        (2, 2, TF_ALL_OR_NOTHING.to_be_bytes().to_vec()),
        (2, 4, sequence.to_be_bytes().to_vec()),
        (2, 27, last_ledger.to_be_bytes().to_vec()),
        (6, 8, drops(fee)),
        (7, 3, vl(&pk)),
        (8, 1, vl(&account)),
    ];
    let signed = [assemble(outer.clone()), raw.clone()].concat();
    let mut sig = secp256k1::sign(&sk, &sha512_half(&[&b"STX\0"[..], &signed].concat())).map_err(|e| e.to_string())?;
    if forge == "outer" {
        let at = sig.len() / 2;
        sig[at] ^= 1;
    }
    outer.push((7, 4, vl(&sig)));
    let blob = [assemble(outer), raw].concat();
    let id = |b: &[u8]| hex::encode_upper(sha512_half(&[&b"TXN\0"[..], b].concat()));
    let address = xrpl_core::address::encode_account_id(&account);
    println!(
        "{}",
        json!({
            "tx_blob": hex::encode_upper(&blob),
            "hash": id(&blob),
            "tx_json": {"TransactionType": "Batch", "Account": address, "Sequence": sequence, "Fee": fee.to_string(),
                        "LastLedgerSequence": last_ledger, "NetworkID": network_id, "Flags": TF_ALL_OR_NOTHING},
            "inner_transactions": inners.iter().map(|i| json!({"hash": id(i), "tx_blob": hex::encode_upper(i)})).collect::<Vec<_>>(),
            "account": address,
            "published_key_id": hex::encode_upper(key_id),
            "published_key_account": xrpl_core::address::encode_account_id(&key_id),
            "key_form_len": form.len(),
            "pq_key_signature_len": pks_len,
            "forge": forge,
        })
    );
    Ok(())
}
