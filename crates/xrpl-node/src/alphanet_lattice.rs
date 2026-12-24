//! Feature `pq`: the lattice of AlphaNet's encrypted balances, as the ledger crate asks for it
//! (`xrpl_ledger::tx::alphanet::confidential`): the SDK's ciphertexts and its verifier of the proofs.

use xrpl_lattice::{context, verify, wire};
use xrpl_ledger::tx::alphanet::confidential::{Claim, Lattice};

/// How the ledger's bytes are read: xrpld's `LatticeConfidential.cpp`.
pub struct Wire;

/// Every part of an encryption after the other, as its fields hold them.
fn joined(parts: &[&[u8]]) -> Option<wire::Encryption> {
    wire::decode_encryption(&parts.concat(), parts.len())
}

impl Lattice for Wire {
    fn is_key(&self, b: &[u8]) -> bool {
        wire::decode_public_key(b).is_some()
    }
    fn is_balance(&self, b: &[u8]) -> bool {
        wire::decode_ciphertext(b).is_some()
    }
    fn no_balance(&self) -> Vec<u8> {
        wire::zero_balance().encode()
    }
    fn empty_inbox(&self) -> Vec<u8> {
        wire::zero_transfer().encode()
    }
    fn open(&self, amount: u32) -> Vec<u8> {
        wire::trivial(&wire::amount_message(amount)).encode()
    }
    fn sum(&self, a: &[u8], b: &[u8], minus: bool) -> Option<Vec<u8>> {
        let (a, b) = (wire::decode_ciphertext(a)?, wire::decode_ciphertext(b)?);
        Some(if minus { wire::subtract(&a, &b) } else { wire::add(&a, &b) }.encode())
    }
    fn part(&self, parts: &[&[u8]], n: usize) -> Option<Vec<u8>> {
        wire::part_of(&joined(parts)?, n).map(|c| c.encode())
    }
    fn proven(&self, by: &[u8; 20], token: &[u8; 24], n: u32, claim: &Claim<'_>, proof: &[u8]) -> bool {
        self.verified(by, token, n, claim, proof).unwrap_or(false)
    }
    fn describes(&self, schema: &[u8], data: &[u8]) -> bool {
        crate::mempool::known_types::schema::describes(schema, data)
    }
    fn is_schema(&self, schema: &[u8]) -> bool {
        crate::mempool::known_types::schema::well_formed(schema)
    }
}

impl Wire {
    fn verified(&self, by: &[u8; 20], token: &[u8; 24], n: u32, claim: &Claim<'_>, proof: &[u8]) -> Option<bool> {
        const MESSAGE: usize = 64;
        let key = |b: &[u8]| wire::decode_public_key(b);
        let balance = |b: &[u8]| wire::decode_ciphertext(b);
        Some(match *claim {
            Claim::IssuerKey { key: k } => verify::register(proof, &context::issuance_set(by, token, n), &key(k)?),
            Claim::HolderKey { key: k } => verify::register(proof, &context::convert(by, token, n), &key(k)?),
            Claim::Refresh { version, holder, issuer, spending, inbox, parts } => {
                let whole = wire::add(&balance(spending)?, &balance(inbox)?);
                verify::refresh(proof, &context::merge_inbox(by, token, n, version), &key(holder)?, &key(issuer)?, &whole, &joined(&parts)?)
            }
            Claim::Back { version, holder, spending, amount } => {
                verify::convert_back(proof, &context::convert_back(by, token, n, version), &key(holder)?, &balance(spending)?, amount)
            }
            Claim::Send { version, to, keys: [mine, theirs, issuer], spending, parts } => {
                let about = context::send(by, token, n, to, version);
                verify::send(proof, &about, &key(mine)?, &key(theirs)?, &key(issuer)?, &balance(spending)?, &joined(&parts)?)
            }
            Claim::Clawback { holder, issuer, mirror } => {
                // The proof, then the message it opens.
                let (proof, message) = proof.split_at(proof.len().checked_sub(MESSAGE)?);
                let about = context::clawback(by, token, n, holder);
                verify::clawback(proof, &about, &key(issuer)?, &balance(mirror)?, &wire::decode_message(message)?)
            }
        })
    }
}
