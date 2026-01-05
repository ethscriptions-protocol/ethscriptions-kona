use alloc::{
    string::{String, ToString},
    vec::Vec,
};
use alloy_consensus::{Eip658Value, Receipt, Transaction, TxEnvelope};
use alloy_primitives::{keccak256, Address, B256, Bytes, TxKind, U256, address};
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use crc::{Crc, CRC_32_ISO_HDLC};
use miniz_oxide::inflate;
use op_alloy_consensus::TxDeposit;

use crate::errors::PipelineEncodingError;
use crate::helpers::ethscriptions_protocol::derive_protocol_params_for_create;

/// Ethscriptions L2 predeploy contract address.
pub(crate) const ETHSCRIPTIONS_ADDRESS: Address =
    address!("3300000000000000000000000000000000000001");

/// Deposit tx gas limit used by the Ruby derivation node.
pub(crate) const ETHSCRIPTIONS_DEPOSIT_GAS_LIMIT: u64 = 1_000_000_000;

/// ESIP fork activation thresholds (mainnet).
///
/// Kona assumes the chain is running in its post-import, post-fork state, so all
/// ESIP features are treated as enabled.

/// Derive Optimism `0x7d` deposit transactions for the Ethscriptions app-chain.
///
/// Mirrors the Ruby implementation in `ethscriptions-indexer`:
/// - Calldata creates: `DataUri.valid?` → `createEthscription(...)`
/// - Calldata transfers: 32-byte IDs (ESIP-5 allows N×32) → `transferEthscription(s)`
/// - Event creates/transfers: ESIP-1/2/3 gated by fork blocks
/// - `sourceHash` is domain-0 with payload: `blockHash || keccak(sourceType) || selector || sourceIndex`
pub fn derive_ethscriptions_deposits(
    txs: &[TxEnvelope],
    receipts: &[Receipt],
    l1_block_hash: B256,
    _l1_block_number: u64,
    _is_testnet: bool,
) -> Result<Vec<Bytes>, PipelineEncodingError> {
    debug_assert_eq!(txs.len(), receipts.len(), "txs/receipts length mismatch");

    let create_topic0 = keccak256(b"ethscriptions_protocol_CreateEthscription(address,string)");
    let esip1_topic0 = keccak256(b"ethscriptions_protocol_TransferEthscription(address,bytes32)");
    let esip2_topic0 =
        keccak256(b"ethscriptions_protocol_TransferEthscriptionForPreviousOwner(address,address,bytes32)");

    let create_selector =
        selector("createEthscription((bytes32,bytes32,address,bytes,string,bool,(string,string,bytes)))");
    let transfer_selector = selector("transferEthscription(address,bytes32)");
    let transfer_many_selector = selector("transferEthscriptions(address,bytes32[])");
    let transfer_prev_owner_selector = selector("transferEthscriptionForPreviousOwner(address,bytes32,address)");

    let mut out = Vec::new();

    // `logIndex` in JSON-RPC is a global index across all logs in a block.
    // `alloy_consensus::Receipt` logs do not retain the global index, so we reconstruct it.
    let mut global_log_index: u64 = 0;

    for (tx_index, (tx, receipt)) in txs.iter().zip(receipts).enumerate() {
        // Failed L1 txs do not produce deposits.
        if receipt.status != Eip658Value::Eip658(true) {
            global_log_index = global_log_index.saturating_add(receipt.logs.len() as u64);
            continue;
        }

        let tx_hash = *match tx {
            TxEnvelope::Legacy(inner) => inner.hash(),
            TxEnvelope::Eip2930(inner) => inner.hash(),
            TxEnvelope::Eip1559(inner) => inner.hash(),
            TxEnvelope::Eip4844(inner) => inner.hash(),
            TxEnvelope::Eip7702(inner) => inner.hash(),
        };

        let (maybe_to, input): (Option<Address>, &Bytes) = match tx {
            TxEnvelope::Legacy(inner) => (Option::<Address>::from(inner.tx().to), &inner.tx().input),
            TxEnvelope::Eip2930(inner) => (Option::<Address>::from(inner.tx().to), &inner.tx().input),
            TxEnvelope::Eip1559(inner) => (Option::<Address>::from(inner.tx().to), &inner.tx().input),
            TxEnvelope::Eip4844(inner) => (Option::<Address>::from(inner.tx().to()), inner.tx().input()),
            TxEnvelope::Eip7702(inner) => (Some(inner.tx().to), &inner.tx().input),
        };

        // ---------------------------
        // 1) Calldata-derived ops
        // ---------------------------
        if let Some(to_addr) = maybe_to {
            // 1a) Creation via Data URI calldata
            if let Some(content_uri) = calldata_to_utf8_string(input.as_ref(), true) {
                if let Ok(data_uri) = DataUri::parse(&content_uri) {
                    let raw_content = data_uri.decoded_data()?;
                    let mimetype = truncate_chars(&data_uri.mimetype, 1000);
                    let esip6 = data_uri.esip6;

                    let from = tx.recover_signer().unwrap_or_default();
                    let protocol_params =
                        derive_protocol_params_for_create(&data_uri, &raw_content, tx_hash, from)?;

                    let calldata = build_create_calldata(
                        create_selector,
                        tx_hash,
                        sha256_bytes32(content_uri.as_bytes()),
                        to_addr,
                        raw_content,
                        mimetype,
                        esip6,
                        protocol_params,
                    )?;

                    let source_hash = compute_ethscriptions_source_hash(
                        l1_block_hash,
                        SourceType::Input,
                        create_selector,
                        tx_index as u64,
                    );

                    out.push(encode_deposit_tx(source_hash, from, calldata));
                }
            }

            // 1b) Transfers via 32-byte calldata (ESIP-5 allows batching)
            //
            // Note: Transfer calldata is raw bytes (bytes32 IDs), not guaranteed to be UTF-8.
            // Do not gate this on `calldata_to_utf8_string`.
            if is_transfer_calldata(input.as_ref(), true) {
                let ids = parse_bytes32_chunks(input.as_ref())?;
                if !ids.is_empty() {
                    let (selector_used, calldata) = if ids.len() == 1 {
                        (transfer_selector, build_transfer_calldata(transfer_selector, to_addr, ids[0], None)?)
                    } else {
                        (
                            transfer_many_selector,
                            build_transfer_many_calldata(transfer_many_selector, to_addr, ids)?,
                        )
                    };

                    let source_hash = compute_ethscriptions_source_hash(
                        l1_block_hash,
                        SourceType::Input,
                        selector_used,
                        tx_index as u64,
                    );

                    let from = tx.recover_signer().unwrap_or_default();
                    out.push(encode_deposit_tx(source_hash, from, calldata));
                }
            }
        }

        // ---------------------------
        // 2) Event-derived ops
        // ---------------------------
        for log in &receipt.logs {
            let topic0 = log.data.topics().first().copied().unwrap_or_default();

            if topic0 == create_topic0 {
                // ESIP-3: CreateEthscription(address indexed initialOwner, string contentUri)
                if log.data.topics().len() == 2 {
                    let initial_owner = topic_to_address(log.data.topics()[1]);
                    let content_uri = decode_abi_string(log.data.data.as_ref())
                        .and_then(|s| clean_utf8_bytes(s.as_bytes()));

                    if let Some(content_uri) = content_uri {
                        if let Ok(data_uri) = DataUri::parse(&content_uri) {
                            let raw_content = data_uri.decoded_data()?;
                            let mimetype = truncate_chars(&data_uri.mimetype, 1000);
                            let esip6 = data_uri.esip6;

                            let tx_sender = tx.recover_signer().unwrap_or_default();
                            let protocol_params = derive_protocol_params_for_create(
                                &data_uri,
                                &raw_content,
                                tx_hash,
                                tx_sender,
                            )?;

                            let calldata = build_create_calldata(
                                create_selector,
                                tx_hash,
                                sha256_bytes32(content_uri.as_bytes()),
                                initial_owner,
                                raw_content,
                                mimetype,
                                esip6,
                                protocol_params,
                            )?;

                            let source_hash = compute_ethscriptions_source_hash(
                                l1_block_hash,
                                SourceType::Event,
                                create_selector,
                                global_log_index,
                            );

                            out.push(encode_deposit_tx(source_hash, log.address, calldata));
                        }
                    }
                }
            } else if topic0 == esip1_topic0 {
                // ESIP-1: TransferEthscription(address indexed to, bytes32 indexed ethscriptionId)
                if log.data.topics().len() == 3 {
                    let to = topic_to_address(log.data.topics()[1]);
                    let id = log.data.topics()[2];
                    let calldata = build_transfer_calldata(transfer_selector, to, id, None)?;

                    let source_hash = compute_ethscriptions_source_hash(
                        l1_block_hash,
                        SourceType::Event,
                        transfer_selector,
                        global_log_index,
                    );

                    out.push(encode_deposit_tx(source_hash, log.address, calldata));
                }
            } else if topic0 == esip2_topic0 {
                // ESIP-2: TransferEthscriptionForPreviousOwner(address indexed previousOwner, address indexed to, bytes32 indexed ethscriptionId)
                if log.data.topics().len() == 4 {
                    let prev_owner = topic_to_address(log.data.topics()[1]);
                    let to = topic_to_address(log.data.topics()[2]);
                    let id = log.data.topics()[3];
                    let calldata =
                        build_transfer_calldata(transfer_prev_owner_selector, to, id, Some(prev_owner))?;

                    let source_hash = compute_ethscriptions_source_hash(
                        l1_block_hash,
                        SourceType::Event,
                        transfer_prev_owner_selector,
                        global_log_index,
                    );

                    out.push(encode_deposit_tx(source_hash, log.address, calldata));
                }
            }

            global_log_index = global_log_index.saturating_add(1);
        }
    }

    Ok(out)
}

