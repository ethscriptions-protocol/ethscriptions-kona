//! Ethscriptions app-chain derivation stage.
//!
//! Ethscriptions does not derive L2 blocks from sequencer batches published to an inbox contract.
//! Instead, the chain produces a single deposits-only block per L1 block (plus optional filler
//! blocks when L1 misses slots). This stage drives the existing [`AttributesBuilder`] directly by
//! selecting the appropriate L1 epoch for the next L2 block.

use crate::{
    errors::{PipelineError, ResetError},
    traits::{AttributesBuilder, ChainProvider, NextAttributes, OriginAdvancer, OriginProvider, SignalReceiver},
    types::{ActivationSignal, PipelineResult, ResetSignal, Signal},
};
use alloc::{boxed::Box, sync::Arc};
use async_trait::async_trait;
use core::fmt::Debug;
use kona_genesis::RollupConfig;
use kona_protocol::{BlockInfo, L2BlockInfo, OpAttributesWithParent};

/// A minimal stage that selects the next Ethscriptions epoch and produces payload attributes.
#[derive(Debug)]
pub struct EthscriptionsAttributesStage<L1P, AB>
where
    L1P: ChainProvider + Debug,
    AB: AttributesBuilder + Debug,
{
    cfg: Arc<RollupConfig>,
    l1_provider: L1P,
    builder: AB,
    origin: Option<BlockInfo>,
}

impl<L1P, AB> EthscriptionsAttributesStage<L1P, AB>
where
    L1P: ChainProvider + Debug,
    AB: AttributesBuilder + Debug,
{
    /// Create a new [`EthscriptionsAttributesStage`].
    pub const fn new(cfg: Arc<RollupConfig>, l1_provider: L1P, builder: AB, origin: BlockInfo) -> Self {
        Self { cfg, l1_provider, builder, origin: Some(origin) }
    }
}

#[async_trait]
impl<L1P, AB> NextAttributes for EthscriptionsAttributesStage<L1P, AB>
where
    L1P: ChainProvider + Debug + Send,
    AB: AttributesBuilder + Debug + Send,
{
    async fn next_attributes(
        &mut self,
        parent: L2BlockInfo,
    ) -> PipelineResult<OpAttributesWithParent> {
        let next_l2_time = parent.block_info.timestamp + self.cfg.block_time;
        let next_l1_origin_number = parent.l1_origin.number.saturating_add(1);

        // Fetch the next L1 origin block. This is required to decide whether we should advance
        // the epoch or continue producing filler blocks for the current epoch.
        let next_l1_origin =
            self.l1_provider.block_info_by_number(next_l1_origin_number).await.map_err(Into::into)?;
        self.origin = Some(next_l1_origin);

        // If the next L2 timestamp is still behind the next L1 timestamp, we must remain in the
        // current epoch and create a filler block. Otherwise, we advance the epoch.
        let epoch = if next_l2_time < next_l1_origin.timestamp {
            parent.l1_origin
        } else {
            next_l1_origin.id()
        };

        let attributes = self.builder.prepare_payload_attributes(parent, epoch).await?;
        Ok(OpAttributesWithParent { attributes, parent, is_last_in_span: true })
    }
}

#[async_trait]
impl<L1P, AB> OriginAdvancer for EthscriptionsAttributesStage<L1P, AB>
where
    L1P: ChainProvider + Debug + Send,
    AB: AttributesBuilder + Debug + Send,
{
    async fn advance_origin(&mut self) -> PipelineResult<()> {
        let current = self.origin.ok_or(PipelineError::MissingOrigin.crit())?;
        let next = self.l1_provider.block_info_by_number(current.number.saturating_add(1)).await.map_err(Into::into)?;

        if next.parent_hash != current.hash {
            return Err(ResetError::ReorgDetected(current.hash, next.parent_hash).into());
        }

        self.origin = Some(next);
        Ok(())
    }
}

impl<L1P, AB> OriginProvider for EthscriptionsAttributesStage<L1P, AB>
where
    L1P: ChainProvider + Debug,
    AB: AttributesBuilder + Debug,
{
    fn origin(&self) -> Option<BlockInfo> {
        self.origin
    }
}

