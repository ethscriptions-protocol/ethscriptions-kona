//! Info Subcommand

use crate::flags::{GlobalArgs, MetricsArgs};
use clap::Parser;
use kona_registry::{OPCHAINS, ROLLUP_CONFIGS};
use tracing::info;

/// The `info` Subcommand
///
/// The `info` subcommand is used to run the information stack for the `kona-node`.
///
/// # Usage
///
/// ```sh
/// kona-node info
/// ```

#[derive(Parser, Debug, Clone)]
#[command(about = "Runs the information stack for the kona-node.")]
pub struct InfoCommand;

impl InfoCommand {
    /// Initializes the telemetry stack and Prometheus metrics recorder.
    pub fn init_telemetry(&self, args: &GlobalArgs, metrics: &MetricsArgs) -> anyhow::Result<()> {
        args.init_tracing(None)?;
        metrics.init_metrics()
    }

    /// Runs the information stack for the kona-node.
    pub fn run(&self, args: &GlobalArgs) -> anyhow::Result<()> {
        info!("Running info command");

        let rollup_config = ROLLUP_CONFIGS
            .get(&args.l2_chain_id)
            .ok_or(anyhow::anyhow!("No Rollup config found for chain ID {}", args.l2_chain_id))?;

        if let Some(chain_config) = OPCHAINS.get(&args.l2_chain_id) {
            println!("Name: {}", chain_config.name);
            println!("Block Time: {}", chain_config.block_time);
            println!("Identifier: {}", chain_config.chain_id);
            println!("Public RPC - {}", chain_config.public_rpc);
            println!("Sequencer RPC - {}", chain_config.sequencer_rpc);
            println!("Explorer - {}", chain_config.explorer);
        } else {
            println!("Name: Custom Chain");
            println!("Identifier: {}", args.l2_chain_id);
            println!("Block Time: {}", rollup_config.block_time);
            println!(
                "Genesis L1: {} (hash: {})",
                rollup_config.genesis.l1.number, rollup_config.genesis.l1.hash
            );
            println!(
                "Genesis L2: {} (hash: {})",
                rollup_config.genesis.l2.number, rollup_config.genesis.l2.hash
            );
        }

        println!("Hardforks: {}", rollup_config.hardforks);
        println!("-------------");

        Ok(())
    }
}
