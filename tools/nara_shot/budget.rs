use std::{io, time::Instant};

use nara::{
    app::profiling::RuntimeBudgetSnapshot,
    asset::{AssetStates, is_runtime_asset_resident},
    core::AssetId,
    render_core::{ExtractedViews, RenderFrameSourceGeneration, RenderFrameTarget},
    render_wgpu::{GpuTimingState, OffscreenFrame},
};
use serde_json::{Value, json};

use crate::{
    args::Options,
    capture::{self, CaptureError},
    readback,
    wire::{CaptureAdapter, CaptureDiagnostic, CaptureSeverity},
};

const WARMUP_FRAMES: u64 = 8;

pub struct BudgetCapture {
    pub ok: bool,
    scene_id: AssetId,
    archive_blake3: String,
    adapter: CaptureAdapter,
    skipped_component_count: usize,
    skipped_dependency_count: usize,
    samples: Vec<Value>,
    gpu_timing: GpuTimingCounts,
    diagnostics: Vec<CaptureDiagnostic>,
}

#[derive(Default)]
struct GpuTimingCounts {
    not_compiled: u32,
    unsupported: u32,
    pending: u32,
    collected: u32,
}

impl GpuTimingCounts {
    fn record(&mut self, state: GpuTimingState) {
        *match state {
            GpuTimingState::NotCompiled => &mut self.not_compiled,
            GpuTimingState::Unsupported => &mut self.unsupported,
            GpuTimingState::Pending => &mut self.pending,
            GpuTimingState::Collected => &mut self.collected,
        } += 1;
    }

    fn diagnostics(&self) -> impl Iterator<Item = Value> {
        [
            ("not_compiled", self.not_compiled),
            ("unsupported", self.unsupported),
            ("pending", self.pending),
            ("collected", self.collected),
        ]
        .into_iter()
        .filter(|&(_, count)| count != 0)
        .map(|(state, count)| {
            json!({
                "code": format!("nara.shot.gpu_timing.{state}"),
                "stage": "budget",
                "sample_count": count,
                "severity": "info",
                "message": format!("GPU timing {state} for {count} sampled frame(s)."),
            })
        })
    }
}

