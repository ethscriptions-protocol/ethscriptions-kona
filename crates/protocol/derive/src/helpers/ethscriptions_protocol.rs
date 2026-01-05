use alloc::{
    string::{String, ToString},
    vec::Vec,
};

use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use base64::{engine::general_purpose::STANDARD as BASE64_STANDARD, Engine as _};
use serde_json::Value;

use crate::{errors::PipelineEncodingError, helpers::ethscriptions_deposits::DataUri};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProtocolSource {
    Json,
    Header,
}

#[derive(Clone, Debug)]
struct ParsedProtocol {
    protocol: String,
    operation: String,
    params: Value,
    source: ProtocolSource,
}

pub(crate) fn derive_protocol_params_for_create(
    data_uri: &DataUri,
    decoded_content: &[u8],
    ethscription_id: B256,
    tx_sender: Address,
) -> Result<(String, String, Bytes), PipelineEncodingError> {
    let json_protocol = parse_json_protocol(decoded_content);
    let header_protocol = parse_header_protocol(&data_uri.parameters);

    if json_protocol.is_some() && header_protocol.is_some() {
        return Ok(empty_protocol_params());
    }

    let Some(parsed) = json_protocol.or(header_protocol) else {
        // Import fallback for collections is not implemented yet in Kona; match the
        // default (no protocol) behavior until we embed the canonical dataset.
        return Ok(empty_protocol_params());
    };

    match parsed.protocol.as_str() {
        "erc-20" | "erc-20-fixed-denomination" => {
            let decoded_str = core::str::from_utf8(decoded_content).unwrap_or("");
            Ok(encode_erc20_fixed_denom(decoded_str, parsed.source).unwrap_or_else(empty_protocol_params))
        }
        "erc-721-ethscriptions-collection" => Ok(
            encode_erc721_collections(&parsed, decoded_content, ethscription_id, tx_sender)
                .unwrap_or_else(empty_protocol_params),
        ),
        _ => Ok(empty_protocol_params()),
    }
}

fn empty_protocol_params() -> (String, String, Bytes) {
    (String::new(), String::new(), Bytes::new())
}

fn parse_json_protocol(decoded_content: &[u8]) -> Option<ParsedProtocol> {
    let decoded_str = core::str::from_utf8(decoded_content).ok()?;
    if !decoded_str.trim_start().starts_with('{') {
        return None;
    }

    let value: Value = serde_json::from_str(decoded_str).ok()?;
    let Value::Object(obj) = &value else {
        return None;
    };

    let protocol = obj
        .get("p")
        .or_else(|| obj.get("protocol"))
        .and_then(Value::as_str)?
        .to_string();
    let operation = obj
        .get("op")
        .or_else(|| obj.get("operation"))
        .or_else(|| obj.get("type"))
        .and_then(Value::as_str)?
        .to_string();

    Some(ParsedProtocol {
        protocol,
        operation,
        params: value,
        source: ProtocolSource::Json,
    })
}

fn parse_header_protocol(parameters: &[String]) -> Option<ParsedProtocol> {
    let mut map: alloc::collections::BTreeMap<String, Vec<String>> = alloc::collections::BTreeMap::new();

    for seg in parameters {
        if seg.is_empty() {
            continue;
        }
        if let Some(eq) = seg.find('=') {
            let key = seg[..eq].trim().to_ascii_lowercase();
            let val = seg[eq + 1..].trim().to_string();
            map.entry(key).or_default().push(val);
        }
    }

    let p_values = map.get("p")?;
    let op_values = map.get("op")?;
    if p_values.len() != 1 || op_values.len() != 1 {
        return None;
    }

    let protocol = p_values[0].clone();
    let operation = op_values[0].clone();

    if !valid_identifier(&protocol) || !valid_identifier(&operation) {
        return None;
    }

    let mut d_values: Vec<String> = Vec::new();
    if let Some(v) = map.get("d") {
        d_values.extend(v.iter().cloned());
    }
    if let Some(v) = map.get("data") {
        d_values.extend(v.iter().cloned());
    }
    if d_values.len() > 1 {
        return None;
    }

    let params = if d_values.len() == 1 {
        let raw = BASE64_STANDARD.decode(&d_values[0]).ok()?;
        let raw_str = core::str::from_utf8(&raw).ok()?;
        let parsed: Value = serde_json::from_str(raw_str).ok()?;
        match parsed {
            Value::Object(_) => parsed,
            _ => Value::Object(Default::default()),
        }
    } else {
        Value::Object(Default::default())
    };

    Some(ParsedProtocol {
        protocol,
        operation,
        params,
        source: ProtocolSource::Header,
    })
}