#[async_trait]
impl<L1P, AB> SignalReceiver for EthscriptionsAttributesStage<L1P, AB>
where
    L1P: ChainProvider + Debug + Send,
    AB: AttributesBuilder + Debug + Send,
{
    async fn signal(&mut self, signal: Signal) -> PipelineResult<()> {
        match signal {
            Signal::Reset(ResetSignal { l1_origin, .. }) |
            Signal::Activation(ActivationSignal { l1_origin, .. }) => {
                self.origin = Some(l1_origin);
            }
            Signal::FlushChannel => {}
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::TestChainProvider;
    use alloc::{sync::Arc, vec::Vec};
    use alloy_primitives::{Address, B256};
    use alloy_rpc_types_engine::PayloadAttributes;
    use kona_genesis::RollupConfig;
    use kona_protocol::{BlockInfo, L2BlockInfo, OpAttributesWithParent};
    use op_alloy_rpc_types_engine::OpPayloadAttributes;

    #[derive(Debug, Default)]
    struct RecordingBuilder {
        epochs: Vec<alloy_eips::BlockNumHash>,
    }

    #[async_trait]
    impl AttributesBuilder for RecordingBuilder {
        async fn prepare_payload_attributes(
            &mut self,
            _l2_parent: L2BlockInfo,
            epoch: alloy_eips::BlockNumHash,
        ) -> PipelineResult<OpPayloadAttributes> {
            self.epochs.push(epoch);
            Ok(OpPayloadAttributes {
                payload_attributes: PayloadAttributes {
                    timestamp: 0,
                    prev_randao: B256::ZERO,
                    suggested_fee_recipient: Address::ZERO,
                    withdrawals: None,
                    parent_beacon_block_root: None,
                },
                transactions: None,
                no_tx_pool: None,
                gas_limit: None,
                eip_1559_params: None,
            })
        }
    }

    fn default_parent(l1_origin: alloy_eips::BlockNumHash, timestamp: u64) -> L2BlockInfo {
        L2BlockInfo {
            block_info: kona_protocol::BlockInfo { timestamp, ..Default::default() },
            l1_origin,
            seq_num: 0,
        }
    }

    #[tokio::test]
    async fn advances_epoch_when_next_l2_time_reaches_next_l1_time() {
        let cfg = Arc::new(RollupConfig { block_time: 12, ..Default::default() });

        let l1_origin = BlockInfo { number: 1, timestamp: 100, hash: B256::from([0x11; 32]), ..Default::default() };
        let next_l1 = BlockInfo { number: 2, timestamp: 112, hash: B256::from([0x22; 32]), parent_hash: l1_origin.hash, ..Default::default() };

        let mut l1_provider = TestChainProvider::default();
        l1_provider.insert_block(l1_origin.number, l1_origin);
        l1_provider.insert_block(next_l1.number, next_l1);

        let builder = RecordingBuilder::default();
        let mut stage = EthscriptionsAttributesStage::new(cfg, l1_provider, builder, l1_origin);

        let parent = default_parent(l1_origin.id(), 100);
        let out = stage.next_attributes(parent).await.unwrap();

        assert_eq!(out.is_last_in_span, true);
        assert_eq!(out.parent.block_info.timestamp, 100);
        assert_eq!(stage.builder.epochs.len(), 1);
        assert_eq!(stage.builder.epochs[0], next_l1.id());
    }

    #[tokio::test]
    async fn stays_in_epoch_when_next_l1_time_is_ahead() {
        let cfg = Arc::new(RollupConfig { block_time: 12, ..Default::default() });

        let l1_origin = BlockInfo { number: 1, timestamp: 100, hash: B256::from([0x11; 32]), ..Default::default() };
        let next_l1 = BlockInfo { number: 2, timestamp: 124, hash: B256::from([0x22; 32]), parent_hash: l1_origin.hash, ..Default::default() };

        let mut l1_provider = TestChainProvider::default();
        l1_provider.insert_block(l1_origin.number, l1_origin);
        l1_provider.insert_block(next_l1.number, next_l1);

        let builder = RecordingBuilder::default();
        let mut stage = EthscriptionsAttributesStage::new(cfg, l1_provider, builder, l1_origin);

        // parent.timestamp=100 => next_l2_time=112, which is still < next_l1.timestamp=124.
        let parent = default_parent(l1_origin.id(), 100);
        let _out: OpAttributesWithParent = stage.next_attributes(parent).await.unwrap();

        assert_eq!(stage.builder.epochs.len(), 1);
        assert_eq!(stage.builder.epochs[0], l1_origin.id());
    }

    #[tokio::test]
    async fn yields_when_next_l1_block_is_missing() {
        let cfg = Arc::new(RollupConfig { block_time: 12, ..Default::default() });

        let l1_origin = BlockInfo { number: 1, timestamp: 100, hash: B256::from([0x11; 32]), ..Default::default() };
        let mut l1_provider = TestChainProvider::default();
        l1_provider.insert_block(l1_origin.number, l1_origin);

        let builder = RecordingBuilder::default();
        let mut stage = EthscriptionsAttributesStage::new(cfg, l1_provider, builder, l1_origin);

        let parent = default_parent(l1_origin.id(), 100);
        let err = stage.next_attributes(parent).await.unwrap_err();
        assert!(matches!(err, crate::errors::PipelineErrorKind::Temporary(_)));
    }
}
