#!/bin/bash

set -euo pipefail

: "${L1_RPC:?Set L1_RPC to your Ethereum mainnet RPC URL (archive recommended)}"
export L1_RPC
export L2_RPC="${L2_RPC:-https://mainnet.ethscriptions.com/}"

echo "L1_RPC=<set>"
echo "L2_RPC=$L2_RPC"

echo
echo "== Derivation parity samples (L1->L2 tx bytes) =="

function compare_range() {
  local start="$1"
  local end="$2"
  echo
  echo "-- compare $start..$end"
  cargo run -p ethscriptions-derivation-compare -- "$start" "$end"
}

compare_range 2000000 2000004
compare_range 3000000 3000004
compare_range 4500000 4500004
compare_range 5842790 5842794

echo
echo "-- compare tail 10"
cargo run -p ethscriptions-derivation-compare -- --tail 10

echo
echo "== STF parity samples (execution fixture replay) =="

echo
echo "-- validate block 2000009 (known multi-deposit block)"
L2_RPC="$L2_RPC" ./scripts/validate.sh 2000009

echo
echo "-- validate block 3000002"
L2_RPC="$L2_RPC" ./scripts/validate.sh 3000002

echo
echo "-- validate block 4500004"
L2_RPC="$L2_RPC" ./scripts/validate.sh 4500004

echo
echo "-- validate block 5842794"
L2_RPC="$L2_RPC" ./scripts/validate.sh 5842794

echo
echo "-- validate recent block (latest - 5)"
latest_hex="$(curl -sS -H 'content-type: application/json' \
  --data '{"jsonrpc":"2.0","id":1,"method":"eth_blockNumber","params":[]}' \
  "$L2_RPC" | python3 -c 'import json,sys; print(json.load(sys.stdin)["result"])')"
latest_dec=$((16#${latest_hex#0x}))
sample=$((latest_dec - 5))
echo "latest=$latest_dec sample=$sample"
L2_RPC="$L2_RPC" ./scripts/validate.sh "$sample"

echo
echo "OK: sample verification complete"
