//! The [`AttributesBuilder`] and it's default implementation.

use crate::{
    errors::{BuilderError, PipelineError, PipelineErrorKind},
    traits::{AttributesBuilder, ChainProvider, L2ChainProvider},
    types::PipelineResult,
};
use alloc::{boxed::Box, fmt::Debug, sync::Arc, vec, vec::Vec};
use alloy_eips::BlockNumHash;
use alloy_primitives::{Address, Bytes};
use alloy_rpc_types_engine::PayloadAttributes;
use async_trait::async_trait;
use kona_genesis::RollupConfig;
use kona_protocol::{
    L1BlockInfoEcotone, L1BlockInfoTx, L2BlockInfo
};
use op_alloy_rpc_types_engine::OpPayloadAttributes;
use op_alloy_consensus::{DepositSourceDomain, L1InfoDepositSource, TxDeposit};
use alloy_primitives::{TxKind, U256, address};
use kona_protocol::Predeploys;
use crate::helpers::ethscriptions_deposits::{derive_ethscriptions_deposits, ETHSCRIPTIONS_DEPOSIT_GAS_LIMIT};

// Define constants used for building the deposit transaction
const L1_INFO_DEPOSITOR_ADDRESS: Address = address!("deaddeaddeaddeaddeaddeaddeaddeaddead0001");
const REGOLITH_SYSTEM_TX_GAS: u64 = ETHSCRIPTIONS_DEPOSIT_GAS_LIMIT;
const ETHSCRIPTIONS_L2_BLOCK_GAS_LIMIT: u64 = 10_000_000_000;
const ETHSCRIPTIONS_BASE_FEE_SCALAR: u32 = 0;
const ETHSCRIPTIONS_BLOB_BASE_FEE_SCALAR: u32 = 1;
const ETHSCRIPTIONS_BLOB_BASE_FEE: u128 = 1;

/// A stateful implementation of the [AttributesBuilder].
#[derive(Debug, Default)]
pub struct StatefulAttributesBuilder<L1P, L2P>
where
    L1P: ChainProvider + Debug,
    L2P: L2ChainProvider + Debug,
{
    /// The rollup config.
    rollup_cfg: Arc<RollupConfig>,
    /// The system config fetcher.
    config_fetcher: L2P,
    /// The L1 receipts fetcher.
    receipts_fetcher: L1P,
}

impl<L1P, L2P> StatefulAttributesBuilder<L1P, L2P>
where
    L1P: ChainProvider + Debug,
    L2P: L2ChainProvider + Debug,
{
    /// Create a new [StatefulAttributesBuilder] with the given epoch.
    pub const fn new(rcfg: Arc<RollupConfig>, sys_cfg_fetcher: L2P, receipts: L1P) -> Self {
        Self { rollup_cfg: rcfg, config_fetcher: sys_cfg_fetcher, receipts_fetcher: receipts }
    }
}

