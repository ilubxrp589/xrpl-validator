// CallbackReadView.h — minimal ReadView that proxies SLE lookups to a C callback.
//
// Design: Rust owns RocksDB. When libxrpl needs an SLE, it calls read(Keylet),
// which calls our callback (a function pointer + user_data), which queries
// Rust and returns raw SLE bytes. We deserialize via STLedgerEntry and return.
//
// Iteration methods throw — they're not needed for single-tx apply.

#pragma once

#include <xrpl/ledger/ReadView.h>
#include <xrpl/protocol/LedgerHeader.h>
#include <xrpl/protocol/Rules.h>
#include <xrpl/protocol/Fees.h>

#include <functional>
#include <memory>
#include <optional>
#include <utility>

namespace xrpl {

// rippled 3.5.0's identifier-naming sweep renamed ReadView's nested types: tx_type -> TxType and
// SlesType/TxsType::iter_base -> IterBase (ReadView.h at tag 3.5.0: :43, :217-234, :254), with no alias
// for the old names. The overrides below name each type through the return type of the virtual it
// overrides, so this one source builds against libxrpl 3.4.x and 3.5.0 alike.
namespace callback_read_view_detail {
using TxReadResult =
    decltype(std::declval<ReadView const&>().txRead(std::declval<ReadView::key_type const&>()));
using SlesIterPtr = decltype(std::declval<ReadView const&>().slesBegin());
using TxsIterPtr = decltype(std::declval<ReadView const&>().txsBegin());
}  // namespace callback_read_view_detail

/** Callback signature for SLE lookup.
 *  Returns true if found, fills out_data and out_len.
 *  The pointer must remain valid for the duration of the apply() call.
 */
using SleLookupCallback = std::function<bool(
    uint256 const& key,
    uint8_t const** out_data,
    size_t* out_len)>;

/** Callback for succ() — find the next key strictly greater than `key`.
 *  If `last` is non-null, only return keys <= *last.
 *  Returns true and fills out_key if found, false if no successor.
 */
using SleSuccCallback = std::function<bool(
    uint256 const& key,
    uint256 const* last,
    uint256& out_key)>;

class CallbackReadView : public ReadView
{
public:
    CallbackReadView(
        LedgerHeader const& header,
        Rules const& rules,
        Fees const& fees,
        bool open,
        SleLookupCallback lookup,
        SleSuccCallback succ = {});

    ~CallbackReadView() override = default;

    // === Header / metadata ===
    LedgerHeader const& header() const override { return header_; }
    bool open() const override { return open_; }
    Fees const& fees() const override { return fees_; }
    Rules const& rules() const override { return rules_; }

    // === SLE lookup (via callback) ===
    bool exists(Keylet const& k) const override;
    std::shared_ptr<SLE const> read(Keylet const& k) const override;
    std::optional<key_type> succ(
        key_type const& key,
        std::optional<key_type> const& last = std::nullopt) const override;

    // === txRead / txExists — not needed for apply ===
    bool txExists(key_type const& key) const override;
    callback_read_view_detail::TxReadResult txRead(key_type const& key) const override;

    // === Hooks: 3.2.0's balanceHookIOU/MPT/SelfIssueMPT + ownerCountHook are all
    //     non-pure with no-op defaults, so we no longer override them. ===

    // === Iteration — THROWS (not needed for single-tx apply) ===
    callback_read_view_detail::SlesIterPtr slesBegin() const override;
    callback_read_view_detail::SlesIterPtr slesEnd() const override;
    callback_read_view_detail::SlesIterPtr slesUpperBound(key_type const& key) const override;
    callback_read_view_detail::TxsIterPtr txsBegin() const override;
    callback_read_view_detail::TxsIterPtr txsEnd() const override;

private:
    LedgerHeader header_;
    Rules rules_;
    Fees fees_;
    bool open_;
    SleLookupCallback lookup_;
    SleSuccCallback succ_;
};

}  // namespace xrpl
