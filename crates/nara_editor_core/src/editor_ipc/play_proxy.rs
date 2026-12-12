//! Proxies reads through the editor's supervised Play session.
//!
//! Both requests sample `DescribeCapabilities` at the runtime boundary. Snapshot JSON v1 reports
//! `scene_revision`, `startup_document`, `startup_scene` (the first activated startup instance),
//! and `components` (runtime grants), with the sample stamp in the reply's `fence`.
//! The bridge offers addressed field reads. Its stamp can recur across frames, and the Play
//! review cache also contains values inferred from write receipts. The snapshot is limited to
//! metadata from the one capabilities reply.
//!
//! The fence's opaque `session_epoch` identifies the supervised session and runtime epoch within
//! the control endpoint. The other three coordinates come directly from the runtime stamp.

use std::{
    io,
    sync::atomic::{AtomicU64, Ordering},
    task::Poll,
    time::Duration,
};

use nara_core::DocumentId;
use nara_dev_protocol::editor_ipc::{
    EditorControlResponse, EditorIpcErrorCode, MAX_LIVE_SNAPSHOT_BYTES, PlayEpochFence,
    PlaySamplePhaseWire,
};
use nara_reflect::{RuntimeComponentCapability, runtime_wire};
use serde::Serialize;

use crate::play::{
    LiveBridgeRejection, LiveCapabilities, LiveRequestError, LiveSampleStamp, LiveScene, PlayError,
    PlayModeSession, PlaySampleRequest, SamplePhase,
};
use nara_editor_ipc::EditorIpcError;

#[cfg(test)]
mod tests;

const SAMPLE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct PlayProxy {
    pending: Option<PendingRead>,
    epoch: Option<PlayEpoch>,
}

struct PendingRead {
    request: PlayRead,
    sample: PlaySampleRequest,
}

struct PlayEpoch {
    local_session_id: u64,
    runtime_epoch: u64,
    wire_epoch: u64,
}

pub(super) enum PlayRead {
    Status,
    Snapshot { expected: PlayFence, max_bytes: u32 },
}

#[derive(Default)]
pub(super) struct PlayFence {
    pub(crate) session_epoch: Option<u64>,
    pub(crate) control_gen: Option<u64>,
    pub(crate) fixed_tick: Option<u64>,
    pub(crate) sample_phase: Option<PlaySamplePhaseWire>,
}

impl PlayProxy {
    /// Starts one read. `Ok(None)` means the adapter should keep its request open.
    pub(super) fn start(
        &mut self,
        play: Option<&mut PlayModeSession>,
        request: PlayRead,
    ) -> Result<Option<EditorControlResponse>, EditorIpcError> {
        if self.pending.is_some() {
            return Err(EditorIpcError::new(
                EditorIpcErrorCode::Conflict,
                "A Play sample is already outstanding.",
            ));
        }
        if let PlayRead::Snapshot { max_bytes, .. } = &request {
            if *max_bytes == 0 {
                return Err(EditorIpcError::new(
                    EditorIpcErrorCode::InvalidRequest,
                    "The Play snapshot byte limit must be positive.",
                ));
            }
            if *max_bytes > MAX_LIVE_SNAPSHOT_BYTES {
                return Err(snapshot_too_large());
            }
        }
        let Some(play) = play else {
            return request.inactive().map(Some);
        };
        let sample = match play.request_play_sample(SAMPLE_TIMEOUT) {
            Ok(sample) => sample,
            Err(error) => {
                let code = match error {
                    LiveRequestError::Unavailable => return request.inactive().map(Some),
                    LiveRequestError::Busy => EditorIpcErrorCode::Conflict,
                    LiveRequestError::Play(PlayError::Io(error)) => match error.kind() {
                        io::ErrorKind::BrokenPipe => return request.inactive().map(Some),
                        io::ErrorKind::WouldBlock => EditorIpcErrorCode::Conflict,
                        _ => EditorIpcErrorCode::Internal,
                    },
                    _ => EditorIpcErrorCode::Internal,
                };
                return Err(EditorIpcError::new(
                    code,
                    "Could not queue the Play sample request.",
                ));
            }
        };
        self.pending = Some(PendingRead { request, sample });
        Ok(None)
    }

    /// Collects a reply after the host's regular Play poll has delivered frames.
    /// A missing or replaced session completes the outstanding read as `UnknownOutcome`.
    pub(super) fn poll(
        &mut self,
        play: Option<&mut PlayModeSession>,
    ) -> Option<EditorControlResponse> {
        let pending = self.pending.as_ref()?;
        let result = match play {
            Some(play) => match play.poll_play_sample(&pending.sample) {
                Poll::Pending => return None,
                Poll::Ready(result) => result.and_then(|sample| {
                    // A received stamp still confirms a snapshot after its process exits.
                    if matches!(pending.request, PlayRead::Status)
                        && play.leader_exited().map_err(PlayError::Io)?
                    {
                        return Ok(None);
                    }
                    Ok(Some((play.local_session_id(), sample)))
                }),
            },
            None => Err(LiveRequestError::SessionExited),
        };
        let pending = self.pending.take()?;
        Some(
            self.complete(pending.request, result)
                .unwrap_or_else(|error| EditorControlResponse::Error {
                    code: error.code,
                    message: error.message,
                }),
        )
    }

