use crate::shot::{
    Options,
    aov::{self, CapturePass},
    camera, diagnostic,
    evidence::{SubmittedView, ViewWriter},
    gi, pixels, readback,
    scene_meshes::{MaterialProbePass, SceneMeshes},
    wire::{
        CaptureAdapter, CaptureCameraPose, CaptureEvidence, CaptureFrameMetrics, CaptureReport,
        CaptureSeverity, CaptureSkippedComponent,
    },
};
use nara_app::{App, FixedTime};
use nara_asset::{cooked::NpakArchive, source::asset_product_path};
use nara_dev_protocol::visual_verification::{Aov, VisualProbe, open_regular};
use nara_render_core::gpu::{PostProcessStage, RenderFrameOutput, Renderer, WgpuRenderError};
use nara_render_core::{
    ExtractedViews, RenderFrameSourceGeneration, RenderFrameTarget, RenderImagePacket,
    ViewPipelineId,
};
use nara_render_host::offscreen::OffscreenFrame;
use std::{
    io::Seek,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

mod error;
mod setup;
#[cfg(test)]
mod tests;
pub use error::CaptureError;
#[cfg(test)]
pub(super) use setup::preview_app;
use setup::{Preview, check_routes};
pub use setup::{backends, load_preview};
pub(super) use setup::{prepare_preview, preview_renderer, select_scene, skipped_diagnostics};

pub(super) fn open_hashed_archive(path: &Path) -> Result<(NpakArchive, String), CaptureError> {
    let mut file = open_regular(path)?;
    let archive = NpakArchive::from_file(file.try_clone()?)?;
    file.rewind()?;
    let hash = blake3::Hasher::new().update_reader(file)?.finalize();
    Ok((archive, hash.to_hex().to_string()))
}

pub(super) fn adapter_info(renderer: &Renderer) -> CaptureAdapter {
    let adapter = renderer.context().adapter().get_info();
    CaptureAdapter {
        name: adapter.name,
        backend: adapter.backend.to_str().into(),
        device_type: format!("{:?}", adapter.device_type),
        vendor_id: adapter.vendor,
        device_id: adapter.device,
        driver: adapter.driver,
        driver_info: adapter.driver_info,
    }
}

/// Capture the selected views and publish their images and diagnostics.
pub fn run(options: &Options, out: &Path) -> Result<CaptureReport, CaptureError> {
    run_with_setup(options, out, |_| {})
}

/// Customize the prepared scene before the first frame is rendered.
pub fn run_with_setup(
    options: &Options,
    out: &Path,
    configure_app: impl FnOnce(&mut App),
) -> Result<CaptureReport, CaptureError> {
    let archive_path = options.archive.as_path();
    let protected: Vec<_> = std::iter::once(archive_path)
        .chain(options.compare.as_deref())
        .collect();
    let outputs = options.output_plan(out, &protected)?;
    let (archive, archive_blake3) = open_hashed_archive(archive_path)?;
    let scene = select_scene(&archive, options.scene.as_deref())?;
    let reference = options
        .compare
        .as_deref()
        .map(|path| pixels::read_reference(path, options.width, options.height))
        .transpose()
        .map_err(CaptureError::Reference)?;

    let Preview {
        mut app,
        images,
        bindings,
        spawned,
        default_light_applied,
    } = prepare_preview(archive, scene, outputs.views.len(), options)?;
    configure_app(&mut app);
    let fixed_steps = app.world().resource::<FixedTime>().tick();
    let mut renderer = preview_renderer(&mut app, options.backend)?;
    let adapter = adapter_info(&renderer);
    let CapturedFrames {
        mut last,
        shots,
        metrics,
        meshes,
    } = render_frames(&mut app, &mut renderer, &images, options)?;

    let mut diagnostics = skipped_diagnostics(scene, &spawned, CaptureSeverity::Warning);
    let skipped_components = spawned
        .skipped_components
        .iter()
        .map(|component| CaptureSkippedComponent {
            type_hash: format!("{:016x}", component.type_hash),
            row_count: component.row_count,
        })
        .collect();

    let som_mapping = renderer
        .passes_mut()
        .post_process_mut::<CapturePass>(aov::PASS)
        .map(CapturePass::take_mapping)
        .unwrap_or_default();
    if let Some(pass) = renderer
        .passes_mut()
        .view_pass_mut::<MaterialProbePass>(ViewPipelineId::RENDER_3D)
    {
        pass.finish();
    }
    let mut writer = ViewWriter {
        batch: options.strict.then(pixels::PngBatch::default),
        options,
        protected: &protected,
        reference: reference.as_ref(),
        world: app.world(),
        meshes: meshes.as_deref(),
        som_mapping: &som_mapping,
        diagnostics: &mut diagnostics,
    };
    let mut views = Vec::with_capacity(images.len());
    for (index, ((image, binding), paths)) in images
        .iter()
        .zip(bindings.iter())
        .zip(&outputs.views)
        .enumerate()
    {
        let target = RenderFrameTarget::Image(*image);
        let packet = last
            .report
            .presented_packet(target)
            .ok_or(CaptureError::MissingOutput)?;
        let slot = last
            .images
            .iter()
            .position(|(candidate, _)| candidate == image)
            .ok_or(CaptureError::MissingOutput)?;
        let (_, image) = last.images.swap_remove(slot);
        views.push(writer.write(
            index,
            paths,
            &mut renderer,
            SubmittedView {
                packet,
                shots: &shots,
                binding,
                image: &image,
                draw_calls: last.report.draw_calls(target) as u64,
            },
        )?);
    }
    writer.finish()?;
    let light_atlas = views
        .iter()
        .any(|view| matches!(view.image.camera.pose, CaptureCameraPose::ThreeD { .. }))
        .then(|| gi::light_atlas(&mut renderer, options, app.world(), &mut diagnostics))
        .flatten();
    if options.require_gi
        && nara_dev_protocol::visual_verification::has_gi_degradation(&views, light_atlas.as_ref())
        && diagnostics
            .iter()
            .all(|entry| entry.severity != CaptureSeverity::Error)
    {
        diagnostics.push(diagnostic(
            "nara.shot.gi_degraded",
            CaptureSeverity::Error,
            "The submitted capture reports degraded global illumination.",
        ));
    }
    let primary = views
        .first()
        .ok_or(CaptureError::MissingOutput)?
        .image
        .clone();
    let ok = diagnostics
        .iter()
        .all(|entry| entry.severity != CaptureSeverity::Error);
    Ok(CaptureReport {
        schema_version: 1,
        ok,
        diagnostics,
        evidence: Some(CaptureEvidence {
            scene_id: scene.source_id(),
            scene_path: asset_product_path(scene).to_string(),
            archive_blake3,
            width: options.width,
            height: options.height,
            steps: fixed_steps,
            frames: options.frames,
            fixed_dt_ns: options.fixed_dt_ns(),
            color_conversion: options.conversion.name().into(),
            default_light_applied,
            adapter,
            skipped_components,
            frame_metrics: metrics,
            primary,
            som_mapping,
            views,
            light_atlas,
        }),
    })
}

struct CapturedFrames {
    last: RenderFrameOutput,
    shots: std::collections::HashMap<nara_render_core::RenderViewId, camera::PbrShot>,
    metrics: Vec<CaptureFrameMetrics>,
    meshes: Option<Arc<SceneMeshes>>,
}

fn render_frames(
    app: &mut App,
    renderer: &mut Renderer,
    images: &[RenderImagePacket],
    options: &Options,
) -> Result<CapturedFrames, CaptureError> {
    let generation =
        RenderFrameSourceGeneration::try_acquire().ok_or(CaptureError::IncompleteTarget)?;
    let mut metrics = Vec::with_capacity(options.frames as usize);
    let collect_meshes = options.aovs.contains(&Aov::EntityId)
        || options.probes.contains(&VisualProbe::MissingMat)
        || options.probes.contains(&VisualProbe::Zfight);
    if options.probes.contains(&VisualProbe::MissingMat) {
        MaterialProbePass::install(renderer)?;
    }
    for index in 1..=options.frames {
        if index > 1 {
            app.update_with_delta(Duration::ZERO)?;
        }
        check_routes(app)?;
        let final_frame = index == options.frames;
        let meshes = if final_frame && collect_meshes {
            Some(Arc::new(SceneMeshes::freeze(app.world_mut()?)))
        } else {
            None
        };
        if let Some(meshes) = &meshes
            && let Some(pass) = renderer
                .passes_mut()
                .view_pass_mut::<MaterialProbePass>(ViewPipelineId::RENDER_3D)
        {
            pass.enable_recording(Arc::clone(meshes));
        }
        if final_frame && let Some(pass) = CapturePass::new(options, meshes.clone()) {
            renderer
                .passes_mut()
                .register_post_process(aov::PASS, PostProcessStage::BeforeToneMapping, pass)
                .map_err(WgpuRenderError::from)?;
        }
        let world = app.world_mut()?;
        let views = world.resource::<ExtractedViews>();
        let frame = OffscreenFrame::capture(views, u64::from(index), generation)?;
        let mut shots = std::collections::HashMap::new();
        if final_frame {
            for view in views.as_slice() {
                if let Some(shot) = camera::PbrShot::freeze(world, view) {
                    shots.insert(view.id, shot);
                }
            }
        }
        let start = Instant::now();
        let output = frame.submit(renderer, world)?;
        readback::poll_gpu(
            renderer.context(),
            Some(output.report.submission.clone()),
            readback::GPU_TIMEOUT,
        )?;
        let render_ns = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        renderer.check_errors()?;

        let mut metric = CaptureFrameMetrics {
            frame_index: u64::from(index),
            render_ns,
            draw_calls: 0,
            view_draw_calls: Vec::with_capacity(images.len()),
            world_instances: 0,
            graph_passes: 0,
        };
        for (view_index, &image) in images.iter().enumerate() {
            let target = RenderFrameTarget::Image(image);
            let packet = output
                .report
                .presented_packet(target)
                .ok_or(CaptureError::MissingOutput)?;
            if packet.views().is_empty() {
                return Err(CaptureError::NoCamera(view_index + 1));
            }
            if final_frame {
                pixels::validate_content(
                    output.report.world_instances(target),
                    output.report.ui_draws(target),
                )
                .map_err(|error| CaptureError::EmptyView(view_index + 1, error))?;
            }
            metric.frame_index = packet.frame_index();
            let draw_calls = output.report.draw_calls(target) as u64;
            metric.view_draw_calls.push(draw_calls);
            metric.draw_calls += draw_calls;
            metric.world_instances += output.report.world_instances(target) as u64;
            metric.graph_passes += output.report.pass_count(target) as u64;
        }
        metrics.push(metric);
        if final_frame {
            return Ok(CapturedFrames {
                last: output,
                shots,
                metrics,
                meshes,
            });
        }
    }
    Err(CaptureError::MissingOutput)
}
