//! Feature `pq`: RISC Zero's receipts, as the ledger crate asks for them (`xrpl_ledger::tx::alphanet::moves`). The checks are the mempool's
//! (`mempool::key_moves::zk`), which are the SDK's with XRPLF's program IDs.

use xrpl_ledger::tx::alphanet::moves::{Moved, Receipts};
use xrpl_zk::transaction::migrate;

use crate::mempool::confidential::{ec_ciphertext, ec_point};
use crate::mempool::context::network_id;
use crate::mempool::key_moves::{recover_binding, zk};

pub struct Risc0;

impl Receipts for Risc0 {
    fn about(&self, proof: &[u8]) -> Option<[u8; 20]> {
        zk::recover_read_account(proof)
    }

    fn recovers(&self, owner: &[u8; 20], by: &[u8; 20], sequence: u32, proof: &[u8]) -> bool {
        zk::recover_verify(proof, &recover_binding(network_id(), owner, by, sequence))
    }

    fn on_curve(&self, [key, spending, inbox]: &[&[u8]; 3]) -> bool {
        ec_point(key) && ec_ciphertext(spending) && ec_ciphertext(inbox)
    }

    fn moves(&self, m: &Moved<'_>, proof: &[u8]) -> bool {
        let Some((receipt, register)) = migrate::split_proof(proof) else { return false };
        let own = migrate::register_context(m.by, m.token, m.sequence);
        if !xrpl_lattice::wire::decode_public_key(m.key).is_some_and(|key| xrpl_lattice::verify::register(register, &own, &key)) {
            return false;
        }
        let context = migrate::context(m.by, m.token, m.sequence, m.version);
        let said = migrate::MigrateFields {
            stored_key: m.old[0],
            spending: m.old[1],
            inbox: m.old[2],
            new_key: m.key,
            issuer_key: m.issuer,
            holder_amount: m.parts[0],
            issuer_amount: m.parts[1],
        };
        migrate::binding(&context, &said).is_ok_and(|binding| zk::migrate_verify(receipt, &binding))
    }
}
