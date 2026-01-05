#!/bin/bash

set -euo pipefail

if [ $# -lt 1 ]; then
  echo "Usage: $0 <l2_block> [l2_end_block]"
  echo "Env: L1_RPC (required; set to your Ethereum mainnet RPC URL)"
  echo "Env: L2_RPC (default: https://mainnet.ethscriptions.com/)"
  exit 1
fi

START="$1"
END="${2:-$START}"

: "${L1_RPC:?Set L1_RPC to your Ethereum mainnet RPC URL (archive recommended)}"
export L1_RPC
export L2_RPC="${L2_RPC:-https://mainnet.ethscriptions.com/}"

exec cargo run -p ethscriptions-derivation-compare -- "$START" "$END"
