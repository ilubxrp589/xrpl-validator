#!/usr/bin/env bash
# fetch-zk-vectors.sh: XRPLF's test vectors of the QuantumRecover seed proof and the
# ConfidentialMPTMigrate receipt (1.7 MB in all, not kept in this repository), into
# crates/xrpl-node/tests/vectors/zk/, each checked against its SHA-256 below.
#
# Sources (public, XRPLF/rippled):
#   xrplf/quantum-sunset             @49dc7caf65d152abece23ac75ea00ef5a4b0112a
#       src/tests/libxrpl/protocol/data/seed-proof-*.bin (SeedProof.cpp's vectors)
#   xrplf/confidential-balance-move  @fb83da2288d21fb2f71b04e6cf13c5d54f83722a
#       src/tests/libxrpl/protocol/MigrateProofVectors.cpp (MigrateProof.cpp's receipt)
#
# The engine tests of AlphaNet c755b98 (tests/mempool_key_moves.rs) read them; without
# them those tests say "skipped", unless XRPL_ZK_VECTORS=required.
set -euo pipefail
cd "$(dirname "$0")/../crates/xrpl-node/tests/vectors"
mkdir -p zk
cd zk
SUNSET=49dc7caf65d152abece23ac75ea00ef5a4b0112a
MOVE=fb83da2288d21fb2f71b04e6cf13c5d54f83722a
RAW=https://raw.githubusercontent.com/XRPLF/rippled
fetch() { # fetch <name> <commit> <path> <sha256>
  local name=$1 commit=$2 path=$3 want=$4
  if [ ! -f "$name" ] || [ "$(sha256sum "$name" | cut -d' ' -f1)" != "$want" ]; then
    curl -fsSL --retry 3 -o "$name.part" "$RAW/$commit/$path"
    mv "$name.part" "$name"
  fi
  local got
  got=$(sha256sum "$name" | cut -d' ' -f1)
  if [ "$got" != "$want" ]; then
    echo "$name: SHA-256 $got, not $want" >&2
    rm -f "$name"
    exit 1
  fi
  echo "$name ok"
}
DATA=src/tests/libxrpl/protocol/data
fetch seed-proof-composite.bin      $SUNSET $DATA/seed-proof-composite.bin      75b151b48a585ded5790fa6f23d7826337a1dc4d98cd9b934fdf8d6aec2ab403
fetch seed-proof-ed25519.bin        $SUNSET $DATA/seed-proof-ed25519.bin        6204688f73a833614acab7d35d8eb679b92e9259df7052eb4d3b107237d305cd
fetch seed-proof-ed25519-secret.bin $SUNSET $DATA/seed-proof-ed25519-secret.bin 44ab826ee0901301d21be0b6e57d9aee6a08d9c7b552088dc9d5a227ee63881a
fetch seed-proof-exit-code.bin      $SUNSET $DATA/seed-proof-exit-code.bin      7c45cce9601a7f3cf6b30c9a18f4545024cea9096540fcf3617ab79e0deb49ce
fetch seed-proof-fake.bin           $SUNSET $DATA/seed-proof-fake.bin           b9a598efa271e2208cc6d9bc31a0502045e3fc9b2cd95985787b2235f54a6186
fetch seed-proof-groth16.bin        $SUNSET $DATA/seed-proof-groth16.bin        214b6481b86c83a5d667406f849e6718c645fe6f06a754a99f0943eec624c62c
fetch seed-proof-other-program.bin  $SUNSET $DATA/seed-proof-other-program.bin  59a2ec366a0227ed6fa127794e79bc1e8d8ba8291c8648b8f7d3a7a86cce265c
fetch seed-proof-secp256k1.bin      $SUNSET $DATA/seed-proof-secp256k1.bin      f44f7fc9801cd6613c77674887fd1e2e9cb102cd76fb34bb2da6f76239beceb2
fetch MigrateProofVectors.cpp       $MOVE   src/tests/libxrpl/protocol/MigrateProofVectors.cpp d2524abacc36fef79002144f98785a8ac86b689fa713eeccfedabc2c239e51e7