fn valid_identifier(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 50 {
        return false;
    }
    bytes.iter().all(|b| match b {
        b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' => true,
        _ => false,
    })
}

fn encode_erc20_fixed_denom(decoded_content: &str, source: ProtocolSource) -> Option<(String, String, Bytes)> {
    if source != ProtocolSource::Json {
        return None;
    }

    let mut rest = decoded_content;
    rest = consume_prefix(rest, "{\"p\":\"")?;
    let (protocol, r) = parse_until_quote(rest)?;
    if protocol != "erc-20" && protocol != "erc-20-fixed-denomination" {
        return None;
    }
    rest = consume_prefix(r, ",\"op\":\"")?;
    let (op, r) = parse_until_quote(rest)?;
    rest = r;

    match op {
        "deploy" => {
            rest = consume_prefix(rest, ",\"tick\":\"")?;
            let (tick, r) = parse_until_quote(rest)?;
            if !valid_tick(tick) {
                return None;
            }
            rest = consume_prefix(r, ",\"max\":\"")?;
            let (max_s, r) = parse_until_quote(rest)?;
            if !valid_uint_string(max_s) {
                return None;
            }
            rest = consume_prefix(r, ",\"lim\":\"")?;
            let (lim_s, r) = parse_until_quote(rest)?;
            rest = r;
            rest = consume_prefix(rest, "}")?;
            if !valid_uint_string(lim_s) || !rest.is_empty() {
                return None;
            }

            let max: U256 = max_s.parse().ok()?;
            let lim: U256 = lim_s.parse().ok()?;

            use alloy_sol_types::{SolType, sol};
            type Args = sol!((string,uint256,uint256));
            let encoded = Args::abi_encode(&(tick.to_string(), max, lim));

            Some((
                "erc-20-fixed-denomination".to_string(),
                "deploy".to_string(),
                Bytes::from(encoded),
            ))
        }
        "mint" => {
            rest = consume_prefix(rest, ",\"tick\":\"")?;
            let (tick, r) = parse_until_quote(rest)?;
            if !valid_tick(tick) {
                return None;
            }
            rest = consume_prefix(r, ",\"id\":\"")?;
            let (id_s, r) = parse_until_quote(rest)?;
            if !valid_uint_string(id_s) {
                return None;
            }
            rest = consume_prefix(r, ",\"amt\":\"")?;
            let (amt_s, r) = parse_until_quote(rest)?;
            rest = r;
            rest = consume_prefix(rest, "}")?;
            if !valid_uint_string(amt_s) || !rest.is_empty() {
                return None;
            }

            let id: U256 = id_s.parse().ok()?;
            let amt: U256 = amt_s.parse().ok()?;

            use alloy_sol_types::{SolType, sol};
            type Args = sol!((string,uint256,uint256));
            let encoded = Args::abi_encode(&(tick.to_string(), id, amt));

            Some((
                "erc-20-fixed-denomination".to_string(),
                "mint".to_string(),
                Bytes::from(encoded),
            ))
        }
        _ => None,
    }
}

fn consume_prefix<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    input.strip_prefix(prefix)
}

fn parse_until_quote<'a>(input: &'a str) -> Option<(&'a str, &'a str)> {
    let end = input.find('"')?;
    let (val, rest) = input.split_at(end);
    Some((val, &rest[1..]))
}

fn valid_tick(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 28 {
        return false;
    }
    bytes.iter().all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9'))
}

fn valid_uint_string(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if bytes == b"0" {
        return true;
    }
    if bytes[0] == b'0' {
        return false;
    }
    bytes.iter().all(|b| matches!(b, b'0'..=b'9'))
}

