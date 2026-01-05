use anyhow::{Context, Result, bail};
use clap::{ArgAction, Parser};
use kona_cli::init_tracing_subscriber;
use std::sync::Arc;
use tracing::info;
use tracing_subscriber::EnvFilter;
use url::Url;

use alloy_eips::eip2718::Encodable2718;
use alloy_primitives::{Bytes, keccak256};
use alloy_provider::{Provider, RootProvider};
use kona_derive::{
    attributes::StatefulAttributesBuilder,
    stages::EthscriptionsAttributesStage,
    traits::{ChainProvider as _, NextAttributes as _},
};
use kona_genesis::RollupConfig;
use kona_protocol::BatchValidationProvider as _;
use kona_providers_alloy::{AlloyChainProvider, AlloyL2ChainProvider};
use kona_registry::ROLLUP_CONFIGS;
use op_alloy_network::Optimism;

/// Compare Ethscriptions derivation (L1→L2) against a live op-geth RPC.
#[derive(Parser, Debug, Clone)]
#[command(about = "Compares derived Ethscriptions payload transactions vs live L2 blocks")]
struct Cli {
    /// Verbosity level (0-5). Defaults to info-level.
    #[arg(long, short, default_value = "3", action = ArgAction::Count)]
    v: u8,

    /// L1 JSON-RPC URL (archival recommended).
    #[arg(long, env = "L1_RPC")]
    l1_rpc: Url,

    /// L2 JSON-RPC URL (must expose op-geth eth_* methods).
    #[arg(long, env = "L2_RPC", default_value = "https://mainnet.ethscriptions.com/")]
    l2_rpc: Url,

    /// L2 start block (inclusive). Must be >= 1.
    start: Option<u64>,

    /// L2 end block (inclusive). Defaults to `start`.
    end: Option<u64>,

    /// Compare the last N L2 blocks (inclusive of the latest).
    ///
    /// When set, positional `start`/`end` are ignored.
    #[arg(long)]
    tail: Option<u64>,

    /// Provider cache size (LRU).
    #[arg(long, default_value = "64")]
    cache_size: usize,

    /// Allow comparing blocks before Ecotone activation time.
    ///
    /// The Ethscriptions derivation implementation in this fork targets post-import/post-fork
    /// behavior and assumes Ecotone-style L1 info deposits.
    #[arg(long, default_value_t = false)]
    allow_pre_ecotone: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    init_tracing_subscriber(cli.v, None::<EnvFilter>)?;

    let l2_inner = RootProvider::<Optimism>::new_http(cli.l2_rpc.clone());
    let latest = l2_inner
        .get_block_number()
        .await
        .context("failed to fetch latest L2 block number")?;

    let (start, end) = if let Some(tail) = cli.tail {
        if tail == 0 {
            bail!("--tail must be >= 1");
        }
        let end = latest;
        let start = end.saturating_sub(tail.saturating_sub(1)).max(1);
        (start, end)
    } else if let Some(start) = cli.start {
        let end = cli.end.unwrap_or(start);
        if start == 0 {
            bail!("start must be >= 1 (needs a parent block)");
        }
        if end < start {
            bail!("end must be >= start");
        }
        (start, end)
    } else {
        bail!("provide <start> [end] or pass --tail N");
    };

    let chain_id = l2_inner.get_chain_id().await.context("failed to fetch L2 chain id")?;

    let rollup_config: Arc<RollupConfig> = Arc::new(
        ROLLUP_CONFIGS
            .get(&chain_id)
            .cloned()
            .with_context(|| format!("missing rollup config for chain id {chain_id}"))?,
    );

    let mut l2 = AlloyL2ChainProvider::new(l2_inner, rollup_config.clone(), cli.cache_size);
    let l1_provider = AlloyChainProvider::new_http(cli.l1_rpc.clone(), cli.cache_size);

