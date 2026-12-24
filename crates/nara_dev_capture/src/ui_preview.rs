use std::{path::Path, time::Duration};

use nara_app::App;
use nara_asset::{AssetPlugin, fret::MAX_FRET_PRODUCT_BYTES};
use nara_core::vfs::{DirAssetSource, VfsPath, read_bounded};
use nara_dev_protocol::ui_inspect::{UiInspectReport, preview_extent};
use nara_input::InputPlugin;
use nara_render_core::{RenderPlugin, gpu::GpuDeviceRequirements};
use nara_render_host::{OffscreenRunner, png};
use nara_ui::{Ui, UiDocument, UiPlugin, compile_fret_project_blueprint, inspect_surface};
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
    pub png: Vec<u8>,
    pub inspect: UiInspectReport,
}

fn setup(error: impl std::fmt::Display) -> CaptureError {
    CaptureError::Setup(error.to_string())
}

fn load_document(path: &Path, project: Option<&Path>) -> Result<UiDocument, CaptureError> {
    let path = project.map_or_else(|| path.to_owned(), |root| root.join(path));
    let path = path.canonicalize().map_err(setup)?;
    let root = project
        .or_else(|| path.parent())
        .ok_or(CaptureError::Invalid("missing source directory"))?;
    let source = DirAssetSource::new(root).map_err(setup)?;
    let entry = path
        .strip_prefix(source.root())
        .ok()
        .and_then(Path::to_str)
        .filter(|name| name.ends_with(".fret"))
        .ok_or(CaptureError::Invalid(
            "expected a .fret file inside the project",
        ))?
        .replace('\\', "/");
    let blueprint = compile_fret_project_blueprint(&entry, |name| {
        let mut file = source.open(&VfsPath::new(name)?)?;
        read_bounded(&mut file, MAX_FRET_PRODUCT_BYTES).map(Some)
    })
    .map_err(|error| match &error.read_source {
        Some(cause) => setup(format!("{error}: {cause}")),
        None => setup(error),
    })?;
    let module = blueprint
        .compile(nara_ui::base::CONTROL_TAGS)
        .map_err(setup)?;
    let template = module
        .entry_template_names()
        .into_iter()
        .min()
        .ok_or(CaptureError::Invalid("no exported Fret component"))?;
    let bytes = module
        .fretb_bytes()
        .ok_or(CaptureError::Invalid("missing Fret image"))?;
    UiDocument::from_fretb(bytes, template).map_err(setup)
}

/// Render the first exported component (in name order) and inspect that same frame.
/// Relative paths resolve against the project, or the current directory for standalone files.
pub fn render_fret_ui_preview(
    fret_path: &Path,
    project_root: Option<&Path>,
    options: &UiPreviewOptions,
) -> Result<UiPreviewOutput, CaptureError> {
    let UiPreviewOptions {
        width,
        height,
        scale_factor,
        max_nodes,
        backend,
    } = *options;
    let (physical_width, physical_height) =
        preview_extent(width, height, scale_factor).map_err(CaptureError::Invalid)?;
    let document = load_document(fret_path, project_root)?;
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
                scope.with_world_mut(|world| inspect_surface(world.non_send::<Ui>(), id, max_nodes))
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
    Ok(UiPreviewOutput {
        width,
        height,
        physical_width,
        physical_height,
        scale_factor,
        png,
        inspect,
    })
}