fn encode_erc721_collections(
    parsed: &ParsedProtocol,
    decoded_content: &[u8],
    _ethscription_id: B256,
    _tx_sender: Address,
) -> Option<(String, String, Bytes)> {
    let op = parsed.operation.as_str();

    let schema_keys = collections_schema_keys(op)?;

    let obj = parsed.params.as_object()?;

    if parsed.source == ProtocolSource::Json {
        let expected = collections_expected_top_keys(schema_keys);
        let actual: Vec<&str> = obj.keys().map(String::as_str).collect();
        if actual != expected {
            return None;
        }
    } else {
        if obj.len() != schema_keys.len() {
            return None;
        }
        if !schema_keys.iter().all(|k| obj.contains_key(*k)) {
            return None;
        }
    }

    let content_hash = match op {
        "create_collection_and_add_self" | "create_and_add_self" | "add_self_to_collection" => {
            Some(keccak256(decoded_content))
        }
        _ => None,
    };

    let encoded = match op {
        "create_collection" => encode_collections_create_collection(obj, parsed.source),
        "create_collection_and_add_self" | "create_and_add_self" => {
            encode_collections_create_and_add(obj, parsed.source, content_hash?)
        }
        "add_self_to_collection" => encode_collections_add_self(obj, parsed.source, content_hash?),
        "transfer_ownership" => encode_collections_transfer_ownership(obj, parsed.source),
        "renounce_ownership" => encode_collections_renounce_ownership(obj, parsed.source),
        "remove_items" => encode_collections_remove_items(obj, parsed.source),
        "edit_collection" => encode_collections_edit_collection(obj, parsed.source),
        "edit_collection_item" => encode_collections_edit_collection_item(obj, parsed.source),
        "lock_collection" => encode_collections_lock_collection(obj, parsed.source),
        _ => None,
    }?;

    Some((
        "erc-721-ethscriptions-collection".to_string(),
        op.to_string(),
        encoded,
    ))
}

fn collections_schema_keys(operation: &str) -> Option<&'static [&'static str]> {
    Some(match operation {
        "create_collection" => &[
            "name",
            "symbol",
            "max_supply",
            "description",
            "logo_image_uri",
            "banner_image_uri",
            "background_color",
            "website_link",
            "twitter_link",
            "discord_link",
            "merkle_root",
            "initial_owner",
        ],
        "create_collection_and_add_self" | "create_and_add_self" => &["metadata", "item"],
        "add_self_to_collection" => &["collection_id", "item"],
        "transfer_ownership" => &["collection_id", "new_owner"],
        "renounce_ownership" => &["collection_id"],
        "remove_items" => &["collection_id", "ethscription_ids"],
        "edit_collection" => &[
            "collection_id",
            "description",
            "logo_image_uri",
            "banner_image_uri",
            "background_color",
            "website_link",
            "twitter_link",
            "discord_link",
            "merkle_root",
        ],
        "edit_collection_item" => &[
            "collection_id",
            "item_index",
            "name",
            "background_color",
            "description",
            "attributes",
        ],
        "lock_collection" => &["collection_id"],
        _ => return None,
    })
}

fn collections_expected_top_keys(schema_keys: &'static [&'static str]) -> Vec<&'static str> {
    let mut out = Vec::with_capacity(2 + schema_keys.len());
    out.push("p");
    out.push("op");
    out.extend_from_slice(schema_keys);
    out
}

