use std::{
    io,
    sync::Arc,
    task::Poll,
    time::{Duration, Instant},
};

use nara_dev_protocol::dev_channel::{
    DevChannelFrame, DevControlCommand, DevFrameEncoding, DevFrameKind, TOPIC_BRIDGE,
};
use nara_reflect::{
    ComponentFieldPath, ComponentTypeId, ComponentValue, ComponentValueDecodeBudget,
    runtime_wire::{decode_json, encode_json_to_writer},
};
use nara_scene::authoring::document_digest;
use serde::{Deserialize, Serialize};

use super::{
    LiveBridgeRejection, LiveCapabilities, LiveEntityAddress, LiveFieldAddress, LiveFieldSample,
    LiveReply, LiveRequestError, LiveRequestTicket, LiveSampleStamp, OperationKey, OperationStatus,
    PendingLiveReply, ReliableWriteBatch, ReliableWritePayload, ReliableWriteReceipt,
    UnknownOutcomeReason, writes,
};
use crate::play::{
    PendingPlaySample, PlayModeSession, PlaySampleRequest, PlayState, Snapshot, SnapshotReply,
};

pub use nara_scene::bridge::live::LIVE_BRIDGE_PROTOCOL_VERSION as PLAY_BRIDGE_PROTOCOL_VERSION;
pub(super) const MAX_REQUEST_BYTES: usize = 1024 * 1024;

#[derive(Default)]
struct RequestBuffer(Vec<u8>);

impl io::Write for RequestBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > MAX_REQUEST_BYTES - self.0.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl RequestBuffer {
    fn write_json(&mut self, value: &impl Serialize) -> Result<(), LiveRequestError> {
        encode_json_to_writer(self, value).map_err(|_| LiveRequestError::InvalidRequest)
    }

    fn append(&mut self, bytes: &[u8]) -> Result<(), LiveRequestError> {
        io::Write::write_all(self, bytes).map_err(|_| LiveRequestError::InvalidRequest)
    }
}

