use std::{
    io,
    path::{Component, Path},
    time::Duration,
};

use nara_app::App;
use nara_asset::{AssetPlugin, fret::MAX_FRET_PRODUCT_BYTES};
use nara_core::vfs::{DirAssetSource, VfsPath, read_bounded};
use nara_dev_protocol::ui_inspect::{UiInspectReport, preview_extent};
use nara_dev_protocol::{ui_inspect::UiPreviewDiagnostic, visual_verification::CaptureSeverity};
use nara_input::InputPlugin;
use nara_render_core::{RenderPlugin, gpu::GpuDeviceRequirements};
use nara_render_host::{OffscreenRunner, png};
use nara_ui::{
    Ui, UiDocument, UiPlugin,
    authoring::{FretDiagnosticEntry, FretDiagnosticSeverity, compile_fret_project_for_preview},
    inspect_surface, observe_ui_summary,
};
use nara_window::{Window, WindowPlugin, WindowResolution};

use crate::CaptureError;

#[derive(Debug, Clone)]
pub struct UiPreviewOptions {
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
    pub max_nodes: usize,
    pub backend: Option<wgpu::Backends>,
}

impl Default for UiPreviewOptions {
    fn default() -> Self {
        Self {
            width: 640,
            height: 360,
            scale_factor: 1.,
            max_nodes: 512,
            backend: None,
        }
    }
}

#[derive(Debug)]
pub struct UiPreviewOutput {
    pub width: u32,
    pub height: u32,
    pub physical_width: u32,
    pub physical_height: u32,
    pub scale_factor: f32,
    pub logical_width: f32,
    pub logical_height: f32,
    pub diagnostics: Vec<UiPreviewDiagnostic>,
    pub png: Vec<u8>,
    pub inspect: UiInspectReport,
}

fn setup(error: impl std::fmt::Display) -> CaptureError {
    CaptureError::Setup(error.to_string())
}

#[derive(Debug, thiserror::Error)]
pub enum UiPreviewError {
    #[error("invalid UI preview arguments: {0}")]
    Invalid(&'static str),
    #[error("Fret preview failed: {0}")]
    Content(String, Vec<UiPreviewDiagnostic>),
    #[error("{0}")]
    Gpu(CaptureError, Vec<UiPreviewDiagnostic>),
}

fn diagnostic(d: FretDiagnosticEntry) -> UiPreviewDiagnostic {
    UiPreviewDiagnostic {
        code: d.code,
        stage: "fret".into(),
        severity: match d.severity {
            FretDiagnosticSeverity::Error => CaptureSeverity::Error,
            FretDiagnosticSeverity::Warning => CaptureSeverity::Warning,
        },
        message: d.message,
        path: Some(d.path),
        line: d.line,
        column: d.column,
        end_line: d.end_line,
        end_column: d.end_column,
        suggestion: d.suggestion,
    }
}

fn read_local(source: &DirAssetSource, name: &str) -> io::Result<Option<Vec<u8>>> {
    let path = VfsPath::new(name)?;
    let mut current = source.root().to_owned();
    for part in path.as_str().split('/') {
        current.push(part);
        if nara_core::fs::is_link_at(&current)? {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("linked preview path '{name}'"),
            ));
        }
    }
    // DirAssetSource canonicalizes the candidate and checks containment before opening it.
    read_bounded(&mut source.open(&path)?, MAX_FRET_PRODUCT_BYTES).map(Some)
}

fn load_document(
    path: &Path,
    project: Option<&Path>,
) -> Result<(UiDocument, Vec<UiPreviewDiagnostic>), UiPreviewError> {
    let invalid = |msg: &str| UiPreviewError::Content(msg.into(), Vec::new());
    if path.components().any(|part| part == Component::ParentDir) {
        return Err(invalid("parent traversal in preview path"));
    }
    let absolute = |p: &Path| std::path::absolute(p).map_err(|e| invalid(&e.to_string()));
    let path = absolute(&project.map_or_else(|| path.to_owned(), |root| root.join(path)))?;
    let root = absolute(
        project
            .or_else(|| path.parent())
            .ok_or_else(|| invalid("missing source directory"))?,
    )?;
    let entry = path
        .strip_prefix(&root)
        .ok()
        .and_then(Path::to_str)
        .filter(|name| name.ends_with(".fret"))
        .ok_or_else(|| invalid("expected a .fret file inside the project"))?
        .replace('\\', "/");
    if nara_core::fs::is_link_at(&root).map_err(|e| invalid(&e.to_string()))? {
        return Err(invalid("linked preview root"));
    }
    let source = DirAssetSource::new(root).map_err(|e| invalid(&e.to_string()))?;
    compile_fret_project_for_preview(&entry, |name| read_local(&source, name))
        .map(|(document, diagnostics)| {
            (document, diagnostics.into_iter().map(diagnostic).collect())
        })
        .map_err(|error| {
            let message = error
                .read_source
                .as_ref()
                .map_or_else(|| error.to_string(), ToString::to_string);
            let mut entries: Vec<_> = error.diagnostics.into_iter().map(diagnostic).collect();
            if !entries
                .iter()
                .any(|d| matches!(d.severity, CaptureSeverity::Error))
            {
                entries.push(UiPreviewDiagnostic {
                    code: "nara.shot.ui_preview_failed".into(),
                    stage: "ui_preview".into(),
                    severity: CaptureSeverity::Error,
                    path: Some(entry),
                    message: message.clone(),
                    line: None,
                    column: None,
                    end_line: None,
                    end_column: None,
                    suggestion: None,
                });
            }
            UiPreviewError::Content(message, entries)
        })
}

