//! Serializable capture evidence and diagnostic summaries.
/// Budget sampling includes informational timing counters, unlike image capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BudgetSeverity {
    Info,
    Warning,
    Error,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct BudgetDiagnostic {
    pub code: String,
    pub stage: String,
    pub message: String,
    pub severity: BudgetSeverity,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sample_count: Option<u32>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BudgetCaptureReport {
    pub schema_version: u32,
    pub ok: bool,
    pub exit_code: u8,
    pub failure_kind: Option<String>,
    pub scene_id: nara_core::AssetId,
    pub archive_blake3: String,
    pub adapter: CaptureAdapter,
    pub skipped_component_count: usize,
    pub skipped_dependency_count: usize,
    pub vram_bytes_source: String,
    pub diagnostics: Vec<BudgetDiagnostic>,
    pub snapshots: Vec<serde_json::Value>,
}

/// The capture result exchanged by the standalone GPU helper and the CLI.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureReport {
    pub schema_version: u32,
    pub ok: bool,
    pub diagnostics: Vec<CaptureDiagnostic>,
    #[serde(flatten)]
    pub evidence: Option<CaptureEvidence>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde", rename_all = "snake_case")]
pub enum CaptureSeverity {
    Warning,
    Error,
}

impl CaptureSeverity {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::Error => "error",
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureDiagnostic {
    pub code: String,
    pub stage: String,
    pub severity: CaptureSeverity,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureEvidence {
    #[serde(
        serialize_with = "serialize_capture_uuid",
        deserialize_with = "deserialize_capture_uuid"
    )]
    pub scene_id: nara_core::AssetId,
    pub scene_path: String,
    pub archive_blake3: String,
    pub width: u32,
    pub height: u32,
    pub steps: u64,
    pub frames: u32,
    pub fixed_dt_ns: u64,
    pub color_conversion: String,
    pub default_light_applied: bool,
    pub adapter: CaptureAdapter,
    pub skipped_components: Vec<CaptureSkippedComponent>,
    pub frame_metrics: Vec<CaptureFrameMetrics>,
    #[serde(flatten)]
    pub primary: CaptureImageEvidence,
    /// Stable entity IDs shared by every entity-ID raster in this capture.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub som_mapping: Vec<CaptureSomMapping>,
    pub views: Vec<CaptureViewEvidence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub light_atlas: Option<CaptureLightAtlasEvidence>,
}

impl std::ops::Deref for CaptureEvidence {
    type Target = CaptureImageEvidence;

    fn deref(&self) -> &Self::Target {
        &self.primary
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureImageEvidence {
    pub out: String,
    pub image_blake3: String,
    pub camera: CaptureCamera,
    pub pixel_summary: CapturePixelSummary,
    pub comparison: Option<CaptureComparison>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureViewEvidence {
    /// Starts at one and follows the order of the camera selectors.
    pub index: u32,
    pub selector: Option<String>,
    #[serde(flatten)]
    pub image: CaptureImageEvidence,
    /// Draw commands in the final submitted frame for this image target.
    pub draw_calls: u64,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub aovs: std::collections::BTreeMap<String, CaptureAovEvidence>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub som: Option<CaptureSomCoverage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub som_index: Vec<CaptureSomIndexEntry>,
    #[serde(default, skip_serializing_if = "CaptureProbes::is_empty")]
    pub probes: CaptureProbes,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gi_status: Option<CaptureGiStatus>,
}

/// GI effects recorded for the captured view and any degradation codes.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureGiStatus {
    pub ssil: bool,
    pub sscs: bool,
    pub ddgi: bool,
    pub ambient_cubes: usize,
    pub issues: Vec<String>,
}

/// Shared light atlas admission for the captured submission.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureLightAtlasEvidence {
    pub lightmap: Option<bool>,
    pub admitted_sources: usize,
    pub resident_bytes: u64,
    pub dropped: CaptureLightAtlasDrops,
    /// Helpers that report resolution failures include the number of affected visible meshes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unresolved_lightmaps: Option<usize>,
}

fn usize_is_zero(value: &usize) -> bool {
    *value == 0
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureLightAtlasDrops {
    pub missing_baked_irradiance: usize,
    pub omit_baked_contribution: usize,
    pub unmodulated_light: usize,
    #[serde(default, skip_serializing_if = "usize_is_zero")]
    pub omit_decal_texture: usize,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureFrameMetrics {
    pub frame_index: u64,
    /// Wall time to prepare, encode, submit, and finish this frame on the GPU.
    /// This includes graph-encoded copies. ECS updates, CPU readback, and PNG writes run outside it.
    pub render_ns: u64,
    pub draw_calls: u64,
    pub view_draw_calls: Vec<u64>,
    pub world_instances: u64,
    pub graph_passes: u64,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureCamera {
    pub source: CaptureCameraSource,
    pub entity_id: Option<String>,
    pub order: i32,
    pub viewport: CaptureViewport,
    #[serde(flatten)]
    pub pose: CaptureCameraPose,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde", rename_all = "snake_case")]
pub enum CaptureCameraSource {
    Authored,
    Override,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureViewport {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde", tag = "dimension")]
pub enum CaptureCameraPose {
    #[serde(rename = "2d")]
    TwoD {
        center: [f32; 2],
        zoom: f32,
        viewport_height: f32,
        world_from_camera: [f32; 6],
        world_to_clip: [f32; 9],
    },
    #[serde(rename = "3d")]
    ThreeD {
        eye: [f32; 3],
        target: [f32; 3],
        forward: [f32; 3],
        world_from_camera: [f32; 16],
        world_to_clip: [f32; 16],
        clip_from_camera: [f32; 16],
        projection: CaptureProjection,
        aspect_ratio: f32,
        msaa: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde", tag = "kind", rename_all = "snake_case")]
pub enum CaptureProjection {
    Perspective {
        fov_deg: f32,
        near: f32,
        far: Option<f32>,
    },
    Orthographic {
        viewport_height: f32,
        near: f32,
        far: f32,
    },
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureAdapter {
    pub name: String,
    pub backend: String,
    pub device_type: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub driver: String,
    pub driver_info: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CapturePixelSummary {
    pub non_black_pixels: u64,
    pub non_transparent_pixels: u64,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureComparison {
    pub reference: String,
    pub passed: bool,
    pub max_channel_diff: u8,
    pub mean_abs_error: f64,
    pub outlier_ratio: f64,
    pub outlier_pixels: u64,
    pub channel_tolerance: u8,
    pub exceeded_budgets: Vec<String>,
    pub budgets: CaptureComparisonBudgets,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureComparisonBudgets {
    pub max_channel_diff: Option<u8>,
    pub max_mean_abs_error: Option<f64>,
    pub max_outlier_ratio: Option<f64>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureSkippedComponent {
    pub type_hash: String,
    pub row_count: usize,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(
    crate = "serde",
    tag = "status",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum CaptureAovEvidence {
    Ready {
        out: String,
        image_blake3: String,
        encoding: CaptureAovEncoding,
        #[serde(skip_serializing_if = "Option::is_none")]
        depth: Option<CaptureDepthSummary>,
    },
    Unavailable {
        reason: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde", rename_all = "snake_case")]
pub enum CaptureAovEncoding {
    ReverseZUnorm16,
    ViewNormalRgbAlpha,
    EntityIdLeRgba8,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureDepthSummary {
    pub valid_pixels: u64,
    pub background_pixels: u64,
    pub min: Option<f32>,
    pub max: Option<f32>,
    pub mean: Option<f64>,
    /// Fingerprint of the full reverse-Z raster as little-endian f32 values.
    pub raw_blake3: String,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureSomCoverage {
    pub raster: String,
    pub unmapped_meshes: u64,
    /// Mesh candidates outside the exact raster's coverage, including alpha masks.
    pub approximate_meshes: u64,
    pub truncated: bool,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureSomMapping {
    pub id: u32,
    #[serde(
        serialize_with = "serialize_capture_uuid",
        deserialize_with = "deserialize_capture_uuid"
    )]
    pub entity_uuid: nara_core::EntityUuid,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureSomIndexEntry {
    pub id: u32,
    #[serde(
        serialize_with = "serialize_capture_uuid",
        deserialize_with = "deserialize_capture_uuid"
    )]
    pub entity_uuid: nara_core::EntityUuid,
    pub visible_pixels: u64,
    /// Pixel coordinates from the top-left of the image, then inclusive width and height.
    pub bbox: [u32; 4],
    /// Mean of visible pixel centers, in image pixels.
    pub centroid: [f64; 2],
    /// Fraction of the entire image covered by the entity.
    pub coverage_ratio: f64,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureProbes {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zfight: Option<CaptureZfightProbe>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing_mat: Option<CaptureMissingMatProbe>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub luma_hist: Option<CaptureLumaHistogram>,
}

impl CaptureProbes {
    pub const fn is_empty(&self) -> bool {
        self.zfight.is_none() && self.missing_mat.is_none() && self.luma_hist.is_none()
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureZfightProbe {
    pub geometry: Option<CaptureCoplanarProbe>,
    pub depth: Option<CaptureDepthEdges>,
    pub unavailable_reason: Option<String>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureCoplanarProbe {
    pub checked_pairs: u64,
    pub skipped_meshes: u64,
    pub truncated: bool,
    pub candidates: Vec<CaptureCoplanarPair>,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureCoplanarPair {
    pub entities: [Option<String>; 2],
    pub triangles: [u32; 2],
    pub plane_separation_meters: f32,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureDepthEdges {
    pub camera_samples: u32,
    pub tested_pixels: u64,
    pub discontinuity_pixels: u64,
    pub alternating_depth_pixels: u64,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureMissingMatProbe {
    pub checked_meshes: u64,
    pub unassigned_meshes: u64,
    pub missing_resource_meshes: u64,
    pub invalid_resource_meshes: u64,
    /// Meshes whose requested custom material failed pipeline validation for this view.
    pub rejected_pipeline_meshes: u64,
    pub unresolved_meshes: u64,
    pub truncated: bool,
    pub findings: Vec<CaptureMissingMaterial>,
    pub unavailable_reason: Option<String>,
}

impl CaptureMissingMatProbe {
    /// Each failed mesh contributes to exactly one counter, even beyond the detail cap.
    pub fn total_findings(&self) -> u64 {
        [
            self.unassigned_meshes,
            self.missing_resource_meshes,
            self.invalid_resource_meshes,
            self.rejected_pipeline_meshes,
            self.unresolved_meshes,
        ]
        .into_iter()
        .fold(0, u64::saturating_add)
    }

    pub fn omitted_findings(&self) -> u64 {
        self.total_findings()
            .saturating_sub(self.findings.len() as u64)
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureMissingMaterial {
    pub entity_uuid: Option<String>,
    pub reason: CaptureMissingMaterialReason,
}

#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde", rename_all = "snake_case")]
pub enum CaptureMissingMaterialReason {
    Unassigned,
    MissingResource,
    InvalidResource,
    PipelineRejected,
    OtherRejection,
    LodUnobserved,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(crate = "serde")]
pub struct CaptureLumaHistogram {
    pub bins: [u64; 16],
    pub min: f64,
    pub mean: f64,
    pub p50: f64,
    pub p95: f64,
    pub max: f64,
    pub clipped_white_ratio: f64,
    pub crushed_black_ratio: f64,
}

fn serialize_capture_uuid<T: std::fmt::Display, S: serde::Serializer>(
    value: &T,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

fn deserialize_capture_uuid<'de, T, D>(deserializer: D) -> Result<T, D::Error>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
    D: serde::Deserializer<'de>,
{
    <String as serde::Deserialize>::deserialize(deserializer)?
        .parse()
        .map_err(serde::de::Error::custom)
}

/// Whether `--require-gi` must fail for the reported views and their shared light atlas.
pub fn has_gi_degradation(
    views: &[CaptureViewEvidence],
    light_atlas: Option<&CaptureLightAtlasEvidence>,
) -> bool {
    views.iter().any(|view| {
        view.gi_status
            .as_ref()
            .is_some_and(|status| !status.issues.is_empty())
    }) || light_atlas.is_some_and(|atlas| {
        atlas.unresolved_lightmaps.unwrap_or_default() > 0
            || atlas.dropped.missing_baked_irradiance > 0
            || atlas.dropped.omit_baked_contribution > 0
    })
}
