//! Wire contracts and hard safety caps for the isolated untrusted asset probe worker.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const PROBE_PROTOCOL_VERSION: u32 = 1;

/// Hard untrusted media inspection limits (ADR-011 §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeLimits {
    pub max_main_file_bytes: u64,
    pub max_closure_bytes: u64,
    pub max_closure_files: usize,
    pub max_gltf_json_bytes: usize,
    pub max_gltf_json_depth: usize,
    pub max_gltf_nodes: usize,
    pub max_gltf_primitives: usize,
    pub max_gltf_vertices: u64,
    pub max_gltf_indices: u64,
    pub max_image_bytes: u64,
    pub max_image_dimension: u32,
    pub max_image_texels: u64,
    pub max_decoded_buffer_bytes: u64,
    pub max_worker_ram_bytes: u64,
    pub worker_cpu_secs: u64,
    pub worker_wall_secs: u64,
    pub max_report_bytes: usize,
}

impl ProbeLimits {
    pub const DEFAULT: Self = Self {
        max_main_file_bytes: 64 * 1024 * 1024,
        max_closure_bytes: 128 * 1024 * 1024,
        max_closure_files: 64,
        max_gltf_json_bytes: 8 * 1024 * 1024,
        max_gltf_json_depth: 64,
        max_gltf_nodes: 16_384,
        max_gltf_primitives: 4_096,
        max_gltf_vertices: 1_000_000,
        max_gltf_indices: 3_000_000,
        max_image_bytes: 16 * 1024 * 1024,
        max_image_dimension: 8_192,
        max_image_texels: 16_777_216,
        max_decoded_buffer_bytes: 256 * 1024 * 1024,
        max_worker_ram_bytes: 512 * 1024 * 1024,
        worker_cpu_secs: 3,
        worker_wall_secs: 5,
        max_report_bytes: 1024 * 1024,
    };
}

impl Default for ProbeLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeRequest {
    pub protocol_version: u32,
    /// Target asset path (absolute or relative to `project_root`).
    pub path: String,
    /// Optional project root for resolving companion files safely within root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_root: Option<String>,
    #[serde(default)]
    pub limits: ProbeLimits,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeStatus {
    Ok,
    ResourceLimit,
    InvalidInput,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeLimitKind {
    MainFileBytes,
    ClosureBytes,
    ClosureFiles,
    GltfJsonBytes,
    GltfJsonDepth,
    GltfNodes,
    GltfPrimitives,
    GltfVertices,
    GltfIndices,
    ImageBytes,
    ImageDimension,
    ImageTexels,
    DecodedBuffers,
    WorkerMemory,
    WorkerCpuTime,
    WorkerWallTime,
    ReportBytes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeLimitBreach {
    pub kind: ProbeLimitKind,
    pub limit: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<u64>,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeDiagnostic {
    pub code: String,
    pub severity: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbePlacementPlan {
    pub uniform_scale: f32,
    pub pivot_offset: [f32; 3],
    pub fitted_min: [f32; 3],
    pub fitted_max: [f32; 3],
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeModelFacts {
    pub rest_bounds: Option<[[f32; 3]; 2]>,
    pub recommended_placement: Option<ProbePlacementPlan>,
    #[serde(default)]
    pub lod0_triangles: u64,
    #[serde(default)]
    pub missing_base_color_textures: usize,
    #[serde(default)]
    pub degenerate_uv_triangles: usize,
    #[serde(default)]
    pub missing_texcoord_primitives: usize,
    #[serde(default)]
    pub duplicate_geometry_groups: usize,
    #[serde(default)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeJointNode {
    pub node_index: usize,
    pub name: Option<String>,
    pub parent_node_index: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeClipFacts {
    pub name: Option<String>,
    pub channel_count: usize,
    pub sampler_count: usize,
    pub duration_seconds: f32,
    pub has_root_motion: bool,
    pub targeted_nodes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeImageFacts {
    pub format: String,
    pub width: u32,
    pub height: u32,
    pub texels: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bit_depth: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mip_levels: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProbeAudioFacts {
    pub format: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sample_rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bits_per_sample: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeSpriteAnimFacts {
    pub format: String,
    pub frame_count: usize,
    pub tag_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub clip_names: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet_image: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeAnimationFacts {
    pub format: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub summary: BTreeMap<String, usize>,
}