/// Render the first exported component (in name order) and inspect that same frame.
/// Relative paths resolve against the project, or the current directory for standalone files.
pub fn render_fret_ui_preview(
    fret_path: &Path,
    project_root: Option<&Path>,
    options: &UiPreviewOptions,
) -> Result<UiPreviewOutput, UiPreviewError> {
    render_fret_ui_preview_with_detail(fret_path, project_root, options, false)
}

/// Summary mode counts all issues without constructing node or issue vectors.
pub fn render_fret_ui_preview_with_detail(
    fret_path: &Path,
    project_root: Option<&Path>,
    options: &UiPreviewOptions,
    summary_only: bool,
) -> Result<UiPreviewOutput, UiPreviewError> {
    let (physical_width, physical_height) =
        preview_extent(options.width, options.height, options.scale_factor)
            .map_err(UiPreviewError::Invalid)?;
    let (document, diagnostics) = load_document(fret_path, project_root)?;
    match render(
        document,
        options,
        physical_width,
        physical_height,
        summary_only,
    ) {
        Ok(mut output) => {
            output.diagnostics = diagnostics;
            Ok(output)
        }
        Err(error) => Err(UiPreviewError::Gpu(error, diagnostics)),
    }
}

fn render(
    document: UiDocument,
    options: &UiPreviewOptions,
    physical_width: u32,
    physical_height: u32,
    summary_only: bool,
) -> Result<UiPreviewOutput, CaptureError> {
    let UiPreviewOptions {
        width,
        height,
        scale_factor,
        max_nodes,
        backend,
    } = *options;
    let resolution = WindowResolution::new(physical_width, physical_height)
        .with_scale_factor(scale_factor.into());
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        InputPlugin,
        WindowPlugin {
            primary_window: Some(Window::new("UI preview", resolution)),
        },
        RenderPlugin::default(),
        UiPlugin,
    ))
    .map_err(setup)?;
    let id = app
        .world_mut()
        .map_err(setup)?
        .non_send_mut::<Ui>()
        .mount_overlay(document);
    let requirements = app.world().resource::<GpuDeviceRequirements>().clone();
    let gpu = OffscreenRunner::request_gpu(backend, Some(requirements))?;
    if physical_width.max(physical_height) > gpu.device().limits().max_texture_dimension_2d {
        return Err(CaptureError::Invalid(
            "scaled UI preview exceeds device texture limits",
        ));
    }
    let mut runner = OffscreenRunner::new_window(gpu, app, Default::default()).map_err(setup)?;
    let capture = (|| {
        let frame = runner.step(Duration::from_millis(16)).map_err(setup)?;
        let pixels = runner.readback_primary(&frame).map_err(setup)?;
        let result = runner
            .runtime_mut()
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    let ui = world.non_send::<Ui>();
                    if !summary_only {
                        return inspect_surface(ui, id, max_nodes);
                    }
                    let summary = observe_ui_summary(ui);
                    Some(UiInspectReport {
                        surfaces: summary.surfaces,
                        total_nodes: summary.total_nodes,
                        total_overlaps: summary.overlap_count,
                        total_clipped_text: summary.clipped_text_count,
                        total_layout_blames: summary.layout_blame_count,
                        truncated: summary.total_nodes > 0,
                        ..Default::default()
                    })
                })
            })
            .map_err(setup)?;
        if let Some(fault) = result.post_operation_fault {
            return Err(setup(format!("{fault:?}")));
        }
        let inspect = result
            .output
            .ok_or(CaptureError::Invalid("missing preview surface"))?;
        Ok((pixels, inspect))
    })();
    let shutdown = runner.finish();
    let (mut pixels, inspect) = capture?;
    shutdown.map_err(setup)?;
    png::unpremultiply_srgb_rgba8(&mut pixels);
    let png = png::encode_rgba8_png(physical_width, physical_height, &pixels).map_err(setup)?;
    let surface = inspect
        .surfaces
        .iter()
        .find(|s| s.ui_id == id.raw() && !s.stale_geometry)
        .ok_or(CaptureError::Invalid("preview surface was not presented"))?;
    Ok(UiPreviewOutput {
        logical_width: surface.logical_width,
        logical_height: surface.logical_height,
        diagnostics: Vec::new(),
        width,
        height,
        physical_width,
        physical_height,
        scale_factor,
        png,
        inspect,
    })
}