fn encode_deposit_tx(source_hash: B256, from: Address, input: Bytes) -> Bytes {
    let dep = TxDeposit {
        source_hash,
        from,
        to: TxKind::Call(ETHSCRIPTIONS_ADDRESS),
        mint: None,
        value: U256::ZERO,
        gas_limit: ETHSCRIPTIONS_DEPOSIT_GAS_LIMIT,
        is_system_transaction: false,
        input,
        ..Default::default()
    };
    use alloy_eips::eip2718::Encodable2718;
    dep.encoded_2718().into()
}

#[derive(Clone, Copy, Debug)]
enum SourceType {
    Input,
    Event,
}

impl SourceType {
    fn tag_bytes(self) -> &'static [u8] {
        match self {
            Self::Input => b"input",
            Self::Event => b"event",
        }
    }
}

fn compute_ethscriptions_source_hash(
    l1_block_hash: B256,
    source_type: SourceType,
    selector: [u8; 4],
    source_index: u64,
) -> B256 {
    let source_tag_hash = keccak256(source_type.tag_bytes());

    let mut payload = Vec::with_capacity(32 + 32 + 4 + 32);
    payload.extend_from_slice(l1_block_hash.as_ref());
    payload.extend_from_slice(source_tag_hash.as_ref());
    payload.extend_from_slice(&selector);
    payload.extend_from_slice(&zpad_u64_32(source_index));

    let inner = keccak256(payload);

    let mut outer = Vec::with_capacity(64);
    outer.extend_from_slice(&[0u8; 32]); // domain 0
    outer.extend_from_slice(inner.as_ref());
    keccak256(outer)
}

