use super::{
    DevEventEnvelope, MAX_EVENT_DATA_BYTES, MAX_SESSION_RPC_REQUEST_BYTES,
    MAX_SESSION_RPC_RESPONSE_BYTES, SessionRpcRequest, SessionRpcResponse,
};
use crate::dev_channel::{
    DevChannelFrame, DevFrameEncoding, DevFrameKind, TOPIC_EVENTS, TOPIC_SESSION_RPC,
};
use std::io;

pub fn encode_request(request: &SessionRpcRequest) -> io::Result<DevChannelFrame> {
    let payload = serde_json::to_vec(request)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if payload.len() > MAX_SESSION_RPC_REQUEST_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session RPC request exceeds size limit",
        ));
    }
    Ok(DevChannelFrame::request(
        TOPIC_SESSION_RPC,
        DevFrameEncoding::Json,
        payload,
    ))
}

pub fn decode_request(frame: &DevChannelFrame) -> io::Result<SessionRpcRequest> {
    if frame.topic != TOPIC_SESSION_RPC
        || frame.kind != DevFrameKind::Request
        || frame.encoding != DevFrameEncoding::Json
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a session RPC JSON request frame",
        ));
    }
    if frame.payload.len() > MAX_SESSION_RPC_REQUEST_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session RPC request exceeds size limit",
        ));
    }
    serde_json::from_slice(&frame.payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub fn encode_response(
    sequence: u64,
    response: &SessionRpcResponse,
) -> io::Result<DevChannelFrame> {
    let payload = serde_json::to_vec(response)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    if payload.len() > MAX_SESSION_RPC_RESPONSE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session RPC response exceeds size limit",
        ));
    }
    Ok(DevChannelFrame::ack(
        sequence,
        TOPIC_SESSION_RPC,
        DevFrameEncoding::Json,
        payload,
    ))
}

pub fn decode_response(frame: &DevChannelFrame) -> io::Result<SessionRpcResponse> {
    if frame.topic != TOPIC_SESSION_RPC
        || frame.kind != DevFrameKind::Ack
        || frame.encoding != DevFrameEncoding::Json
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a session RPC JSON ack frame",
        ));
    }
    if frame.payload.len() > MAX_SESSION_RPC_RESPONSE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session RPC response exceeds size limit",
        ));
    }
    serde_json::from_slice(&frame.payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

pub fn encode_event(event: &DevEventEnvelope) -> io::Result<DevChannelFrame> {
    let payload = serde_json::to_vec(event)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    check_event_size(&payload)?;
    Ok(DevChannelFrame::event(
        TOPIC_EVENTS,
        DevFrameEncoding::Json,
        payload,
    ))
}

pub fn decode_event(frame: &DevChannelFrame) -> io::Result<DevEventEnvelope> {
    if frame.topic != TOPIC_EVENTS
        || frame.kind != DevFrameKind::Event
        || frame.encoding != DevFrameEncoding::Json
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a session event JSON frame",
        ));
    }
    check_event_size(&frame.payload)?;
    serde_json::from_slice(&frame.payload)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn check_event_size(payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_EVENT_DATA_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "session event exceeds size limit",
        ));
    }
    Ok(())
}

#[test]
fn session_event_limit_includes_json_overhead() {
    let mut event: DevEventEnvelope = serde_json::from_value(
        serde_json::json!({"level":"info","channel":"runtime","message":""}),
    )
    .unwrap();
    let overhead = encode_event(&event).unwrap().payload.len();
    event.message = "x".repeat(MAX_EVENT_DATA_BYTES - overhead);
    let mut frame = encode_event(&event).unwrap();
    assert_eq!(decode_event(&frame).unwrap(), event);
    event.message.push('x');
    assert_eq!(
        encode_event(&event).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    frame.payload.push(b' ');
    assert_eq!(
        decode_event(&frame).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
}
