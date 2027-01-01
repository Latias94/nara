#[cfg(any(feature = "serde", feature = "postcard"))]
use super::*;

/// Maximum encoded request length for either byte entry point.
#[cfg(any(feature = "serde", feature = "postcard"))]
pub const MAX_RUNTIME_BRIDGE_REQUEST_BYTES: usize = 1024 * 1024;

/// Maximum encoded response length for either byte entry point.
pub const MAX_RUNTIME_BRIDGE_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

#[cfg(any(feature = "serde", feature = "postcard"))]
#[derive(Debug, Error)]
pub enum RuntimeBridgeCodecError {
    #[error("runtime bridge request exceeds {MAX_RUNTIME_BRIDGE_REQUEST_BYTES} bytes")]
    RequestTooLarge,
    #[error("could not decode runtime bridge request: {0}")]
    Decode(String),
    #[error("could not encode runtime bridge response after execution: {0}")]
    Encode(String),
    #[error(
        "runtime bridge response after execution exceeds {MAX_RUNTIME_BRIDGE_RESPONSE_BYTES} bytes"
    )]
    ResponseTooLarge,
}

#[cfg(any(feature = "serde", feature = "postcard"))]
pub(super) fn check_request_size(bytes: &[u8]) -> Result<(), RuntimeBridgeCodecError> {
    if bytes.len() > MAX_RUNTIME_BRIDGE_REQUEST_BYTES {
        return Err(RuntimeBridgeCodecError::RequestTooLarge);
    }
    Ok(())
}

#[cfg(feature = "serde")]
/// Executes a JSON batch and encodes a bounded response. Encoding errors can follow committed operations.
pub fn execute_runtime_batch_json(
    world: &mut World,
    request_json: &[u8],
) -> Result<Vec<u8>, RuntimeBridgeCodecError> {
    execute_json_metered(
        world,
        request_json,
        &mut ResponseBudget(MAX_RUNTIME_BRIDGE_RESPONSE_BYTES),
        None,
        MAX_RUNTIME_BRIDGE_RESPONSE_BYTES,
    )
}

#[cfg(feature = "serde")]
pub(super) fn execute_json_metered(
    world: &mut World,
    request_json: &[u8],
    memory: &mut ResponseBudget,
    grants: Option<&script_host::ScriptGrantRequirements>,
    maximum: usize,
) -> Result<Vec<u8>, RuntimeBridgeCodecError> {
    use nara_reflect::runtime_wire::{decode_json_seed, encode_json_to_writer};

    check_request_size(request_json)?;
    let request = decode_json_seed(request_json, request_decode::RequestSeed::new(world))
        .map_err(|error| RuntimeBridgeCodecError::Decode(error.to_string()))?;
    execute_wire_metered(
        world,
        request,
        memory,
        grants,
        maximum,
        |writer, value| encode_json_to_writer(writer, value),
        |writer, value| encode_json_to_writer(writer, value),
    )
}

#[cfg(feature = "postcard")]
/// Executes a Postcard batch and encodes a bounded response. Encoding errors can follow committed operations.
pub fn execute_runtime_batch_postcard(
    world: &mut World,
    request_bytes: &[u8],
) -> Result<Vec<u8>, RuntimeBridgeCodecError> {
    execute_postcard_metered(
        world,
        request_bytes,
        &mut ResponseBudget(MAX_RUNTIME_BRIDGE_RESPONSE_BYTES),
        None,
        MAX_RUNTIME_BRIDGE_RESPONSE_BYTES,
    )
}

#[cfg(feature = "postcard")]
pub(super) fn execute_postcard_metered(
    world: &mut World,
    request_bytes: &[u8],
    memory: &mut ResponseBudget,
    grants: Option<&script_host::ScriptGrantRequirements>,
    maximum: usize,
) -> Result<Vec<u8>, RuntimeBridgeCodecError> {
    use nara_reflect::runtime_wire::{decode_postcard_seed, encode_postcard_to_writer};

    check_request_size(request_bytes)?;
    let (request, tail) =
        decode_postcard_seed(request_bytes, request_decode::RequestSeed::new(world))
            .map_err(|error| RuntimeBridgeCodecError::Decode(error.to_string()))?;
    if !tail.is_empty() {
        return Err(RuntimeBridgeCodecError::Decode(
            "trailing bytes after the batch".into(),
        ));
    }
    execute_wire_metered(
        world,
        request,
        memory,
        grants,
        maximum,
        |writer, value| encode_postcard_to_writer(value, writer).map(|_| ()),
        |writer, value| encode_postcard_to_writer(value, writer).map(|_| ()),
    )
}

#[cfg(any(feature = "serde", feature = "postcard"))]
fn execute_wire_metered<E: std::fmt::Display>(
    world: &mut World,
    request: RuntimeBatchRequest,
    memory: &mut ResponseBudget,
    grants: Option<&script_host::ScriptGrantRequirements>,
    maximum: usize,
    item: impl Fn(&mut wire::EncodedBudget, &RuntimeOpResult) -> Result<(), E>,
    frame: impl FnOnce(&mut wire::FrameWriter, &RuntimeBatchResponse) -> Result<(), E>,
) -> Result<Vec<u8>, RuntimeBridgeCodecError> {
    let budget = wire::EncodedBudget::new(maximum);
    if budget.exhausted {
        return Err(RuntimeBridgeCodecError::ResponseTooLarge);
    }
    let mut encode_error = None;
    let response = execute_metered(world, request, memory, grants, budget, |budget, result| {
        budget.measure(result, &mut encode_error, |trial, result| {
            item(trial, result)
        })
    });
    if let Some(error) = encode_error
        && response.results.is_empty()
    {
        return Err(RuntimeBridgeCodecError::Encode(error));
    }
    if response.results.is_empty()
        && response.error == Some(RuntimeBridgeError::ResponseBudgetExceeded)
    {
        return Err(RuntimeBridgeCodecError::ResponseTooLarge);
    }
    let mut output = wire::FrameWriter::new(maximum);
    let result = frame(&mut output, &response);
    output.finish(result)
}