fn zpad_u64_32(value: u64) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[24..32].copy_from_slice(&value.to_be_bytes());
    out
}

fn selector(signature: &str) -> [u8; 4] {
    let h = keccak256(signature.as_bytes());
    let mut out = [0u8; 4];
    out.copy_from_slice(&h.as_slice()[0..4]);
    out
}

fn sha256_bytes32(data: &[u8]) -> B256 {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(data);
    B256::from_slice(digest.as_slice())
}

fn topic_to_address(topic: B256) -> Address {
    // Indexed `address` values are right-aligned (last 20 bytes) in the 32-byte topic.
    Address::from_slice(&topic.as_slice()[12..32])
}

fn decode_abi_string(data: &[u8]) -> Option<String> {
    use alloy_sol_types::{SolType, sol};
    <sol!(string)>::abi_decode(data).ok()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn is_transfer_calldata(input: &[u8], esip5: bool) -> bool {
    if esip5 {
        !input.is_empty() && input.len() % 32 == 0
    } else {
        input.len() == 32
    }
}

fn parse_bytes32_chunks(input: &[u8]) -> Result<Vec<B256>, PipelineEncodingError> {
    if input.len() % 32 != 0 {
        return Err(PipelineEncodingError::Custom("invalid bytes32 chunk length".into()));
    }
    let mut out = Vec::with_capacity(input.len() / 32);
    for chunk in input.chunks_exact(32) {
        out.push(B256::from_slice(chunk));
    }
    Ok(out)
}

fn build_create_calldata(
    selector_bytes: [u8; 4],
    ethscription_id: B256,
    content_uri_hash: B256,
    initial_owner: Address,
    raw_content: Vec<u8>,
    mimetype: String,
    esip6: bool,
    protocol_params: (String, String, Bytes),
) -> Result<Bytes, PipelineEncodingError> {
    use alloy_sol_types::{SolType, sol};

    type CreateTuple = sol!(
        (bytes32,bytes32,address,bytes,string,bool,(string,string,bytes))
    );

    let encoded = CreateTuple::abi_encode(&(
        ethscription_id,
        content_uri_hash,
        initial_owner,
        Bytes::from(raw_content),
        mimetype,
        esip6,
        protocol_params,
    ));

    let mut out = Vec::with_capacity(4 + encoded.len());
    out.extend_from_slice(&selector_bytes);
    out.extend_from_slice(&encoded);
    Ok(out.into())
}

fn build_transfer_calldata(
    selector_bytes: [u8; 4],
    to: Address,
    id: B256,
    enforced_previous_owner: Option<Address>,
) -> Result<Bytes, PipelineEncodingError> {
    use alloy_sol_types::{SolType, sol};

    let encoded = if let Some(prev) = enforced_previous_owner {
        type Args = sol!((address,bytes32,address));
        Args::abi_encode_params(&(to, id, prev))
    } else {
        type Args = sol!((address,bytes32));
        Args::abi_encode_params(&(to, id))
    };

    let mut out = Vec::with_capacity(4 + encoded.len());
    out.extend_from_slice(&selector_bytes);
    out.extend_from_slice(&encoded);
    Ok(out.into())
}

fn build_transfer_many_calldata(
    selector_bytes: [u8; 4],
    to: Address,
    ids: Vec<B256>,
) -> Result<Bytes, PipelineEncodingError> {
    use alloy_sol_types::{SolType, sol};

    type Args = sol!((address,bytes32[]));
    let encoded = Args::abi_encode_params(&(to, ids));

    let mut out = Vec::with_capacity(4 + encoded.len());
    out.extend_from_slice(&selector_bytes);
    out.extend_from_slice(&encoded);
    Ok(out.into())
}

// -----------------------------
// Calldata → UTF-8 decoding
// -----------------------------

fn calldata_to_utf8_string(input: &[u8], support_gzip: bool) -> Option<String> {
    let bytes = if support_gzip && input.len() >= 2 && input[0] == 0x1f && input[1] == 0x8b {
        // Mirror `HexDataProcessor.decompress_with_ratio_limit(binary_data, 10)`.
        gzip_decompress_with_ratio_limit(input, 10).ok()?
    } else {
        input.to_vec()
    };

    clean_utf8_bytes(&bytes)
}

fn clean_utf8_bytes(bytes: &[u8]) -> Option<String> {
    // Ruby:
    // - force UTF-8
    // - replace invalid/undef with U+FFFD
    // - delete nulls
    let s = String::from_utf8_lossy(bytes).to_string();
    Some(s.replace('\u{0}', ""))
}

// -----------------------------
// Gzip decompression
// -----------------------------

const GZIP_CRC32: Crc<u32> = Crc::<u32>::new(&CRC_32_ISO_HDLC);

fn gzip_decompress_with_ratio_limit(data: &[u8], max_ratio: usize) -> Result<Vec<u8>, PipelineEncodingError> {
    let original_size = data.len().max(1);
    let max_size = original_size.saturating_mul(max_ratio);

    let parts = gzip_parse_single_member(data).ok_or_else(|| {
        PipelineEncodingError::Custom("invalid gzip header".into())
    })?;

    let decompressed = inflate::decompress_to_vec_with_limit(parts.deflate, max_size)
        .map_err(|_| PipelineEncodingError::Custom("gzip decompress failed".into()))?;

    // Mirror Ruby's `Zlib::GzipReader` behavior, which verifies the trailer CRC32/ISIZE.
    // If these do not match, Ruby would raise (CRCError / LengthError) and the indexer would
    // treat the calldata as invalid (no create deposit).
    let actual_crc32 = GZIP_CRC32.checksum(&decompressed);
    if actual_crc32 != parts.crc32 {
        return Err(PipelineEncodingError::Custom("gzip crc32 mismatch".into()));
    }

    let actual_isize = (decompressed.len() as u64) & 0xffff_ffff;
    if actual_isize as u32 != parts.isize {
        return Err(PipelineEncodingError::Custom("gzip isize mismatch".into()));
    }

    Ok(decompressed)
}

struct GzipMember<'a> {
    deflate: &'a [u8],
    crc32: u32,
    isize: u32,
}

