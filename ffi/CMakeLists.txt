# This is the authoritative build for the xrpl_shim static library.
# The old ffi/Makefile has been removed (it didn't produce the artifact
# that crates/xrpl-ffi/build.rs expects). Build with:
#   cmake -B build && cmake --build build
cmake_minimum_required(VERSION 3.22)
project(xrpl_shim CXX)

set(CMAKE_CXX_STANDARD 23)   # rippled 3.3.0 headers use std::expected
set(CMAKE_CXX_STANDARD_REQUIRED ON)
set(CMAKE_CXX_EXTENSIONS OFF)
set(CMAKE_POSITION_INDEPENDENT_CODE ON)

# The shim links against libxrpl (built inside vendor/rippled/.build)
# and the conan-provided C++ dependencies (boost, openssl, etc).

# Point to the vendored rippled build dir. XRPL_RIPPLED_DIR (default: vendor/rippled) names another rippled
# checkout with its libxrpl built in .build, so one source tree can keep a shim build per rippled version
# (cmake -S ffi -B <dir> -DXRPL_RIPPLED_DIR=<checkout>): each build dir's cache then pins its own checkout
# instead of whatever vendor/rippled points at when it is next rebuilt.
set(XRPL_RIPPLED_DIR ${CMAKE_CURRENT_SOURCE_DIR}/vendor/rippled CACHE PATH
    "rippled checkout whose .build holds libxrpl and its conan generators")
set(RIPPLED_BUILD_DIR ${XRPL_RIPPLED_DIR}/.build)
set(RIPPLED_SRC_DIR ${XRPL_RIPPLED_DIR})

# Pull in conan's generated find_package helpers
list(PREPEND CMAKE_PREFIX_PATH ${RIPPLED_BUILD_DIR}/build/generators)
list(PREPEND CMAKE_MODULE_PATH ${RIPPLED_BUILD_DIR}/build/generators)

# Conan-provided dependencies (matching rippled 3.1.2's own find_package list)
find_package(Boost REQUIRED)
find_package(OpenSSL REQUIRED)
find_package(protobuf REQUIRED)
find_package(gRPC REQUIRED)
find_package(date REQUIRED)
find_package(xxHash REQUIRED)
find_package(lz4 REQUIRED)
find_package(LibArchive REQUIRED)
find_package(SOCI REQUIRED)
find_package(mpt-crypto REQUIRED)   # rippled 3.3.0: Protocol.h includes <mpt_protocol.h>
find_package(SQLite3 REQUIRED)
find_package(RocksDB REQUIRED)
find_package(nudb REQUIRED)
find_package(absl REQUIRED)
find_package(Snappy REQUIRED)
find_package(BZip2 REQUIRED)
find_package(ZLIB REQUIRED)

# ed25519 and secp256k1 became conan packages in rippled 3.2.0 (they were
# external/ source builds in <=3.1.x). Resolve them via the conan-generated
# configs already on CMAKE_PREFIX_PATH — targets ed25519::ed25519 /
# secp256k1::secp256k1, matching rippled 3.2.0's own cmake/XrplCore.cmake.
find_package(ed25519 REQUIRED)
find_package(secp256k1 REQUIRED)

