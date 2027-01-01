use std::{io, path::Path, time::Instant};

use nara_app::profiling::RuntimeBudgetSnapshot;
use nara_asset::{AssetStates, is_runtime_asset_resident};
use nara_core::AssetId;
use nara_dev_protocol::session_rpc::EngineHealthSnapshot;
use nara_dev_protocol::visual_verification::{
    BudgetCaptureReport, BudgetDiagnostic, BudgetSeverity,
};
use nara_render_core::gpu::{GpuProfilerConfig, GpuTelemetry, GpuTimingState};
use nara_render_core::{ExtractedViews, RenderFrameSourceGeneration, RenderFrameTarget};
use nara_render_host::offscreen::OffscreenFrame;
use serde_json::{Value, json};

use crate::shot::{
    Options,
    capture::{self, CaptureError},
    readback,
    wire::{CaptureAdapter, CaptureDiagnostic, CaptureSeverity},
};

const WARMUP_FRAMES: u64 = 8;

pub struct BudgetCapture {
    pub ok: bool,
    pub scene_id: AssetId,
    pub archive_blake3: String,
    pub adapter: CaptureAdapter,
    pub skipped_component_count: usize,
    pub skipped_dependency_count: usize,
    pub samples: Vec<Value>,
    pub gpu_timing: GpuTimingCounts,
    pub diagnostics: Vec<CaptureDiagnostic>,
}

#[derive(Default)]
pub struct GpuTimingCounts {
    pub not_compiled: u32,
    pub unsupported: u32,
    pub pending: u32,
    pub collected: u32,
}

impl GpuTimingCounts {
    pub fn record(&mut self, state: GpuTimingState) {
        *match state {
            GpuTimingState::NotCompiled => &mut self.not_compiled,
            GpuTimingState::Unsupported => &mut self.unsupported,
            GpuTimingState::Pending => &mut self.pending,
            GpuTimingState::Collected => &mut self.collected,
        } += 1;
    }

    pub fn diagnostics(&self) -> impl Iterator<Item = BudgetDiagnostic> {
        [
            ("not_compiled", self.not_compiled),
            ("unsupported", self.unsupported),
            ("pending", self.pending),
            ("collected", self.collected),
        ]
        .into_iter()
        .filter(|&(_, count)| count != 0)
        .map(|(state, count)| BudgetDiagnostic {
            code: format!("nara.shot.gpu_timing.{state}"),
            stage: "budget".into(),
            sample_count: Some(count),
            severity: BudgetSeverity::Info,
            asset_id: None,
            message: format!("GPU timing {state} for {count} sampled frame(s)."),
        })
    }
}

pub fn run(options: &Options) -> Result<BudgetCapture, CaptureError> {
    run_with_profile(options, None)
}

fn validate_profile_output(path: &Path, archive: &Path) -> Result<(), CaptureError> {
    use super::wire::CaptureValidationError::Bounds;
    use nara_core::{
        fs::{is_link, same_file},
        vfs::open_regular,
    };
    let alias = || Bounds("profile path aliases the input archive");
    if path == archive {
        return Err(alias().into());
    }
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(CaptureError::ProfileOutput(e)),
    };
    if is_link(&metadata) || !metadata.is_file() {
        return Err(CaptureError::ProfileOutput(io::Error::new(
            io::ErrorKind::InvalidInput,
            "profile output must be a regular file without a symlink",
        )));
    }
    let output = open_regular(path).map_err(CaptureError::ProfileOutput)?;
    if same_file(&output, &open_regular(archive)?).map_err(CaptureError::ProfileOutput)? {
        return Err(alias().into());
    }
    Ok(())
}