    if let Some(ecotone_time) = rollup_config.hardforks.ecotone_time {
        let start_block = l2
            .block_by_number(start)
            .await
            .with_context(|| format!("failed to fetch L2 block {start}"))?;
        let ts = start_block.header.timestamp;
        if !cli.allow_pre_ecotone && ts < ecotone_time {
            bail!(
                "start block {start} has timestamp {ts}, which is before Ecotone activation time {ecotone_time}; pick a later block (e.g. 2000000) or pass --allow-pre-ecotone"
            );
        }
        if rollup_config.is_first_ecotone_block(ts) {
            info!(
                start,
                ts,
                ecotone_time,
                "start block appears to be the first Ecotone block; OP spec uses a Bedrock-style L1 info tx in the first Ecotone block, so consider starting later"
            );
        }
    }

    let l2_parent = l2
        .l2_block_info_by_number(start - 1)
        .await
        .with_context(|| format!("failed to fetch L2 parent info for block {}", start - 1))?;
    let l1_origin = l1_provider
        .clone()
        .block_info_by_number(l2_parent.l1_origin.number)
        .await
        .with_context(|| {
            format!(
                "failed to fetch L1 origin block info (number {})",
                l2_parent.l1_origin.number
            )
        })?;

    if l1_origin.hash != l2_parent.l1_origin.hash {
        bail!(
            "L1 origin mismatch: L2 parent claims {} ({}), but L1 RPC returned {}",
            l2_parent.l1_origin.number,
            l2_parent.l1_origin.hash,
            l1_origin.hash
        );
    }

    let attributes_builder =
        StatefulAttributesBuilder::new(rollup_config.clone(), l2.clone(), l1_provider.clone());
    let mut stage = EthscriptionsAttributesStage::new(
        rollup_config.clone(),
        l1_provider,
        attributes_builder,
        l1_origin,
    );

    info!(
        chain_id,
        start,
        end,
        latest,
        l1_rpc = %cli.l1_rpc,
        l2_rpc = %cli.l2_rpc,
        "starting ethscriptions derivation comparison"
    );

    for number in start..=end {
        let parent = l2
            .l2_block_info_by_number(number - 1)
            .await
            .with_context(|| format!("failed to fetch L2 parent info for block {}", number - 1))?;

        let expected = stage
            .next_attributes(parent)
            .await
            .with_context(|| format!("failed to derive payload attributes for L2 block {number}"))?
            .attributes;

        let expected_txs = expected
            .transactions
            .as_ref()
            .context("derived payload missing transactions")?;

        let actual_block = l2
            .block_by_number(number)
            .await
            .with_context(|| format!("failed to fetch L2 block {number}"))?;

        let actual_txs: Vec<Bytes> =
            actual_block.body.transactions().map(|tx| tx.encoded_2718().into()).collect();

        if expected.payload_attributes.timestamp != actual_block.header.timestamp {
            bail!(
                "timestamp mismatch at L2 block {number}: expected {} got {}",
                expected.payload_attributes.timestamp,
                actual_block.header.timestamp
            );
        }

        if expected.gas_limit != Some(actual_block.header.gas_limit) {
            bail!(
                "gas_limit mismatch at L2 block {number}: expected {:?} got {}",
                expected.gas_limit,
                actual_block.header.gas_limit
            );
        }

        if expected.payload_attributes.prev_randao != actual_block.header.mix_hash {
            bail!("prev_randao/mix_hash mismatch at L2 block {number}");
        }

        if expected.payload_attributes.parent_beacon_block_root
            != actual_block.header.parent_beacon_block_root
        {
            bail!("parent_beacon_block_root mismatch at L2 block {number}");
        }

        if expected_txs.len() != actual_txs.len() {
            bail!(
                "tx count mismatch at L2 block {number}: expected {} got {}",
                expected_txs.len(),
                actual_txs.len()
            );
        }

        if expected_txs != &actual_txs {
            let mut first_mismatch = None;
            for i in 0..expected_txs.len() {
                if expected_txs[i] != actual_txs[i] {
                    first_mismatch = Some(i);
                    break;
                }
            }
            if let Some(i) = first_mismatch {
                let expected_hash = keccak256(expected_txs[i].as_ref());
                let actual_hash = keccak256(actual_txs[i].as_ref());
                bail!(
                    "tx bytes mismatch at L2 block {number}, tx_index {i}: expected {} got {}",
                    expected_hash,
                    actual_hash
                );
            }
            bail!("tx bytes mismatch at L2 block {number}");
        }

        println!("ok {number} ({} txs)", actual_txs.len());
    }

    println!("all blocks matched");
    Ok(())
}
