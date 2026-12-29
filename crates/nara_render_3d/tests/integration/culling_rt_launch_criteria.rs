use nara_core::{
    Aabb3d, Affine3A, Mat4, Vec2, Vec3, camera::rh::proj::directx::perspective_infinite_reverse,
};
use nara_ecs::World;
use nara_render_3d::{
    MeshletCullingSeam, MeshletData3d, RenderLayers, SoftwareOccluder3d, SoftwareOccluderConfig,
    geometry,
};
use nara_render_core::gpu::{
    BlasGeometryDesc, GpuDeviceRequirements, RayTracingCapabilities, RayTracingGateReason,
    RayTracingLaunchCriteria, RayTracingLaunchDecision, RayTracingUseCase,
    RayTracingWorkloadEvidence, TlasInstanceDesc, evaluate_rt_launch_gate, wgpu,
};
use nara_render_data_3d::{
    VisibilityScene3d, VisibilityScratch3d,
    meshlet::{
        CameraPathKind, CameraPathTelemetry, ClusterCullLaunchCriteria, HlodLaunchCriteria,
        LaunchGateDecision, MeshletFrameInput, MeshletView, evaluate_cluster_cull_launch_gate,
        evaluate_hlod_launch_gate,
    },
};
use nara_scene::spatial::{Frustum, GlobalTransform, Transform};