/// Optionally publish one ticket-aligned profile without changing the budget wire format.
pub fn run_with_profile(
    options: &Options,
    profile_path: Option<&Path>,
) -> Result<BudgetCapture, CaptureError> {
    options.validate_request(None, None, true)?;
    if let Some(path) = profile_path {
        validate_profile_output(path, &options.archive)?;
    }
    let (archive, archive_blake3) = capture::open_hashed_archive(&options.archive)?;
    let scene = capture::select_scene(&archive, options.scene.as_deref())?;
    let view_count = options.view_count();
    let preview = capture::prepare_preview(archive, scene, view_count, options)?;
    let mut app = preview.app;
    let mut renderer = capture::preview_renderer(&mut app, options.backend)?;
    let mut profiles = profile_path.map(|_| GpuTelemetry::default());
    if profiles.is_some() {
        let mut config = app.world_mut()?.get_resource_or_init::<GpuProfilerConfig>();
        config.pass_profiling = true;
        config.scope_profiling = true;
        renderer.set_material_stats_provider(|pass, target, view| {
            pass.downcast_ref::<nara_render_3d::Gpu3dPass>()?
                .view_submission_stats(target, view)
        });
    }
    let adapter = capture::adapter_info(&renderer);
    let generation =
        RenderFrameSourceGeneration::try_acquire().ok_or(CaptureError::IncompleteTarget)?;
    let mut samples = Vec::with_capacity(options.frames as usize);
    let mut gpu_timing = GpuTimingCounts::default();
    for index in 1..=WARMUP_FRAMES + u64::from(options.frames) {
        let start = Instant::now();
        app.update_with_delta(options.fixed_dt())?;
        let world = app.world_mut()?;
        let views = world.resource::<ExtractedViews>();
        let frame = OffscreenFrame::capture(views, index, generation)?;
        let output = frame.submit(&mut renderer, world)?;
        let cpu_elapsed = start.elapsed();
        let cpu_ms = cpu_elapsed.as_secs_f64() * 1_000.0;
        if index > WARMUP_FRAMES
            && let Some(profiles) = &mut profiles
        {
            renderer.record_profile(
                profiles,
                &output.report,
                cpu_elapsed,
                Some(format!("{} frame {index}", scene.source_id())),
            )?;
        }
        readback::poll_gpu(
            renderer.context(),
            Some(output.report.submission.clone()),
            readback::GPU_TIMEOUT,
        )?;
        renderer.check_errors()?;
        if let Some(profiles) = &mut profiles {
            renderer.resolve_profiles(profiles);
        }
        for (view, &image) in preview.images.iter().enumerate() {
            if output
                .report
                .presented_packet(RenderFrameTarget::Image(image))
                .is_none_or(|packet| packet.views().is_empty())
            {
                return Err(CaptureError::NoCamera(view + 1));
            }
        }
        if index > WARMUP_FRAMES {
            let mut runtime = RuntimeBudgetSnapshot::from_world(world, index, cpu_ms);
            gpu_timing.record(renderer.populate_gpu_budget(&mut runtime, &output.report));
            // The preview instantiates its entry snapshot directly, outside the typed asset slots.
            let resident_assets = 1 + world
                .resource::<AssetStates>()
                .iter()
                .filter(|(id, _)| is_runtime_asset_resident(world, *id))
                .count() as u64;
            let vram_bytes = renderer
                .context()
                .device()
                .generate_allocator_report()
                .map(|report| report.total_reserved_bytes);
            let health = sample_health(world, renderer.effective_memory_pressure());
            let mut snapshot = sample(runtime, resident_assets, vram_bytes);
            snapshot["health"] = json!(health);
            samples.push(snapshot);
        }
    }
    if let Some((path, profiles)) = profile_path.zip(profiles) {
        let profile = profiles
            .latest_profile()
            .ok_or(CaptureError::MissingOutput)?;
        let bytes = serde_json::to_vec_pretty(&profile)
            .map_err(io::Error::other)
            .map_err(CaptureError::ProfileOutput)?;
        nara_core::vfs::write_atomic(path, &bytes).map_err(CaptureError::ProfileOutput)?;
    }
    let skipped_component_count = preview
        .spawned
        .skipped_components
        .iter()
        .map(|entry| entry.row_count)
        .sum();
    let skipped_dependency_count = preview.spawned.skipped_dependencies.len();
    let ok = !options.strict || (skipped_component_count == 0 && skipped_dependency_count == 0);
    let severity = if options.strict {
        CaptureSeverity::Error
    } else {
        CaptureSeverity::Warning
    };
    Ok(BudgetCapture {
        ok,
        scene_id: scene.source_id(),
        archive_blake3,
        adapter,
        skipped_component_count,
        skipped_dependency_count,
        samples,
        gpu_timing,
        diagnostics: capture::skipped_diagnostics(scene, &preview.spawned, severity),
    })
}