    fn complete(
        &mut self,
        request: PlayRead,
        result: Result<Option<(u64, LiveCapabilities)>, LiveRequestError>,
    ) -> Result<EditorControlResponse, EditorIpcError> {
        let (local_session_id, capabilities) = match result {
            Ok(Some(sample)) => sample,
            Ok(None) => return request.inactive(),
            Err(LiveRequestError::Rejected(
                LiveBridgeRejection::BridgeUnavailable | LiveBridgeRejection::SessionClosed,
            )) => return request.inactive(),
            Err(LiveRequestError::Rejected(LiveBridgeRejection::ResponseUnavailable)) => {
                return Err(snapshot_too_large());
            }
            Err(LiveRequestError::SessionExited) => {
                return Err(EditorIpcError::new(
                    EditorIpcErrorCode::UnknownOutcome,
                    "Play ended or was replaced before the sample could be collected.",
                ));
            }
            Err(error) => {
                return Err(EditorIpcError::new(
                    EditorIpcErrorCode::UnknownOutcome,
                    format!("Could not confirm the Play sample: {error}"),
                ));
            }
        };
        let wire_epoch = self.wire_epoch(local_session_id, capabilities.stamp.session_epoch)?;
        let fence = sample_fence(wire_epoch, capabilities.stamp);
        match request {
            PlayRead::Status => Ok(EditorControlResponse::PlayStatus {
                active: true,
                fence: Some(fence),
            }),
            PlayRead::Snapshot {
                expected,
                max_bytes,
            } => {
                expected.check(fence)?;
                let payload_json = encode_snapshot(&capabilities, max_bytes as usize)?;
                Ok(EditorControlResponse::LiveSnapshot {
                    fence,
                    payload_json,
                })
            }
        }
    }

    fn wire_epoch(
        &mut self,
        local_session_id: u64,
        runtime_epoch: u64,
    ) -> Result<u64, EditorIpcError> {
        if let Some(epoch) = &self.epoch
            && epoch.local_session_id == local_session_id
            && epoch.runtime_epoch == runtime_epoch
        {
            return Ok(epoch.wire_epoch);
        }
        static NEXT_EPOCH: AtomicU64 = AtomicU64::new(1);
        let wire_epoch = NEXT_EPOCH
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |next| {
                next.checked_add(1)
            })
            .map_err(|_| {
                EditorIpcError::new(
                    EditorIpcErrorCode::Internal,
                    "Play fence epochs are exhausted.",
                )
            })?;
        self.epoch = Some(PlayEpoch {
            local_session_id,
            runtime_epoch,
            wire_epoch,
        });
        Ok(wire_epoch)
    }
}

impl PlayRead {
    fn inactive(&self) -> Result<EditorControlResponse, EditorIpcError> {
        match self {
            Self::Status => Ok(EditorControlResponse::PlayStatus {
                active: false,
                fence: None,
            }),
            Self::Snapshot { .. } => Err(EditorIpcError::new(
                EditorIpcErrorCode::PlayInactive,
                "A ready Snapshot Play session with a live bridge is required.",
            )),
        }
    }
}

fn sample_fence(wire_epoch: u64, stamp: LiveSampleStamp) -> PlayEpochFence {
    PlayEpochFence {
        session_epoch: wire_epoch,
        control_gen: stamp.control_gen,
        fixed_tick: stamp.fixed_tick,
        sample_phase: match stamp.sample_phase {
            SamplePhase::PreFixed => PlaySamplePhaseWire::PreFixed,
            SamplePhase::PostFixed => PlaySamplePhaseWire::PostFixed,
            SamplePhase::Paused => PlaySamplePhaseWire::Paused,
            SamplePhase::PostPresent => PlaySamplePhaseWire::PostPresent,
        },
    }
}

impl PlayFence {
    fn check(self, fence: PlayEpochFence) -> Result<(), EditorIpcError> {
        for (matches, field) in [
            (
                self.session_epoch
                    .is_none_or(|value| value == fence.session_epoch),
                "session_epoch",
            ),
            (
                self.control_gen
                    .is_none_or(|value| value == fence.control_gen),
                "control_gen",
            ),
            (
                self.fixed_tick
                    .is_none_or(|value| value == fence.fixed_tick),
                "fixed_tick",
            ),
            (
                self.sample_phase
                    .is_none_or(|value| value == fence.sample_phase),
                "sample_phase",
            ),
        ] {
            if !matches {
                return Err(EditorIpcError::new(
                    EditorIpcErrorCode::FenceMismatch,
                    format!("The Play sample has a different {field}."),
                ));
            }
        }
        Ok(())
    }
}

#[derive(Serialize)]
struct SnapshotPayload<'a> {
    schema_version: u32,
    scene_revision: u64,
    startup_document: Option<DocumentId>,
    startup_scene: Option<LiveScene>,
    components: &'a [RuntimeComponentCapability],
}

fn snapshot_too_large() -> EditorIpcError {
    EditorIpcError::new(
        EditorIpcErrorCode::PayloadTooLarge,
        "The Play snapshot exceeds the byte limit.",
    )
}

fn encode_snapshot(
    capabilities: &LiveCapabilities,
    max_bytes: usize,
) -> Result<String, EditorIpcError> {
    let mut output = SnapshotBuffer {
        bytes: Vec::new(),
        max_bytes,
    };
    let payload = SnapshotPayload {
        schema_version: 1,
        scene_revision: capabilities.scene_revision,
        startup_document: capabilities.startup_document,
        startup_scene: capabilities.main_scene,
        components: &capabilities.components,
    };
    let encode_error = || {
        EditorIpcError::new(
            EditorIpcErrorCode::Internal,
            "Could not encode the Play snapshot.",
        )
    };
    runtime_wire::encode_json_to_writer(&mut output, &payload).map_err(|error| {
        if error.io_error_kind() == Some(io::ErrorKind::FileTooLarge) {
            snapshot_too_large()
        } else {
            encode_error()
        }
    })?;
    String::from_utf8(output.bytes).map_err(|_| encode_error())
}

struct SnapshotBuffer {
    bytes: Vec<u8>,
    max_bytes: usize,
}

impl io::Write for SnapshotBuffer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.max_bytes - self.bytes.len() {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        self.bytes.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
