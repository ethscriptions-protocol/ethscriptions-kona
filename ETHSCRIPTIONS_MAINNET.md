# Ethscriptions Mainnet (Chain ID `0xeeee`) — Kona fork notes

This repo is a fork of Kona that has been adapted to **Ethscriptions mainnet**.

Ethscriptions is an **app-chain**: blocks are derived from **L1 receipts/logs** (not OP Stack
sequencer batches), and the only L2 transactions are:

- the **L1 info** deposit tx (Ecotone-style), and
- **Ethscriptions deposit txs** (type `0x7d`) that call the Ethscriptions predeploy.

The goal of this fork is **post-import / current behavior parity** with live `op-geth` for this
chain, not historical fork/ESIP replay.

## Chain config

- **L2 chain id:** `0xeeee` (decimal `61166`)
- **Mainnet L2 RPC:** `https://mainnet.ethscriptions.com/`
- **L1 RPC:** `<L1_RPC>` (bring your own; archive recommended)
- **L1 genesis block (rollup genesis):** `17478949`
- **Rollup config:** `configs/ethscriptions-mainnet-rollup.json`

Notes:
- The rollup config sets `ecotone_time`/`fjord_time` so the executor uses Cancun-era fields (and
  Ecotone-style L1 info tx encoding) for post-fork behavior.
- This fork intentionally does **not** try to model pre-ecotone derivation formats.

## What changed (high-level)

### 1) Added an Ethscriptions derivation stage (no batch inbox)

Ethscriptions does not publish sequencer batches to an inbox contract. Instead:

- Each L1 block corresponds to (at least) one L2 block.
- If L1 “misses slots”, L2 produces **filler blocks** that keep time monotonic.

Implementation:
- `crates/protocol/derive/src/stages/ethscriptions.rs` adds `EthscriptionsAttributesStage`, which
  directly drives the existing `StatefulAttributesBuilder` by selecting the correct L1 epoch for
  the next L2 block (advance epoch when `next_l2_time >= next_l1_time`, otherwise stay in-epoch).

### 2) Implemented Ethscriptions deposit derivation (type `0x7d`)

Ethscriptions L2 blocks include deposit txs that call the Ethscriptions predeploy:

- `ETHSCRIPTIONS_ADDRESS = 0x3300000000000000000000000000000000000001`
- Gas limit: `1_000_000_000` (matches the Ruby derivation node)

Implementation:
- `crates/protocol/derive/src/helpers/ethscriptions_deposits.rs`:
  - Builds `TxDeposit` transactions (type `0x7d`) that call the predeploy.
  - Derives deposits from:
    - **calldata creates** (Data URI → `createEthscription(...)`)
    - **calldata transfers** (bytes32 IDs; batch transfers via ESIP-5 selector)
    - **event creates/transfers** (Create/Transfer topics)
  - Handles modern L1 tx envelope types (notably **EIP-7702 / type `0x04`**) so Ethscriptions transfers
    derived from recent Ethereum mainnet blocks are not missed.
  - Reconstructs the **global log index** for `sourceHash` (RPC logIndex is global-per-block).
  - Treats ESIP features as **enabled** (post-import/post-fork scope).

### 3) Implemented protocol parsing/encoding for supported Ethscriptions protocols

The fork supports the protocols needed by the Ethscriptions mainnet genesis/indexer:

- `erc-20-fixed-denomination` (JSON `deploy` / `mint`)
- `erc-721-ethscriptions-collection` (collections operations)

Implementation:
- `crates/protocol/derive/src/helpers/ethscriptions_protocol.rs`:
  - Supports protocol definitions from either:
    - JSON body (`{"p":"...","op":"...","..."}`), or
    - header parameters (`p=...&op=...&d=<base64(json)>`)
  - Encodes “protocol params” into the deposit calldata to match the on-chain handlers.

### 4) Added a derivation-vs-live comparison tool

New example:
- `examples/ethscriptions-derivation-compare/`

This tool derives payload tx bytes via `EthscriptionsAttributesStage + StatefulAttributesBuilder`
and compares them to live L2 blocks fetched via RPC.

Convenience wrapper:
- `scripts/compare_derivation.sh`

### 5) Hardened providers and validation tooling

- `crates/providers/providers-alloy/src/chain_provider.rs` now falls back to per-tx receipts when
  the RPC doesn’t support `eth_getBlockReceipts`.
- `scripts/validate_block.sh` / `scripts/validate.sh` tightened shell safety and improved macOS
  library env setup.
- Executor fixture validation output spam was reduced (moved to tracing debug).

### 6) Removed Facet-only codepaths and tools

Ethscriptions is an app-chain and does not use Facet-specific protocols/tools (FCT, mint
calculator, etc.). This fork removed the Facet validation binaries and Facet protocol modules.

## How to verify against live mainnet

### Derivation parity (L1→L2 tx bytes)

```bash
L1_RPC=<L1_RPC> \
L2_RPC=https://mainnet.ethscriptions.com/ \
cargo run -p ethscriptions-derivation-compare -- --tail 20
```

Or:

```bash
./scripts/compare_derivation.sh 2000000 2000010
```

### STF parity (state transition)

This creates an execution fixture from `op-geth` and replays it through `kona-executor`:

```bash
L2_RPC=https://mainnet.ethscriptions.com/ ./scripts/validate.sh 2000009
```

### Confidence sampling

For a quick “high confidence” smoke test that samples multiple points in chain history plus near
head, run:

```bash
./scripts/verify_ethscriptions_mainnet_sample.sh
```

This runs:
- derivation comparisons for several fixed ranges and `--tail 10`
- STF validation for several fixed blocks plus `latest-5`

## Verified samples (last run)

Recent successful validations against live RPCs:

- **2026-01-04**:
  - Derivation compare `--tail 10` (head was `6732805`) → all matched
- **2026-01-03**:
  - STF parity (bulk): `6725129..6726128` (1000 blocks) → all passed
  - STF parity (bulk): `2000000..2000999` (1000 blocks) → all passed
  - Derivation compare: `6726148..6726160` (includes calldata transfers from L1 type `0x04` / EIP-7702 txs) → all matched
  - Sampling suite: `scripts/verify_ethscriptions_mainnet_sample.sh` (fixed history points + near-head)

## Dependencies (patched `revm` / `op-alloy`)

This fork relies on patched dependencies for Optimism deposits (type `0x7d`).

By default, `Cargo.toml` is configured to use **vendored copies**:

- `vendor/op-alloy`
- `vendor/revm`

If you want to switch to git patches instead, see the comments in `Cargo.toml` and the helper
scripts `scripts/switch-op-alloy.sh` and `scripts/switch-revm.sh`.

Implementation note: the vendored `op-alloy` / `revm` crates use the Cargo `package.workspace`
field to pin their workspace root inside `vendor/`, so their `*.workspace = true` dependency
inheriting keeps working even when built from this monorepo.

## What “post-import/post-fork” means here

- The derivation implementation targets the **current** Ethscriptions chain behavior after the
  import and after protocol forks have already occurred.
- It does not attempt to validate historical transitions for earlier protocol versions.
