//! Contains an online derivation pipeline.

use crate::{AlloyChainProvider, AlloyL2ChainProvider, OnlineBeaconClient, OnlineBlobProvider};
use async_trait::async_trait;
use core::fmt::Debug;
use kona_derive::{
    errors::PipelineErrorKind,
    pipeline::{DerivationPipeline, PipelineBuilder},
    prelude::{AttributesQueueStage, StatefulAttributesBuilder},
    sources::EthereumDataSource,
    stages::EthscriptionsAttributesStage,
    traits::{L2ChainProvider, OriginProvider, Pipeline, SignalReceiver},
    types::{PipelineResult, ResetSignal, Signal, StepResult},
};
use kona_genesis::{RollupConfig, SystemConfig};
use kona_protocol::{BlockInfo, L2BlockInfo, OpAttributesWithParent};
use std::sync::Arc;

/// An online derivation pipeline.
pub type OnlineDerivationPipeline = DerivationPipeline<
    AttributesQueueStage<
        OnlineDataProvider,
        AlloyChainProvider,
        AlloyL2ChainProvider,
        OnlineAttributesBuilder,
    >,
    AlloyL2ChainProvider,
>;

/// An online derivation pipeline for the Ethscriptions app-chain.
pub type EthscriptionsDerivationPipeline =
    DerivationPipeline<EthscriptionsAttributesStage<AlloyChainProvider, OnlineAttributesBuilder>, AlloyL2ChainProvider>;

/// An RPC-backed Ethereum data source.
pub type OnlineDataProvider =
    EthereumDataSource<AlloyChainProvider, OnlineBlobProvider<OnlineBeaconClient>>;

/// An RPC-backed payload attributes builder for the `AttributesQueue` stage of the derivation
/// pipeline.
pub type OnlineAttributesBuilder =
    StatefulAttributesBuilder<AlloyChainProvider, AlloyL2ChainProvider>;

#[derive(Debug)]
enum OnlinePipelineInner {
    Op(OnlineDerivationPipeline),
    Ethscriptions(EthscriptionsDerivationPipeline),
}

/// An oracle-backed derivation pipeline.
#[derive(Debug)]
pub struct OnlinePipeline {
    /// The internal derivation pipeline.
    pipeline: OnlinePipelineInner,
}

impl OnlinePipeline {
    /// Constructs a new oracle-backed derivation pipeline.
    pub async fn new(
        cfg: Arc<RollupConfig>,
        l2_safe_head: L2BlockInfo,
        l1_origin: BlockInfo,
        blob_provider: OnlineBlobProvider<OnlineBeaconClient>,
        chain_provider: AlloyChainProvider,
        mut l2_chain_provider: AlloyL2ChainProvider,
    ) -> PipelineResult<Self> {
        const ETHSCRIPTIONS_MAINNET_CHAIN_ID: u64 = 0xeeee;
        const ETHSCRIPTIONS_SEPOLIA_CHAIN_ID: u64 = 0xeeeea;

        let attributes = StatefulAttributesBuilder::new(
            cfg.clone(),
            l2_chain_provider.clone(),
            chain_provider.clone(),
        );

        let system_config = l2_chain_provider
            .system_config_by_number(l2_safe_head.block_info.number, cfg.clone())
            .await
            .ok();

        let pipeline = if matches!(
            cfg.l2_chain_id,
            ETHSCRIPTIONS_MAINNET_CHAIN_ID | ETHSCRIPTIONS_SEPOLIA_CHAIN_ID
        ) {
            let stage =
                EthscriptionsAttributesStage::new(cfg.clone(), chain_provider, attributes, l1_origin);
            let mut pipeline = DerivationPipeline::new(stage, cfg.clone(), l2_chain_provider.clone());
            pipeline
                .signal(ResetSignal { l2_safe_head, l1_origin, system_config }.signal())
                .await?;
            OnlinePipelineInner::Ethscriptions(pipeline)
        } else {
            let dap = EthereumDataSource::new_from_parts(chain_provider.clone(), blob_provider, &cfg);
            let mut pipeline = PipelineBuilder::new()
                .rollup_config(cfg.clone())
                .dap_source(dap)
                .l2_chain_provider(l2_chain_provider.clone())
                .chain_provider(chain_provider)
                .builder(attributes)
                .origin(l1_origin)
                .build();

            pipeline
                .signal(ResetSignal { l2_safe_head, l1_origin, system_config }.signal())
                .await?;
            OnlinePipelineInner::Op(pipeline)
        };

        Ok(Self { pipeline })
    }
}

#[async_trait]
impl SignalReceiver for OnlinePipeline {
    /// Receives a signal from the driver.
    async fn signal(&mut self, signal: Signal) -> PipelineResult<()> {
        match &mut self.pipeline {
            OnlinePipelineInner::Op(p) => p.signal(signal).await,
            OnlinePipelineInner::Ethscriptions(p) => p.signal(signal).await,
        }
    }
}

impl OriginProvider for OnlinePipeline {
    /// Returns the optional L1 [BlockInfo] origin.
    fn origin(&self) -> Option<BlockInfo> {
        match &self.pipeline {
            OnlinePipelineInner::Op(p) => p.origin(),
            OnlinePipelineInner::Ethscriptions(p) => p.origin(),
        }
    }
}

impl Iterator for OnlinePipeline {
    type Item = OpAttributesWithParent;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.pipeline {
            OnlinePipelineInner::Op(p) => p.next(),
            OnlinePipelineInner::Ethscriptions(p) => p.next(),
        }
    }
}

#[async_trait]
impl Pipeline for OnlinePipeline {
    /// Peeks at the next [OpAttributesWithParent] from the pipeline.
    fn peek(&self) -> Option<&OpAttributesWithParent> {
        match &self.pipeline {
            OnlinePipelineInner::Op(p) => p.peek(),
            OnlinePipelineInner::Ethscriptions(p) => p.peek(),
        }
    }

    /// Attempts to progress the pipeline.
    async fn step(&mut self, cursor: L2BlockInfo) -> StepResult {
        match &mut self.pipeline {
            OnlinePipelineInner::Op(p) => p.step(cursor).await,
            OnlinePipelineInner::Ethscriptions(p) => p.step(cursor).await,
        }
    }

    /// Returns the rollup config.
    fn rollup_config(&self) -> &RollupConfig {
        match &self.pipeline {
            OnlinePipelineInner::Op(p) => p.rollup_config(),
            OnlinePipelineInner::Ethscriptions(p) => p.rollup_config(),
        }
    }

    /// Returns the [SystemConfig] by L2 number.
    async fn system_config_by_number(
        &mut self,
        number: u64,
    ) -> Result<SystemConfig, PipelineErrorKind> {
        match &mut self.pipeline {
            OnlinePipelineInner::Op(p) => p.system_config_by_number(number).await,
            OnlinePipelineInner::Ethscriptions(p) => p.system_config_by_number(number).await,
        }
    }
}
