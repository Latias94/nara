//! Typed JSON RPC contracts shared by `nara_dev_runtime`, `nara_project`, and `nara_cli`
//! for live session control and spatial diagnostics.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::events::{EventChannel, EventLevel};

mod causal;
mod mutation;
mod observe;
mod perf;
mod run;
#[cfg(any(unix, windows))]
pub mod wire;

pub use causal::{project_causal, shrink_causal};
pub use mutation::*;
pub use observe::*;
pub use perf::*;
pub use run::*;

pub const SESSION_RPC_PROTOCOL_VERSION: u32 = 1;
pub const MAX_SESSION_RPC_REQUEST_BYTES: usize = 256 * 1024;
pub const MAX_EVENT_DATA_BYTES: usize = 256 * 1024;
pub const MAX_SESSION_RPC_RESPONSE_BYTES: usize = 512 * 1024;
pub const DEFAULT_OBSERVE_SUMMARY_BYTES: u32 = 4 * 1024;
pub const MAX_OBSERVE_FOCUSED_BYTES: u32 = 16 * 1024;
pub const MAX_SYNTHETIC_INPUTS_PER_BATCH: usize = 256;
pub const MAX_ACTIONS_PER_BATCH: usize = 64;
pub const MAX_ROUTE_WAYPOINTS: usize = 256;
pub const MAX_SIGHTLINE_LANDMARKS: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionSamplePhase {
    PreFixed,
    PostFixed,
    Paused,
    PostPresent,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSampleStamp {
    pub session_epoch: u64,
    pub control_gen: u64,
    pub fixed_tick: u64,
    pub frame_index: u64,
    pub scene_revision: u64,
    pub paused: bool,
    pub sample_phase: Option<SessionSamplePhase>,
    #[serde(default)]
    pub runtime_dropped_events: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionFence {
    pub session_epoch: Option<u64>,
    pub control_gen: Option<u64>,
    pub fixed_tick: Option<u64>,
    pub sample_phase: Option<SessionSamplePhase>,
}

impl SessionFence {
    pub fn matches(self, stamp: SessionSampleStamp) -> Result<(), &'static str> {
        if self
            .session_epoch
            .is_some_and(|expected| expected != stamp.session_epoch)
        {
            return Err("session_epoch");
        }
        if self
            .control_gen
            .is_some_and(|expected| expected != stamp.control_gen)
        {
            return Err("control_gen");
        }
        if self
            .fixed_tick
            .is_some_and(|expected| expected != stamp.fixed_tick)
        {
            return Err("fixed_tick");
        }
        if self
            .sample_phase
            .is_some_and(|expected| Some(expected) != stamp.sample_phase)
        {
            return Err("sample_phase");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", rename_all = "snake_case", deny_unknown_fields)]
#[allow(
    clippy::large_enum_variant,
    reason = "Keep the existing public Observe request constructor and wire shape"
)]
pub enum SessionRpcRequest {
    Observe(ObserveRequest),
    Run(RunRequest),
    Patch(PatchRequest),
    Sync(SyncRequest),
    Checkpoint(CheckpointRequest),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionRpcResponse {
    Observe(ObserveResponse),
    Run(RunResponse),
    Patch(PatchResponse),
    Sync(ReloadSyncReceipt),
    Checkpoint(CheckpointResponse),
    Error { code: String, message: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DevEventEnvelope {
    pub channel: EventChannel,
    pub level: EventLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fixed_tick: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_index: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene_revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_json: Option<String>,
}

impl DevEventEnvelope {
    /// Runtime event payloads have no text provenance. Keep the typed channel and stamps.
    pub fn project_diagnostic(&mut self) {
        self.message = self.channel.as_str().into();
        self.code = None;
        self.scene_revision = self
            .scene_revision
            .as_ref()
            .and_then(|s| s.parse::<u64>().ok())
            .map(|n| n.to_string());
        self.data_json = self
            .data_json
            .take()
            .filter(|s| s.len() <= MAX_EVENT_DATA_BYTES)
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .map(|mut v| {
                project_causal(&mut v);
                v.to_string()
            });
    }
}
