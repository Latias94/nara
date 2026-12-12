use std::{io, time::Instant};

use nara::{
    app::profiling::RuntimeBudgetSnapshot,
    asset::{AssetStates, cooked::NpakArchive, is_runtime_asset_resident},
    render_core::{ExtractedViews, RenderFrameSourceGeneration, RenderFrameTarget},
    render_wgpu::OffscreenFrame,
};
use nara_dev_protocol::visual_verification::open_regular;
use serde_json::{Value, json};

use crate::{
    args::Options,
    capture::{self, CaptureError},
    readback,
    wire::CaptureDiagnostic,
};

const WARMUP_FRAMES: u64 = 8;

pub struct BudgetCapture {
    samples: Vec<Value>,
    diagnostics: Vec<CaptureDiagnostic>,
}

pub fn run(options: &Options) -> Result<BudgetCapture, CaptureError> {
    let archive = NpakArchive::from_file(open_regular(&options.archive)?)?;
    let scene = capture::select_scene(&archive, options.scene.as_deref())?;
    let view_count = options.cameras.len().max(1);
    let preview = capture::prepare_preview(archive, scene, view_count, options)?;
    let mut app = preview.app;
    let mut renderer = capture::preview_renderer(&mut app, options.backend)?;
    let generation =
        RenderFrameSourceGeneration::try_acquire().ok_or(CaptureError::IncompleteTarget)?;
    let mut samples = Vec::with_capacity(options.frames as usize);
    for index in 1..=WARMUP_FRAMES + u64::from(options.frames) {
        let start = Instant::now();
        app.update_with_delta(options.fixed_dt())?;
        let world = app.world();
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
            renderer.populate_gpu_budget(&mut runtime, &output.report);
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
    Ok(BudgetCapture {
        samples,
        diagnostics: capture::skipped_diagnostics(scene, &preview.spawned),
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
    serde_json::to_writer(
        output,
        &json!({
            "schema_version": 1,
            "ok": true,
            "vram_bytes_source": "wgpu_allocator_reserved",
            "diagnostics": capture.diagnostics,
            "snapshots": capture.samples,
        }),
    )
    .map_err(io::Error::other)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod tests {
    use nara_project::workflow::verify::BudgetSnapshot;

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
                samples: vec![snapshot, sample(runtime, 4, None)],
                diagnostics: Vec::new(),
            },
        )
        .unwrap();
        let series: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(series["schema_version"], 1);
        let decoded: Vec<BudgetSnapshot> =
            serde_json::from_value(series["snapshots"].clone()).unwrap();
        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[1].vram_bytes, None);
        assert_eq!(decoded[1].resident_asset_count, Some(4));
    }
}
