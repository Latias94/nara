//! Extended worker JSON, also readable by the protocol v1 consumer.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbePlacementPlan {
    pub uniform_scale: f32,
    pub pivot_offset: [f32; 3],
    pub fitted_min: [f32; 3],
    pub fitted_max: [f32; 3],
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeReport {
    pub protocol_version: u32,
    pub status: ProbeStatus,
    pub path: String,
    pub detected_kind: String,
    pub file_bytes: u64,
    pub closure_bytes: u64,
    pub closure_files: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_breach: Option<ProbeLimitBreach>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ProbeModelFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<ProbeImageFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<ProbeAudioFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sprite_animation: Option<ProbeSpriteAnimFacts>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub animation: Option<ProbeAnimationFacts>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<ProbeDiagnostic>,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProbeModelFacts {
    pub rest_bounds: Option<[[f32; 3]; 2]>,
    pub recommended_placement: Option<ProbePlacementPlan>,
    pub lod0_triangles: u64,
    pub missing_base_color_textures: usize,
    pub degenerate_uv_triangles: usize,
    pub missing_texcoord_primitives: usize,
    pub duplicate_geometry_groups: usize,
    pub unchecked_primitives: usize,
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gltf_version: Option<String>,
    pub scene_count: usize,
    pub node_count: usize,
    pub mesh_count: usize,
    pub primitive_count: usize,
    pub material_count: usize,
    pub texture_count: usize,
    pub skin_count: usize,
    pub vertex_count: u64,
    pub index_count: u64,
    pub triangle_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds_min: Option<[f32; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bounds_max: Option<[f32; 3]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skeletons: Vec<ProbeSkeletonFacts>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clips: Vec<ProbeClipFacts>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub material_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub companion_uris: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub animation_preflight_issues: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeSkeletonFacts {
    pub name: Option<String>,
    #[serde(default)]
    pub rig_convention: Option<String>,
    #[serde(default)]
    pub matched_humanoid_bones: Vec<String>,
    #[serde(default)]
    pub missing_core_humanoid_bones: Vec<String>,
    pub joint_count: usize,
    pub root_joint: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub joints: Vec<ProbeJointNode>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeClipFacts {
    pub name: Option<String>,
    pub channel_count: usize,
    pub sampler_count: usize,
    #[serde(default)]
    pub duration_secs: f32,
    pub duration_seconds: f32,
    pub has_root_motion: bool,
    pub targeted_nodes: usize,
}
