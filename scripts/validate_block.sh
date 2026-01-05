#!/bin/bash

# Validate a block by creating a fixture from Geth and testing it
# Usage: ./scripts/validate_block.sh <block_number>

set -euo pipefail

if [ $# -eq 0 ]; then
    echo "Usage: $0 <block_number>"
    echo "Optional: set L2_RPC to validate against a remote archive node (default: http://127.0.0.1:8545)"
    echo "Example: $0 6"
    exit 1
fi

BLOCK=$1
L2_RPC=${L2_RPC:-http://127.0.0.1:8545}
TEMP_DIR=$(mktemp -d)
trap 'rm -rf "$TEMP_DIR"' EXIT
echo "🎯 Validating block $BLOCK"
echo "🌐 L2 RPC: $L2_RPC"
echo "📂 Using temp directory: $TEMP_DIR"

# macOS specific setup so Cargo build scripts can locate libclang.dylib (required by bindgen / librocksdb-sys)
if [[ "$OSTYPE" == "darwin"* ]]; then
    if [[ -z "${LIBCLANG_PATH:-}" ]] && command -v brew >/dev/null 2>&1; then
        export LIBCLANG_PATH="$(brew --prefix llvm)/lib"
    fi
    export DYLD_FALLBACK_LIBRARY_PATH="${LIBCLANG_PATH:-}:${DYLD_FALLBACK_LIBRARY_PATH:-}"
fi

# Build execution-fixture if needed (inherits env above)
echo "🔨 Building execution-fixture..."
cargo build -p execution-fixture

# Create fixture from Geth
echo "📦 Creating fixture from Geth..."
./target/debug/execution-fixture --l2-rpc "$L2_RPC" --block-number "$BLOCK" --output-dir "$TEMP_DIR"

# Check if fixture was created
if [ ! -f "$TEMP_DIR/block-${BLOCK}.tar.gz" ]; then
    echo "❌ Failed to create fixture"
    exit 1
fi

# Run validation test
echo "✅ Running validation test..."
TEST_RESULT=0
if FIXTURE_PATH="$TEMP_DIR/block-${BLOCK}.tar.gz" cargo test -p kona-executor test_validate_single_fixture -- --nocapture; then
    TEST_RESULT=0
else
    TEST_RESULT=$?
fi

# Clean up
echo "🧹 Cleaning up..."

if [ $TEST_RESULT -eq 0 ]; then
    echo "✅ Block $BLOCK validation successful!"
else
    echo "❌ Block $BLOCK validation failed!"
fi

exit $TEST_RESULT