pub fn run(options: &Options, strict: bool) -> Result<BudgetCapture, CaptureError> {
    let (archive, archive_blake3) = capture::open_hashed_archive(&options.archive)?;
    let scene = capture::select_scene(&archive, options.scene.as_deref())?;
    let view_count = options.cameras.len().max(1);
    let preview = capture::prepare_preview(archive, scene, view_count, options)?;
    let mut app = preview.app;
    let mut renderer = capture::preview_renderer(&mut app, options.backend)?;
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
        let cpu_ms = start.elapsed().as_secs_f64() * 1_000.0;
        readback::poll_gpu(
            renderer.context(),
            Some(output.report.submission.clone()),
            readback::GPU_TIMEOUT,
        )?;
        renderer.check_errors()?;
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
            samples.push(sample(runtime, resident_assets, vram_bytes));
        }
    }
    let skipped_component_count = preview
        .spawned
        .skipped_components
        .iter()
        .map(|entry| entry.row_count)
        .sum();
    let skipped_dependency_count = preview.spawned.skipped_dependencies.len();
    let ok = !strict || (skipped_component_count == 0 && skipped_dependency_count == 0);
    let severity = if strict {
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

fn sample(runtime: RuntimeBudgetSnapshot, resident_assets: u64, vram_bytes: Option<u64>) -> Value {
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

pub fn write_report(output: impl io::Write, capture: &BudgetCapture) -> io::Result<()> {
    let diagnostics: Vec<_> = capture
        .diagnostics
        .iter()
        .map(|entry| json!(entry))
        .chain(capture.gpu_timing.diagnostics())
        .collect();
    serde_json::to_writer(
        output,
        &json!({
            "schema_version": 1,
            "ok": capture.ok,
            "failure_kind": (!capture.ok).then_some("domain"),
            "scene_id": capture.scene_id,
            "archive_blake3": capture.archive_blake3,
            "adapter": capture.adapter,
            "skipped_component_count": capture.skipped_component_count,
            "skipped_dependency_count": capture.skipped_dependency_count,
            "vram_bytes_source": "wgpu_allocator_reserved",
            "diagnostics": diagnostics,
            "snapshots": capture.samples,
        }),
    )
    .map_err(io::Error::other)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod tests {
    use nara_project::workflow::{
        diagnostics::{Diagnostic, DiagnosticSeverity},
        verify::BudgetSnapshot,
    };

    use super::*;

    #[test]
    fn output_matches_the_verifier_snapshot_schema() {
        let runtime = RuntimeBudgetSnapshot {
            frame_index: 9,
            cpu_frame_ms: 4.25,
            gpu_frame_ms: Some(1.5),
            entity_count: 12,
            archetype_count: 5,
            gpu_created_buffers: 0,
            gpu_created_textures: 1,
            gpu_idle_texture_bytes: 64,
            gpu_active_textures: 2,
            resident_asset_bytes: None,
        };
        let snapshot = sample(runtime, 3, Some(1_048_576));
        let mut output = Vec::new();
        let decoded: BudgetSnapshot = serde_json::from_value(snapshot.clone()).unwrap();
        assert_eq!(
            decoded,
            BudgetSnapshot {
                schema_version: Some(1),
                frame_index: Some(9),
                cpu_frame_ms: Some(4.25),
                gpu_frame_ms: Some(1.5),
                entity_count: Some(12),
                archetype_count: Some(5),
                gpu_created_buffers: Some(0),
                gpu_created_textures: Some(1),
                gpu_idle_texture_bytes: Some(64),
                gpu_active_textures: Some(2),
                resident_asset_bytes: None,
                vram_bytes: Some(1_048_576),
                resident_asset_count: Some(3),
            }
        );
        write_report(
            &mut output,
            &BudgetCapture {
                ok: true,
                scene_id: "0193a100-1111-7000-8000-000000000001".parse().unwrap(),
                archive_blake3: "0".repeat(64),
                adapter: CaptureAdapter {
                    name: "Fixture".into(),
                    backend: "vulkan".into(),
                    device_type: "DiscreteGpu".into(),
                    vendor_id: 0,
                    device_id: 0,
                    driver: String::new(),
                    driver_info: String::new(),
                },
                skipped_component_count: 0,
                skipped_dependency_count: 0,
                samples: vec![snapshot, sample(runtime, 4, None)],
                gpu_timing: GpuTimingCounts {
                    collected: 2,
                    ..Default::default()
                },
                diagnostics: Vec::new(),
            },
        )
        .unwrap();
        let series: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(series["schema_version"], 1);
        assert_eq!(series["scene_id"], "0193a100-1111-7000-8000-000000000001");
        assert_eq!(series["archive_blake3"], "0".repeat(64));
        assert_eq!(series["adapter"]["name"], "Fixture");
        assert_eq!(series["skipped_component_count"], 0);
        assert_eq!(series["skipped_dependency_count"], 0);
        let diagnostics: Vec<Diagnostic> =
            serde_json::from_value(series["diagnostics"].clone()).unwrap();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[0].code, "nara.shot.gpu_timing.collected");
        assert_eq!(diagnostics[0].severity, DiagnosticSeverity::Info);
        assert_eq!(diagnostics[0].stage, "budget");
        assert_eq!(series["diagnostics"][0]["sample_count"], 2);
        let decoded: Vec<BudgetSnapshot> =
            serde_json::from_value(series["snapshots"].clone()).unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[1].vram_bytes, None);
        assert_eq!(decoded[1].resident_asset_count, Some(4));
    }

    #[test]
    fn missing_gpu_timing_reports_its_availability() {
        assert!(sample(RuntimeBudgetSnapshot::default(), 0, None)["gpu_frame_ms"].is_null());
        for (state, wire) in [
            (GpuTimingState::NotCompiled, "not_compiled"),
            (GpuTimingState::Unsupported, "unsupported"),
            (GpuTimingState::Pending, "pending"),
        ] {
            let mut counts = GpuTimingCounts::default();
            counts.record(state);
            let entries: Vec<_> = counts.diagnostics().collect();
            assert_eq!(entries.len(), 1);
            let entry: Diagnostic = serde_json::from_value(entries[0].clone()).unwrap();
            assert_eq!(entry.code, format!("nara.shot.gpu_timing.{wire}"));
            assert_eq!(entry.severity, DiagnosticSeverity::Info);
        }
    }
}
