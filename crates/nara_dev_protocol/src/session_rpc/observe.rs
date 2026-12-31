use super::{
    MAX_ROUTE_WAYPOINTS, MAX_SIGHTLINE_LANDMARKS, PerfQuery, SessionFence, SessionSampleStamp,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