fn gzip_parse_single_member(data: &[u8]) -> Option<GzipMember<'_>> {
    if data.len() < 18 {
        return None;
    }
    if data[0] != 0x1f || data[1] != 0x8b {
        return None;
    }
    if data[2] != 0x08 {
        return None; // only DEFLATE
    }
    let flg = data[3];
    let mut idx = 10usize; // base header

    // FEXTRA
    if flg & 0x04 != 0 {
        if idx + 2 > data.len() {
            return None;
        }
        let xlen = u16::from_le_bytes([data[idx], data[idx + 1]]) as usize;
        idx = idx.checked_add(2 + xlen)?;
    }
    // FNAME (null-terminated)
    if flg & 0x08 != 0 {
        while idx < data.len() && data[idx] != 0 {
            idx += 1;
        }
        idx += 1;
    }
    // FCOMMENT (null-terminated)
    if flg & 0x10 != 0 {
        while idx < data.len() && data[idx] != 0 {
            idx += 1;
        }
        idx += 1;
    }
    // FHCRC
    if flg & 0x02 != 0 {
        idx = idx.checked_add(2)?;
    }

    if idx >= data.len() {
        return None;
    }

    // Trailer (CRC32 + ISIZE).
    let trailer = data.len().checked_sub(8)?;
    if trailer <= idx {
        return None;
    }
    let crc32 = u32::from_le_bytes([data[trailer], data[trailer + 1], data[trailer + 2], data[trailer + 3]]);
    let isize =
        u32::from_le_bytes([data[trailer + 4], data[trailer + 5], data[trailer + 6], data[trailer + 7]]);
    Some(GzipMember { deflate: &data[idx..trailer], crc32, isize })
}

// -----------------------------
// Data URI parsing
// -----------------------------

#[derive(Clone, Debug)]
pub(crate) struct DataUri {
    mimetype: String,
    data: String,
    pub(crate) parameters: Vec<String>,
    header_contains_base64: bool,
    esip6: bool,
}

impl DataUri {
    fn parse(uri: &str) -> Result<Self, PipelineEncodingError> {
        if uri.starts_with("data:,") {
            return Ok(Self {
                mimetype: "text/plain".into(),
                data: uri.splitn(2, ',').nth(1).unwrap_or_default().to_string(),
                parameters: Vec::new(),
                header_contains_base64: false,
                esip6: false,
            });
        }

        if !uri.starts_with("data:") {
            return Err(PipelineEncodingError::Custom("invalid data URI".into()));
        }

        let comma = uri.find(',').ok_or_else(|| PipelineEncodingError::Custom("invalid data URI".into()))?;
        let header = &uri[..comma];
        let mut mediatype = &uri[5..comma]; // after "data:"

        let header_contains_base64 = header.to_ascii_lowercase().contains("base64");
        let extension_base64 = mediatype.ends_with(";base64");
        if extension_base64 {
            mediatype = &mediatype[..mediatype.len() - ";base64".len()];
        }

        let mut mimetype = "text/plain".to_string();
        let mut esip6 = false;
        let mut parameters = Vec::new();

        if !mediatype.is_empty() {
            let mut parts = mediatype.split(';');
            if let Some(first) = parts.next() {
                if first.contains('/') && !first.is_empty() {
                    mimetype = first.to_string();
                }
            }
            for seg in parts {
                if seg.is_empty() {
                    continue;
                }
                parameters.push(seg.to_string());
                if seg.eq_ignore_ascii_case("rule=esip6") {
                    esip6 = true;
                }
            }
        }

        let data = uri[comma + 1..].to_string();

        // Validate base64 if the URI explicitly claims to be base64 (exact ";base64" suffix).
        if extension_base64 && strict_base64_decode(&data).is_none() {
            return Err(PipelineEncodingError::Custom("malformed base64 content".into()));
        }

        Ok(Self { mimetype, data, parameters, header_contains_base64, esip6 })
    }