fn encode_collections_create_collection(
    obj: &serde_json::Map<String, Value>,
    _source: ProtocolSource,
) -> Option<Bytes> {
    let get = |k: &str| obj.get(k);
    let (name, symbol, max_supply, description, logo, banner, bg, website, twitter, discord, merkle_root, initial_owner) =
        (
            validate_string(get("name")?)?,
            validate_string(get("symbol")?)?,
            validate_uint256(get("max_supply")?)?,
            validate_string(get("description")?)?,
            validate_string(get("logo_image_uri")?)?,
            validate_string(get("banner_image_uri")?)?,
            validate_string(get("background_color")?)?,
            validate_string(get("website_link")?)?,
            validate_string(get("twitter_link")?)?,
            validate_string(get("discord_link")?)?,
            validate_bytes32(get("merkle_root")?)?,
            validate_address(get("initial_owner")?, true)?,
        );

    use alloy_sol_types::{SolType, sol};
    type Args = sol!((string,string,uint256,string,string,string,string,string,string,string,bytes32,address));
    let encoded = Args::abi_encode(&(
        name,
        symbol,
        max_supply,
        description,
        logo,
        banner,
        bg,
        website,
        twitter,
        discord,
        merkle_root,
        initial_owner,
    ));
    Some(Bytes::from(encoded))
}

fn encode_collections_create_and_add(
    obj: &serde_json::Map<String, Value>,
    source: ProtocolSource,
    content_hash: B256,
) -> Option<Bytes> {
    let get = |k: &str| obj.get(k);
    let metadata_v = if source == ProtocolSource::Json {
        get("metadata")?
    } else {
        get("metadata")?
    };
    let item_v = if source == ProtocolSource::Json { get("item")? } else { get("item")? };

    let metadata = validate_collection_metadata(metadata_v)?;
    let item = validate_item(item_v, true)?;

    use alloy_sol_types::{SolType, sol};
    type Args = sol!(
        ((string,string,uint256,string,string,string,string,string,string,string,bytes32,address),(bytes32,uint256,string,string,string,(string,string)[],bytes32[]))
    );

    let meta_tuple = (
        metadata.name,
        metadata.symbol,
        metadata.max_supply,
        metadata.description,
        metadata.logo_image_uri,
        metadata.banner_image_uri,
        metadata.background_color,
        metadata.website_link,
        metadata.twitter_link,
        metadata.discord_link,
        metadata.merkle_root,
        metadata.initial_owner,
    );

    let item_tuple = (
        content_hash,
        item.item_index,
        item.name,
        item.background_color,
        item.description,
        item.attributes,
        item.merkle_proof,
    );

    let encoded = Args::abi_encode(&(meta_tuple, item_tuple));
    Some(Bytes::from(encoded))
}

fn encode_collections_add_self(
    obj: &serde_json::Map<String, Value>,
    _source: ProtocolSource,
    content_hash: B256,
) -> Option<Bytes> {
    let get = |k: &str| obj.get(k);
    let collection_id_v = get("collection_id")?;
    let item_v = get("item")?;

    let collection_id = validate_bytes32(collection_id_v)?;
    let item = validate_item(item_v, true)?;

    use alloy_sol_types::{SolType, sol};
    type Args = sol!((bytes32,(bytes32,uint256,string,string,string,(string,string)[],bytes32[])));

    let item_tuple = (
        content_hash,
        item.item_index,
        item.name,
        item.background_color,
        item.description,
        item.attributes,
        item.merkle_proof,
    );

    let encoded = Args::abi_encode(&(collection_id, item_tuple));
    Some(Bytes::from(encoded))
}

fn encode_collections_transfer_ownership(
    obj: &serde_json::Map<String, Value>,
    _source: ProtocolSource,
) -> Option<Bytes> {
    let collection_id = validate_bytes32(obj.get("collection_id")?)?;
    let new_owner = validate_address(obj.get("new_owner")?, false)?;

    use alloy_sol_types::{SolType, sol};
    type Args = sol!((bytes32,address));
    let encoded = Args::abi_encode(&(collection_id, new_owner));
    Some(Bytes::from(encoded))
}

fn encode_collections_renounce_ownership(
    obj: &serde_json::Map<String, Value>,
    _source: ProtocolSource,
) -> Option<Bytes> {
    let collection_id = validate_bytes32(obj.get("collection_id")?)?;

    use alloy_sol_types::{SolType, sol};
    type Args = sol!(bytes32);
    let encoded = Args::abi_encode(&collection_id);
    Some(Bytes::from(encoded))
}

