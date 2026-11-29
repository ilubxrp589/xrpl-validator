#!/bin/bash
# pitwall_shim_txmeta.sh STOCK_BUILD_DIR OUT_DIR
#
# Make a libxrpl_shim.a that also exports the transaction records (ffi/xrpl_shim_txmeta.cpp), WITHOUT rebuilding
# or touching the stock shim: compile the one extra translation unit with the stock build's own flags
# (STOCK_BUILD_DIR/CMakeFiles/xrpl_shim.dir/flags.make) and add it to a COPY of the stock archive in OUT_DIR.
# Point a checkout's ffi/build at OUT_DIR and build with `--features ffi-meta`.
set -euo pipefail
STOCK=${1:?stock ffi/build dir}; OUT=${2:?output dir}
HERE=$(cd "$(dirname "$0")/.." && pwd)
FLAGS=$STOCK/CMakeFiles/xrpl_shim.dir/flags.make
[ -f "$STOCK/libxrpl_shim.a" ] && [ -f "$FLAGS" ] || { echo "no stock shim build at $STOCK"; exit 2; }
mkdir -p "$OUT"
val() { sed -n "s/^$1 = //p" "$FLAGS"; }
cp "$STOCK/libxrpl_shim.a" "$OUT/libxrpl_shim.a"
# shellcheck disable=SC2046
eval nice -n 19 c++ $(val CXX_DEFINES) $(val CXX_INCLUDES) $(val CXX_FLAGS) -I"$HERE/ffi" \
    -c "$HERE/ffi/xrpl_shim_txmeta.cpp" -o "$OUT/xrpl_shim_txmeta.o"
ar rs "$OUT/libxrpl_shim.a" "$OUT/xrpl_shim_txmeta.o"
nm "$OUT/libxrpl_shim.a" | grep -E ' T xrpl_result_tx_(count|at)$'
