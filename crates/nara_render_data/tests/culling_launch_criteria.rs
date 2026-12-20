use nara_core::{Affine3A, Mat4, Vec3, camera::rh::proj::directx::perspective_infinite_reverse};
use nara_render_data::{
    geometry::sphere,
    meshlet::{
        CameraPathKind, CameraPathTelemetry, ClusterCullLaunchCriteria, CullingComparisonSample,
        HlodLaunchCriteria, LaunchGateDecision, LaunchGateReason, MeshletBounds, MeshletData3d,
        MeshletFrameInput, MeshletView, evaluate_cluster_cull_launch_gate,
        evaluate_hlod_launch_gate,
    },
};
use nara_scene::spatial::Frustum;

fn view_from_eye(eye: Vec3) -> MeshletView {
    let proj = perspective_infinite_reverse(std::f32::consts::FRAC_PI_2, 1.0, 0.1);
    let clip = proj * Mat4::from_translation(-eye);
    MeshletView {
        clip,
        eye,
        frustum: Frustum::from_clip_matrix(clip).unwrap(),
        viewport: [1280.0, 720.0],
        min_pixels: 1.0,
    }
}

#[test]
fn occluded_vs_open_vista_camera_paths_produce_repeatable_meshlet_metrics_and_gate_decisions() {
    let mesh = sphere(1.5, 24, 16).unwrap();
    let meshlets = MeshletData3d::new(mesh, 64).unwrap();
    let table = meshlets.table();
    assert!(
        table.meshlets.len() >= 8,
        "expected multi-cluster rigid mesh, got {} meshlets",
        table.meshlets.len()
    );

    let expected_vram = (table.meshlets.len() * size_of::<MeshletBounds>()
        + table.indices.len() * size_of::<u32>()) as u64;

    // Occluded corridor: 8 spheres inside the forward corridor + 16 spheres behind/outside walls.
    let mut occluded_instances = Vec::with_capacity(24);
    for i in 0..8_u32 {
        let x = if i.is_multiple_of(2) { -1.5 } else { 1.5 };
        let z = -10.0 - i as f32 * 1.5;
        occluded_instances.push((table, Affine3A::from_translation(Vec3::new(x, 0.0, z))));
    }
    for i in 0..16_u32 {
        let pos = if i.is_multiple_of(2) {
            Vec3::new(0.0, 0.0, 12.0 + i as f32 * 2.0)
        } else {
            Vec3::new(80.0, 0.0, -10.0 - i as f32)
        };
        occluded_instances.push((table, Affine3A::from_translation(pos)));
    }

    // Open vista: all 24 rigid spheres sit in front of the camera inside the 90-degree frustum.
    let mut open_vista_instances = Vec::with_capacity(24);
    for row in 0..4_u32 {
        for col in 0..6_u32 {
            let x = (col as f32 - 2.5) * 4.5;
            let y = (row as f32 - 1.5) * 4.0;
            let z = -30.0 - row as f32 * 3.0;
            open_vista_instances.push((table, Affine3A::from_translation(Vec3::new(x, y, z))));
        }
    }

    let mut occluded_path = CameraPathTelemetry::new("corridor_occluded", CameraPathKind::Occluded);
    let mut open_vista_path =
        CameraPathTelemetry::new("valley_open_vista", CameraPathKind::OpenVista);

    for step in 0..4_u32 {
        let eye = Vec3::new(0.0, 0.0, -(step as f32) * 0.5);
        let occluded_sample = occluded_path.record_meshlet_frame(MeshletFrameInput {
            view: view_from_eye(eye),
            instances: &occluded_instances,
            shadow_draw_submissions: 8,
            visibility_error_pixels: 0,
            baseline_ms: 9.4,
            candidate_ms: 8.1,
        });
        assert_eq!(occluded_sample.cpu_draw_submissions, 8);
        assert_eq!(occluded_sample.gpu_culled_draws, 16);
        assert_eq!(occluded_sample.vram_bytes, expected_vram);
        assert!(occluded_sample.culled_triangle_share() > 0.65);

        let open_sample = open_vista_path.record_meshlet_frame(MeshletFrameInput {
            view: view_from_eye(eye),
            instances: &open_vista_instances,
            shadow_draw_submissions: 24,
            visibility_error_pixels: 0,
            baseline_ms: 11.2,
            candidate_ms: 11.3,
        });
        assert_eq!(open_sample.cpu_draw_submissions, 24);
        assert_eq!(open_sample.gpu_culled_draws, 0);
        assert_eq!(open_sample.vram_bytes, expected_vram);
    }

    assert!(occluded_path.all_samples_valid());
    assert!(open_vista_path.all_samples_valid());
    assert!(
        occluded_path.mean_culled_triangle_share() > open_vista_path.mean_culled_triangle_share()
    );
    assert!(
        open_vista_path.mean_cpu_draw_submissions() > occluded_path.mean_cpu_draw_submissions()
    );

    let cluster_criteria = ClusterCullLaunchCriteria::default();
    assert_eq!(
        evaluate_cluster_cull_launch_gate(
            &[occluded_path.clone(), open_vista_path.clone()],
            &cluster_criteria,
        ),
        LaunchGateDecision::Ready
    );

    // Visibility regression on open-vista immediately defers cluster culling.
    let mut regressed_vis = open_vista_path.clone();
    regressed_vis.samples[2].visibility_error_pixels = 3;
    let vis_decision = evaluate_cluster_cull_launch_gate(
        &[occluded_path.clone(), regressed_vis],
        &cluster_criteria,
    );
    assert!(!vis_decision.is_ready());
    assert!(
        vis_decision
            .reasons()
            .contains(&LaunchGateReason::VisibilityRegression {
                max_allowed_pixels: 0,
                observed_pixels: 3,
            })
    );

    // Non-repeatable gain (one sample drops below min gain) defers launch.
    let mut flaky_occluded = occluded_path.clone();
    flaky_occluded.samples[3].candidate_ms = 9.3;
    let flaky_decision = evaluate_cluster_cull_launch_gate(
        &[flaky_occluded, open_vista_path.clone()],
        &cluster_criteria,
    );
    assert!(
        flaky_decision
            .reasons()
            .contains(&LaunchGateReason::RepeatableGainNotDemonstrated {
                required_samples: 4,
                passing_samples: 3,
            })
    );

    // Open-vista frame-time regression beyond ceiling defers launch.
    let mut slow_open = open_vista_path.clone();
    slow_open.samples[1].candidate_ms = 11.9;
    let open_reg_decision =
        evaluate_cluster_cull_launch_gate(&[occluded_path.clone(), slow_open], &cluster_criteria);
    assert!(
        open_reg_decision
            .reasons()
            .iter()
            .any(|reason| matches!(reason, LaunchGateReason::OpenVistaRegression { .. }))
    );

    // Exceeding VRAM ceiling defers launch.
    let tight_vram = ClusterCullLaunchCriteria {
        max_vram_bytes: expected_vram - 1,
        ..cluster_criteria
    };
    let vram_decision =
        evaluate_cluster_cull_launch_gate(&[occluded_path, open_vista_path], &tight_vram);
    assert!(
        vram_decision
            .reasons()
            .contains(&LaunchGateReason::VramBudgetExceeded {
                max_bytes: expected_vram - 1,
                observed_bytes: expected_vram,
            })
    );
}

