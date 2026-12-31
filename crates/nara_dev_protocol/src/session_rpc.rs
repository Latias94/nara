//! Typed JSON RPC contracts shared by `nara_dev_runtime`, `nara_project`, and `nara_cli`
//! for live session control and spatial diagnostics.

use std::io;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::events::{EventChannel, EventLevel};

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

// ---------------------------------------------------------------------------
// Observe + Native Route Clearance + Live-Camera Sightline / hero_px
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObserveView {
    Status,
    Snapshot,
    Entities,
    Components,
    Camera,
    Ui,
    Audio,
    Animation,
    Physics,
    Materials,
    Pick,
    Perf,
    Why,
    RouteClearance,
    Sightline,
    Ai,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AiObserveMode {
    #[default]
    Summary,
    Decision,
    Spatial,
    Htn,
    Crowd,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AiObserveQuery {
    pub mode: AiObserveMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CausalDomain {
    Audio,
    Ui,
    Input,
    Lifecycle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CausalMode {
    Summary,
    Why,
    History,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CausalObserveQuery {
    pub domain: CausalDomain,
    pub mode: CausalMode,

    #[serde(default)]
    pub window: Option<u64>,

    #[serde(default)]
    pub seat: Option<u32>,

    #[serde(default)]
    pub target_id: Option<u64>,

    #[serde(default)]
    pub since: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ObserveFilter {
    pub entity_uuid: Option<String>,
    pub scene_instance: Option<u64>,
    pub component: Option<String>,
    pub name_prefix: Option<String>,
    pub camera_name: Option<String>,
    pub why_targets: Vec<String>,
    pub pick_screen_pos: Option<[f32; 2]>,
    pub route_clearance: Option<RouteClearanceQuery>,
    pub sightline: Option<SightlineQuery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai: Option<AiObserveQuery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub causal: Option<CausalObserveQuery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perf: Option<Box<PerfQuery>>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObserveRequest {
    pub view: ObserveView,
    #[serde(default)]
    pub filter: ObserveFilter,
    #[serde(default)]
    pub fence: Option<SessionFence>,
    #[serde(default)]
    pub max_bytes: Option<u32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ObserveResponse {
    pub stamp: SessionSampleStamp,
    pub view: ObserveView,
    pub truncated: bool,
    pub total_items: usize,
    pub data: Value,
}

#[test]
fn ai_observation_wire_contract() {
    use serde_json::{from_value, json, to_value};
    assert_eq!(to_value(ObserveView::Ai).unwrap(), "ai");
    assert!(
        to_value(ObserveFilter::default())
            .unwrap()
            .get("ai")
            .is_none()
    );
    for mode in ["summary", "decision", "spatial", "htn", "crowd"] {
        let query = json!({"mode": mode, "agent_id": u64::MAX, "limit": 0});
        let filter: ObserveFilter = from_value(json!({"ai": query})).unwrap();
        assert_eq!(to_value(filter.ai.unwrap()).unwrap(), query);
    }
    assert!(from_value::<ObserveFilter>(json!({"ai": {"mode": "htn", "extra": 1}})).is_err());
}

fn default_sample_step() -> f32 {
    0.5
}
fn default_foot_radius() -> f32 {
    0.35
}
fn default_step_height() -> f32 {
    0.45
}
fn default_agent_height() -> f32 {
    1.8
}
fn default_max_drop() -> f32 {
    0.6
}
fn default_ground_probe_depth() -> f32 {
    4.0
}
fn default_reference_height_px() -> f32 {
    720.0
}
fn default_target_height() -> f32 {
    1.7
}

/// Evaluates ground continuity, step transitions, headroom, and body clearance along a 3D route.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteClearanceQuery {
    pub waypoints: Vec<[f32; 3]>,
    #[serde(default = "default_sample_step")]
    pub sample_step: f32,
    #[serde(default = "default_foot_radius")]
    pub foot_radius: f32,
    #[serde(default = "default_step_height")]
    pub step_height: f32,
    #[serde(default = "default_agent_height")]
    pub agent_height: f32,
    #[serde(default = "default_max_drop")]
    pub max_drop: f32,
    #[serde(default = "default_ground_probe_depth")]
    pub ground_probe_depth: f32,
    #[serde(default)]
    pub exclude_entities: Vec<String>,
}

impl RouteClearanceQuery {
    pub fn validate(&self) -> Result<(), String> {
        if self.waypoints.len() < 2 || self.waypoints.len() > MAX_ROUTE_WAYPOINTS {
            return Err(format!(
                "waypoints must contain 2..={MAX_ROUTE_WAYPOINTS} points"
            ));
        }
        if self
            .waypoints
            .iter()
            .any(|p| !p.iter().all(|v| v.is_finite()))
        {
            return Err("waypoints must be finite".into());
        }
        if !self.sample_step.is_finite() || self.sample_step <= 0.02 {
            return Err("sample_step must be finite and > 0.02".into());
        }
        if !self.foot_radius.is_finite() || self.foot_radius <= 0.0 {
            return Err("foot_radius must be finite and > 0".into());
        }
        if !self.step_height.is_finite() || self.step_height < 0.0 {
            return Err("step_height must be finite and >= 0".into());
        }
        if !self.agent_height.is_finite() || self.agent_height <= 0.0 {
            return Err("agent_height must be finite and > 0".into());
        }
        if !self.max_drop.is_finite() || self.max_drop < 0.0 {
            return Err("max_drop must be finite and >= 0".into());
        }
        if !self.ground_probe_depth.is_finite() || self.ground_probe_depth <= 0.0 {
            return Err("ground_probe_depth must be finite and > 0".into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RouteClearanceIssue {
    pub segment_index: usize,
    pub sample_index: usize,
    pub position: [f32; 3],
    pub measured: f32,
    pub limit: f32,
    pub blocker_entity: Option<String>,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RouteClearanceReport {
    pub pass: bool,
    pub sample_count: usize,
    pub worst_step_delta: f32,
    pub min_headroom: Option<f32>,
    pub gaps: Vec<RouteClearanceIssue>,
    pub step_violations: Vec<RouteClearanceIssue>,
    pub headroom_intrusions: Vec<RouteClearanceIssue>,
    pub body_collisions: Vec<RouteClearanceIssue>,
}

/// Evaluates camera sightlines to a character's 3-point body (feet/waist/head), projected
/// `hero_px` height normalized to 720p, and optional landmark visibility.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SightlineQuery {
    #[serde(default)]
    pub camera_name: Option<String>,
    pub target_entity: String,
    #[serde(default = "default_target_height")]
    pub target_height: f32,
    #[serde(default)]
    pub landmark_entities: Vec<String>,
    #[serde(default = "default_reference_height_px")]
    pub reference_height_px: f32,
}

impl SightlineQuery {
    pub fn validate(&self) -> Result<(), String> {
        if self.target_entity.trim().is_empty() {
            return Err("target_entity must be non-empty".into());
        }
        if !self.target_height.is_finite() || self.target_height <= 0.0 {
            return Err("target_height must be finite and > 0".into());
        }
        if !self.reference_height_px.is_finite() || self.reference_height_px <= 0.0 {
            return Err("reference_height_px must be finite and > 0".into());
        }
        if self.landmark_entities.len() > MAX_SIGHTLINE_LANDMARKS {
            return Err(format!(
                "landmark_entities exceeds limit of {MAX_SIGHTLINE_LANDMARKS}"
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SightlinePointSample {
    pub label: String,
    pub world_pos: [f32; 3],
    pub screen_pos: Option<[f32; 2]>,
    pub in_frustum: bool,
    pub clear: bool,
    pub blocker_entity: Option<String>,
    pub blocker_distance: Option<f32>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LandmarkSightline {
    pub entity: String,
    pub in_frustum: bool,
    pub clear: bool,
    pub screen_pos: Option<[f32; 2]>,
    pub blocker_entity: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SightlineReport {
    pub camera_name: String,
    pub target_entity: String,
    pub target_in_frustum: bool,
    pub viewport_height_px: f32,
    pub hero_px_actual: f32,
    pub hero_px_720p: f32,
    pub screen_rect: Option<[f32; 4]>,
    pub body_points: Vec<SightlinePointSample>,
    pub all_clear: bool,
    pub any_clear: bool,
    pub landmarks: Vec<LandmarkSightline>,
}

// ---------------------------------------------------------------------------
// Run (Deterministic Batch Stepping, Synthetic Input & RuntimeAction)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum SyntheticInputKind {
    TouchStart {
        window: u64,
        device: u64,
        contact: u64,
        #[serde(default)]
        incarnation: Option<u64>,
        x: f32,
        y: f32,
        #[serde(default)]
        force: Option<f32>,
    },

    TouchMove {
        window: u64,
        device: u64,
        contact: u64,
        #[serde(default)]
        incarnation: Option<u64>,
        x: f32,
        y: f32,
        #[serde(default)]
        force: Option<f32>,
    },

    TouchEnd {
        window: u64,
        device: u64,
        contact: u64,
        #[serde(default)]
        incarnation: Option<u64>,
        x: f32,
        y: f32,
    },

    TouchCancel {
        window: u64,
        device: u64,
        contact: u64,
        #[serde(default)]
        incarnation: Option<u64>,
    },

    ImeBegin {
        window: u64,
        composition: u64,
    },

    ImePreedit {
        window: u64,
        composition: u64,
        text: String,
        #[serde(default)]
        cursor: Option<[u32; 2]>,
    },

    ImeCommit {
        window: u64,
        composition: u64,
        text: String,
    },

    ImeCancel {
        window: u64,
        composition: u64,
    },

    GamepadConnect {
        gamepad: u64,
    },

    GamepadDisconnect {
        gamepad: u64,
    },

    WindowFocus {
        window: u64,
    },

    WindowBlur {
        window: u64,
    },

    ViewportMetricsChanged {
        window: u64,
        metrics: SyntheticViewportMetrics,
    },

    KeyDown {
        code: String,
        #[serde(default)]
        text: Option<String>,
    },
    KeyUp {
        code: String,
    },
    Text {
        text: String,
    },
    PointerMove {
        x: f32,
        y: f32,
    },
    PointerDown {
        button: String,
        x: f32,
        y: f32,
    },
    PointerUp {
        button: String,
        x: f32,
        y: f32,
    },
    PointerScroll {
        dx: f32,
        dy: f32,
    },
    GamepadButton {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gamepad: Option<u64>,
        button: String,
        pressed: bool,
    },
    GamepadAxis {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gamepad: Option<u64>,
        axis: String,
        value: f32,
    },
    SemanticUiClick {
        node_id: String,
        #[serde(default)]
        surface_id: Option<String>,
    },
    SemanticUiText {
        node_id: String,
        text: String,
        #[serde(default)]
        surface_id: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyntheticViewportMetrics {
    pub physical_width: u32,
    pub physical_height: u32,
    pub scale_factor: f64,
    pub safe_area_px: [f32; 4],
    pub visible_rect: [f64; 4],

    #[serde(default)]
    pub ime_occlusion: Option<[f64; 4]>,

    pub keyboard_mode: SyntheticKeyboardMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum SyntheticKeyboardMode {
    Unknown,
    Hidden,
    Resized,
    Overlay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DevelopmentActionClass {
    Gameplay,
    LifecycleFault,
}
pub fn classify_dev_action(action_id: &str) -> DevelopmentActionClass {
    match action_id {
        "test.surface_lost"
        | "test.device_lost"
        | "test.application_suspend"
        | "test.application_resume"
        | "test.audio_interrupted"
        | "test.audio_resume"
        | "test.memory_pressure" => DevelopmentActionClass::LifecycleFault,
        _ => DevelopmentActionClass::Gameplay,
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TickInputEvent {
    #[serde(default)]
    pub tick_offset: u32,
    #[serde(default)]
    pub seat: u32,
    pub kind: SyntheticInputKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TickActionCall {
    #[serde(default)]
    pub tick_offset: u32,
    pub action_id: String,
    #[serde(default)]
    pub args: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StepUntilCondition {
    FixedTick {
        target: u64,
    },
    ActionQueueIdle,
    ReloadIdle,
    EntityFieldEquals {
        entity: String,
        component: String,
        path: String,
        value: Value,
    },
    AnimationState {
        entity: String,
        #[serde(default)]
        clip: Option<String>,
        #[serde(default)]
        playing: Option<bool>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum RunOp {
    StepFixed {
        ticks: u32,
        #[serde(default)]
        inputs: Vec<TickInputEvent>,
        #[serde(default)]
        actions: Vec<TickActionCall>,
    },
    StepUntil {
        max_ticks: u32,
        condition: StepUntilCondition,
        #[serde(default)]
        inputs: Vec<TickInputEvent>,
        #[serde(default)]
        actions: Vec<TickActionCall>,
    },
    HostFrame {
        #[serde(default)]
        inputs: Vec<TickInputEvent>,
    },
    Input {
        inputs: Vec<TickInputEvent>,
    },
    Action {
        action_id: String,
        #[serde(default)]
        args: Map<String, Value>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunRequest {
    pub lease_id: u64,
    pub op: RunOp,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct InputReceipt {
    pub index: usize,
    pub tick: u64,
    pub accepted: bool,
    pub consumed_by_ui: bool,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ActionReceipt {
    pub index: usize,
    pub tick: u64,
    pub action_id: String,
    pub ok: bool,
    pub value: Option<Value>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReplayActionRecord {
    pub tick: u64,
    pub order: u32,
    #[serde(deserialize_with = "gameplay_action_id")]
    pub action_id: String,
    pub args: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunResponse {
    pub stamp: SessionSampleStamp,
    pub ticks_executed: u32,
    pub condition_met: Option<bool>,
    pub input_receipts: Vec<InputReceipt>,
    pub action_receipts: Vec<ActionReceipt>,
    pub replay_records: Vec<ReplayActionRecord>,
}

// ---------------------------------------------------------------------------
// Patch (Full-Fence Live Writes, Safe Paused Same-Tick Revert & Caller Dedup)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchOperationKey {
    pub session_epoch: u64,
    pub caller_id: u64,
    pub op_id: u64,
    #[serde(default)]
    pub request_digest: Option<[u8; 32]>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchAtomicity {
    #[default]
    AllOrNothing,
    Batch,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchFieldEdit {
    pub scene_instance: Option<u64>,
    pub entity: String,
    pub component: String,
    pub path: String,
    pub value: Value,
    #[serde(default)]
    pub expected_value: Option<Value>,
    #[serde(default)]
    pub expected_field_version: Option<u64>,
}

/// Globally unique live identity for one instance inside a `MultiMesh3d` entity.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultiMeshInstanceAddress {
    pub session_epoch: u64,
    pub scene_instance: u64,
    pub entity_uuid: String,
    pub instance_index: u32,
    pub instance_revision: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum PatchOp {
    FieldWrite {
        key: PatchOperationKey,
        #[serde(default)]
        fence: SessionFence,
        #[serde(default)]
        expected_revision: Option<u64>,
        #[serde(default)]
        atomicity: PatchAtomicity,
        edits: Vec<PatchFieldEdit>,
    },
    MultiMeshWrite {
        key: PatchOperationKey,
        #[serde(default)]
        fence: SessionFence,
        target: MultiMeshInstanceAddress,
        #[serde(default)]
        transform: Option<[f32; 16]>,
        #[serde(default)]
        color: Option<[f32; 4]>,
        #[serde(default)]
        custom: Option<[f32; 4]>,
    },
    FieldRevert {
        key: PatchOperationKey,
        target_operation: PatchOperationKey,
        #[serde(default)]
        fence: SessionFence,
    },
    LookupOp {
        key: PatchOperationKey,
    },
}

impl PatchOp {
    /// Deterministic BLAKE3 digest over the canonical operation payload, excluding the
    /// operation's own `key.request_digest` field so callers can compute and embed it cleanly.
    pub fn digest(&self) -> io::Result<[u8; 32]> {
        let mut canonical = self.clone();
        match &mut canonical {
            Self::FieldWrite { key, .. }
            | Self::MultiMeshWrite { key, .. }
            | Self::FieldRevert { key, .. }
            | Self::LookupOp { key } => {
                key.request_digest = None;
            }
        }
        let bytes = serde_json::to_vec(&canonical)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
        Ok(*blake3::hash(&bytes).as_bytes())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchRequest {
    pub lease_id: u64,
    pub op: PatchOp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchOutcomeStatus {
    Applied,
    Reverted,
    Rejected,
    Recorded,
    NotFoundOrExpired,
    Expired,
    AlreadyReverted,
    StaleRevision,
    DigestMismatch,
    SessionMismatch,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldVersionEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scene_instance: Option<u64>,
    pub entity: String,
    pub component: String,
    pub path: String,
    pub field_version: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PatchResponse {
    pub stamp: SessionSampleStamp,
    pub status: PatchOutcomeStatus,
    pub committed_prefix: u32,
    pub failed_index: Option<u32>,
    pub error: Option<String>,
    pub field_versions: Vec<FieldVersionEntry>,
}

// ---------------------------------------------------------------------------
// Sync (5-Layer Reload Proof Receipt: Request -> Product -> Consumer -> Renderer -> Output)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReloadSyncStage {
    Observed,
    Applied,
    Presented,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReloadSyncStatus {
    Ok,
    Partial,
    Rejected,
    TimedOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReloadSyncReason {
    UnsupportedMode,
    Unchanged,
    SnapshotOverride,
    Superseded,
    Deferred,
    ConsumerRejected,
    RendererFallback,
    DeviceLost,
    Timeout,
    MissingWatcher,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReloadProductProof {
    pub source_id: String,
    pub product_ref: String,
    pub published_version: Option<u64>,
    pub status: ReloadSyncStatus,
    pub reason: Option<ReloadSyncReason>,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReloadConsumerProof {
    pub consumer_id: u64,
    pub kind: String,
    pub accepted: bool,
    pub reason: Option<ReloadSyncReason>,
    pub detail: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReloadSyncReceipt {
    pub request_id: u64,
    pub target_stage: ReloadSyncStage,
    pub reached_stage: Option<ReloadSyncStage>,
    pub status: ReloadSyncStatus,
    pub reason: Option<ReloadSyncReason>,
    pub input_generation: u64,
    pub products: Vec<ReloadProductProof>,
    pub consumers: Vec<ReloadConsumerProof>,
    pub renderer_generation: Option<u64>,
    pub output_frame_index: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SyncRequest {
    pub lease_id: u64,
    pub target_stage: ReloadSyncStage,
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

// ---------------------------------------------------------------------------
// Checkpoint (Honest Admission-Gated Same-World Rollback)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum CheckpointOp {
    Capabilities,
    Capture {
        #[serde(default)]
        label: Option<String>,
    },
    Rollback {
        checkpoint_id: u64,
    },
    Drop {
        checkpoint_id: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointRequest {
    pub lease_id: Option<u64>,
    pub op: CheckpointOp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncompatiblePluginInfo {
    pub plugin_id: String,
    pub compatibility: String,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackAdmissionReport {
    pub admitted: bool,
    pub registered_checkpoints: usize,
    pub world_tainted: bool,
    pub incompatible_plugins: Vec<IncompatiblePluginInfo>,
    pub unknown_plugins: Vec<String>,
    #[serde(default)]
    pub uncovered_checkpointable_plugins: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckpointOutcomeStatus {
    Capabilities,
    Captured,
    Restored,
    Dropped,
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointResponse {
    pub stamp: SessionSampleStamp,
    pub status: CheckpointOutcomeStatus,
    pub checkpoint_id: Option<u64>,
    pub admission: RollbackAdmissionReport,
    pub reason: Option<String>,
    pub recommend_disposable_session: bool,
}

// ---------------------------------------------------------------------------
// Streamed Runtime Event Envelope (TOPIC_EVENTS)
// ---------------------------------------------------------------------------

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

// Only RuntimeAction replay records are classified. Resolved InputAction names remain opaque.
fn gameplay_action_id<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let id = String::deserialize(d)?;
    if classify_dev_action(&id) == DevelopmentActionClass::LifecycleFault {
        return Err(serde::de::Error::custom(
            "lifecycle fault in gameplay replay",
        ));
    }
    Ok(id)
}

/// Project untrusted provider data before buffering, recording or reducing it. Both keys
/// and string values are closed sets. In particular a numeric-looking field is not a
/// license to carry an arbitrary label or a map keyed by a user identifier.
pub fn project_causal(value: &mut Value) {
    fn project(v: &mut Value) -> bool {
        match v {
            Value::String(s) => matches!(
                s.as_str(),
                "headless"
                    | "offscreen"
                    | "windowed"
                    | "paused"
                    | "post_fixed"
                    | "post_present"
                    | "status"
                    | "snapshot"
                    | "entities"
                    | "components"
                    | "camera"
                    | "animation"
                    | "physics"
                    | "materials"
                    | "pick"
                    | "perf"
                    | "why"
                    | "route_clearance"
                    | "sightline"
                    | "ai"
                    | "idle"
                    | "mode_a_arena"
                    | "mode_b_authoritative"
                    | "mode_c_relay"
                    | "connecting"
                    | "in_game"
                    | "resyncing"
                    | "disconnected"
                    | "poisoned"
                    | "ui"
                    | "audio"
                    | "input"
                    | "lifecycle"
                    | "provider_unavailable"
                    | "target_unavailable"
                    | "history_unavailable"
                    | "no_target"
                    | "consumed"
                    | "blocked"
                    | "rejected"
                    | "modal_scope"
                    | "group_limit"
                    | "eligible"
                    | "disabled"
                    | "Idle"
                    | "Playing"
                    | "Paused"
                    | "Stopped"
                    | "Finished"
                    | "Virtual"
                    | "Failed"
                    | "WaitingForClip"
                    | "Device"
                    | "Mock"
            ),
            Value::Array(rows) => {
                rows.retain_mut(project);
                true
            }
            Value::Object(o) => {
                o.retain(|k, v| {
                    matches!(
                        k.as_str(),
                        "readiness"
                            | "active_mode"
                            | "simulation_ready"
                            | "content_ready"
                            | "first_output_ready"
                            | "output_applicable"
                            | "stamp"
                            | "session_epoch"
                            | "control_gen"
                            | "scene_revision"
                            | "sample_phase"
                            | "runtime_dropped_events"
                            | "views"
                            | "admitted"
                            | "registered_checkpoints"
                            | "world_tainted"
                            | "incompatible_plugins"
                            | "uncovered_checkpointable_plugins"
                            | "unknown_plugins"
                            | "ok"
                            | "state_digest"
                            | "cameras"
                            | "ui_surfaces"
                            | "animation_warnings"
                            | "perf"
                            | "available"
                            | "domain"
                            | "reason"
                            | "why"
                            | "summary"
                            | "history"
                            | "rows"
                            | "candidates"
                            | "preview"
                            | "total_items"
                            | "truncated"
                            | "since"
                            | "next_cursor"
                            | "target_id"
                            | "event_id"
                            | "window"
                            | "seat"
                            | "id"
                            | "count"
                            | "code"
                            | "sequence"
                            | "frame_index"
                            | "fixed_tick"
                            | "kind"
                            | "outcome"
                            | "decision"
                            | "generations"
                            | "generation"
                            | "rect"
                            | "clip_rect"
                            | "visible_rect"
                            | "extent"
                            | "flags"
                            | "state"
                            | "elapsed_ms"
                            | "transition_seq"
                            | "network"
                            | "mode"
                            | "health"
                            | "local_tick"
                            | "settled_tick"
                            | "rollback_count"
                            | "max_rollback_depth"
                            | "desync_count"
                            | "rtt_ms"
                            | "packet_loss_pct"
                            | "peer_count"
                            | "total_replay_steps"
                            | "tx_bytes_per_sec"
                            | "rx_bytes_per_sec"
                            | "aoi_visible_entities"
                            | "aoi_quarantined_entities"
                            | "physics_soft_reconciles"
                            | "physics_hard_rollbacks"
                            | "physics_wakes"
                            | "ai_settled_effects"
                            | "trace_frames_retained"
                            | "peers"
                            | "components"
                            | "peer_id"
                            | "connected"
                            | "jitter_ms"
                            | "ack_lag_ticks"
                            | "quarantined_entities"
                            | "component_id"
                            | "updates_sent"
                            | "updates_received"
                            | "bytes_sent"
                            | "bytes_received"
                            | "entity_count"
                            | "fixed_dt"
                            | "frame"
                            | "real_dt"
                            | "residency"
                            | "meshes"
                            | "materials"
                            | "images"
                            | "lifecycle"
                            | "lifecycle_metrics"
                            | "application"
                            | "gpu"
                            | "audio"
                            | "surface"
                            | "phase"
                            | "attempt"
                            | "attempts"
                            | "retry_after_ms"
                            | "next_retry_ms"
                            | "overwritten"
                            | "window_generation"
                            | "surface_generation"
                            | "geometry_revision"
                            | "gpu_epoch"
                            | "audio_epoch"
                            | "pressure"
                            | "focused"
                            | "occluded"
                            | "input"
                            | "input_metrics"
                            | "active_device"
                            | "gamepad"
                            | "layout"
                            | "confirm"
                            | "binding_revision"
                            | "contexts"
                            | "context_id"
                            | "priority"
                            | "policy"
                            | "last_action"
                            | "action_id"
                            | "buffers"
                            | "pending"
                            | "expired"
                            | "discarded"
                            | "capture"
                            | "pointer"
                            | "touches"
                            | "remapping"
                            | "haptics"
                            | "capability"
                            | "supported"
                            | "active"
                            | "device"
                            | "control"
                            | "raw_value"
                            | "calibrated_value"
                            | "binding_id"
                            | "winning_context_id"
                            | "consumed_by"
                            | "trigger_phase"
                            | "fixed_action_emitted"
                            | "stage"
                            | "ui"
                            | "surface_id"
                            | "surfaces"
                            | "nodes"
                            | "node_count"
                            | "ui_id"
                            | "parent_id"
                            | "node_id"
                            | "layout_revision"
                            | "scale_factor"
                            | "logical_width"
                            | "logical_height"
                            | "visible"
                            | "interactive"
                            | "clipped_text"
                            | "depth"
                            | "focus"
                            | "scope_id"
                            | "trapped"
                            | "restore_node_id"
                            | "modal_depth"
                            | "virtualization"
                            | "visible_items"
                            | "mounted_items"
                            | "pinned_items"
                            | "first_visible"
                            | "ime"
                            | "enabled"
                            | "composing"
                            | "candidate_valid"
                            | "client_current"
                            | "presentation"
                            | "geometry_valid"
                            | "presentation_sequence"
                            | "binding_diagnostics"
                            | "blocking_scope_id"
                            | "materialized"
                            | "top_interactive_id"
                            | "requested_geometry"
                            | "current_geometry"
                            | "presented_geometry"
                            | "consumed_by_scope"
                            | "rank"
                            | "eligible"
                            | "transport"
                            | "sample_rate"
                            | "rendered_frame"
                            | "estimated_audible_frame"
                            | "estimated_latency_ms"
                            | "voices"
                            | "physical"
                            | "virtual_voices"
                            | "retiring"
                            | "promotions"
                            | "demotions"
                            | "stolen"
                            | "rejected"
                            | "master"
                            | "pre_limiter_peak"
                            | "post_limiter_peak"
                            | "gain_reduction_db"
                            | "nonfinite_samples"
                            | "hard_clip_samples"
                            | "limiter_delay_frames"
                            | "realtime"
                            | "command_capacity"
                            | "command_backlog"
                            | "command_high_watermark"
                            | "late_commands"
                            | "rejected_commands"
                            | "retirement_backlog"
                            | "underruns"
                            | "underrun_frames"
                            | "buffered_frames"
                            | "target_buffer_frames"
                            | "music"
                            | "state_id"
                            | "pending_id"
                            | "transition_frame"
                            | "beat"
                            | "bar"
                            | "rollback"
                            | "confirmed_tick"
                            | "deduplicated"
                            | "cancelled"
                            | "duplicate_starts"
                            | "grace_fades"
                            | "acoustics"
                            | "ray_budget"
                            | "rays_used"
                            | "deferred"
                            | "active_zones"
                            | "wet_sends"
                            | "requested_frame"
                            | "request_id"
                            | "voice"
                            | "victim"
                            | "group_limit"
                            | "active_in_group"
                            | "candidate_gain_db"
                            | "bus_id"
                            | "sidechain_bus_id"
                            | "threshold_db"
                            | "detector_db"
                            | "attack_frames"
                            | "release_frames"
                            | "players"
                            | "playing"
                            | "listeners"
                            | "entity"
                            | "volume"
                            | "spatial_2d"
                            | "spatial_3d"
                            | "buses"
                            | "paused"
                            | "peak"
                            | "output"
                            | "physical_voices"
                            | "pcm"
                            | "frames"
                            | "sampled_frames"
                            | "profile"
                    ) && match k.as_str() {
                        "rect" | "clip_rect" | "visible_rect" => {
                            v.is_null()
                                || v.as_array()
                                    .is_some_and(|a| a.len() == 4 && a.iter().all(Value::is_number))
                        }
                        "generations" | "voice" | "victim" | "extent" | "peak" | "state_digest"
                            if v.is_array() =>
                        {
                            v.as_array()
                                .is_some_and(|a| a.iter().all(|v| v.is_null() || v.is_number()))
                        }
                        "why" => v.is_object() && project(v),
                        _ => project(v),
                    }
                });
                true
            }
            _ => true,
        }
    }
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }
    project(value);
}

/// One reduction step, shared by the session envelope and the escaped MCP envelope.
/// Structural arrays, decisions and generation identities are indivisible.
pub fn shrink_causal(data: &mut Value) -> bool {
    fn reduce(v: &mut Value, keys: &[&str], rows: bool) -> bool {
        let Some(obj) = v.as_object_mut() else {
            return false;
        };
        for &k in keys {
            if rows {
                if let Some(a) = obj.get_mut(k).and_then(Value::as_array_mut)
                    && !a.is_empty()
                {
                    a.truncate(a.len() / 2);
                    return true;
                }
            } else if obj.remove(k).is_some() {
                return true;
            }
        }
        obj.values_mut().any(|child| reduce(child, keys, rows))
    }
    reduce(data, &["history"], true)
        || reduce(
            data,
            &[
                "candidates",
                "rows",
                "players",
                "buses",
                "contexts",
                "surfaces",
                "nodes",
                "binding_diagnostics",
            ],
            true,
        )
        || reduce(data, &["preview", "pcm"], false)
        || reduce(
            data,
            &[
                "acoustics",
                "music",
                "rollback",
                "haptics",
                "capture",
                "virtualization",
                "binding_diagnostics",
                "realtime",
                "master",
                "surfaces",
                "contexts",
                "players",
                "buses",
                "nodes",
            ],
            false,
        )
}

/// Reserve trusted metadata and replay arguments before invoking mutable providers.
pub struct RunBudget {
    remaining: usize,
}
impl RunBudget {
    pub fn reserve(inputs: usize, actions: &[TickActionCall]) -> Option<Self> {
        let mut remaining = MAX_SESSION_RPC_RESPONSE_BYTES
            .checked_sub(inputs.checked_mul(256)?.checked_add(4096)?)?;
        for call in actions {
            // Both the trusted receipt and replay record carry the escaped identifier.
            let id = serde_json::to_vec(&call.action_id).ok()?.len();
            let args = serde_json::to_vec(&call.args).ok()?.len();
            remaining = remaining
                .checked_sub(512)?
                .checked_sub(id.checked_mul(2)?)?
                .checked_sub(args)?;
        }
        Some(Self { remaining })
    }
    pub fn fit(&mut self, receipt: &mut ActionReceipt) {
        if let Some(value) = &receipt.value {
            let size = serde_json::to_vec(value).map_or(usize::MAX, |v| v.len());
            if size > self.remaining {
                receipt.value = None;
            } else {
                self.remaining -= size;
            }
        }
    }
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

// ---------------------------------------------------------------------------
// Wire Helpers (NDC1 Framing)
// ---------------------------------------------------------------------------

#[cfg(any(unix, windows))]
pub mod wire {
    use super::*;
    use crate::dev_channel::{
        DevChannelFrame, DevFrameEncoding, DevFrameKind, TOPIC_EVENTS, TOPIC_SESSION_RPC,
    };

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
        serde_json::from_slice(&frame.payload)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PerfQuery {
    pub frame_sequence: Option<u64>,
    pub limit: Option<usize>,
    pub budget: Option<nara_telemetry::PerfBudgetSpec>,
    pub mode: Option<PerfMode>,
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PerfMode {
    Summary,
    Hitch,
    Frame,
    Cpu,
    Gpu,
    Budget,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PerfGpuScope {
    pub ticket: nara_telemetry::SubmissionTicket,
    pub index: u16,
    pub parent: Option<u16>,
    pub start_ns: u64,
    pub duration_ns: u64,
    pub exclusive_ns: Option<u64>,
    pub has_missing_children: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PerfGpuTree {
    pub ticket: nara_telemetry::SubmissionTicket,
    pub complete: bool,
    pub dropped_scopes: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PerfObservation {
    pub sample: nara_telemetry::FrameSample,
    pub report: nara_telemetry::PerfBudgetReport,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spans: Vec<nara_telemetry::SpanRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_scopes: Vec<PerfGpuScope>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub gpu_trees: Vec<PerfGpuTree>,
}
impl PerfObservation {
    pub fn from_capture(c: &nara_telemetry::PerfCapture, q: &PerfQuery) -> Option<Self> {
        let sample = *c
            .frames
            .iter()
            .rev()
            .find(|f| q.frame_sequence.is_none_or(|n| n == f.key.sequence))?;
        let report = nara_telemetry::evaluate_budget(
            c,
            &q.budget
                .clone()
                .unwrap_or_else(nara_telemetry::PerfBudgetSpec::realtime),
        );
        Some(Self {
            sample,
            report,
            spans: vec![],
            gpu_scopes: vec![],
            gpu_trees: vec![],
        })
    }
}
pub use nara_telemetry::EngineHealthSnapshot;

/// Preserve only typed, label-free profiler and health evidence through both trust boundaries.
pub fn project_perf(value: &mut Value) {
    let perf = value
        .as_object_mut()
        .and_then(|o| o.remove("profiler"))
        .and_then(|v| serde_json::from_value::<PerfObservation>(v).ok());
    let health = value
        .as_object_mut()
        .and_then(|o| o.remove("health"))
        .and_then(|v| {
            serde_json::from_value::<EngineHealthSnapshot>(v)
                .ok()
                .filter(|h| h.validate().is_ok())
        });
    project_causal(value);
    if let Some(p) = perf {
        value["profiler"] = serde_json::json!(p);
    }
    if let Some(h) = health {
        value["health"] = serde_json::json!(h);
    }
}
/// Drop optional detail before either required health or network summary.
pub fn shrink_perf_summary(data: &mut Value) -> bool {
    let Some(o) = data.as_object_mut() else {
        return false;
    };
    if let Some(key) = o
        .iter()
        .find(|(k, v)| !matches!(k.as_str(), "network" | "health" | "profiler") || v.is_null())
        .map(|(k, _)| k.clone())
    {
        o.remove(&key);
        return true;
    }
    if let Some(p) = o.get_mut("profiler").and_then(Value::as_object_mut)
        && p.remove("sample").is_some()
    {
        return true;
    }
    o.get("health")
        .is_some_and(|h| h.as_object().is_some_and(|fields| !fields.is_empty()))
        && o.remove("profiler").is_some()
}

pub fn shrink_perf(data: &mut Value) -> bool {
    for path in [
        "/profiler/spans",
        "/profiler/gpu_scopes",
        "/profiler/gpu_trees",
        "/profiler/report/hitches",
        "/profiler/report/checks",
    ] {
        if let Some(v) = data.pointer_mut(path).and_then(Value::as_array_mut)
            && !v.is_empty()
        {
            v.truncate(v.len() / 2);
            return true;
        }
    }
    false
}