fn encode_collections_remove_items(
    obj: &serde_json::Map<String, Value>,
    _source: ProtocolSource,
) -> Option<Bytes> {
    let collection_id = validate_bytes32(obj.get("collection_id")?)?;
    let ids = validate_bytes32_array(obj.get("ethscription_ids")?)?;

    use alloy_sol_types::{SolType, sol};
    type Args = sol!((bytes32,bytes32[]));
    let encoded = Args::abi_encode(&(collection_id, ids));
    Some(Bytes::from(encoded))
}

fn encode_collections_edit_collection(
    obj: &serde_json::Map<String, Value>,
    _source: ProtocolSource,
) -> Option<Bytes> {
    let collection_id = validate_bytes32(obj.get("collection_id")?)?;
    let description = validate_string(obj.get("description")?)?;
    let logo = validate_string(obj.get("logo_image_uri")?)?;
    let banner = validate_string(obj.get("banner_image_uri")?)?;
    let bg = validate_string(obj.get("background_color")?)?;
    let website = validate_string(obj.get("website_link")?)?;
    let twitter = validate_string(obj.get("twitter_link")?)?;
    let discord = validate_string(obj.get("discord_link")?)?;
    let merkle_root = validate_bytes32(obj.get("merkle_root")?)?;

    use alloy_sol_types::{SolType, sol};
    type Args = sol!((bytes32,string,string,string,string,string,string,string,bytes32));
    let encoded = Args::abi_encode(&(
        collection_id,
        description,
        logo,
        banner,
        bg,
        website,
        twitter,
        discord,
        merkle_root,
    ));
    Some(Bytes::from(encoded))
}

fn encode_collections_edit_collection_item(
    obj: &serde_json::Map<String, Value>,
    _source: ProtocolSource,
) -> Option<Bytes> {
    let collection_id = validate_bytes32(obj.get("collection_id")?)?;
    let item_index = validate_uint256(obj.get("item_index")?)?;
    let name = validate_string(obj.get("name")?)?;
    let bg = validate_string(obj.get("background_color")?)?;
    let description = validate_string(obj.get("description")?)?;
    let attributes = validate_attributes_array(obj.get("attributes")?)?;

    use alloy_sol_types::{SolType, sol};
    type Args = sol!((bytes32,uint256,string,string,string,(string,string)[]));
    let encoded = Args::abi_encode(&(collection_id, item_index, name, bg, description, attributes));
    Some(Bytes::from(encoded))
}

fn encode_collections_lock_collection(
    obj: &serde_json::Map<String, Value>,
    _source: ProtocolSource,
) -> Option<Bytes> {
    let collection_id = validate_bytes32(obj.get("collection_id")?)?;

    use alloy_sol_types::{SolType, sol};
    type Args = sol!(bytes32);
    let encoded = Args::abi_encode(&collection_id);
    Some(Bytes::from(encoded))
}

fn validate_string(value: &Value) -> Option<String> {
    value.as_str().map(ToString::to_string)
}

fn validate_uint256(value: &Value) -> Option<U256> {
    let s = value.as_str()?;
    if !valid_uint_string(s) {
        return None;
    }
    s.parse().ok()
}

fn validate_bytes32(value: &Value) -> Option<B256> {
    let s = value.as_str()?;
    let s = s.strip_prefix("0x")?;
    if s.len() != 64 {
        return None;
    }
    if !s.as_bytes().iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut out = [0u8; 32];
    hex_decode_into(s.as_bytes(), &mut out)?;
    Some(B256::from(out))
}

fn validate_address(value: &Value, allow_zero: bool) -> Option<Address> {
    let s = value.as_str()?;
    let s = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
    if s.len() != 40 {
        return None;
    }
    if !s
        .as_bytes()
        .iter()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F'))
    {
        return None;
    }

    let mut out = [0u8; 20];
    hex_decode_into(s.as_bytes(), &mut out)?;
    let addr = Address::from(out);
    if !allow_zero && addr == Address::ZERO {
        return None;
    }
    Some(addr)
}

fn validate_bytes32_array(value: &Value) -> Option<Vec<B256>> {
    let arr = value.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for v in arr {
        out.push(validate_bytes32(v)?);
    }
    Some(out)
}