#[async_trait]
impl<L1P, L2P> AttributesBuilder for StatefulAttributesBuilder<L1P, L2P>
where
    L1P: ChainProvider + Debug + Send,
    L2P: L2ChainProvider + Debug + Send,
{
    async fn prepare_payload_attributes(
        &mut self,
        l2_parent: L2BlockInfo,
        epoch: BlockNumHash,
    ) -> PipelineResult<OpPayloadAttributes> {
        tracing::info!(
            target: "attributes_builder",
            "prepare_payload_attributes called for L2 block {} (parent: {}), L1 origin: {} -> epoch: {}",
            l2_parent.block_info.number + 1,
            l2_parent.block_info.number,
            l2_parent.l1_origin.number,
            epoch.number
        );
        let l1_header: alloy_consensus::Header;
        let deposit_transactions: Vec<Bytes>;
        let _system_config = self
            .config_fetcher
            .system_config_by_number(l2_parent.block_info.number, self.rollup_cfg.clone())
            .await
            .map_err(Into::into)?;

        // If the L1 origin changed in this block, then we are in the first block of the epoch.
        // In this case we need to fetch all transaction receipts from the L1 origin block so
        // we can scan for user deposits.
        let sequence_number = if l2_parent.l1_origin.number != epoch.number {
            tracing::info!(
                target: "attributes_builder",
                "L1 origin changed from {} to {} for L2 block {}",
                l2_parent.l1_origin.number,
                epoch.number,
                l2_parent.block_info.number + 1
            );
            let header =
                self.receipts_fetcher.header_by_hash(epoch.hash).await.map_err(Into::into)?;
            if l2_parent.l1_origin.hash != header.parent_hash {
                return Err(PipelineErrorKind::Reset(
                    BuilderError::BlockMismatchEpochReset(
                        epoch,
                        l2_parent.l1_origin,
                        header.parent_hash,
                    )
                    .into(),
                ));
            }
            let receipts =
                self.receipts_fetcher.receipts_by_hash(epoch.hash).await.map_err(Into::into)?;
            let (_, txs) = self
                .receipts_fetcher
                .block_info_and_transactions_by_hash(epoch.hash)
                .await
                .map_err(Into::into)?;

            tracing::info!(
                target: "attributes_builder",
                "Processing L1 block {} with {} transactions and {} receipts",
                epoch.number,
                txs.len(),
                receipts.len()
            );
            
            l1_header = header;

            // Ethscriptions: derive deposits directly from L1 tx calldata and logs.
            // Kona assumes post-import, post-fork derivation (all ESIPs enabled).
            let deposits = derive_ethscriptions_deposits(
                &txs,
                &receipts,
                l1_header.hash_slow(),
                l1_header.number,
                false,
            )
            .map_err(|e| PipelineError::BadEncoding(e).crit())?;

            tracing::info!(
                target: "attributes_builder",
                "derive_ethscriptions_deposits returned {} deposits for L2 block {}",
                deposits.len(),
                l2_parent.block_info.number + 1
            );
            deposit_transactions = deposits;
            0
        } else {
            tracing::debug!(
                target: "attributes_builder",
                "L1 origin unchanged at {} for L2 block {}, sequence number {}",
                epoch.number,
                l2_parent.block_info.number + 1,
                l2_parent.seq_num + 1
            );
            
            #[allow(clippy::collapsible_else_if)]
            if l2_parent.l1_origin.hash != epoch.hash {
                return Err(PipelineErrorKind::Reset(
                    BuilderError::BlockMismatch(epoch, l2_parent.l1_origin).into(),
                ));
            }

            let header =
                self.receipts_fetcher.header_by_hash(epoch.hash).await.map_err(Into::into)?;
            l1_header = header;
            deposit_transactions = vec![];
            l2_parent.seq_num + 1
        };

        // Sanity check the L1 origin was correctly selected to maintain the time invariant
        // between L1 and L2.
        // Ethscriptions: the first block of a new L1 epoch uses the L1 timestamp directly,
        // while subsequent blocks in the same epoch increment by `block_time`.
        let next_l2_time = if sequence_number == 0 {
            l1_header.timestamp
        } else {
            l2_parent.block_info.timestamp + self.rollup_cfg.block_time
        };
        if next_l2_time < l1_header.timestamp {
            return Err(PipelineErrorKind::Reset(
                BuilderError::BrokenTimeInvariant(
                    l2_parent.l1_origin,
                    next_l2_time,
                    BlockNumHash { hash: l1_header.hash_slow(), number: l1_header.number },
                    l1_header.timestamp,
                )
                .into(),
            ));
        }

        // Ethscriptions always uses the Ecotone packed L1 info calldata with fixed scalars.
        let l1_info_tx = L1BlockInfoTx::Ecotone(L1BlockInfoEcotone {
            number: l1_header.number,
            time: l1_header.timestamp,
            base_fee: l1_header.base_fee_per_gas.unwrap_or(0),
            block_hash: l1_header.hash_slow(),
            sequence_number,
            batcher_address: Address::ZERO,
            blob_base_fee: ETHSCRIPTIONS_BLOB_BASE_FEE,
            blob_base_fee_scalar: ETHSCRIPTIONS_BLOB_BASE_FEE_SCALAR,
            base_fee_scalar: ETHSCRIPTIONS_BASE_FEE_SCALAR,
            empty_scalars: false,
            l1_fee_overhead: U256::ZERO,
        });

        // Build the deposit transaction envelope from the updated info.
        let source = DepositSourceDomain::L1Info(L1InfoDepositSource {
            l1_block_hash: l1_info_tx.block_hash(),
            seq_number: sequence_number,
        });

        let deposit_tx = TxDeposit {
            source_hash: source.source_hash(),
            from: L1_INFO_DEPOSITOR_ADDRESS,
            to: TxKind::Call(Predeploys::L1_BLOCK_INFO),
            mint: None,
            value: U256::ZERO,
            gas_limit: REGOLITH_SYSTEM_TX_GAS,
            is_system_transaction: false,
            input: l1_info_tx.encode_calldata(),
        };

        // Use standard encoding from op-alloy (which now uses 0x7d)
        use alloy_eips::eip2718::Encodable2718;
        let encoded_l1_info_tx = deposit_tx.encoded_2718();

        let mut txs = Vec::with_capacity(1 + deposit_transactions.len());
        txs.push(encoded_l1_info_tx.into());
        txs.extend(deposit_transactions.clone());
        
        tracing::info!(
            target: "attributes_builder",
            "Building payload for L2 block {} with {} total transactions (1 L1 info + {} deposits)",
            l2_parent.block_info.number + 1,
            txs.len(),
            deposit_transactions.len(),
        );

        let withdrawals = Some(Vec::default());
        let parent_beacon_root = l1_header.parent_beacon_block_root;

        tracing::debug!(
            target: "attributes_builder",
            "Using L1 header for payload attributes: number={}, hash={:?}, mix_hash={:?}",
            l1_header.number,
            l1_header.hash_slow(),
            l1_header.mix_hash
        );
        
        Ok(OpPayloadAttributes {
            payload_attributes: PayloadAttributes {
                timestamp: next_l2_time,
                prev_randao: l1_header.mix_hash,
                suggested_fee_recipient: Address::ZERO, // Ethscriptions uses the zero address
                parent_beacon_block_root: parent_beacon_root,
                withdrawals,
            },
            transactions: Some(txs),
            no_tx_pool: Some(true),
            gas_limit: Some(ETHSCRIPTIONS_L2_BLOCK_GAS_LIMIT),
            eip_1559_params: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        errors::ResetError,
        test_utils::{TestChainProvider, TestSystemConfigL2Fetcher},
    };
    use alloy_consensus::Header;
    use alloy_primitives::B256;
    use kona_genesis::SystemConfig;
    use kona_protocol::BlockInfo;

    #[tokio::test]
    async fn test_prepare_payload_block_mismatch_epoch_reset() {
        let cfg = Arc::new(RollupConfig::default());
        let l2_number = 1;
        let mut fetcher = TestSystemConfigL2Fetcher::default();
        fetcher.insert(l2_number, SystemConfig::default());
        let mut provider = TestChainProvider::default();
        let header = Header::default();
        let hash = header.hash_slow();
        provider.insert_header(hash, header);
        let mut builder = StatefulAttributesBuilder::new(cfg, fetcher, provider);
        let epoch = BlockNumHash { hash, number: l2_number };
        let l2_parent = L2BlockInfo {
            block_info: BlockInfo { hash: B256::ZERO, number: l2_number, ..Default::default() },
            l1_origin: BlockNumHash { hash: B256::left_padding_from(&[0xFF]), number: 2 },
            seq_num: 0,
        };
        // This should error because the l2 parent's l1_origin.hash should equal the epoch header
        // hash. Here we use the default header whose hash will not equal the custom `l2_hash`.
        let expected =
            BuilderError::BlockMismatchEpochReset(epoch, l2_parent.l1_origin, B256::default());
        let err = builder.prepare_payload_attributes(l2_parent, epoch).await.unwrap_err();
        assert_eq!(err, PipelineErrorKind::Reset(expected.into()));
    }

    #[tokio::test]
    async fn test_prepare_payload_block_mismatch() {
        let cfg = Arc::new(RollupConfig::default());
        let l2_number = 1;
        let mut fetcher = TestSystemConfigL2Fetcher::default();
        fetcher.insert(l2_number, SystemConfig::default());
        let mut provider = TestChainProvider::default();
        let header = Header::default();
        let hash = header.hash_slow();
        provider.insert_header(hash, header);
        let mut builder = StatefulAttributesBuilder::new(cfg, fetcher, provider);
        let epoch = BlockNumHash { hash, number: l2_number };
        let l2_parent = L2BlockInfo {
            block_info: BlockInfo { hash: B256::ZERO, number: l2_number, ..Default::default() },
            l1_origin: BlockNumHash { hash: B256::ZERO, number: l2_number },
            seq_num: 0,
        };
        // This should error because the l2 parent's l1_origin.hash should equal the epoch hash
        // Here the default header is used whose hash will not equal the custom `l2_hash` above.
        let expected = BuilderError::BlockMismatch(epoch, l2_parent.l1_origin);
        let err = builder.prepare_payload_attributes(l2_parent, epoch).await.unwrap_err();
        assert_eq!(err, PipelineErrorKind::Reset(ResetError::AttributesBuilder(expected)));
    }

    #[tokio::test]
    async fn test_prepare_payload_broken_time_invariant() {
        let block_time = 10;
        let timestamp = 100;
        let cfg = Arc::new(RollupConfig { block_time, ..Default::default() });
        let l2_number = 1;
        let mut fetcher = TestSystemConfigL2Fetcher::default();
        fetcher.insert(l2_number, SystemConfig::default());
        let mut provider = TestChainProvider::default();
        let header = Header { timestamp, ..Default::default() };
        let hash = header.hash_slow();
        provider.insert_header(hash, header);
        let mut builder = StatefulAttributesBuilder::new(cfg, fetcher, provider);
        let epoch = BlockNumHash { hash, number: l2_number };
        let l2_parent = L2BlockInfo {
            block_info: BlockInfo { hash: B256::ZERO, number: l2_number, ..Default::default() },
            l1_origin: BlockNumHash { hash, number: l2_number },
            seq_num: 0,
        };
        let next_l2_time = l2_parent.block_info.timestamp + block_time;
        let block_id = BlockNumHash { hash, number: 0 };
        let expected = BuilderError::BrokenTimeInvariant(
            l2_parent.l1_origin,
            next_l2_time,
            block_id,
            timestamp,
        );
        let err = builder.prepare_payload_attributes(l2_parent, epoch).await.unwrap_err();
        assert_eq!(err, PipelineErrorKind::Reset(ResetError::AttributesBuilder(expected)));
    }

    #[tokio::test]
    async fn test_prepare_payload_without_forks() {
        let block_time = 10;
        let timestamp = 100;
        let cfg = Arc::new(RollupConfig { block_time, ..Default::default() });
        let l2_number = 1;
        let mut fetcher = TestSystemConfigL2Fetcher::default();
        fetcher.insert(l2_number, SystemConfig::default());
        let mut provider = TestChainProvider::default();
        let header = Header { timestamp, ..Default::default() };
        let prev_randao = header.mix_hash;
        let hash = header.hash_slow();
        provider.insert_header(hash, header);
        let mut builder = StatefulAttributesBuilder::new(cfg, fetcher, provider);
        let epoch = BlockNumHash { hash, number: l2_number };
        let l2_parent = L2BlockInfo {
            block_info: BlockInfo {
                hash: B256::ZERO,
                number: l2_number,
                timestamp,
                parent_hash: hash,
            },
            l1_origin: BlockNumHash { hash, number: l2_number },
            seq_num: 0,
        };
        let next_l2_time = l2_parent.block_info.timestamp + block_time;
        let payload = builder.prepare_payload_attributes(l2_parent, epoch).await.unwrap();
        let expected = OpPayloadAttributes {
            payload_attributes: PayloadAttributes {
                timestamp: next_l2_time,
                prev_randao,
                suggested_fee_recipient: Address::ZERO,
                parent_beacon_block_root: None,
                withdrawals: Some(Vec::default()),
            },
            transactions: payload.transactions.clone(),
            no_tx_pool: Some(true),
            gas_limit: Some(ETHSCRIPTIONS_L2_BLOCK_GAS_LIMIT),
            eip_1559_params: None,
        };
        assert_eq!(payload, expected);
        assert_eq!(payload.transactions.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn test_prepare_payload_with_parent_beacon_block_root() {
        let block_time = 10;
        let timestamp = 100;
        let cfg = Arc::new(RollupConfig { block_time, ..Default::default() });
        let l2_number = 1;
        let mut fetcher = TestSystemConfigL2Fetcher::default();
        fetcher.insert(l2_number, SystemConfig::default());
        let mut provider = TestChainProvider::default();
        let header = Header {
            timestamp,
            parent_beacon_block_root: Some(B256::from([0x11u8; 32])),
            ..Default::default()
        };
        let prev_randao = header.mix_hash;
        let parent_beacon_block_root = header.parent_beacon_block_root;
        let hash = header.hash_slow();
        provider.insert_header(hash, header);
        let mut builder = StatefulAttributesBuilder::new(cfg, fetcher, provider);
        let epoch = BlockNumHash { hash, number: l2_number };
        let l2_parent = L2BlockInfo {
            block_info: BlockInfo {
                hash: B256::ZERO,
                number: l2_number,
                timestamp,
                parent_hash: hash,
            },
            l1_origin: BlockNumHash { hash, number: l2_number },
            seq_num: 0,
        };
        let next_l2_time = l2_parent.block_info.timestamp + block_time;
        let payload = builder.prepare_payload_attributes(l2_parent, epoch).await.unwrap();
        let expected = OpPayloadAttributes {
            payload_attributes: PayloadAttributes {
                timestamp: next_l2_time,
                prev_randao,
                suggested_fee_recipient: Address::ZERO,
                parent_beacon_block_root,
                withdrawals: Some(Vec::default()),
            },
            transactions: payload.transactions.clone(),
            no_tx_pool: Some(true),
            gas_limit: Some(ETHSCRIPTIONS_L2_BLOCK_GAS_LIMIT),
            eip_1559_params: None,
        };
        assert_eq!(payload, expected);
        assert_eq!(payload.transactions.unwrap().len(), 1);
    }
}
