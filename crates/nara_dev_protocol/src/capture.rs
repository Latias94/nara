//! Shared wire contracts for non-polluting multi-camera capture, multi-domain
//! Entity-ID / Set-of-Marks (SoM), contact sheets, and `"why invisible?"` diagnostics (ADR-011 §4).

use serde::{Deserialize, Serialize};

/// Distinguishes live-game capture from offline preview helper or standalone UI preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureDomain {
    LiveGame,
    PreviewHelper,
    UiPreview,
}

/// Stable live entity address across additive/multi-instance scenes (`SceneInstanceId`, `EntityUuid`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LiveEntityAddress {
    pub scene_instance_id: u64,
    pub entity_uuid: String,
}

/// Unified SoM identity across 2D, HD-2D alpha cutouts, 3D rigid/skinned meshes, and `MultiMesh3d`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SomEntityKey {
    pub session_epoch: u64,
    pub address: LiveEntityAddress,
    /// Only the scene manager can attest to a writable address.
    #[serde(default)]
    pub identity_verified: bool,
    /// Disambiguate unmanaged entities that share diagnostic scene metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic_entity: Option<u64>,
    pub instance_index: u32,
    pub instance_revision: u64,
}

/// Geometry/draw family represented by a SoM entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SomDrawKind {
    Mesh3dOpaque,
    Mesh3dCutout,
    Mesh3dSkinned,
    MultiMesh3d,
    Sprite2d,
    Tilemap2d,
    Mesh2d,
}

/// Diagnostic camera projection specification (independent of ECS game cameras).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DiagnosticProjection {
    Perspective3d {
        fov_y_degrees: f32,
        near: f32,
        far: f32,
    },
    Orthographic3d {
        half_height: f32,
        near: f32,
        far: f32,
    },
    Flat2d {
        center: [f32; 2],
        half_extents: [f32; 2],
    },
}

/// A self-contained diagnostic camera view rendered from a frozen extraction snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiagnosticCameraSpec {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub projection: DiagnosticProjection,
    #[serde(default)]
    pub position: [f32; 3],
    #[serde(default)]
    pub target: [f32; 3],
    #[serde(default = "default_up")]
    pub up: [f32; 3],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layer_mask: Option<u64>,
}

const fn default_up() -> [f32; 3] {
    [0.0, 1.0, 0.0]
}

/// Requested AOV channels for diagnostic capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureAovKind {
    Color,
    Depth,
    Normal,
    EntityId,
}

/// Honest SoM coverage denominator counted against the actual submitted draw/instance set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SomCoverageStats {
    pub submitted_draws: u32,
    pub submitted_instances: u32,
    pub covered_draws: u32,
    pub covered_instances: u32,
    pub covered_2d: u32,
    pub covered_cutout_3d: u32,
    pub covered_skinned_3d: u32,
    pub covered_multimesh_3d: u32,
    pub unmapped_draws: u32,
    pub truncated: bool,
    /// Eligible sources omitted during extraction, before frustum testing.
    #[serde(default)]
    pub skipped_draws: u32,
    #[serde(default)]
    pub skipped_instances: u32,
    #[serde(default)]
    pub complete: bool,
}

/// Per-entity visible pixel summary in an Entity-ID / SoM readback.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SomHitSummary {
    pub som_id: u32,
    pub key: SomEntityKey,
    pub kind: SomDrawKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub pixel_count: u64,
    pub coverage_pct: f32,
    /// `[min_x, min_y, width, height]` in view pixels.
    pub screen_rect: [u32; 4],
}

/// Causal reasons why an entity was invisible or partially clipped in a captured view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhyInvisibleReason {
    Visible,
    BehindCamera,
    OutsideFrustum,
    NearFarClipped,
    ZeroAreaOrSubpixel,
    HiddenVisibility,
    LayerMismatch,
    MaterialCulledOrTransparent,
    OccludedByDepth,
    DrawOrderOverlay,
    TransparentOverlay,
    InsufficientEvidence,
    AlphaCutoutDiscarded,
    NotSubmitted,
    NoActiveCamera,
    InvalidBuffer,
}

/// Frame-level black-screen classifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlackScreenClassification {
    InvalidBuffer,
    NotBlack,
    AllZeroAlpha,
    ClearColorOnly,
    UnlitOrZeroExposure,
    CameraInsideGeometry,
    NoDrawsSubmitted,
}

/// Per-entity `"why invisible?"` diagnostic report for a captured camera view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WhyInvisibleReport {
    pub camera_name: String,
    pub entity_uuid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world_bounds_min: Option<[f32; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world_bounds_max: Option<[f32; 3]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_rect: Option<[f32; 4]>,
    pub visible_pixels: u64,
    pub visible_pct: f32,
    pub reasons: Vec<WhyInvisibleReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub black_screen: Option<BlackScreenClassification>,
}

/// One labelled tile placed inside a single-image contact sheet PNG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactSheetTile {
    pub label: String,
    pub camera_name: String,
    pub aov: CaptureAovKind,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Layout manifest of a composed contact sheet image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactSheetManifest {
    pub width: u32,
    pub height: u32,
    pub columns: u32,
    pub rows: u32,
    pub tiles: Vec<ContactSheetTile>,
}