# xrpld sources needed by the apply()/preflight() path.
# We include the tx engine and its direct dependencies, excluding
# infrastructure that pulls in overlay/consensus/rpc symbols.
file(GLOB_RECURSE xrpld_tx_sources CONFIGURE_DEPENDS
    "${RIPPLED_SRC_DIR}/src/xrpld/app/tx/*.cpp"
)
file(GLOB_RECURSE xrpld_misc_sources CONFIGURE_DEPENDS
    "${RIPPLED_SRC_DIR}/src/xrpld/app/misc/*.cpp"
)
file(GLOB_RECURSE xrpld_ledger_sources CONFIGURE_DEPENDS
    "${RIPPLED_SRC_DIR}/src/xrpld/app/ledger/*.cpp"
)
file(GLOB_RECURSE xrpld_paths_sources CONFIGURE_DEPENDS
    "${RIPPLED_SRC_DIR}/src/xrpld/app/paths/*.cpp"
)
file(GLOB_RECURSE xrpld_other_sources CONFIGURE_DEPENDS
    "${RIPPLED_SRC_DIR}/src/xrpld/app/rdb/*.cpp"
    "${RIPPLED_SRC_DIR}/src/xrpld/core/*.cpp"
    "${RIPPLED_SRC_DIR}/src/xrpld/conditions/*.cpp"
    "${RIPPLED_SRC_DIR}/src/xrpld/shamap/*.cpp"
    "${RIPPLED_SRC_DIR}/src/xrpld/nodestore/*.cpp"
)
# Exclude files that reference overlay/consensus/rpc symbols we don't have
list(FILTER xrpld_ledger_sources EXCLUDE REGEX "LedgerMaster\\.cpp$")
list(FILTER xrpld_ledger_sources EXCLUDE REGEX "LedgerToJson\\.cpp$")
list(FILTER xrpld_ledger_sources EXCLUDE REGEX "ConsensusTransSetSF\\.cpp$")
list(FILTER xrpld_ledger_sources EXCLUDE REGEX "InboundLedger\\.cpp$")
list(FILTER xrpld_ledger_sources EXCLUDE REGEX "InboundLedgers\\.cpp$")
list(FILTER xrpld_ledger_sources EXCLUDE REGEX "LedgerReplayer\\.cpp$")
list(FILTER xrpld_ledger_sources EXCLUDE REGEX "LedgerReplay\\.cpp$")
list(FILTER xrpld_ledger_sources EXCLUDE REGEX "LedgerCleaner\\.cpp$")
list(FILTER xrpld_ledger_sources EXCLUDE REGEX "TransactionStateSF\\.cpp$")
list(FILTER xrpld_ledger_sources EXCLUDE REGEX "AccountStateSF\\.cpp$")
list(FILTER xrpld_ledger_sources EXCLUDE REGEX "BookListeners\\.cpp$")
list(FILTER xrpld_ledger_sources EXCLUDE REGEX "/Ledger\\.cpp$")
list(FILTER xrpld_misc_sources EXCLUDE REGEX "ValidatorList\\.cpp$")
list(FILTER xrpld_misc_sources EXCLUDE REGEX "ValidatorSite\\.cpp$")
list(FILTER xrpld_misc_sources EXCLUDE REGEX "NetworkOPs\\.cpp$")
list(FILTER xrpld_misc_sources EXCLUDE REGEX "LoadManager\\.cpp$")
list(FILTER xrpld_paths_sources EXCLUDE REGEX "PathRequests\\.cpp$")
list(FILTER xrpld_paths_sources EXCLUDE REGEX "PathRequest\\.cpp$")
set(xrpld_sources
    ${xrpld_tx_sources}
    ${xrpld_misc_sources}
    ${xrpld_ledger_sources}
    ${xrpld_paths_sources}
    ${xrpld_other_sources}
)

add_library(xrpl_shim STATIC
    xrpl_shim.cpp
    xrpl_arith.cpp
    MinimalApp.cpp
    CallbackReadView.cpp
    MutationCollector.cpp
    ${xrpld_sources}
)
target_include_directories(xrpl_shim PUBLIC
    ${CMAKE_CURRENT_SOURCE_DIR}
    ${RIPPLED_SRC_DIR}/include
    ${RIPPLED_SRC_DIR}/src
    ${RIPPLED_BUILD_DIR}/pb-xrpl.libpb
    ${RIPPLED_BUILD_DIR}/pb-xrpl.libpb/xrpl/proto
)
target_compile_definitions(xrpl_shim PUBLIC
    BOOST_ASIO_DISABLE_CONCEPTS
    RIPPLE_ROCKSDB_AVAILABLE=1
)
target_compile_options(xrpl_shim PRIVATE -ffunction-sections -fdata-sections)
target_link_options(xrpl_shim PUBLIC -Wl,--gc-sections)
target_link_libraries(xrpl_shim PUBLIC
    ${RIPPLED_BUILD_DIR}/libxrpl.a
    ${RIPPLED_BUILD_DIR}/libxrpl.libpb.a
    ed25519::ed25519
    secp256k1::secp256k1
    boost::boost
    openssl::openssl
    protobuf::libprotobuf
    gRPC::grpc++
    date::date
    xxHash::xxhash
    lz4::lz4
    LibArchive::LibArchive
    soci::soci
    SQLite::SQLite3
    RocksDB::rocksdb
    NuDB::nudb
    mpt-crypto::mpt-crypto
    absl::random_random
    Snappy::snappy
    BZip2::BZip2
    ZLIB::ZLIB
    pthread
    dl
)

# Test binary — boost_test_exec_monitor provides main() that calls test_main()
# which we define in test_shim.c (compiled as C++ so the mangled name matches)
set_source_files_properties(test_shim.c PROPERTIES LANGUAGE CXX)
add_executable(test_shim test_shim.c)
target_link_libraries(test_shim PRIVATE xrpl_shim)