    fn decoded_data(&self) -> Result<Vec<u8>, PipelineEncodingError> {
        if self.header_contains_base64 {
            if let Some(decoded) = strict_base64_decode(&self.data) {
                return Ok(decoded);
            }
        }

        Ok(percent_decode_bytes(self.data.as_bytes()))
    }
}

fn strict_base64_decode(data: &str) -> Option<Vec<u8>> {
    BASE64_STANDARD.decode(data).ok()
}

fn percent_decode_bytes(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i] == b'%' && i + 2 < input.len() {
            if let (Some(h), Some(l)) = (from_hex_nibble(input[i + 1]), from_hex_nibble(input[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn from_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(10 + (b - b'a')),
        b'A'..=b'F' => Some(10 + (b - b'A')),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloy_consensus::{SignableTransaction, Signed, TxEip7702, TxLegacy};
    use alloy_eips::eip2718::Decodable2718;
    use alloy_primitives::{Log, LogData, Signature};
    use op_alloy_consensus::OpTxEnvelope;

    fn legacy_tx(to: TxKind, input: Bytes) -> TxEnvelope {
        let sig = Signature::test_signature();
        TxEnvelope::Legacy(Signed::new_unchecked(
            TxLegacy { to, input, ..Default::default() },
            sig,
            Default::default(),
        ))
    }

    fn eip7702_tx(to: Address, input: Bytes) -> TxEnvelope {
        let sig = Signature::test_signature();
        let tx = TxEip7702 { to, input, ..Default::default() };
        let signature_hash = tx.signature_hash();
        TxEnvelope::Eip7702(Signed::new_unchecked(tx, sig, signature_hash))
    }

    fn ok_receipt(logs: Vec<Log>) -> Receipt {
        Receipt { status: Eip658Value::Eip658(true), logs, ..Default::default() }
    }

    #[test]
    fn calldata_create_emits_deposit() {
        let to = address!("1111111111111111111111111111111111111111");
        let input = Bytes::from("data:text/plain;base64,SGVsbG8=".as_bytes().to_vec());
        let tx = legacy_tx(TxKind::Call(to), input);
        let receipt = ok_receipt(Vec::new());

        let l1_block_hash = B256::from([0x22u8; 32]);
        let deposits =
            derive_ethscriptions_deposits(&[tx], &[receipt], l1_block_hash, 0, true).unwrap();
        assert_eq!(deposits.len(), 1);

        let env = OpTxEnvelope::decode_2718(&mut deposits[0].as_ref()).unwrap();
        let OpTxEnvelope::Deposit(dep) = env else {
            panic!("expected deposit tx");
        };

        let create_selector =
            selector("createEthscription((bytes32,bytes32,address,bytes,string,bool,(string,string,bytes)))");
        assert_eq!(&dep.input.as_ref()[0..4], &create_selector);
        assert_eq!(dep.to, TxKind::Call(ETHSCRIPTIONS_ADDRESS));
        assert_eq!(dep.gas_limit, ETHSCRIPTIONS_DEPOSIT_GAS_LIMIT);
        assert!(!dep.is_system_transaction);

        let expected_source_hash =
            compute_ethscriptions_source_hash(l1_block_hash, SourceType::Input, create_selector, 0);
        assert_eq!(dep.source_hash, expected_source_hash);
    }

    #[test]
    fn calldata_transfer_single_id_emits_deposit() {
        let to = address!("1111111111111111111111111111111111111111");
        // Use bytes that are not valid UTF-8 to ensure we don't gate transfers on UTF-8 parsing.
        let id = B256::from([0xffu8; 32]);
        let tx = legacy_tx(TxKind::Call(to), Bytes::from(id.as_slice().to_vec()));
        let receipt = ok_receipt(Vec::new());

        let l1_block_hash = B256::from([0x44u8; 32]);
        let deposits =
            derive_ethscriptions_deposits(&[tx], &[receipt], l1_block_hash, 0, false).unwrap();
        assert_eq!(deposits.len(), 1);

        let env = OpTxEnvelope::decode_2718(&mut deposits[0].as_ref()).unwrap();
        let OpTxEnvelope::Deposit(dep) = env else {
            panic!("expected deposit tx");
        };

        let transfer_selector = selector("transferEthscription(address,bytes32)");
        assert_eq!(&dep.input.as_ref()[0..4], &transfer_selector);
        let expected_source_hash = compute_ethscriptions_source_hash(
            l1_block_hash,
            SourceType::Input,
            transfer_selector,
            0,
        );
        assert_eq!(dep.source_hash, expected_source_hash);
    }

    #[test]
    fn calldata_transfer_batch_uses_esip5_selector() {
        let to = address!("1111111111111111111111111111111111111111");
        let id1 = B256::from([0x01u8; 32]);
        let id2 = B256::from([0x02u8; 32]);
        let mut input = Vec::new();
        input.extend_from_slice(id1.as_slice());
        input.extend_from_slice(id2.as_slice());

        let tx = legacy_tx(TxKind::Call(to), Bytes::from(input));
        let receipt = ok_receipt(Vec::new());

        let l1_block_hash = B256::from([0x55u8; 32]);
        let deposits = derive_ethscriptions_deposits(
            &[tx],
            &[receipt],
            l1_block_hash,
            0,
            false,
        )
        .unwrap();
        assert_eq!(deposits.len(), 1);

        let env = OpTxEnvelope::decode_2718(&mut deposits[0].as_ref()).unwrap();
        let OpTxEnvelope::Deposit(dep) = env else {
            panic!("expected deposit tx");
        };

        let transfer_many_selector = selector("transferEthscriptions(address,bytes32[])");
        assert_eq!(&dep.input.as_ref()[0..4], &transfer_many_selector);
        let expected_source_hash = compute_ethscriptions_source_hash(
            l1_block_hash,
            SourceType::Input,
            transfer_many_selector,
            0,
        );
        assert_eq!(dep.source_hash, expected_source_hash);
    }

    #[test]
    fn calldata_transfer_eip7702_type4_is_supported() {
        let to = address!("1111111111111111111111111111111111111111");
        let id = B256::from([0x11u8; 32]);
        let tx = eip7702_tx(to, Bytes::from(id.as_slice().to_vec()));
        let receipt = ok_receipt(Vec::new());

        let l1_block_hash = B256::from([0x99u8; 32]);
        let deposits = derive_ethscriptions_deposits(&[tx], &[receipt], l1_block_hash, 0, false).unwrap();
        assert_eq!(deposits.len(), 1);

        let env = OpTxEnvelope::decode_2718(&mut deposits[0].as_ref()).unwrap();
        let OpTxEnvelope::Deposit(dep) = env else {
            panic!("expected deposit tx");
        };

        let transfer_selector = selector("transferEthscription(address,bytes32)");
        assert_eq!(&dep.input.as_ref()[0..4], &transfer_selector);
    }

    #[test]
    fn event_transfer_uses_global_log_index() {
        let tx0 = legacy_tx(TxKind::Create, Bytes::new());
        let tx1 = legacy_tx(TxKind::Create, Bytes::new());

        let transfer_topic0 =
            keccak256(b"ethscriptions_protocol_TransferEthscription(address,bytes32)");
        let to = address!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let id = B256::from([0x66u8; 32]);

        let unrelated = Log {
            address: address!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            data: LogData::new_unchecked(vec![B256::ZERO], Bytes::new()),
        };

        let transfer_log = Log {
            address: ETHSCRIPTIONS_ADDRESS,
            data: LogData::new_unchecked(vec![transfer_topic0, to.into_word(), id], Bytes::new()),
        };

        let receipts = [ok_receipt(vec![unrelated]), ok_receipt(vec![transfer_log])];

        let l1_block_hash = B256::from([0x77u8; 32]);
        let deposits = derive_ethscriptions_deposits(
            &[tx0, tx1],
            &receipts,
            l1_block_hash,
            0,
            true,
        )
        .unwrap();
        assert_eq!(deposits.len(), 1);

        let env = OpTxEnvelope::decode_2718(&mut deposits[0].as_ref()).unwrap();
        let OpTxEnvelope::Deposit(dep) = env else {
            panic!("expected deposit tx");
        };

        let transfer_selector = selector("transferEthscription(address,bytes32)");
        let expected_source_hash = compute_ethscriptions_source_hash(
            l1_block_hash,
            SourceType::Event,
            transfer_selector,
            1,
        );
        assert_eq!(dep.source_hash, expected_source_hash);
        assert_eq!(dep.from, ETHSCRIPTIONS_ADDRESS);
    }

    #[test]
    fn gzip_calldata_create_is_supported_when_esip7() {
        use miniz_oxide::deflate;

        let to = address!("1111111111111111111111111111111111111111");
        let payload = b"data:,hello";
        let deflated = deflate::compress_to_vec(payload, 6);

        let mut gzip = Vec::new();
        gzip.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00]); // ID1, ID2, CM, FLG
        gzip.extend_from_slice(&[0, 0, 0, 0]); // MTIME
        gzip.push(0); // XFL
        gzip.push(255); // OS
        gzip.extend_from_slice(&deflated);
        gzip.extend_from_slice(&GZIP_CRC32.checksum(payload).to_le_bytes());
        gzip.extend_from_slice(&(payload.len() as u32).to_le_bytes());

        let tx = legacy_tx(TxKind::Call(to), Bytes::from(gzip));
        let receipt = ok_receipt(Vec::new());

        let deposits = derive_ethscriptions_deposits(
            &[tx],
            &[receipt],
            B256::from([0x88u8; 32]),
            0,
            false,
        )
        .unwrap();
        assert_eq!(deposits.len(), 1);

        let env = OpTxEnvelope::decode_2718(&mut deposits[0].as_ref()).unwrap();
        let OpTxEnvelope::Deposit(dep) = env else {
            panic!("expected deposit tx");
        };

        let create_selector =
            selector("createEthscription((bytes32,bytes32,address,bytes,string,bool,(string,string,bytes)))");
        assert_eq!(&dep.input.as_ref()[0..4], &create_selector);
    }

    #[test]
    fn gzip_trailer_is_validated() {
        use miniz_oxide::deflate;

        let payload = b"data:,hello";
        let deflated = deflate::compress_to_vec(payload, 6);

        let mut gzip = Vec::new();
        gzip.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00]); // ID1, ID2, CM, FLG
        gzip.extend_from_slice(&[0, 0, 0, 0]); // MTIME
        gzip.push(0); // XFL
        gzip.push(255); // OS
        gzip.extend_from_slice(&deflated);

        // Intentionally write a bad trailer (CRC mismatch).
        gzip.extend_from_slice(&0u32.to_le_bytes());
        gzip.extend_from_slice(&(payload.len() as u32).to_le_bytes());

        assert!(gzip_decompress_with_ratio_limit(&gzip, 10).is_err());
    }

    #[test]
    fn protocol_erc20_deploy_encodes() {
        use alloy_sol_types::{SolType, sol};

        let content_uri =
            "data:application/json,{\"p\":\"erc-20\",\"op\":\"deploy\",\"tick\":\"abc\",\"max\":\"100\",\"lim\":\"10\"}";
        let data_uri = DataUri::parse(content_uri).unwrap();
        let decoded = data_uri.decoded_data().unwrap();

        let (protocol, operation, encoded) = derive_protocol_params_for_create(
            &data_uri,
            &decoded,
            B256::from([0x11u8; 32]),
            Address::from([0x22u8; 20]),
        )
        .unwrap();

        assert_eq!(protocol, "erc-20-fixed-denomination");
        assert_eq!(operation, "deploy");

        type Args = sol!((string,uint256,uint256));
        let expected = Args::abi_encode(&(String::from("abc"), U256::from(100), U256::from(10)));
        assert_eq!(encoded, Bytes::from(expected));
    }

    #[test]
    fn protocol_erc20_mint_encodes() {
        use alloy_sol_types::{SolType, sol};

        let content_uri =
            "data:application/json,{\"p\":\"erc-20-fixed-denomination\",\"op\":\"mint\",\"tick\":\"xyz\",\"id\":\"7\",\"amt\":\"1\"}";
        let data_uri = DataUri::parse(content_uri).unwrap();
        let decoded = data_uri.decoded_data().unwrap();

        let (protocol, operation, encoded) = derive_protocol_params_for_create(
            &data_uri,
            &decoded,
            B256::from([0x11u8; 32]),
            Address::from([0x22u8; 20]),
        )
        .unwrap();

        assert_eq!(protocol, "erc-20-fixed-denomination");
        assert_eq!(operation, "mint");

        type Args = sol!((string,uint256,uint256));
        let expected = Args::abi_encode(&(String::from("xyz"), U256::from(7), U256::from(1)));
        assert_eq!(encoded, Bytes::from(expected));
    }

    #[test]
    fn protocol_collections_create_collection_encodes() {
        use alloy_sol_types::{SolType, sol};

        let content_uri = "data:application/json,{\"p\":\"erc-721-ethscriptions-collection\",\"op\":\"create_collection\",\"name\":\"n\",\"symbol\":\"s\",\"max_supply\":\"1\",\"description\":\"d\",\"logo_image_uri\":\"l\",\"banner_image_uri\":\"b\",\"background_color\":\"c\",\"website_link\":\"w\",\"twitter_link\":\"t\",\"discord_link\":\"x\",\"merkle_root\":\"0x0000000000000000000000000000000000000000000000000000000000000000\",\"initial_owner\":\"0x0000000000000000000000000000000000000000\"}";

        let data_uri = DataUri::parse(content_uri).unwrap();
        let decoded = data_uri.decoded_data().unwrap();

        let (protocol, operation, encoded) = derive_protocol_params_for_create(
            &data_uri,
            &decoded,
            B256::from([0x11u8; 32]),
            Address::from([0x22u8; 20]),
        )
        .unwrap();

        assert_eq!(protocol, "erc-721-ethscriptions-collection");
        assert_eq!(operation, "create_collection");

        type Args = sol!((string,string,uint256,string,string,string,string,string,string,string,bytes32,address));
        let expected = Args::abi_encode(&(
            String::from("n"),
            String::from("s"),
            U256::from(1),
            String::from("d"),
            String::from("l"),
            String::from("b"),
            String::from("c"),
            String::from("w"),
            String::from("t"),
            String::from("x"),
            B256::ZERO,
            Address::ZERO,
        ));
        assert_eq!(encoded, Bytes::from(expected));
    }

    #[test]
    fn protocol_collections_create_collection_requires_key_order() {
        let content_uri = "data:application/json,{\"p\":\"erc-721-ethscriptions-collection\",\"op\":\"create_collection\",\"symbol\":\"s\",\"name\":\"n\",\"max_supply\":\"1\",\"description\":\"d\",\"logo_image_uri\":\"l\",\"banner_image_uri\":\"b\",\"background_color\":\"c\",\"website_link\":\"w\",\"twitter_link\":\"t\",\"discord_link\":\"x\",\"merkle_root\":\"0x0000000000000000000000000000000000000000000000000000000000000000\",\"initial_owner\":\"0x0000000000000000000000000000000000000000\"}";

        let data_uri = DataUri::parse(content_uri).unwrap();
        let decoded = data_uri.decoded_data().unwrap();

        let (protocol, operation, encoded) = derive_protocol_params_for_create(
            &data_uri,
            &decoded,
            B256::from([0x11u8; 32]),
            Address::from([0x22u8; 20]),
        )
        .unwrap();

        assert!(protocol.is_empty());
        assert!(operation.is_empty());
        assert!(encoded.is_empty());
    }

    #[test]
    fn protocol_collections_create_and_add_self_injects_content_hash() {
        use alloy_sol_types::{SolType, sol};

        let content_uri = "data:application/json,{\"p\":\"erc-721-ethscriptions-collection\",\"op\":\"create_collection_and_add_self\",\"metadata\":{\"name\":\"n\",\"symbol\":\"s\",\"max_supply\":\"1\",\"description\":\"d\",\"logo_image_uri\":\"l\",\"banner_image_uri\":\"b\",\"background_color\":\"c\",\"website_link\":\"w\",\"twitter_link\":\"t\",\"discord_link\":\"x\",\"merkle_root\":\"0x0000000000000000000000000000000000000000000000000000000000000000\",\"initial_owner\":\"0x0000000000000000000000000000000000000000\"},\"item\":{\"item_index\":\"0\",\"name\":\"i\",\"background_color\":\"c\",\"description\":\"d\",\"attributes\":[],\"merkle_proof\":[]}}";

        let data_uri = DataUri::parse(content_uri).unwrap();
        let decoded = data_uri.decoded_data().unwrap();

        let (protocol, operation, encoded) = derive_protocol_params_for_create(
            &data_uri,
            &decoded,
            B256::from([0x11u8; 32]),
            Address::from([0x22u8; 20]),
        )
        .unwrap();

        assert_eq!(protocol, "erc-721-ethscriptions-collection");
        assert_eq!(operation, "create_collection_and_add_self");

        let content_hash = keccak256(decoded.as_slice());

        type Args = sol!(
            ((string,string,uint256,string,string,string,string,string,string,string,bytes32,address),(bytes32,uint256,string,string,string,(string,string)[],bytes32[]))
        );
        let meta_tuple = (
            String::from("n"),
            String::from("s"),
            U256::from(1),
            String::from("d"),
            String::from("l"),
            String::from("b"),
            String::from("c"),
            String::from("w"),
            String::from("t"),
            String::from("x"),
            B256::ZERO,
            Address::ZERO,
        );
        let item_tuple = (
            content_hash,
            U256::from(0),
            String::from("i"),
            String::from("c"),
            String::from("d"),
            Vec::<(String, String)>::new(),
            Vec::<B256>::new(),
        );
        let expected = Args::abi_encode(&(meta_tuple, item_tuple));
        assert_eq!(encoded, Bytes::from(expected));
    }

    #[test]
    fn header_protocol_parameters_are_supported_for_collections() {
        use alloy_sol_types::{SolType, sol};
        use base64::Engine as _;

        let d_json = "{\"collection_id\":\"0x1111111111111111111111111111111111111111111111111111111111111111\",\"new_owner\":\"0x2222222222222222222222222222222222222222\"}";
        let d_b64 = BASE64_STANDARD.encode(d_json.as_bytes());
        let mut content_uri =
            String::from("data:text/plain;p=erc-721-ethscriptions-collection;op=transfer_ownership;d=");
        content_uri.push_str(&d_b64);
        content_uri.push_str(",hello");

        let data_uri = DataUri::parse(&content_uri).unwrap();
        let decoded = data_uri.decoded_data().unwrap();

        let (protocol, operation, encoded) = derive_protocol_params_for_create(
            &data_uri,
            &decoded,
            B256::from([0x11u8; 32]),
            Address::from([0x22u8; 20]),
        )
        .unwrap();

        assert_eq!(protocol, "erc-721-ethscriptions-collection");
        assert_eq!(operation, "transfer_ownership");

        type Args = sol!((bytes32,address));
        let expected = Args::abi_encode(&(B256::from([0x11u8; 32]), Address::from([0x22u8; 20])));
        assert_eq!(encoded, Bytes::from(expected));
    }

    #[test]
    fn header_protocol_key_order_is_not_enforced() {
        use alloy_sol_types::{SolType, sol};
        use base64::Engine as _;

        let d_json = "{\"new_owner\":\"0x2222222222222222222222222222222222222222\",\"collection_id\":\"0x1111111111111111111111111111111111111111111111111111111111111111\"}";
        let d_b64 = BASE64_STANDARD.encode(d_json.as_bytes());
        let mut content_uri =
            String::from("data:text/plain;p=erc-721-ethscriptions-collection;op=transfer_ownership;d=");
        content_uri.push_str(&d_b64);
        content_uri.push_str(",hello");

        let data_uri = DataUri::parse(&content_uri).unwrap();
        let decoded = data_uri.decoded_data().unwrap();

        let (protocol, operation, encoded) = derive_protocol_params_for_create(
            &data_uri,
            &decoded,
            B256::from([0x11u8; 32]),
            Address::from([0x22u8; 20]),
        )
        .unwrap();

        assert_eq!(protocol, "erc-721-ethscriptions-collection");
        assert_eq!(operation, "transfer_ownership");

        type Args = sol!((bytes32,address));
        let expected = Args::abi_encode(&(B256::from([0x11u8; 32]), Address::from([0x22u8; 20])));
        assert_eq!(encoded, Bytes::from(expected));
    }
}
