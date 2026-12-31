use super::*;
pub fn execute_live_bridge_json(
    world: &mut World,
    stamp: LiveSampleStamp,
    bytes: &[u8],
) -> Result<Vec<u8>, RuntimeBridgeCodecError> {
    execute_live_bridge_json_observed(world, stamp, bytes).map(|(bytes, _)| bytes)
}

pub fn execute_live_bridge_json_observed(
    world: &mut World,
    stamp: LiveSampleStamp,
    bytes: &[u8],
) -> Result<(Vec<u8>, bool), RuntimeBridgeCodecError> {
    execute_live_bridge_json_detailed(world, stamp, bytes)
        .map(|result| (result.bytes, result.mutated))
}

/// Local execution metadata. The encoded bridge response stays identical on replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveBridgeJsonOutcome {
    pub bytes: Vec<u8>,
    /// An equal-value commit may advance field versions without changing a value.
    pub mutated: bool,
    /// True only when a reliable write returned a previously recorded receipt.
    pub replayed_receipt: bool,
}

pub fn execute_live_bridge_json_detailed(
    world: &mut World,
    stamp: LiveSampleStamp,
    bytes: &[u8],
) -> Result<LiveBridgeJsonOutcome, RuntimeBridgeCodecError> {
    let (response, effect) = match check_request_size(bytes)
        .ok()
        .and_then(|()| decode_json_seed(bytes, LiveSession::decode_seed(world)).ok())
    {
        Some(request) => execute_detailed(world, stamp, request),
        None => (
            LiveBridgeResponse::Error(LiveBridgeError::InvalidRequest),
            WriteEffect::Unchanged,
        ),
    };
    let encode = |response: &LiveBridgeResponse| {
        let mut writer = wire::FrameWriter::new(MAX_RUNTIME_BRIDGE_RESPONSE_BYTES);
        let result = encode_json_to_writer(&mut writer, response);
        writer.finish(result)
    };
    encode(&response)
        .or_else(|_| {
            encode(&LiveBridgeResponse::Error(
                LiveBridgeError::ResponseUnavailable,
            ))
        })
        .map(|bytes| LiveBridgeJsonOutcome {
            bytes,
            mutated: effect == WriteEffect::Mutated,
            replayed_receipt: effect == WriteEffect::Replayed,
        })
}

#[cfg(feature = "postcard")]
pub fn execute_live_bridge_postcard(
    world: &mut World,
    stamp: LiveSampleStamp,
    bytes: &[u8],
) -> Result<Vec<u8>, RuntimeBridgeCodecError> {
    execute_live_bridge_postcard_observed(world, stamp, bytes).map(|(bytes, _)| bytes)
}

#[cfg(feature = "postcard")]
pub fn execute_live_bridge_postcard_observed(
    world: &mut World,
    stamp: LiveSampleStamp,
    bytes: &[u8],
) -> Result<(Vec<u8>, bool), RuntimeBridgeCodecError> {
    use nara_reflect::runtime_wire::{decode_postcard_seed, encode_postcard_to_writer};
    let (response, mutated) = match check_request_size(bytes)
        .ok()
        .and_then(|()| decode_postcard_seed(bytes, LiveSession::decode_seed(world)).ok())
    {
        Some((request, [])) => execute_live_bridge_observed(world, stamp, request),
        _ => (
            LiveBridgeResponse::Error(LiveBridgeError::InvalidRequest),
            false,
        ),
    };
    let encode = |response: &LiveBridgeResponse| {
        let mut writer = wire::FrameWriter::new(MAX_RUNTIME_BRIDGE_RESPONSE_BYTES);
        let result = encode_postcard_to_writer(response, &mut writer).map(|_| ());
        writer.finish(result)
    };
    encode(&response)
        .or_else(|_| {
            encode(&LiveBridgeResponse::Error(
                LiveBridgeError::ResponseUnavailable,
            ))
        })
        .map(|bytes| (bytes, mutated))
}