#[test]
fn hlod_launch_gate_requires_open_vista_draw_pressure_and_repeatable_gains() {
    let criteria = HlodLaunchCriteria::default();

    // High open-vista draw & shadow pressure with repeatable frame-time gains -> Ready.
    let mut vista_ready = CameraPathTelemetry::new("city_vista", CameraPathKind::OpenVista);
    for gain in [1.4_f32, 1.1, 1.3] {
        vista_ready.record_sample(CullingComparisonSample {
            cpu_draw_submissions: 2_100,
            gpu_culled_draws: 120,
            submitted_triangles: 1_800_000,
            culled_triangles: 200_000,
            shadow_draw_submissions: 780,
            visibility_error_pixels: 0,
            vram_bytes: 48 * 1024 * 1024,
            baseline_ms: 14.0,
            candidate_ms: 14.0 - gain,
        });
    }
    assert_eq!(
        evaluate_hlod_launch_gate(&[vista_ready], &criteria),
        LaunchGateDecision::Ready
    );

    // Low open-vista draw counts and insufficient samples -> Defer with explicit reasons.
    let mut vista_small = CameraPathTelemetry::new("small_courtyard", CameraPathKind::OpenVista);
    vista_small.record_sample(CullingComparisonSample {
        cpu_draw_submissions: 320,
        gpu_culled_draws: 40,
        submitted_triangles: 120_000,
        culled_triangles: 30_000,
        shadow_draw_submissions: 95,
        visibility_error_pixels: 0,
        vram_bytes: 4 * 1024 * 1024,
        baseline_ms: 6.0,
        candidate_ms: 5.9,
    });
    let small_decision = evaluate_hlod_launch_gate(&[vista_small], &criteria);
    assert!(!small_decision.is_ready());
    assert!(
        small_decision
            .reasons()
            .contains(&LaunchGateReason::InsufficientSamples {
                required: 3,
                observed: 1,
            })
    );
    assert!(
        small_decision
            .reasons()
            .contains(&LaunchGateReason::DrawCountBelowThreshold {
                min_draws: 1_500,
                observed_draws: 320,
            })
    );
    assert!(
        small_decision
            .reasons()
            .contains(&LaunchGateReason::ShadowDrawCountBelowThreshold {
                min_shadow_draws: 500,
                observed_shadow_draws: 95,
            })
    );

    // Missing OpenVista trajectory defers HLOD; missing Occluded defers cluster culling.
    let occluded_only = CameraPathTelemetry::new("corridor", CameraPathKind::Occluded);
    assert!(
        evaluate_hlod_launch_gate(&[occluded_only], &criteria)
            .reasons()
            .contains(&LaunchGateReason::MissingRequiredPathKind {
                expected: CameraPathKind::OpenVista,
            })
    );
    let open_only = CameraPathTelemetry::new("vista", CameraPathKind::OpenVista);
    assert!(
        evaluate_cluster_cull_launch_gate(&[open_only], &ClusterCullLaunchCriteria::default())
            .reasons()
            .contains(&LaunchGateReason::MissingRequiredPathKind {
                expected: CameraPathKind::Occluded,
            })
    );

    // Non-finite timings are rejected rather than silently passing threshold comparisons.
    let mut nan_vista = CameraPathTelemetry::new("nan_vista", CameraPathKind::OpenVista);
    for _ in 0..3 {
        nan_vista.record_sample(CullingComparisonSample {
            cpu_draw_submissions: 2_500,
            shadow_draw_submissions: 900,
            baseline_ms: f32::NAN,
            candidate_ms: 10.0,
            ..Default::default()
        });
    }
    assert!(
        evaluate_hlod_launch_gate(&[nan_vista], &criteria)
            .reasons()
            .contains(&LaunchGateReason::InvalidTimingMeasurement)
    );
}

#[cfg(all(feature = "authoring", feature = "serde"))]
#[test]
fn telemetry_and_gate_decisions_roundtrip_ron() {
    let mut path = CameraPathTelemetry::new("vista_ron", CameraPathKind::OpenVista);
    path.record_sample(CullingComparisonSample {
        cpu_draw_submissions: 1_800,
        gpu_culled_draws: 90,
        submitted_triangles: 900_000,
        culled_triangles: 100_000,
        shadow_draw_submissions: 600,
        visibility_error_pixels: 0,
        vram_bytes: 16 * 1024 * 1024,
        baseline_ms: 12.5,
        candidate_ms: 11.4,
    });
    let encoded = ron::to_string(&path).unwrap();
    let decoded: CameraPathTelemetry = ron::from_str(&encoded).unwrap();
    assert_eq!(decoded, path);

    let decision = evaluate_hlod_launch_gate(&[path], &HlodLaunchCriteria::default());
    let encoded_decision = ron::to_string(&decision).unwrap();
    let decoded_decision: LaunchGateDecision = ron::from_str(&encoded_decision).unwrap();
    assert_eq!(decoded_decision, decision);
}
