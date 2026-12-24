//! Shared wire contracts for GPU-free Fret UI inspection, layout-blame sweeps,
//! overlap/clipped-text detection, DPI-aware hit-testing, and input receipts (ADR-011 §4).

use serde::{Deserialize, Serialize};

/// High-level metadata for one mounted Fret UI surface.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiSurfaceSummary {
    pub ui_id: u64,
    pub mode: String,
    pub logical_width: f32,
    pub logical_height: f32,
    pub scale_factor: f32,
    pub node_count: usize,
    pub layout_revision: u64,
    pub prepared_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presented_frame: Option<u64>,
    pub stale_geometry: bool,
}

/// Bounded tree node snapshot emitted by `nara_ui/ui-inspect`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiNodeSnapshot {
    pub node_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<u64>,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// `[x, y, width, height]` in logical pixels.
    pub rect: [f32; 4],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub clip_rect: Option<[f32; 4]>,
    pub visible: bool,
    pub interactive: bool,
    pub clipped_text: bool,
    pub overflow_px: [f32; 2],
    pub depth: u16,
}

/// Layout blame diagnosis for a zero-sized, clipped, or constrained node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiLayoutBlame {
    pub ui_id: u64,
    pub node_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub rect: [f32; 4],
    pub reason: String,
    pub ancestor_chain: Vec<u64>,
}

/// Unintended overlap between sibling or interactive/text UI nodes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiOverlapIssue {
    pub ui_id: u64,
    pub first_node: u64,
    pub second_node: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_key: Option<String>,
    pub intersection_rect: [f32; 4],
    pub area_px2: f32,
}

/// Text node clipped by its own bounds or an ancestor clip rect.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiClippedTextIssue {
    pub ui_id: u64,
    pub node_id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    pub text_preview: String,
    pub content_size: [f32; 2],
    pub box_size: [f32; 2],
    pub clipped_by_ancestor: bool,
}

/// DPI-aware hit-test receipt with explicit stale-frame invalidation reporting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiHitTestResult {
    pub ui_id: u64,
    pub logical_point: [f32; 2],
    pub physical_point: [f32; 2],
    pub scale_factor: f32,
    pub hit_nodes: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_node: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_interactive: Option<u64>,
    pub stale_frame: bool,
    pub layout_revision: u64,
}

/// Receipt emitted after dispatching a synthetic pointer/key input at a specific DPI scale.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiInputReceipt {
    pub ui_id: u64,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logical_point: Option<[f32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical_point: Option<[f32; 2]>,
    pub scale_factor: f32,
    pub consumed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_node: Option<u64>,
    pub emitted_actions: Vec<String>,
    pub stale_rejected: bool,
}

/// Bounded full UI inspection report combining surface summaries, tree nodes, and layout diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UiInspectReport {
    pub surfaces: Vec<UiSurfaceSummary>,
    pub nodes: Vec<UiNodeSnapshot>,
    pub truncated: bool,
    pub total_nodes: usize,
    pub overlaps: Vec<UiOverlapIssue>,
    pub clipped_text: Vec<UiClippedTextIssue>,
    pub layout_blames: Vec<UiLayoutBlame>,
}

/// Compact camera-fit / UI observation summary suitable for `<= 4 KiB` MCP responses.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UiObserveSummary {
    pub surface_count: usize,
    pub total_nodes: usize,
    pub overlap_count: usize,
    pub clipped_text_count: usize,
    pub layout_blame_count: usize,
    pub stale_surface_count: usize,
    pub surfaces: Vec<UiSurfaceSummary>,
}
