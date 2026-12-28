#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use nara_project::workflow::{
    diagnostics::{Diagnostic, DiagnosticSeverity},
    verify::BudgetSnapshot,
};

use nara::app::profiling::RuntimeBudgetSnapshot;
use nara::render_wgpu::GpuTimingState;
use nara_dev_capture::shot::budget::{BudgetCapture, GpuTimingCounts, report, sample};
use nara_dev_protocol::visual_verification::CaptureAdapter;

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
    let decoded: BudgetSnapshot = serde_json::from_value(snapshot.clone()).unwrap();
    assert_eq!(
        decoded,
        BudgetSnapshot {
            schema_version: Some(1),
            frame_index: Some(9),
            cpu_frame_ms: Some(4.25),
            fixed_sim_ms: None,
            present_wait_ms: None,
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
    let series = report(&BudgetCapture {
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
    });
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
    let decoded: Vec<BudgetSnapshot> = serde_json::from_value(series["snapshots"].clone()).unwrap();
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