impl ReliableWriteBatch {
    /// Caller IDs are scoped to a Play session and op IDs must increase per caller.
    pub fn new(
        session_epoch: u64,
        caller_id: u64,
        op_id: u64,
        payload: ReliableWritePayload,
    ) -> Result<Self, LiveRequestError> {
        let op_count = u32::try_from(payload.operations.len())
            .map_err(|_| LiveRequestError::InvalidRequest)?;
        if op_count == 0 || op_count > 4096 || op_id == 0 {
            return Err(LiveRequestError::InvalidRequest);
        }
        let mut encoded = RequestBuffer::default();
        encoded.append(br#"{"reliable_write":{"payload":"#)?;
        let start = encoded.0.len();
        encoded.write_json(&payload)?;
        let key = OperationKey {
            session_epoch,
            caller_id,
            op_id,
            request_digest: document_digest(&encoded.0[start..]),
        };
        encoded.append(br#","key":"#)?;
        encoded.write_json(&key)?;
        encoded.append(b"}}")?;
        Ok(Self {
            key,
            encoded: encoded.0,
            op_count,
            effects: payload
                .operations
                .iter()
                .map(|write| writes::WriteEffect::from(&write.operation))
                .collect(),
        })
    }

    pub fn key(&self) -> OperationKey {
        self.key
    }

    pub fn operation_count(&self) -> u32 {
        self.op_count
    }
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Request<'a> {
    DescribeCapabilities,
    ReadField {
        session_epoch: u64,
        target: LiveEntityAddress,
        component: &'a ComponentTypeId,
        path: &'a ComponentFieldPath,
    },
    LookupOperationStatus(OperationKey),
}

impl Request<'_> {
    fn encode(self) -> Result<Vec<u8>, LiveRequestError> {
        let mut encoded = RequestBuffer::default();
        encoded.write_json(&self)?;
        Ok(encoded.0)
    }
}

fn deserialize_component_value<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<ComponentValue, D::Error> {
    ComponentValueDecodeBudget::default().deserialize_tagged(deserializer, 0)
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Response {
    Capabilities(LiveCapabilities),
    Field {
        stamp: LiveSampleStamp,
        #[serde(default)]
        translation_origin: Option<[f64; 3]>,
        spatial_parent: Option<super::SpatialParent>,
        field_version: u64,
        #[serde(deserialize_with = "deserialize_component_value")]
        value: ComponentValue,
    },
    Receipt(ReliableWriteReceipt),
    OperationStatus(OperationStatus),
    Error(LiveBridgeRejection),
}

impl LiveFieldAddress {
    pub(super) fn is_translation(&self) -> bool {
        use nara_reflect::ComponentFieldPathSegment::Field;
        self.component.as_str() == "nara.Transform"
            && matches!(self.path.segments(), [Field(name), ..] if name == "translation")
    }
}

// Only the child knows which entity owns a movable spatial root at this stamp.
// Convert once at ingress so review, delayed samples and Keep see the same authoring value.
fn authored_value(
    field: &LiveFieldAddress,
    mut value: ComponentValue,
    origin: Option<[f64; 3]>,
) -> Result<ComponentValue, LiveRequestError> {
    let Some(origin) = origin else {
        return Ok(value);
    };
    use nara_reflect::ComponentFieldPathSegment::Field;
    if field.component.as_str() != "nara.Transform" {
        return Ok(value);
    }
    let shift = |v: &ComponentValue, d: f64| {
        let absolute = (v.as_f64().ok_or(LiveRequestError::InvalidResponse)? + d) as f32;
        ComponentValue::f64(f64::from(absolute)).map_err(|_| LiveRequestError::InvalidResponse)
    };
    match field.path.segments() {
        [Field(name)] if name == "translation" => {
            for (axis, offset) in ["x", "y", "z"].into_iter().zip(origin) {
                let slot = value
                    .get_path_mut(&ComponentFieldPath::from_fields([axis]))
                    .map_err(|_| LiveRequestError::InvalidResponse)?;
                *slot = shift(slot, offset)?;
            }
        }
        [Field(name), Field(axis)] if name == "translation" => {
            let i = match axis.as_str() {
                "x" => 0,
                "y" => 1,
                "z" => 2,
                _ => return Err(LiveRequestError::InvalidResponse),
            };
            return shift(&value, origin[i]);
        }
        _ => {}
    }
    Ok(value)
}

pub(super) enum ReplyKind {
    Capabilities,
    Field {
        session_epoch: u64,
        field: LiveFieldAddress,
    },
    Write(OperationKey, u32),
    Lookup(OperationKey, u32),
}

impl PendingLiveReply {
    pub(in crate::play) fn is_pending(&self) -> bool {
        self.result.is_none()
    }

    pub(in crate::play) fn receive(
        &mut self,
        frame: &DevChannelFrame,
        snapshot: Option<&mut Snapshot>,
    ) {
        if frame.topic != TOPIC_BRIDGE
            || frame.kind != DevFrameKind::Ack
            || frame.sequence != self.ticket.sequence
            || self.result.is_some()
        {
            return;
        }
        let expired = Instant::now() >= self.deadline;
        let result = if frame.encoding != DevFrameEncoding::Json {
            Err(self.uncertain(UnknownOutcomeReason::InvalidReply))
        } else {
            self.decode(&frame.payload)
        };
        if let Some(snapshot) = snapshot {
            snapshot.observe_live_reply(&self.kind, &result);
        }
        // A matched frame can inform review even after the caller's ticket deadline.
        self.result = Some(if expired {
            Err(self.uncertain(UnknownOutcomeReason::Timeout))
        } else {
            result
        });
    }

    pub(in crate::play) fn close(&mut self, reason: UnknownOutcomeReason) {
        if self.result.is_none() {
            self.result = Some(Err(self.uncertain(reason)));
        }
    }

    fn take_result(&mut self) -> Option<Result<LiveReply, LiveRequestError>> {
        self.result.take().or_else(|| {
            (Instant::now() >= self.deadline)
                .then(|| Err(self.uncertain(UnknownOutcomeReason::Timeout)))
        })
    }

    fn uncertain(&self, reason: UnknownOutcomeReason) -> LiveRequestError {
        match self.kind {
            ReplyKind::Write(key, request_op_count) => LiveRequestError::UnknownOutcome {
                key,
                request_op_count,
                reason,
            },
            _ => match reason {
                UnknownOutcomeReason::Timeout => LiveRequestError::TimedOut,
                UnknownOutcomeReason::InvalidReply => LiveRequestError::InvalidResponse,
                UnknownOutcomeReason::Disconnected => LiveRequestError::Disconnected,
                UnknownOutcomeReason::SessionExited => LiveRequestError::SessionExited,
            },
        }
    }

    pub(super) fn decode(&self, bytes: &[u8]) -> Result<LiveReply, LiveRequestError> {
        match (&self.kind, decode_json(bytes)) {
            (ReplyKind::Capabilities, Ok(Response::Capabilities(capabilities)))
                if capabilities.protocol_version == PLAY_BRIDGE_PROTOCOL_VERSION =>
            {
                Ok(LiveReply::Capabilities(capabilities))
            }
            (
                ReplyKind::Field {
                    session_epoch,
                    field,
                },
                Ok(Response::Field {
                    stamp,
                    value,
                    translation_origin,
                    spatial_parent,
                    field_version,
                }),
            ) if *session_epoch == stamp.session_epoch => {
                let mut sample = LiveFieldSample {
                    stamp,
                    field: field.clone(),
                    value,
                    field_version: Some(field_version),
                    translation: None,
                };
                if field.is_translation() {
                    let spatial_parent = spatial_parent.ok_or(LiveRequestError::InvalidResponse)?;
                    if translation_origin.is_some() && spatial_parent != super::SpatialParent::Root
                    {
                        return Err(LiveRequestError::InvalidResponse);
                    }
                    let authored = authored_value(field, sample.value.clone(), translation_origin)?;
                    sample.translation = Some(Box::new(super::TranslationSample {
                        raw_value: std::mem::replace(&mut sample.value, authored),
                        origin: translation_origin,
                        spatial_parent,
                    }));
                }
                Ok(LiveReply::Field(sample))
            }
            (ReplyKind::Write(key, count), Ok(Response::Receipt(receipt)))
                if valid_receipt(receipt, *key, *count) =>
            {
                Ok(LiveReply::Receipt(receipt))
            }
            (ReplyKind::Lookup(key, count), Ok(Response::OperationStatus(status))) if !matches!(status, OperationStatus::Recorded { receipt } if !valid_receipt(receipt, *key, *count)) => {
                Ok(LiveReply::OperationStatus(status))
            }
            (ReplyKind::Write(..), Ok(Response::Error(error))) => match error {
                LiveBridgeRejection::SessionClosed
                | LiveBridgeRejection::SessionMismatch
                | LiveBridgeRejection::DigestMismatch
                | LiveBridgeRejection::NotFoundOrExpired
                | LiveBridgeRejection::ReceiptBudgetExhausted
                | LiveBridgeRejection::InvalidPayload
                | LiveBridgeRejection::InvalidBatchLength
                | LiveBridgeRejection::InvalidRequest
                | LiveBridgeRejection::BridgeUnavailable => Err(LiveRequestError::Rejected(error)),
                LiveBridgeRejection::ReadFailed(_)
                | LiveBridgeRejection::ResponseUnavailable
                | LiveBridgeRejection::EndpointError => {
                    Err(self.uncertain(UnknownOutcomeReason::InvalidReply))
                }
            },
            (_, Ok(Response::Error(error))) => Err(LiveRequestError::Rejected(error)),
            _ => Err(self.uncertain(UnknownOutcomeReason::InvalidReply)),
        }
    }
}

pub(super) fn valid_receipt(receipt: ReliableWriteReceipt, key: OperationKey, count: u32) -> bool {
    let prefix = receipt.committed_prefix;
    let suffix = receipt.unattempted_suffix;
    receipt.key == key
        && receipt.stamp.session_epoch == key.session_epoch
        && match receipt.failed_op {
            Some(failed) => {
                failed.index == prefix
                    && prefix
                        .checked_add(1)
                        .and_then(|total| total.checked_add(suffix))
                        == Some(count)
            }
            None => prefix == count && suffix == 0,
        }
}

impl Snapshot {
    fn observe_live_reply(
        &mut self,
        kind: &ReplyKind,
        result: &Result<LiveReply, LiveRequestError>,
    ) {
        match (kind, result) {
            (_, Ok(LiveReply::Capabilities(capabilities))) => {
                self.baseline.bind_main_scene(capabilities)
            }
            (_, Ok(LiveReply::Field(sample))) => {
                if super::review::sample_bytes(sample) <= super::LIVE_SAMPLE_CACHE_MAX_BYTES {
                    let order =
                        writes::CausalOrder::observation(sample.stamp, self.writes.next_sequence());
                    self.samples.record_ordered(sample.clone(), order);
                }
            }
            (
                _,
                Ok(
                    LiveReply::Receipt(receipt)
                    | LiveReply::OperationStatus(OperationStatus::Recorded { receipt }),
                ),
            ) => {
                self.writes.reconcile(*receipt, &mut self.samples);
            }
            (ReplyKind::Write(key, _), Err(LiveRequestError::Rejected(_))) => {
                self.writes.reject_batch(*key)
            }
            (ReplyKind::Lookup(key, _), Ok(LiveReply::OperationStatus(_))) => {
                self.writes.discard(*key)
            }
            _ => {}
        }
    }
}

impl PlayModeSession {
    pub fn describe_live_capabilities(
        &mut self,
        timeout: Duration,
    ) -> Result<LiveRequestTicket, LiveRequestError> {
        self.request_live(
            Request::DescribeCapabilities,
            ReplyKind::Capabilities,
            timeout,
        )
    }

    pub fn read_live_field(
        &mut self,
        session_epoch: u64,
        field: LiveFieldAddress,
        timeout: Duration,
    ) -> Result<LiveRequestTicket, LiveRequestError> {
        self.require_live_epoch(session_epoch)?;
        let request = Request::ReadField {
            session_epoch,
            target: field.target,
            component: &field.component,
            path: &field.path,
        };
        self.request_live(
            request,
            ReplyKind::Field {
                session_epoch,
                field: field.clone(),
            },
            timeout,
        )
    }

    pub fn write_live_reliably(
        &mut self,
        batch: &ReliableWriteBatch,
        timeout: Duration,
    ) -> Result<LiveRequestTicket, LiveRequestError> {
        self.require_live_epoch(batch.key.session_epoch)?;
        if let Some(snapshot) = self.snapshot.as_ref() {
            snapshot.writes.check_capacity(batch.key)?;
        }
        let ticket = self.send_live(
            batch.encoded.clone(),
            ReplyKind::Write(batch.key, batch.op_count),
            timeout,
        )?;
        if let Some(snapshot) = &mut self.snapshot {
            snapshot.writes.remember(batch);
        }
        Ok(ticket)
    }

    fn require_live_epoch(&self, session_epoch: u64) -> Result<(), LiveRequestError> {
        let snapshot = self
            .snapshot
            .as_ref()
            .ok_or(LiveRequestError::Unavailable)?;
        let (epoch, _) = snapshot
            .baseline
            .instance
            .ok_or(LiveRequestError::BaselineUnbound)?;
        if epoch != session_epoch {
            return Err(LiveRequestError::BaselineEpochMismatch);
        }
        Ok(())
    }

    /// Use the original operation count from the submitted batch or its `UnknownOutcome`.
    pub fn lookup_live_operation_status(
        &mut self,
        key: OperationKey,
        request_op_count: u32,
        timeout: Duration,
    ) -> Result<LiveRequestTicket, LiveRequestError> {
        if !(1..=4096).contains(&request_op_count) {
            return Err(LiveRequestError::InvalidRequest);
        }
        self.request_live(
            Request::LookupOperationStatus(key),
            ReplyKind::Lookup(key, request_op_count),
            timeout,
        )
    }

    /// Collects a result after `poll` or `poll_channel_frames`. Field replies are recorded on
    /// arrival so they remain available for review even if the game has already exited.
    pub fn take_live_reply(
        &mut self,
        ticket: LiveRequestTicket,
    ) -> Option<Result<LiveReply, LiveRequestError>> {
        let pending = self
            .live_reply
            .as_mut()
            .filter(|pending| pending.ticket == ticket)?;
        let result = pending.take_result()?;
        self.live_reply = None;
        Some(result)
    }

    /// Queues an Editor Control read in its own slot. The normal Play poll delivers its reply.
    pub fn request_play_sample(
        &mut self,
        timeout: Duration,
    ) -> Result<PlaySampleRequest, LiveRequestError> {
        if self
            .play_sample
            .as_ref()
            .is_some_and(|sample| sample.owner.strong_count() != 0)
        {
            return Err(LiveRequestError::Busy);
        }
        if !self.snapshot.as_ref().is_some_and(|snapshot| {
            matches!(
                snapshot.reply,
                SnapshotReply::Idle
                    | SnapshotReply::Control {
                        control: DevControlCommand::Pause
                            | DevControlCommand::Resume
                            | DevControlCommand::StepFixed { ticks: 1 },
                        ..
                    }
            )
        }) {
            return Err(LiveRequestError::Unavailable);
        }
        let reply = self.enqueue_live(
            Request::DescribeCapabilities.encode()?,
            ReplyKind::Capabilities,
            timeout,
        )?;
        let owner = Arc::new(());
        self.play_sample = Some(PendingPlaySample {
            owner: Arc::downgrade(&owner),
            reply,
        });
        Ok(PlaySampleRequest(owner))
    }

    /// Collects only the requesting owner's reply, even across Play replacements.
    pub fn poll_play_sample(
        &mut self,
        request: &PlaySampleRequest,
    ) -> Poll<Result<LiveCapabilities, LiveRequestError>> {
        let Some(sample) = self
            .play_sample
            .as_mut()
            .filter(|sample| sample.owner.ptr_eq(&Arc::downgrade(&request.0)))
        else {
            return Poll::Ready(Err(LiveRequestError::SessionExited));
        };
        let Some(result) = sample.reply.take_result() else {
            return Poll::Pending;
        };
        self.play_sample = None;
        Poll::Ready(result.and_then(|reply| match reply {
            LiveReply::Capabilities(capabilities) => Ok(capabilities),
            _ => Err(LiveRequestError::InvalidResponse),
        }))
    }

    fn request_live(
        &mut self,
        request: Request<'_>,
        kind: ReplyKind,
        timeout: Duration,
    ) -> Result<LiveRequestTicket, LiveRequestError> {
        self.send_live(request.encode()?, kind, timeout)
    }

    fn send_live(
        &mut self,
        payload: Vec<u8>,
        kind: ReplyKind,
        timeout: Duration,
    ) -> Result<LiveRequestTicket, LiveRequestError> {
        if self.live_reply.is_some() {
            return Err(LiveRequestError::Busy);
        }
        if !self
            .snapshot
            .as_ref()
            .is_some_and(|snapshot| matches!(snapshot.reply, SnapshotReply::Idle))
            || !matches!(self.state, PlayState::Running | PlayState::Paused)
        {
            return Err(LiveRequestError::Unavailable);
        }
        let pending = self.enqueue_live(payload, kind, timeout)?;
        let ticket = pending.ticket;
        self.live_reply = Some(pending);
        Ok(ticket)
    }

    fn enqueue_live(
        &mut self,
        payload: Vec<u8>,
        kind: ReplyKind,
        timeout: Duration,
    ) -> Result<PendingLiveReply, LiveRequestError> {
        if payload.len() > MAX_REQUEST_BYTES || timeout.is_zero() {
            return Err(LiveRequestError::InvalidRequest);
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(LiveRequestError::InvalidRequest)?;
        let sequence = self.send_channel_frame(DevChannelFrame::request(
            TOPIC_BRIDGE,
            DevFrameEncoding::Json,
            payload,
        ))?;
        let ticket = LiveRequestTicket {
            session: self.local_id,
            sequence,
        };
        Ok(PendingLiveReply {
            ticket,
            deadline,
            kind,
            result: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::play::{FencedWrite, LiveFence, LiveSceneInstanceId, LiveWriteOp};
    use nara_scene::bridge::RUNTIME_BRIDGE_PROTOCOL_VERSION;
    use serde::Deserialize;

    #[derive(Deserialize)]
    struct BridgeRequest {
        reliable_write: BridgeBatch,
    }

    #[derive(Deserialize)]
    struct BridgeBatch {
        key: OperationKey,
        payload: BridgePayload,
    }

    #[derive(Deserialize)]
    struct BridgePayload {
        #[serde(rename = "fence")]
        _fence: serde::de::IgnoredAny,
        expected_revision: Option<u64>,
        operations: Vec<BridgeWrite>,
    }

    #[derive(Deserialize)]
    struct BridgeWrite {
        operation: PackedOperation,
    }

    #[derive(Deserialize)]
    struct BridgeEntityAddress {
        #[serde(rename = "instance")]
        _instance: LiveSceneInstanceId,
        entity: nara_core::EntityUuid,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum PackedOperation {
        WriteTransforms {
            targets: Vec<BridgeEntityAddress>,
            values: Vec<f32>,
        },
        WriteTransformsXy {
            targets: Vec<BridgeEntityAddress>,
            values: Vec<f32>,
        },
    }

    fn target(index: u16) -> LiveEntityAddress {
        LiveEntityAddress {
            instance: LiveSceneInstanceId(2),
            entity: format!("90b87da8-b82a-4a5f-90d0-ab6ea378{index:04x}")
                .parse()
                .unwrap(),
        }
    }

    fn payload(operations: Vec<LiveWriteOp>) -> ReliableWritePayload {
        ReliableWritePayload {
            fence: LiveFence::default(),
            expected_revision: None,
            operations: operations
                .into_iter()
                .map(|operation| FencedWrite {
                    operation,
                    expected_value: None,
                    expected_field_version: None,
                })
                .collect(),
        }
    }

    #[test]
    fn packed_writes_interoperate_with_live_v1_and_batch_v1_row_order() {
        assert_eq!(RUNTIME_BRIDGE_PROTOCOL_VERSION, 1);
        assert_eq!(PLAY_BRIDGE_PROTOCOL_VERSION, 1);
        let targets = vec![target(2), target(1)];
        let trs = vec![
            1.0, 2.0, 3.0, 0.0, 0.0, 0.0, 1.0, -2.0, 3.0, 4.0, 5.0, 6.0, 7.0, 0.0, 1.0, 0.0, 0.0,
            8.0, 9.0, 10.0,
        ];
        let xy = vec![11.0, 12.0, 13.0, 14.0];
        let batch = ReliableWriteBatch::new(
            37,
            2,
            1,
            payload(vec![
                LiveWriteOp::WriteTransforms {
                    targets: targets.clone(),
                    values: trs.clone(),
                },
                LiveWriteOp::WriteTransformsXy {
                    targets: targets.clone(),
                    values: xy.clone(),
                },
            ]),
        )
        .unwrap();
        assert_eq!(batch.operation_count(), 2);
        let decoded: BridgeRequest =
            nara_reflect::runtime_wire::decode_json(&batch.encoded).unwrap();
        assert_eq!(
            decoded.reliable_write.key.session_epoch,
            batch.key().session_epoch
        );
        assert_eq!(decoded.reliable_write.payload.operations.len(), 2);
        assert_eq!(
            decoded.reliable_write.key.request_digest,
            batch.key().request_digest
        );
        assert!(decoded.reliable_write.payload.expected_revision.is_none());
        for (operation, expected_values) in decoded
            .reliable_write
            .payload
            .operations
            .iter()
            .zip([trs, xy])
        {
            let (actual_targets, actual_values) = match &operation.operation {
                PackedOperation::WriteTransforms { targets, values }
                | PackedOperation::WriteTransformsXy { targets, values } => (targets, values),
            };
            assert_eq!(
                actual_targets
                    .iter()
                    .map(|target| target.entity)
                    .collect::<Vec<_>>(),
                targets
                    .iter()
                    .map(|target| target.entity)
                    .collect::<Vec<_>>()
            );
            assert_eq!(actual_values, &expected_values);
        }
        assert!(matches!(
            decoded.reliable_write.payload.operations[0].operation,
            PackedOperation::WriteTransforms { .. }
        ));
        assert!(matches!(
            decoded.reliable_write.payload.operations[1].operation,
            PackedOperation::WriteTransformsXy { .. }
        ));
    }

    #[test]
    fn reliable_packed_requests_enforce_the_encoded_byte_budget() {
        let full = LiveWriteOp::WriteTransforms {
            targets: vec![target(1); 4096],
            values: vec![-f32::MAX; 4096 * 10],
        };
        let batch = ReliableWriteBatch::new(37, 2, 1, payload(vec![full.clone()])).unwrap();
        assert!(batch.encoded.len() <= MAX_REQUEST_BYTES);
        assert!(matches!(
            ReliableWriteBatch::new(37, 2, 2, payload(vec![full.clone(), full])),
            Err(LiveRequestError::InvalidRequest)
        ));
        let xy = LiveWriteOp::WriteTransformsXy {
            targets: vec![target(1); 4096],
            values: vec![-f32::MAX; 4096 * 2],
        };
        let batch = ReliableWriteBatch::new(37, 2, 3, payload(vec![xy])).unwrap();
        assert!(batch.encoded.len() <= MAX_REQUEST_BYTES);
        assert!(matches!(
            ReliableWriteBatch::new(37, 2, 4, payload(Vec::new())),
            Err(LiveRequestError::InvalidRequest)
        ));
    }
}