fn sample_health(
    world: &nara_ecs::World,
    gpu: nara_core::MemoryPressureLevel,
) -> EngineHealthSnapshot {
    use nara_core::{MemoryDomainClass, MemoryPressureLevel};
    let mut h = EngineHealthSnapshot::default();
    if let Some(server) = world.get_resource::<nara_asset::AssetServer>() {
        let io = server.io_scheduler_stats();
        h.set_io(io.queued_requests, io.in_flight_reads, io.rejected_requests);
    }
    let cpu = world
        .get_resource::<nara_asset::MemoryLedgerResource>()
        .map(|l| l.pressure(MemoryDomainClass::CpuLinear));
    for (level, reading) in [(cpu, &mut h.cpu_pressure), (Some(gpu), &mut h.gpu_pressure)] {
        match level {
            Some(MemoryPressureLevel::Nominal) => reading.set_nominal(),
            Some(MemoryPressureLevel::Elevated) => reading.set_elevated(),
            Some(MemoryPressureLevel::Critical) => reading.set_critical(),
            None => {}
        }
    }
    h
}

pub fn sample(
    runtime: RuntimeBudgetSnapshot,
    resident_assets: u64,
    vram_bytes: Option<u64>,
) -> Value {
    json!({
        "schema_version": 1,
        "frame_index": runtime.frame_index,
        "cpu_frame_ms": runtime.cpu_frame_ms,
        "gpu_frame_ms": runtime.gpu_frame_ms,
        "entity_count": runtime.entity_count,
        "archetype_count": runtime.archetype_count,
        "gpu_created_buffers": runtime.gpu_created_buffers,
        "gpu_created_textures": runtime.gpu_created_textures,
        "gpu_idle_texture_bytes": runtime.gpu_idle_texture_bytes,
        "gpu_active_textures": runtime.gpu_active_textures,
        "resident_asset_bytes": runtime.resident_asset_bytes,
        "vram_bytes": vram_bytes,
        "resident_asset_count": resident_assets,
    })
}

pub fn report(capture: &BudgetCapture) -> BudgetCaptureReport {
    let diagnostics = capture
        .diagnostics
        .iter()
        .map(|entry| BudgetDiagnostic {
            code: entry.code.clone(),
            stage: entry.stage.clone(),
            message: entry.message.clone(),
            severity: match entry.severity {
                CaptureSeverity::Warning => BudgetSeverity::Warning,
                CaptureSeverity::Error => BudgetSeverity::Error,
            },
            asset_id: entry.asset_id.clone(),
            sample_count: None,
        })
        .chain(capture.gpu_timing.diagnostics())
        .collect();
    BudgetCaptureReport {
        schema_version: 1,
        ok: capture.ok,
        exit_code: u8::from(!capture.ok),
        failure_kind: (!capture.ok).then(|| "domain".into()),
        scene_id: capture.scene_id,
        archive_blake3: capture.archive_blake3.clone(),
        adapter: capture.adapter.clone(),
        skipped_component_count: capture.skipped_component_count,
        skipped_dependency_count: capture.skipped_dependency_count,
        vram_bytes_source: "wgpu_allocator_reserved".into(),
        diagnostics,
        snapshots: capture.samples.clone(),
    }
}