fn validate_attributes_array(value: &Value) -> Option<Vec<(String, String)>> {
    let arr = value.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for v in arr {
        let Value::Object(obj) = v else {
            return None;
        };
        let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
        if keys != ["trait_type", "value"] {
            return None;
        }
        let t = validate_string(obj.get("trait_type")?)?;
        let val = validate_string(obj.get("value")?)?;
        out.push((t, val));
    }
    Some(out)
}

struct CollectionMetadata {
    name: String,
    symbol: String,
    max_supply: U256,
    description: String,
    logo_image_uri: String,
    banner_image_uri: String,
    background_color: String,
    website_link: String,
    twitter_link: String,
    discord_link: String,
    merkle_root: B256,
    initial_owner: Address,
}

fn validate_collection_metadata(value: &Value) -> Option<CollectionMetadata> {
    let Value::Object(obj) = value else {
        return None;
    };
    let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    let expected = [
        "name",
        "symbol",
        "max_supply",
        "description",
        "logo_image_uri",
        "banner_image_uri",
        "background_color",
        "website_link",
        "twitter_link",
        "discord_link",
        "merkle_root",
        "initial_owner",
    ];
    if keys != expected {
        return None;
    }

    Some(CollectionMetadata {
        name: validate_string(obj.get("name")?)?,
        symbol: validate_string(obj.get("symbol")?)?,
        max_supply: validate_uint256(obj.get("max_supply")?)?,
        description: validate_string(obj.get("description")?)?,
        logo_image_uri: validate_string(obj.get("logo_image_uri")?)?,
        banner_image_uri: validate_string(obj.get("banner_image_uri")?)?,
        background_color: validate_string(obj.get("background_color")?)?,
        website_link: validate_string(obj.get("website_link")?)?,
        twitter_link: validate_string(obj.get("twitter_link")?)?,
        discord_link: validate_string(obj.get("discord_link")?)?,
        merkle_root: validate_bytes32(obj.get("merkle_root")?)?,
        initial_owner: validate_address(obj.get("initial_owner")?, true)?,
    })
}

struct CollectionItem {
    item_index: U256,
    name: String,
    background_color: String,
    description: String,
    attributes: Vec<(String, String)>,
    merkle_proof: Vec<B256>,
}

fn validate_item(value: &Value, allow_missing_content_hash: bool) -> Option<CollectionItem> {
    let Value::Object(obj) = value else {
        return None;
    };
    let keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    let expected_full = [
        "content_hash",
        "item_index",
        "name",
        "background_color",
        "description",
        "attributes",
        "merkle_proof",
    ];
    let expected_no_hash = [
        "item_index",
        "name",
        "background_color",
        "description",
        "attributes",
        "merkle_proof",
    ];

    if allow_missing_content_hash {
        let without_hash: Vec<&str> = keys.iter().copied().filter(|k| *k != "content_hash").collect();
        if without_hash != expected_no_hash {
            return None;
        }
        if let Some(v) = obj.get("content_hash") {
            validate_bytes32(v)?;
        }
    } else {
        if keys != expected_full {
            return None;
        }
        validate_bytes32(obj.get("content_hash")?)?;
    }

    Some(CollectionItem {
        item_index: validate_uint256(obj.get("item_index")?)?,
        name: validate_string(obj.get("name")?)?,
        background_color: validate_string(obj.get("background_color")?)?,
        description: validate_string(obj.get("description")?)?,
        attributes: validate_attributes_array(obj.get("attributes")?)?,
        merkle_proof: validate_bytes32_array(obj.get("merkle_proof")?)?,
    })
}

fn hex_decode_into(src: &[u8], dst: &mut [u8]) -> Option<()> {
    if src.len() != dst.len() * 2 {
        return None;
    }
    for (i, chunk) in src.chunks_exact(2).enumerate() {
        let hi = from_hex(chunk[0])?;
        let lo = from_hex(chunk[1])?;
        dst[i] = (hi << 4) | lo;
    }
    Some(())
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(10 + (b - b'a')),
        b'A'..=b'F' => Some(10 + (b - b'A')),
        _ => None,
    }
}