fn view_at(eye: Vec3) -> MeshletView {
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
fn render_3d_visibility_and_meshlet_telemetry_gate_occluded_and_open_vista_paths() {
    let mesh = geometry::sphere(1.25, 24, 16).unwrap();
    let meshlet_component = MeshletData3d::new(mesh, 64).unwrap();
    let table = meshlet_component.table().clone();

    let mut world = World::new();
    world.insert_resource(MeshletCullingSeam);
    world.insert_resource(SoftwareOccluderConfig::default());
    let wall = world
        .spawn((
            SoftwareOccluder3d::quad_occluder(Vec2::splat(6.0)),
            GlobalTransform::from_transform(Transform::from_xyz(0.0, 0.0, -3.0)),
            RenderLayers::DEFAULT,
        ))
        .id();
    let occluded_entity = world.spawn(meshlet_component).id();

    let mut vis_scene = VisibilityScene3d::default();
    let mut scratch = VisibilityScratch3d::default();
    vis_scene.capture(&world);

    let occluded_bounds =
        Aabb3d::from_center_half_extents(Vec3::new(0.0, 0.0, -10.0), Vec3::splat(1.0)).unwrap();
    let cull_with_wall = vis_scene
        .prepare(view_at(Vec3::ZERO), &mut scratch, |entity, _| {
            entity == wall
        })
        .unwrap();
    assert!(!cull_with_wall.is_visible(occluded_entity, &occluded_bounds));

    // Verify back-facing clusters are rejected by the meshlet culling seam.
    let quad_mesh = geometry::quad(Vec2::ONE).unwrap();
    let quad_entity = world
        .spawn(MeshletData3d::new(quad_mesh.clone(), 1).unwrap())
        .id();
    vis_scene.capture(&world);
    let cull_seam = vis_scene
        .prepare(view_at(Vec3::ZERO), &mut scratch, |_, _| false)
        .unwrap();
    let back_facing = Affine3A::from_translation(Vec3::new(0.0, 0.0, -5.0))
        * Affine3A::from_rotation_y(std::f32::consts::PI);
    assert!(!cull_seam.mesh_visible(quad_entity, &quad_mesh, back_facing, true));

    // Collect controlled occluded vs open-vista telemetry over multi-cluster rigid spheres.
    let occluded_instances: Vec<_> = (0..6)
        .map(|i| {
            (
                &table,
                Affine3A::from_translation(Vec3::new(0.0, 0.0, -10.0 - i as f32 * 2.0)),
            )
        })
        .chain((0..14).map(|i| {
            (
                &table,
                Affine3A::from_translation(Vec3::new(0.0, 0.0, 12.0 + i as f32)),
            )
        }))
        .collect();
    let open_instances: Vec<_> = (0..20)
        .map(|i| {
            let col = (i % 5) as f32 - 2.0;
            let row = (i / 5) as f32 - 1.5;
            (
                &table,
                Affine3A::from_translation(Vec3::new(col * 5.0, row * 4.0, -32.0)),
            )
        })
        .collect();

    let mut occluded = CameraPathTelemetry::new("render3d_occluded", CameraPathKind::Occluded);
    let mut open_vista = CameraPathTelemetry::new("render3d_open_vista", CameraPathKind::OpenVista);
    for step in 0..3_u32 {
        let view = view_at(Vec3::new(0.0, 0.0, -(step as f32) * 0.25));
        occluded.record_meshlet_frame(MeshletFrameInput {
            view,
            instances: &occluded_instances,
            shadow_draw_submissions: 6,
            visibility_error_pixels: 0,
            baseline_ms: 8.8,
            candidate_ms: 7.5,
        });
        open_vista.record_meshlet_frame(MeshletFrameInput {
            view,
            instances: &open_instances,
            shadow_draw_submissions: 20,
            visibility_error_pixels: 0,
            baseline_ms: 10.2,
            candidate_ms: 10.3,
        });
    }

    assert_eq!(
        evaluate_cluster_cull_launch_gate(
            &[occluded.clone(), open_vista.clone()],
            &ClusterCullLaunchCriteria::default(),
        ),
        LaunchGateDecision::Ready
    );
    // Open vista only has 20 draws here, so regional HLOD stays cleanly deferred.
    assert!(
        !evaluate_hlod_launch_gate(&[occluded, open_vista], &HlodLaunchCriteria::default())
            .is_ready()
    );
}

#[test]
fn non_rt_adapters_and_default_device_keep_experimental_rt_disabled_and_defer_launch() {
    let default_requirements = GpuDeviceRequirements::default();
    assert!(RayTracingCapabilities::experimental_features_disabled(
        &default_requirements
    ));

    let cube = geometry::cuboid(Vec3::ONE).unwrap();
    let indices: Vec<u32> = cube.indices().iter().collect();
    let blas = BlasGeometryDesc::new(
        cube.positions().len() as u32,
        &indices,
        BlasGeometryDesc::OPAQUE,
    )
    .unwrap();
    let tlas = TlasInstanceDesc::new(
        [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
        ],
        0xFF,
        TlasInstanceDesc::FORCE_OPAQUE,
    )
    .unwrap();
    assert_eq!(blas.triangle_count(), 12);
    assert_eq!(tlas.mask(), 0xFF);

    let strong_evidence = RayTracingWorkloadEvidence {
        use_case: Some(RayTracingUseCase::OffScreenReflections),
        requires_ray_tracing_pipeline: false,
        required_blas_geometries: 16,
        required_tlas_instances: 64,
        hardware_support_coverage: 0.72,
        non_rt_fallback_verified: true,
        non_rt_backends_green: true,
        rt_pass_cost_ms: 1.1,
        acceleration_structure_vram_bytes: 32 * 1024 * 1024,
    };
    let criteria = RayTracingLaunchCriteria::default();

    let usable_limits = wgpu::Limits {
        max_blas_geometry_count: 64,
        max_tlas_instance_count: 1024,
        max_blas_primitive_count: 1024,
        ..Default::default()
    };
    let rt_features =
        wgpu::Features::EXPERIMENTAL_RAY_QUERY | wgpu::Features::EXPERIMENTAL_RAY_TRACING_PIPELINES;

    // Non-RT backends and adapters without inline ray queries always defer RT safely.
    for caps in [
        RayTracingCapabilities::from_adapter(
            wgpu::Backend::BrowserWebGpu,
            rt_features,
            &usable_limits,
        ),
        RayTracingCapabilities::from_adapter(wgpu::Backend::Gl, rt_features, &usable_limits),
        RayTracingCapabilities::from_adapter(wgpu::Backend::Noop, rt_features, &usable_limits),
        RayTracingCapabilities::from_adapter(
            wgpu::Backend::Vulkan,
            wgpu::Features::empty(),
            &usable_limits,
        ),
        RayTracingCapabilities::from_adapter(
            wgpu::Backend::Metal,
            rt_features,
            &wgpu::Limits::default(),
        ),
    ] {
        assert!(!caps.supported);
        let decision = evaluate_rt_launch_gate(caps, &strong_evidence, &criteria);
        assert!(!decision.is_ready());
        assert!(
            decision
                .reasons()
                .contains(&RayTracingGateReason::AdapterUnsupported)
        );
        assert!(
            decision
                .reasons()
                .contains(&RayTracingGateReason::RayQueryUnsupported)
        );
    }
}

#[test]
fn rt_launch_gate_enforces_offscreen_need_coverage_fallback_verification_and_limits() {
    let limits = wgpu::Limits {
        max_blas_geometry_count: 64,
        max_tlas_instance_count: 256,
        max_blas_primitive_count: 4096,
        max_acceleration_structures_per_shader_stage: 1,
        ..Default::default()
    };
    let query_only = RayTracingCapabilities::from_adapter(
        wgpu::Backend::Vulkan,
        wgpu::Features::EXPERIMENTAL_RAY_QUERY,
        &limits,
    );
    let full_rt = RayTracingCapabilities::from_adapter(
        wgpu::Backend::Vulkan,
        wgpu::Features::EXPERIMENTAL_RAY_QUERY | wgpu::Features::EXPERIMENTAL_RAY_TRACING_PIPELINES,
        &limits,
    );

    let criteria = RayTracingLaunchCriteria::default();
    let passing = RayTracingWorkloadEvidence {
        use_case: Some(RayTracingUseCase::OffScreenOcclusion),
        requires_ray_tracing_pipeline: false,
        required_blas_geometries: 32,
        required_tlas_instances: 128,
        hardware_support_coverage: 0.65,
        non_rt_fallback_verified: true,
        non_rt_backends_green: true,
        rt_pass_cost_ms: 1.4,
        acceleration_structure_vram_bytes: 64 * 1024 * 1024,
    };

    assert_eq!(
        criteria.evaluate(query_only, &passing),
        RayTracingLaunchDecision::Ready {
            use_case: RayTracingUseCase::OffScreenOcclusion,
        }
    );

    // Missing explicit off-screen use case -> Defer.
    let no_need = RayTracingWorkloadEvidence {
        use_case: None,
        ..passing.clone()
    };
    assert!(
        evaluate_rt_launch_gate(full_rt, &no_need, &criteria)
            .reasons()
            .contains(&RayTracingGateReason::MissingOffScreenNeed)
    );

    // Unverified non-RT fallback or failing non-RT backends -> Defer.
    let unverified = RayTracingWorkloadEvidence {
        non_rt_fallback_verified: false,
        non_rt_backends_green: false,
        ..passing.clone()
    };
    let unverified_decision = evaluate_rt_launch_gate(full_rt, &unverified, &criteria);
    assert!(
        unverified_decision
            .reasons()
            .contains(&RayTracingGateReason::NonRtFallbackUnverified)
    );
    assert!(
        unverified_decision
            .reasons()
            .contains(&RayTracingGateReason::NonRtBackendsNotGreen)
    );

    // Insufficient hardware coverage -> Defer.
    let low_coverage = RayTracingWorkloadEvidence {
        hardware_support_coverage: 0.20,
        ..passing.clone()
    };
    assert!(
        evaluate_rt_launch_gate(full_rt, &low_coverage, &criteria)
            .reasons()
            .contains(&RayTracingGateReason::InsufficientHardwareCoverage {
                min_percent: 50,
                observed_percent: 20,
            })
    );

    // Requesting full RT pipelines on a ray-query-only adapter -> Defer.
    let needs_pipeline = RayTracingWorkloadEvidence {
        requires_ray_tracing_pipeline: true,
        ..passing.clone()
    };
    assert!(
        evaluate_rt_launch_gate(query_only, &needs_pipeline, &criteria)
            .reasons()
            .contains(&RayTracingGateReason::RayTracingPipelineUnsupported)
    );
    assert!(evaluate_rt_launch_gate(full_rt, &needs_pipeline, &criteria).is_ready());

    // Exceeding BLAS/TLAS limits, frame cost, and VRAM ceiling -> Defer with all reasons.
    let over_limits = RayTracingWorkloadEvidence {
        required_blas_geometries: 128,
        required_tlas_instances: 512,
        rt_pass_cost_ms: 3.5,
        acceleration_structure_vram_bytes: 512 * 1024 * 1024,
        ..passing.clone()
    };
    let over_decision = evaluate_rt_launch_gate(full_rt, &over_limits, &criteria);
    assert!(
        over_decision
            .reasons()
            .contains(&RayTracingGateReason::BlasGeometryLimitExceeded {
                required: 128,
                limit: 64,
            })
    );
    assert!(
        over_decision
            .reasons()
            .contains(&RayTracingGateReason::TlasInstanceLimitExceeded {
                required: 512,
                limit: 256,
            })
    );
    assert!(
        over_decision
            .reasons()
            .contains(&RayTracingGateReason::FrameBudgetExceeded {
                max_cost_us: 2_000,
                observed_cost_us: 3_500,
            })
    );
    assert!(
        over_decision
            .reasons()
            .contains(&RayTracingGateReason::VramBudgetExceeded {
                max_bytes: 256 * 1024 * 1024,
                observed_bytes: 512 * 1024 * 1024,
            })
    );

    // Non-finite telemetry metrics are rejected.
    let nan_cost = RayTracingWorkloadEvidence {
        rt_pass_cost_ms: f32::NAN,
        ..passing
    };
    assert!(
        evaluate_rt_launch_gate(full_rt, &nan_cost, &criteria)
            .reasons()
            .contains(&RayTracingGateReason::InvalidMetric)
    );
}
