// xrpl_shim_txmeta.cpp — the transaction records the shim's collector already receives, exported.
//
// OpenView::apply(collector) hands MutationCollector::rawTxInsert every transaction the view filed with its
// binary TransactionMetaData (ApplyStateTable::apply builds it on the closed-ledger view the replay path uses).
// xrpl_shim.cpp keeps the records and exports none of them (xrpl_result_meta_size is a stub). This file adds
// two accessors, so a caller can compare libxrpl's metadata byte for byte (the Pitwall adapter,
// crates/xrpl-node/src/pitwall.rs, `--engine libxrpl` with the `ffi-meta` feature).
//
// It is a separate translation unit on purpose: it is compiled on its own and added to a COPY of an existing
// libxrpl_shim.a (scripts/pitwall_shim_txmeta.sh), so the shared shim build is neither rebuilt nor changed.
// XrplApplyResult must stay token-for-token the definition in xrpl_shim.cpp (one definition rule).

#include "MutationCollector.h"

#include <cstddef>
#include <cstdint>
#include <cstring>
#include <string>

struct XrplApplyResult {
    int32_t ter;
    bool applied;
    std::string ter_name;
    std::string last_fatal;
    xrpl::MutationCollector collector;
};

extern "C" {

size_t xrpl_result_tx_count(const XrplApplyResult *r) {
    return r ? r->collector.tx_mutations().size() : 0;
}

bool xrpl_result_tx_at(
    const XrplApplyResult *r,
    size_t index,
    uint8_t out_hash[32],
    const uint8_t **out_tx,
    size_t *out_tx_len,
    const uint8_t **out_meta,
    size_t *out_meta_len) {
    if (!r || index >= r->collector.tx_mutations().size()) return false;
    auto const &t = r->collector.tx_mutations()[index];
    std::memcpy(out_hash, t.tx_hash.data(), 32);
    *out_tx = t.tx_bytes.data();
    *out_tx_len = t.tx_bytes.size();
    *out_meta = t.meta_bytes.data();
    *out_meta_len = t.meta_bytes.size();
    return true;
}

}  // extern "C"
