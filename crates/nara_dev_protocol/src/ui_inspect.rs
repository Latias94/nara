//! Shared wire contracts for GPU-free Fret UI inspection, layout-blame sweeps,
//! overlap/clipped-text detection, DPI-aware hit-testing, and input receipts (ADR-011 §4).

use serde::{Deserialize, Serialize};
#[cfg(any(unix, windows))]
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    time::Duration,
};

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Bounded full UI inspection report combining surface summaries, tree nodes, and layout diagnostics.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UiInspectReport {
    pub surfaces: Vec<UiSurfaceSummary>,
    pub nodes: Vec<UiNodeSnapshot>,
    pub truncated: bool,
    pub total_nodes: usize,
    #[serde(default)]
    pub total_overlaps: usize,
    #[serde(default)]
    pub total_clipped_text: usize,
    #[serde(default)]
    pub total_layout_blames: usize,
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

/// Standalone Fret source preview and the inspection of its presented frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UiPreviewEvidence {
    pub out: String,
    pub fret_file: String,
    pub width: u32,
    pub height: u32,
    /// Actual layout extent after rounding the requested size to device pixels.
    pub logical_width: f32,
    pub logical_height: f32,
    pub physical_width: u32,
    pub physical_height: u32,
    pub scale_factor: f32,
    pub inspect: UiInspectReport,
}

#[cfg(any(unix, windows))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiPreviewDiagnostic {
    pub code: String,
    pub stage: String,
    pub severity: crate::visual_verification::CaptureSeverity,
    pub message: String,
    pub path: Option<String>,
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub end_line: Option<usize>,
    pub end_column: Option<usize>,
    pub suggestion: Option<String>,
}

#[cfg(any(unix, windows))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UiPreviewReport<D = UiPreviewDiagnostic> {
    pub schema_version: u32,
    pub ok: bool,
    pub diagnostics: Vec<D>,
    pub ui_preview: Option<UiPreviewEvidence>,
}

/// Returns the backing texture size, rounding fractional device pixels once.
pub fn preview_extent(width: u32, height: u32, scale: f32) -> Result<(u32, u32), &'static str> {
    if !(1..=8192).contains(&width) || !(1..=8192).contains(&height) {
        return Err("UI preview width and height must be in 1..=8192");
    }
    if !(0.25..=4.0).contains(&scale) {
        return Err("UI preview scale must be in 0.25..=4.0");
    }
    let physical = |v: u32| ((v as f32 * scale).round() as u32).max(1);
    Ok((physical(width), physical(height)))
}

/// Arguments shared by the native CLI and MCP capture tool.
#[cfg(any(unix, windows))]
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiPreviewRequest {
    pub fret_file: PathBuf,
    pub out: PathBuf,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub scale: Option<f32>,
    pub helper: Option<PathBuf>,
    pub timeout_secs: Option<u64>,
    pub timeout_ms: Option<u64>,
    pub detail: Option<String>,
    pub max_nodes: Option<usize>,
    pub backend: Option<String>,
}

#[cfg(any(unix, windows))]
impl UiPreviewRequest {
    fn dimensions(&self) -> (u32, u32, f32) {
        (
            self.width.unwrap_or(640),
            self.height.unwrap_or(360),
            self.scale.unwrap_or(1.),
        )
    }

    pub fn validate(&self) -> Result<Duration, &'static str> {
        let timeout = match (self.timeout_secs, self.timeout_ms) {
            (Some(_), Some(_)) => return Err("specify one timeout"),
            (_, Some(ms)) => Duration::from_millis(ms),
            (secs, None) => Duration::from_secs(secs.unwrap_or(120)),
        };
        if !(Duration::from_millis(1)..=Duration::from_secs(3600)).contains(&timeout) {
            return Err("timeout must be between 1ms and 1h");
        }
        if self.fret_file.extension().is_none_or(|ext| ext != "fret")
            || self
                .out
                .extension()
                .is_none_or(|ext| !ext.eq_ignore_ascii_case("png"))
        {
            return Err("expected a .fret input and PNG output");
        }
        let (w, h, scale) = self.dimensions();
        preview_extent(w, h, scale)?;
        Ok(timeout)
    }

    /// The helper runs in its own directory. Supply resolved paths here.
    pub fn arguments(&self, file: &Path, out: &Path, project: Option<&Path>) -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![
            "ui".into(),
            file.into(),
            "--out".into(),
            out.into(),
            "--json".into(),
        ];
        if let Some(root) = project {
            args.extend(["--project".into(), root.into()]);
        }
        let (w, h, scale) = self.dimensions();
        for (flag, value) in [
            ("--width", w.to_string()),
            ("--height", h.to_string()),
            ("--scale", scale.to_string()),
        ] {
            args.extend([flag.into(), value.into()]);
        }
        if let Some(n) = self.max_nodes {
            args.extend(["--max-nodes".into(), n.to_string().into()]);
        }
        if let Some(backend) = &self.backend {
            args.extend(["--backend".into(), backend.into()]);
        }
        if let Some(detail) = &self.detail {
            args.extend(["--detail".into(), detail.into()]);
        }
        args
    }

    /// Check the helper's paths and DPI against the request and the published PNG header.
    pub fn verify_output(&self, evidence: &UiPreviewEvidence, file: &Path, out: &Path) -> bool {
        let (w, h, scale) = self.dimensions();
        evidence.out == out.to_string_lossy()
            && evidence.fret_file == file.to_string_lossy()
            && (evidence.width, evidence.height, evidence.scale_factor) == (w, h, scale)
            && preview_extent(w, h, scale)
                == Ok((evidence.physical_width, evidence.physical_height))
            && evidence.inspect.surfaces.first().is_some_and(|surface| {
                surface.logical_width == evidence.logical_width
                    && surface.logical_height == evidence.logical_height
                    && surface.scale_factor == scale
                    && !surface.stale_geometry
                    && surface.presented_frame.is_some()
            })
            && valid_png(out, evidence.physical_width, evidence.physical_height)
    }
}

#[cfg(any(unix, windows))]
fn valid_png(path: &Path, width: u32, height: u32) -> bool {
    use std::io::Read as _;
    let mut head = [0; 24];
    crate::visual_verification::open_regular(path)
        .and_then(|mut file| file.read_exact(&mut head))
        .is_ok()
        && &head[..16] == b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR"
        && head[16..20] == width.to_be_bytes()
        && head[20..] == height.to_be_bytes()
}
