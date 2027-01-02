use crate::{Extent2d, ViewportRect};
use std::time::Duration;

use super::*;
use crate::prepare_tests::gpu::{shared_gpu, wait_for_submission};

const GPU_TIMEOUT: Duration = Duration::from_secs(5);

fn wait_for_history(gpu: &GpuContext, resources: &GpuFrameResources) {
    if let Some((_, submission)) = resources.in_flight_history.back() {
        wait_for_submission(gpu, submission, GPU_TIMEOUT);
    }
}

#[test]
fn temporal_context_reprojects_and_resets_on_discontinuities() {
    let extent = Extent2d::new(64, 64).unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let proj_a = Mat4::from_scale(Vec3::new(1.0, 1.0, 1.0));
    let proj_b = Mat4::from_scale(Vec3::new(1.5, 1.5, 1.0));
    let previous = TemporalSample {
        window_generation: None,
        source,
        target: RenderTarget::PrimaryWindow,
        submission_sequence: 1,
        camera_entity: Entity::PLACEHOLDER,
        layers: RenderLayerMask::DEFAULT,
        camera: ViewTemporalCamera {
            world_to_clip: Mat4::IDENTITY,
            relative_world_to_clip: proj_a,
            projection: Some(proj_a),
            position: Vec3::ZERO,
            forward: Vec3::NEG_Z,
            right: Vec3::X,
            viewport: ViewportRect::from_extent(extent).unwrap(),
            extent,
        },
        camera_origin_exempt: false,
        cuts: ViewTemporalCuts::default(),
        time_seconds: 1.0,
        delta_seconds: 0.016,
        has_clock: true,
        world_origin_offset: [0.0; 3],
    };
    let mut current = TemporalSample {
        time_seconds: 2.0,
        submission_sequence: 2,
        camera: ViewTemporalCamera {
            world_to_clip: Mat4::from_translation(Vec3::X),
            position: Vec3::X,
            ..previous.camera
        },
        ..previous
    };
    let first = previous.context(None, 0);
    assert!(first.reset_geometry);
    assert_eq!(first.prev_world_to_clip, previous.camera.world_to_clip);
    let next = current.context(Some(&previous), 1);
    assert!(!next.reset_geometry);
    assert_eq!(next.prev_world_to_clip, previous.camera.world_to_clip);
    assert_eq!(next.frame_index, 1);
    assert_eq!(next.time_seconds, 2.0);
    assert!((next.delta_seconds - 1.0).abs() < 1e-6);
    // Duplicate submission of the exact same clock sample produces zero delta_seconds.
    assert_eq!(previous.context(Some(&previous), 1).delta_seconds, 0.0);
    // At this elapsed time a single-precision clock advances in 62.5 ms increments.
    let mut late = previous;
    late.time_seconds = f64::from(1 << 19);
    for frame in 1..=120 {
        let sample = TemporalSample {
            time_seconds: f64::from(1 << 19) + f64::from(frame) / 60.0,
            ..late
        };
        let context = sample.context(Some(&late), frame);
        assert!(!context.reset_geometry);
        assert!((context.delta_seconds - 1.0 / 60.0).abs() < 1e-7);
        late = sample;
    }
    current.cuts.lighting = Some(1);
    let lighting = current.context(Some(&previous), 1);
    assert!(!lighting.reset_geometry);
    assert!(lighting.reset_lighting);
    assert_eq!(lighting.prev_world_to_clip, previous.camera.world_to_clip);
    assert!(!current.context(Some(&current), 2).reset_lighting);
    current.cuts.lighting = None;

    // Changing camera projection (FOV/aspect/ortho) must trigger reset_geometry.
    current.camera.projection = Some(proj_b);
    assert!(current.context(Some(&previous), 1).reset_geometry);
    current.camera.projection = Some(proj_a);
    current.camera.extent.width += 1;
    assert!(current.context(Some(&previous), 1).reset_geometry);
    current.camera.extent = extent;
    current.camera.viewport.physical_width -= 1;
    assert!(current.context(Some(&previous), 1).reset_geometry);
    current.camera.viewport = previous.camera.viewport;
    current.cuts.geometry = Some(1);
    let cut = current.context(Some(&previous), 1);
    assert!(cut.reset_geometry);
    assert_eq!(cut.frame_index, 1);
    assert_eq!(cut.prev_world_to_clip, current.camera.world_to_clip);
    assert!(!current.context(Some(&current), 2).reset_geometry);
    current.cuts.geometry = None;
    current.camera.position = Vec3::X * 100.0;
    assert!(current.context(Some(&previous), 1).reset_geometry);
    current.camera.position = Vec3::X;
    current.camera.right = Vec3::NEG_X;
    assert!(current.context(Some(&previous), 1).reset_geometry);

    // Manual ViewMapping3d::new (projection = None) must reset history if the clip matrix
    // changes while the camera pose stays fixed (e.g., an FOV jump).
    let manual_prev = TemporalSample {
        submission_sequence: 1,
        camera_entity: Entity::PLACEHOLDER,
        layers: RenderLayerMask::DEFAULT,
        camera: ViewTemporalCamera {
            projection: None,
            ..previous.camera
        },
        ..previous
    };
    let manual_fov_jump = TemporalSample {
        submission_sequence: 2,
        time_seconds: 2.0,
        camera: ViewTemporalCamera {
            projection: None,
            world_to_clip: proj_b,
            relative_world_to_clip: proj_b,
            ..previous.camera
        },
        ..previous
    };
    assert!(
        manual_fov_jump
            .context(Some(&manual_prev), 1)
            .reset_geometry
    );
}

#[test]
fn sample_count_key_changes_and_removal_cut_both_histories() {
    let mut previous = manual_temporal_sample(Vec3::ZERO, Mat4::IDENTITY);
    // The 3D pass includes the sample count in the geometry revision, even for Off.
    for (key, reset) in [
        (Some(1), true),
        (Some(4), true),
        (Some(4), false),
        (Some(1), true),
        (None, true),
        (None, false),
    ] {
        let mut next = previous;
        next.cuts.geometry = key;
        let context = next.context(Some(&previous), 1);
        assert_eq!(
            (context.reset_geometry, context.reset_lighting),
            (reset, reset)
        );
        previous = next;
    }
}

fn manual_temporal_sample(position: Vec3, relative: Mat4) -> TemporalSample {
    let extent = Extent2d::new(64, 64).unwrap();
    TemporalSample {
        window_generation: None,
        source: RenderFrameSourceGeneration::try_acquire().unwrap(),
        target: RenderTarget::PrimaryWindow,
        submission_sequence: 1,
        camera_entity: Entity::PLACEHOLDER,
        layers: RenderLayerMask::DEFAULT,
        camera: ViewTemporalCamera {
            world_to_clip: relative * Mat4::from_translation(-position),
            relative_world_to_clip: relative,
            projection: None,
            position,
            forward: Vec3::NEG_Z,
            right: Vec3::X,
            extent,
            viewport: ViewportRect::from_extent(extent).unwrap(),
        },
        camera_origin_exempt: false,
        world_origin_offset: [1_000_000_000_000.0, 0.0, 0.0],
        cuts: ViewTemporalCuts::default(),
        time_seconds: 0.0,
        delta_seconds: 0.0,
        has_clock: false,
    }
}

#[test]
fn manual_projection_preserves_history_across_a_rebase_with_rounded_absolute_clip() {
    let relative = Mat4::from_rotation_z(0.35) * Mat4::from_scale(Vec3::new(1.5, 1.5, 1.0));
    let position = Vec3::new(10_001.0, 23_456.0, 0.0);
    let shift = Vec3::new(40_000.0, 0.0, 0.0);
    let previous = manual_temporal_sample(position + shift, relative);
    let mut current = TemporalSample {
        submission_sequence: 2,
        camera: ViewTemporalCamera {
            world_to_clip: relative * Mat4::from_translation(-position),
            position,
            ..previous.camera
        },
        world_origin_offset: (DVec3::from_array(previous.world_origin_offset) + shift.as_dvec3())
            .to_array(),
        ..previous
    };
    assert!(
        !current
            .camera
            .world_to_clip
            .abs_diff_eq(absolute_clip(relative, position), 1e-4)
    );
    let temporal = current.context(Some(&previous), 1);
    assert!(!temporal.reset_geometry);
    assert_eq!(
        temporal.prev_world_to_clip,
        absolute_clip(relative, position)
    );
    assert_eq!(temporal.prev_relative_world_to_clip, relative);
    assert_eq!(temporal.prev_origin, position);

    // Manual mappings can also have cancellation in their reconstructed relative matrices.
    let mut previous = previous;
    for camera in [&mut previous.camera, &mut current.camera] {
        camera.relative_world_to_clip = absolute_clip(camera.world_to_clip, -camera.position);
    }
    assert!(
        !previous
            .camera
            .relative_world_to_clip
            .abs_diff_eq(current.camera.relative_world_to_clip, 1e-4)
    );
    assert!(!current.context(Some(&previous), 1).reset_geometry);

    let mut translated = current;
    translated.camera.relative_world_to_clip.w_axis.x += 1.0;
    translated.camera.world_to_clip.w_axis.x += 1.0;
    assert!(translated.context(Some(&previous), 1).reset_geometry);

    current.camera.relative_world_to_clip.x_axis *= 1.1;
    current.camera.world_to_clip =
        current.camera.relative_world_to_clip * Mat4::from_translation(-position);
    assert!(current.context(Some(&previous), 1).reset_geometry);
}

#[test]
fn exempt_camera_uses_its_own_basis_for_previous_clip_and_projection_changes() {
    let position = Vec3::new(2.0, -1.0, 0.0);
    let relative = Mat4::from_scale(Vec3::new(1.5, 1.5, 1.0));
    let previous = TemporalSample {
        camera_origin_exempt: true,
        ..manual_temporal_sample(position, relative)
    };
    for shift in [8.0, 256.0] {
        let origin = DVec3::from_array(previous.world_origin_offset) + DVec3::X * shift;
        let mut current = TemporalSample {
            submission_sequence: 2,
            world_origin_offset: origin.to_array(),
            ..previous
        };
        let temporal = current.context(Some(&previous), 1);
        assert!(!temporal.reset_geometry, "rebase of {shift} m");
        assert!(!temporal.reset_lighting);
        assert_eq!(temporal.prev_origin, position);
        assert_eq!(temporal.prev_world_to_clip, previous.camera.world_to_clip);
        assert_eq!(temporal.prev_relative_world_to_clip, relative);
        assert_eq!(temporal.world_position_f64(Vec3::ONE), origin + DVec3::ONE);

        current.camera.relative_world_to_clip.x_axis *= 1.25;
        current.camera.world_to_clip =
            current.camera.relative_world_to_clip * Mat4::from_translation(-position);
        let cut = current.context(Some(&previous), 1);
        assert!(cut.reset_geometry, "lens change during rebase of {shift} m");
        assert_eq!(cut.prev_world_to_clip, current.camera.world_to_clip);
    }
}

#[test]
fn either_camera_domain_transition_cuts_geometry_and_keeps_the_clock() {
    for camera_origin_exempt in [false, true] {
        let previous = TemporalSample {
            camera_origin_exempt: !camera_origin_exempt,
            time_seconds: 1.0,
            has_clock: true,
            ..manual_temporal_sample(Vec3::ZERO, Mat4::IDENTITY)
        };
        let current = TemporalSample {
            camera_origin_exempt,
            time_seconds: 1.25,
            submission_sequence: 2,
            ..previous
        };
        let cut = current.context(Some(&previous), 1);
        assert!(cut.reset_geometry);
        assert!(cut.reset_lighting);
        assert_eq!(cut.frame_index, 1);
        assert_eq!(cut.delta_seconds, 0.25);
        assert!(!current.context(Some(&current), 2).reset_geometry);
    }
}

#[test]
fn orthographic_camera_at_100m_has_exact_zero_relative_translation_error() {
    let origin = Vec3::new(100_000_000.0, 0.0, 0.0);
    let world_from_camera = Mat4::from_translation(origin);
    let projection = Mat4::from_cols(
        nara_core::Vec4::new(1.0 / 3.0, 0.0, 0.0, 0.0),
        nara_core::Vec4::new(0.0, 1.0 / 3.0, 0.0, 0.0),
        nara_core::Vec4::new(0.0, 0.0, 1.0 / 99.9, 0.0),
        nara_core::Vec4::new(0.0, 0.0, 100.0 / 99.9, 1.0),
    );
    let mapping = crate::ViewMapping3d::from_camera(world_from_camera, projection).unwrap();
    assert_eq!(mapping.camera_world_position(), Some(origin));
    assert_eq!(mapping.view_to_clip_matrix(), Some(projection));
    let relative = mapping.relative_world_to_clip_matrix().unwrap();
    // Relative origin (0, 0, -10) maps to exact X=0 NDC with zero f32 cancellation!
    let clip = relative * nara_core::Vec4::new(0.0, 0.0, -10.0, 1.0);
    assert!(clip.x.abs() < 1e-7, "expected zero X offset, got {clip:?}");
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn persistent_textures_critical_pressure_releases_optional_history_and_recovers() {
    use nara_core::MemoryPressureLevel::*;
    let gpu = shared_gpu(None);
    let mut res = GpuFrameResources::new(&gpu);
    let key = PersistentTextureKey {
        view: RenderViewId::try_acquire().unwrap(),
        slot: "test.optional",
        target: RenderTarget::PrimaryWindow,
    };
    let desc = PooledTextureDescriptor::target(
        Extent2d::new(8, 8).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let group = HistoryGroup {
        requests: vec![(key, desc)],
        optional: true,
    };
    let world = nara_ecs::World::new();
    for (pressure, expected) in [(Nominal, 2), (Critical, 0), (Nominal, 2), (Nominal, 0)] {
        res.set_pressure(pressure);
        res.apply_budget(RenderMemoryBudget::for_target());
        res.begin_frame(gpu.epoch());
        res.plan_history(&gpu, world.id(), [&group].into_iter())
            .unwrap();
        if pressure == Critical {
            assert!(res.skipped_history.contains(&key));
            assert_eq!(res.persistent_textures.residency(), (0, 0));
            continue;
        }
        let mut work = WgpuNativeWorkStats::default();
        let pair = res
            .acquire_persistent_texture(&gpu, &mut work, key, desc, false)
            .unwrap();
        assert_eq!(pair.history_valid, expected == 0);
        assert_eq!(work.created_texture_calls, expected);
        let mut retained = Vec::new();
        res.retain_transients(&mut retained);
        let owner = gpu.owner().unwrap();
        let ticket = gpu.submit_owned(&owner, [], retained).unwrap().0;
        res.end_frame(&gpu, &owner, Some(&ticket), None);
        drop(owner);
        wait_for_history(&gpu, &res);
        assert_eq!(res.persistent_textures.residency().1, 2);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn persistent_textures_flip_only_on_submission_and_reclaim_inactive_views() {
    let gpu = shared_gpu(None);
    let mut resources = GpuFrameResources::new(&gpu);
    let key = PersistentTextureKey {
        view: RenderViewId::try_acquire().unwrap(),
        slot: "test.history",
        target: RenderTarget::PrimaryWindow,
    };
    let descriptor = PooledTextureDescriptor::target(
        Extent2d::new(4, 4).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let resized = PooledTextureDescriptor::target(
        Extent2d::new(8, 8).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let finish = |resources: &mut GpuFrameResources, commit| {
        resources.stage_target(key.target, 0, 0);
        let owner = gpu.owner().unwrap();
        let ticket = if commit {
            let mut retained = Vec::new();
            resources.retain_transients(&mut retained);
            Some(gpu.submit_owned(&owner, [], retained).unwrap().0)
        } else {
            None
        };
        resources.end_frame(&gpu, &owner, ticket.as_ref(), None);
        resources.begin_frame(gpu.epoch());
    };
    let mut work = WgpuNativeWorkStats::default();
    resources.begin_frame(gpu.epoch());
    let first = resources
        .acquire_persistent_texture(&gpu, &mut work, key, descriptor, false)
        .unwrap();
    assert!(!first.history_valid);
    assert!(first.prev.is_none());
    let first_view = first.current.clone();
    let first_residency = first.current_residency;
    finish(&mut resources, true);
    let allocations = work.created_texture_calls;
    let second = resources
        .acquire_persistent_texture(&gpu, &mut work, key, descriptor, false)
        .unwrap();
    assert_eq!(second.prev, Some(&first_view));
    assert_eq!(second.prev_residency, Some(first_residency));
    let second_view = second.current.clone();
    finish(&mut resources, false);
    let retry = resources
        .acquire_persistent_texture(&gpu, &mut work, key, descriptor, false)
        .unwrap();
    assert_eq!(retry.prev, Some(&first_view));
    assert_eq!(retry.current, &second_view);
    assert_eq!(work.created_texture_calls, allocations);
    finish(&mut resources, true);
    for (new_descriptor, reset) in [(descriptor, true), (resized, false)] {
        let invalidated = resources
            .acquire_persistent_texture(&gpu, &mut work, key, new_descriptor, reset)
            .unwrap();
        assert!(!invalidated.history_valid);
        assert!(invalidated.prev.is_none());
        if reset {
            assert_eq!(invalidated.current, &first_view);
            assert_eq!(work.created_texture_calls, allocations);
        } else {
            assert_ne!(invalidated.current, &first_view);
            assert_ne!(invalidated.current, &second_view);
        }
        finish(&mut resources, false);
    }
    let restored = resources
        .acquire_persistent_texture(&gpu, &mut work, key, descriptor, false)
        .unwrap();
    assert_eq!(restored.prev, Some(&second_view));
    assert_eq!(restored.current, &first_view);
    finish(&mut resources, true);
    for _ in 0..HISTORY_IDLE_FRAMES {
        finish(&mut resources, true);
        assert!(resources.persistent.contains_key(&key));
    }
    finish(&mut resources, false);
    assert!(resources.persistent.contains_key(&key));
    finish(&mut resources, true);
    assert!(!resources.persistent.contains_key(&key));
    let recreated = resources
        .acquire_persistent_texture(&gpu, &mut work, key, descriptor, false)
        .unwrap();
    assert!(!recreated.history_valid);
    finish(&mut resources, true);
    finish(&mut resources, true);
    let skipped_write = resources
        .acquire_persistent_texture(&gpu, &mut work, key, descriptor, false)
        .unwrap();
    assert!(!skipped_write.history_valid);
    assert!(skipped_write.prev.is_none());
    finish(&mut resources, false);
    // Saturating the dedicated persistent pool (without starving the transient pool)
    // and then replacing a view after GPU completion must reclaim inactive history cleanly.
    resources.persistent_textures = TextureCache::with_max_active(8);
    resources.persistent.clear();
    for _ in 0..4 {
        let vkey = PersistentTextureKey {
            view: RenderViewId::try_acquire().unwrap(),
            slot: "test.pool_pressure",
            target: RenderTarget::PrimaryWindow,
        };
        let _ = resources
            .acquire_persistent_texture(&gpu, &mut work, vkey, descriptor, false)
            .unwrap();
    }
    finish(&mut resources, true);
    wait_for_history(&gpu, &resources);
    let replacement = PersistentTextureKey {
        view: RenderViewId::try_acquire().unwrap(),
        slot: "test.pool_pressure",
        target: RenderTarget::PrimaryWindow,
    };
    let _ = resources
        .acquire_persistent_texture(&gpu, &mut work, replacement, descriptor, false)
        .unwrap();
    finish(&mut resources, true);
    resources.discard_caches();
    assert!(resources.persistent.is_empty());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn full_history_pool_resizes_its_last_view_with_one_rollback_pair() {
    let gpu = shared_gpu(None);
    let mut resources = GpuFrameResources::new(&gpu);
    // Exercise replacement under full pressure even when the production ceiling changes.
    resources.persistent_textures = TextureCache::with_max_active(128);
    let keys: [_; 64] = std::array::from_fn(|_| PersistentTextureKey {
        view: RenderViewId::try_acquire().unwrap(),
        slot: "test.full_history",
        target: RenderTarget::PrimaryWindow,
    });
    let descriptor = |width| {
        PooledTextureDescriptor::target(
            Extent2d::new(width, 4).unwrap(),
            wgpu::TextureFormat::Rgba8Unorm,
        )
    };
    let mut work = WgpuNativeWorkStats::default();
    for (width, reset) in [(4, false), (8, false), (8, true)] {
        let peak = if width == 8 && !reset { 130 } else { 128 };
        resources.persistent_textures.set_max_active(Some(peak));
        resources.begin_frame(gpu.epoch());
        for (index, key) in keys.into_iter().enumerate() {
            let last = index == keys.len() - 1;
            let pair = resources
                .acquire_persistent_texture(
                    &gpu,
                    &mut work,
                    key,
                    descriptor(if last { width } else { 4 }),
                    last && reset,
                )
                .unwrap();
            assert_eq!(pair.history_valid, width != 4 && !last);
        }
        assert_eq!(resources.persistent_textures.residency().1, peak);
        let mut retained = Vec::new();
        resources.retain_transients(&mut retained);
        let owner = gpu.owner().unwrap();
        let (ticket, _) = gpu.submit_owned(&owner, [], retained).unwrap();
        resources.end_frame(&gpu, &owner, Some(&ticket), None);
        drop(owner);
        wait_for_submission(&gpu, &ticket, GPU_TIMEOUT);
        assert_eq!(resources.persistent_textures.residency().1, 128);
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn overlapping_pending_submissions_preserve_ping_pong_history_and_advance_temporal_state() {
    let gpu = shared_gpu(None);
    let mut resources = GpuFrameResources::new(&gpu);
    let view = RenderViewId::try_acquire().unwrap();
    let key = PersistentTextureKey {
        view,
        slot: "test.overlapping",
        target: RenderTarget::PrimaryWindow,
    };
    let extent = Extent2d::new(8, 8).unwrap();
    let descriptor = PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba16Float);
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let camera = ViewTemporalCamera {
        world_to_clip: Mat4::IDENTITY,
        relative_world_to_clip: Mat4::IDENTITY,
        projection: Some(Mat4::IDENTITY),
        position: Vec3::ZERO,
        forward: Vec3::NEG_Z,
        right: Vec3::X,
        viewport: ViewportRect::from_extent(extent).unwrap(),
        extent,
    };
    let owner = gpu.owner().unwrap();
    let mut work = WgpuNativeWorkStats::default();
    let mut written_views = Vec::new();
    let mut initial_allocs = 0;

    // Submit three consecutive frames WITHOUT polling/waiting on the GPU between frames
    // (matching browser WebGPU overlapping async submissions).
    for step in 0..3u32 {
        resources.begin_frame(gpu.epoch());
        let temporal = resources.prepare_temporal(
            view,
            TemporalSample {
                window_generation: None,
                source,
                target: RenderTarget::PrimaryWindow,
                submission_sequence: resources.next_submission_sequence(),
                camera_entity: Entity::PLACEHOLDER,
                layers: RenderLayerMask::DEFAULT,
                camera,
                camera_origin_exempt: false,
                cuts: ViewTemporalCuts::default(),
                time_seconds: f64::from(step) * 0.016,
                delta_seconds: 0.016,
                has_clock: true,
                world_origin_offset: [0.0; 3],
            },
        );
        assert_eq!(temporal.frame_index, step);
        assert_eq!(temporal.reset_geometry, step == 0);
        let pair = resources
            .acquire_persistent_texture(&gpu, &mut work, key, descriptor, false)
            .unwrap();
        if step == 0 {
            assert!(!pair.history_valid);
            assert!(pair.prev.is_none());
            initial_allocs = work.created_texture_calls;
        } else {
            assert!(pair.history_valid, "step {step} lost overlapping history");
            assert_eq!(pair.prev, Some(&written_views[(step - 1) as usize]));
            assert_eq!(
                work.created_texture_calls, initial_allocs,
                "overlapping submission at step {step} allocated extra persistent textures"
            );
        }
        written_views.push(pair.current.clone());
        let mut retained = Vec::new();
        resources.retain_transients(&mut retained);
        let (ticket, _) = gpu.submit_owned(&owner, [], retained).unwrap();
        resources.end_frame(&gpu, &owner, Some(&ticket), None);
    }
    assert_eq!(written_views[0], written_views[2]);
    assert_ne!(written_views[0], written_views[1]);
    drop(owner);
    wait_for_history(&gpu, &resources);
    resources.begin_frame(gpu.epoch());
    assert!(resources.in_flight_history.is_empty());
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn temporal_camera_resets_on_view_gaps_and_texture_gaps_only_reset_their_slot() {
    use crate::RenderImage2d;

    let gpu = shared_gpu(None);
    let mut resources = GpuFrameResources::new(&gpu);
    let view = RenderViewId::try_acquire().unwrap();
    let extent = Extent2d::new(8, 8).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let descriptor = PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba16Float);
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let first = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let second = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let owner = gpu.owner().unwrap();
    let mut work = WgpuNativeWorkStats::default();
    let mut written = None;

    let mut previous_write = false;
    for (target, present, write, reset) in [
        (first, true, true, true),
        (first, true, true, false),
        (second, true, true, true),
        (first, true, true, true),
        (first, false, false, false),
        (first, true, true, true),
        (first, true, false, false),
        (first, true, true, false),
        (first, true, true, false),
    ] {
        gpu.collect(&owner).unwrap();
        resources.begin_frame(gpu.epoch());
        let mut encoder = gpu.device().create_command_encoder(&Default::default());
        resources.stage_target(target, 0, 0);
        if present {
            let temporal = resources.prepare_temporal(
                view,
                TemporalSample {
                    window_generation: None,
                    source,
                    target,
                    submission_sequence: resources.next_submission_sequence(),
                    camera_entity: Entity::PLACEHOLDER,
                    layers: RenderLayerMask::DEFAULT,
                    camera: ViewTemporalCamera {
                        world_to_clip: Mat4::IDENTITY,
                        relative_world_to_clip: Mat4::IDENTITY,
                        projection: Some(Mat4::IDENTITY),
                        position: Vec3::ZERO,
                        forward: Vec3::NEG_Z,
                        right: Vec3::X,
                        extent,
                        viewport,
                    },
                    camera_origin_exempt: false,
                    cuts: ViewTemporalCuts::default(),
                    time_seconds: 1.0,
                    delta_seconds: 0.016,
                    has_clock: true,
                    world_origin_offset: [0.0; 3],
                },
            );
            assert_eq!(temporal.target, target);
            assert_eq!(temporal.reset_geometry, reset);
            assert_eq!(temporal.reset_lighting, reset);
            assert_eq!(temporal.frame_index == 0, reset);
            let always = resources
                .acquire_persistent_texture(
                    &gpu,
                    &mut work,
                    PersistentTextureKey {
                        view,
                        slot: "test.continuous",
                        target,
                    },
                    descriptor,
                    false,
                )
                .unwrap();
            assert_eq!(always.history_valid, !reset);
            drop(crate::gpu::begin_color_pass(
                &mut encoder,
                always.current,
                "continuous history",
                wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            ));
            if write {
                let pair = resources
                    .acquire_persistent_texture(
                        &gpu,
                        &mut work,
                        PersistentTextureKey {
                            view,
                            slot: "test.temporal",
                            target,
                        },
                        descriptor,
                        false,
                    )
                    .unwrap();
                let valid = !reset && previous_write;
                assert_eq!(pair.history_valid, valid);
                assert_eq!(pair.prev, written.as_ref().filter(|_| valid));
                drop(crate::gpu::begin_color_pass(
                    &mut encoder,
                    pair.current,
                    "test temporal write",
                    wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                ));
                written = Some(pair.current.clone());
            }
        }
        previous_write = write;
        let mut retained = Vec::new();
        resources.retain_transients(&mut retained);
        let (ticket, _) = gpu
            .submit_owned(&owner, [encoder.finish()], retained)
            .unwrap();
        resources.end_frame(&gpu, &owner, Some(&ticket), None);
    }
    drop(owner);
    wait_for_history(&gpu, &resources);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn temporal_view_identity_and_layers_commit_only_with_the_submission() {
    let gpu = shared_gpu(None);
    let owner = gpu.owner().unwrap();
    let mut resources = GpuFrameResources::new(&gpu);
    let view = RenderViewId::try_acquire().unwrap();
    let mut world = nara_ecs::World::new();
    let first_camera = world.spawn_empty().id();
    let second_camera = world.spawn_empty().id();
    let extent = Extent2d::new(8, 8).unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut sample = TemporalSample {
        window_generation: None,
        source,
        target: RenderTarget::PrimaryWindow,
        submission_sequence: 0,
        camera_entity: first_camera,
        layers: RenderLayerMask::DEFAULT,
        camera: ViewTemporalCamera {
            world_to_clip: Mat4::IDENTITY,
            relative_world_to_clip: Mat4::IDENTITY,
            projection: Some(Mat4::IDENTITY),
            position: Vec3::ZERO,
            forward: Vec3::NEG_Z,
            right: Vec3::X,
            extent,
            viewport: ViewportRect::from_extent(extent).unwrap(),
        },
        camera_origin_exempt: false,
        world_origin_offset: [0.0; 3],
        cuts: ViewTemporalCuts::default(),
        time_seconds: 0.0,
        delta_seconds: 1.0 / 60.0,
        has_clock: true,
    };
    let first_layers = RenderLayerMask::DEFAULT;
    let second_layers = RenderLayerMask::layer(4);
    let mut last_reset = 0;
    for (camera_entity, layers, commit, reset) in [
        (first_camera, first_layers, true, true),
        (first_camera, second_layers, false, true),
        (first_camera, first_layers, true, false),
        (first_camera, second_layers, true, true),
        (first_camera, second_layers, true, false),
        (second_camera, second_layers, false, true),
        (second_camera, second_layers, true, true),
        (second_camera, second_layers, true, false),
    ] {
        resources.begin_frame(gpu.epoch());
        sample.camera_entity = camera_entity;
        sample.layers = layers;
        sample.submission_sequence = resources.next_submission_sequence();
        sample.time_seconds = sample.submission_sequence as f64 / 60.0;
        let temporal = resources.prepare_temporal(view, sample);
        assert_eq!(temporal.reset_geometry, reset);
        assert_eq!(temporal.reset_lighting, reset);
        let generation = resources.pending_temporal[&view].reset_generation;
        assert_eq!(
            generation,
            if reset {
                sample.submission_sequence
            } else {
                last_reset
            }
        );
        let ticket = commit.then(|| gpu.submit_owned(&owner, [], Vec::new()).unwrap().0);
        resources.end_frame(&gpu, &owner, ticket.as_ref(), None);
        if commit {
            last_reset = generation;
        }
        assert_eq!(resources.temporal[&view].reset_generation, last_reset);
    }
}

#[derive(Clone, Copy)]
enum Change {
    OtherTarget,
    Retry,
    Cut,
    Resize,
    Skip,
}
fn check_target_history(change: Change) {
    let gpu = shared_gpu(None);
    let mut resources = GpuFrameResources::new(&gpu);
    let mut work = WgpuNativeWorkStats::default();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let views = [(); 2].map(|_| RenderViewId::try_acquire().unwrap());
    let targets =
        [(); 2].map(|_| RenderTarget::Image(crate::RenderImage2d::allocate_handle().unwrap()));
    for step in 0..3 {
        let owner = gpu.owner().unwrap();
        gpu.collect(&owner).unwrap();
        resources.begin_frame(gpu.epoch());
        let alternate = step == 1 && matches!(change, Change::OtherTarget);
        let target = targets[alternate as usize];
        let view = views[alternate as usize];
        let cut = step == 2 && matches!(change, Change::Cut);
        let resize = step == 2 && matches!(change, Change::Resize);
        let extent = Extent2d::new(if resize { 16 } else { 8 }, 8).unwrap();
        let viewport = ViewportRect::from_extent(extent).unwrap();
        let sample = TemporalSample {
            window_generation: None,
            source,
            target,
            submission_sequence: resources.next_submission_sequence(),
            camera_entity: Entity::PLACEHOLDER,
            layers: RenderLayerMask::DEFAULT,
            camera: ViewTemporalCamera {
                world_to_clip: Mat4::IDENTITY,
                relative_world_to_clip: Mat4::IDENTITY,
                projection: Some(Mat4::IDENTITY),
                position: Vec3::ZERO,
                forward: Vec3::NEG_Z,
                right: Vec3::X,
                extent,
                viewport,
            },
            camera_origin_exempt: false,
            cuts: ViewTemporalCuts {
                geometry: cut.then_some(1),
                lighting: None,
                upscaler: None,
            },
            time_seconds: 1.0,
            delta_seconds: 0.016,
            has_clock: true,
            world_origin_offset: [0.0; 3],
        };
        let temporal = resources.prepare_temporal(view, sample);
        let mut encoder = gpu.device().create_command_encoder(&Default::default());
        if step == 2 {
            assert_eq!(temporal.reset_geometry, cut || resize);
            assert_eq!(
                temporal.target_sequence,
                if matches!(change, Change::OtherTarget | Change::Retry) {
                    2
                } else {
                    3
                }
            );
        }
        if !(step == 1 && matches!(change, Change::Skip)) {
            let pair = resources
                .acquire_persistent_texture(
                    &gpu,
                    &mut work,
                    PersistentTextureKey {
                        view,
                        target,
                        slot: "history",
                    },
                    PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba8Unorm),
                    false,
                )
                .unwrap();
            if step == 2 {
                assert_eq!(
                    pair.history_valid,
                    matches!(change, Change::OtherTarget | Change::Retry)
                );
            }
            drop(crate::gpu::begin_color_pass(
                &mut encoder,
                pair.current,
                "write",
                wgpu::LoadOp::Clear(wgpu::Color::RED),
            ));
        }
        let ticket = if step == 1 && matches!(change, Change::Retry) {
            None
        } else {
            let mut retained = Vec::new();
            resources.retain_transients(&mut retained);
            Some(
                gpu.submit_owned(&owner, [encoder.finish()], retained)
                    .unwrap()
                    .0,
            )
        };
        resources.end_frame(&gpu, &owner, ticket.as_ref(), None);
    }
    wait_for_history(&gpu, &resources);
}
#[test]
#[ignore = "requires a native WGPU adapter"]
fn target_history_a_b_a() {
    check_target_history(Change::OtherTarget);
}
#[test]
#[ignore = "requires a native WGPU adapter"]
fn target_history_single_retry() {
    check_target_history(Change::Retry);
}
#[test]
#[ignore = "requires a native WGPU adapter"]
fn target_history_camera_cut() {
    check_target_history(Change::Cut);
}
#[test]
#[ignore = "requires a native WGPU adapter"]
fn target_history_resize() {
    check_target_history(Change::Resize);
}
#[test]
#[ignore = "requires a native WGPU adapter"]
fn target_history_skipped_slot() {
    check_target_history(Change::Skip);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn history_reuses_96_pairs_and_ages_out_removed_views() {
    let gpu = shared_gpu(None);
    let mut resources = GpuFrameResources::new(&gpu);
    let world = nara_ecs::World::new();
    resources.scope_history(world.id());
    let keys: [_; 96] = std::array::from_fn(|_| PersistentTextureKey {
        view: RenderViewId::try_acquire().unwrap(),
        slot: "test.many",
        target: RenderTarget::PrimaryWindow,
    });
    let desc = PooledTextureDescriptor::target(
        Extent2d::new(2, 2).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let mut work = WgpuNativeWorkStats::default();
    for frame in 0..=3 + HISTORY_IDLE_FRAMES {
        resources.begin_frame(gpu.epoch());
        for &key in &keys[..if frame < 3 { 96 } else { 4 }] {
            let pair = resources
                .acquire_persistent_texture(&gpu, &mut work, key, desc, false)
                .unwrap();
            assert_eq!(pair.history_valid, frame != 0);
        }
        assert_eq!(work.created_texture_calls, 192);
        let owner = gpu.owner().unwrap();
        let (ticket, _) = gpu.submit_owned(&owner, [], Vec::new()).unwrap();
        resources.end_frame(&gpu, &owner, Some(&ticket), None);
    }
    wait_for_history(&gpu, &resources);
    assert_eq!(resources.persistent_textures.residency().1, 8);
    resources.scope_history(world.id());
    assert_eq!(resources.persistent_textures.residency().1, 8);
    resources.scope_history(nara_ecs::World::new().id());
    assert_eq!(resources.persistent_textures.residency().1, 0);
    for _ in 0..64 {
        resources.persistent_textures.advance_frame();
    }
    assert_eq!(resources.persistent_textures.stats().idle, 0);
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn full_history_pool_preserves_resized_original_on_recording_failure() {
    let gpu = shared_gpu(None);
    let mut resources = GpuFrameResources::new(&gpu);
    resources.persistent_textures.set_max_active(Some(4));
    let mut work = WgpuNativeWorkStats::default();
    let [resize, idle] = std::array::from_fn(|_| PersistentTextureKey {
        view: RenderViewId::try_acquire().unwrap(),
        slot: "test.rollback",
        target: RenderTarget::PrimaryWindow,
    });
    let desc = |width| {
        PooledTextureDescriptor::target(
            Extent2d::new(width, 4).unwrap(),
            wgpu::TextureFormat::Rgba8Unorm,
        )
    };
    resources.begin_frame(gpu.epoch());
    let original = resources
        .acquire_persistent_texture(&gpu, &mut work, resize, desc(4), false)
        .unwrap()
        .current_residency;
    resources
        .acquire_persistent_texture(&gpu, &mut work, idle, desc(4), false)
        .unwrap();
    let owner = gpu.owner().unwrap();
    let (ticket, _) = gpu.submit_owned(&owner, [], Vec::new()).unwrap();
    resources.end_frame(&gpu, &owner, Some(&ticket), None);
    drop(owner);
    wait_for_submission(&gpu, &ticket, GPU_TIMEOUT);
    resources.begin_frame(gpu.epoch());
    // Both slots requested. A resize must fail before either committed pair is discarded.
    assert!(matches!(
        resources.prepare_history_group(
            &gpu,
            &mut work,
            &[(resize, desc(8), false), (idle, desc(4), false)]
        ),
        Err(WgpuRenderError::Capacity(_))
    ));
    assert_eq!(resources.persistent.len(), 2);
    let pair = resources
        .acquire_persistent_texture(&gpu, &mut work, resize, desc(8), false)
        .unwrap();
    assert!(!pair.history_valid);
    assert_ne!(pair.current_residency, original);
    assert!(!resources.persistent.contains_key(&idle));
    assert!(resources.persistent.contains_key(&resize));
    assert_eq!(resources.persistent_textures.residency().1, 4);
    resources.end_frame(&gpu, &gpu.owner().unwrap(), None, None);
    assert_eq!(resources.persistent_textures.residency().1, 2);
    resources.begin_frame(gpu.epoch());
    let previous = resources
        .acquire_persistent_texture(&gpu, &mut work, resize, desc(4), false)
        .unwrap();
    assert!(previous.history_valid);
    assert_eq!(previous.prev_residency, Some(original));
}

fn noop_gpu() -> GpuContext {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap()
}

fn commit(gpu: &GpuContext, resources: &mut GpuFrameResources) {
    let owner = gpu.owner().unwrap();
    let (ticket, _) = gpu.submit_owned(&owner, [], Vec::new()).unwrap();
    resources.end_frame(gpu, &owner, Some(&ticket), None);
    drop(owner);
    wait_for_submission(gpu, &ticket, GPU_TIMEOUT);
}

#[test]
fn offscreen_retention_requires_commit_and_respects_pressure() {
    use nara_core::MemoryPressureLevel;
    let gpu = noop_gpu();
    let mut resources = GpuFrameResources::new(&gpu);
    let mut budget = RenderMemoryBudget::desktop();
    budget.idle_texture_budget_bytes = 1 << 30;
    let bytes = 640 << 20;
    let target = RenderTarget::Image(crate::RenderImage2d::allocate_handle().unwrap());
    let group = HistoryGroup {
        requests: vec![(
            PersistentTextureKey {
                view: RenderViewId::try_acquire().unwrap(),
                slot: "test.retention",
                target,
            },
            PooledTextureDescriptor::target(
                Extent2d::new(8, 8).unwrap(),
                wgpu::TextureFormat::Rgba8Unorm,
            ),
        )],
        optional: false,
    };
    resources
        .admit_submission_bytes(bytes, Some(bytes))
        .unwrap();
    assert!(matches!(
        resources.plan_history(&gpu, nara_ecs::World::new().id(), [&group].into_iter()),
        Err(WgpuRenderError::ByteBudget { .. })
    ));
    resources.apply_budget(budget);
    assert_eq!(resources.idle_budget_bytes, 512 << 20);
    // Roll back a recorded target, then commit a sibling while the large target is skipped.
    resources.begin_frame(gpu.epoch());
    resources.stage_target(target, bytes, 0);
    resources.end_frame(&gpu, &gpu.owner().unwrap(), None, None);
    resources.begin_frame(gpu.epoch());
    resources.admit_submission_bytes(bytes, None).unwrap();
    resources.stage_target(RenderTarget::PrimaryWindow, 0, 1);
    commit(&gpu, &mut resources);
    assert!(!resources.has_target_commit(target));
    assert_eq!(resources.idle_budget_bytes, 512 << 20);
    resources.begin_frame(gpu.epoch());
    resources.stage_target(target, bytes, 0);
    commit(&gpu, &mut resources);
    assert_eq!(resources.idle_budget_bytes, bytes);
    budget.idle_texture_budget_bytes = 512 << 20;
    resources.apply_budget(budget);
    assert_eq!(resources.idle_budget_bytes, 512 << 20);
    resources.set_pressure(MemoryPressureLevel::Elevated);
    resources.apply_budget(budget);
    assert_eq!(resources.idle_budget_bytes, 128 << 20);
    resources.set_pressure(MemoryPressureLevel::Critical);
    resources.apply_budget(budget);
    assert_eq!(resources.idle_budget_bytes, 0);
}

#[test]
fn new_history_and_field_pairs_share_admission_before_allocation() {
    let gpu = noop_gpu();
    let world = nara_ecs::World::new();
    let mut resources = GpuFrameResources::new(&gpu);
    let desc = PooledTextureDescriptor::target(
        Extent2d::new(8, 8).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let key = PersistentTextureKey {
        view: RenderViewId::try_acquire().unwrap(),
        slot: "test.history",
        target: RenderTarget::PrimaryWindow,
    };
    let field = crate::gpu::GraphResourceKey::new("test", "field");
    let bytes = resources
        .submission_fields
        .check_updates(
            world.id(),
            gpu.epoch(),
            |_| true,
            [(field, desc)].into_iter(),
            std::iter::empty(),
        )
        .unwrap();
    assert_eq!(bytes, 512);
    assert!(matches!(
        resources.admit_submission_bytes(bytes, Some(511)),
        Err(WgpuRenderError::ByteBudget {
            requested: 512,
            limit: 511,
            ..
        })
    ));
    resources.admit_submission_bytes(bytes, Some(1023)).unwrap();
    let mut group = HistoryGroup {
        requests: vec![(key, desc), (key, desc)],
        optional: false,
    };
    assert!(matches!(
        resources.plan_history(&gpu, world.id(), std::iter::once(&group)),
        Err(WgpuRenderError::ByteBudget {
            requested: 1024,
            limit: 1023,
            ..
        })
    ));
    group.optional = true;
    resources
        .plan_history(&gpu, world.id(), std::iter::once(&group))
        .unwrap();
    assert!(resources.skipped_history.contains(&key));
    assert_eq!(resources.persistent_textures.stats().created, 0);
    assert_eq!(resources.submission_fields.active_textures(), 0);
    resources.admit_submission_bytes(bytes, Some(1024)).unwrap();
    resources
        .plan_history(&gpu, world.id(), std::iter::once(&group))
        .unwrap();
    assert_eq!(resources.planned_history.len(), 1);
}

#[test]
fn resize_round_trip_and_same_size_replacement_cut_history() {
    let mut prior = manual_temporal_sample(Vec3::ZERO, Mat4::IDENTITY);
    prior.window_generation = Some((1, Some(1), 1));
    for generation in [(1, Some(1), 3), (2, Some(1), 1), (1, Some(2), 1)] {
        let current = TemporalSample {
            window_generation: Some(generation),
            ..prior
        };
        let temporal = current.context(Some(&prior), 1);
        assert!(temporal.reset_geometry && temporal.reset_lighting);
    }
}

#[test]
fn alternating_offscreen_targets_reuse_the_committed_working_set_until_it_ages_out() {
    let gpu = noop_gpu();
    let mut resources = GpuFrameResources::new(&gpu);
    let budget = RenderMemoryBudget {
        idle_texture_budget_bytes: 1 << 30,
        ..RenderMemoryBudget::desktop()
    };
    let [large, small] =
        [(); 2].map(|_| RenderTarget::Image(crate::RenderImage2d::allocate_handle().unwrap()));
    let submit = |resources: &mut GpuFrameResources, target| {
        let (side, count) = if target == large {
            (4096, 10)
        } else {
            (2048, 1)
        };
        let desc = PooledTextureDescriptor::target(
            Extent2d::new(side, side).unwrap(),
            wgpu::TextureFormat::Rgba8Unorm,
        );
        resources.apply_budget(budget);
        resources.begin_frame(gpu.epoch());
        let bytes = desc.backing_bytes(false) * count;
        resources.admit_submission_bytes(bytes, None).unwrap();
        drop(
            resources
                .graph_textures(&gpu, &vec![desc; count as usize], &mut Default::default())
                .unwrap(),
        );
        resources.stage_target(target, bytes, 0);
        commit(&gpu, resources);
    };
    for _ in 0..3 {
        submit(&mut resources, large);
        submit(&mut resources, small);
        assert_eq!(resources.idle_budget_bytes, 656 << 20);
        assert_eq!(resources.textures.estimated_idle_bytes(), 656 << 20);
        assert_eq!(resources.textures.stats().created, 11);
    }
    for _ in 1..crate::gpu::texture_cache::IDLE_EVICTION_FRAMES {
        submit(&mut resources, small);
    }
    assert_eq!(resources.idle_budget_bytes, 512 << 20);
    assert!(resources.textures.estimated_idle_bytes() <= 512 << 20);
}

#[test]
fn delayed_lease_returns_share_the_ceiling_in_both_orders() {
    let gpu = noop_gpu();
    let desc = PooledTextureDescriptor::target(
        Extent2d::new(8, 8).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let tile = desc.backing_bytes(false);
    for history_first in [false, true] {
        let mut resources = GpuFrameResources::new(&gpu);
        resources.apply_budget(RenderMemoryBudget {
            idle_texture_budget_bytes: tile * 4,
            ..RenderMemoryBudget::desktop()
        });
        let acquire =
            |cache: &TextureCache| cache.acquire(&gpu, desc, &mut Default::default()).unwrap();
        let mut delayed = vec![
            acquire(&resources.textures),
            acquire(&resources.persistent_textures),
        ];
        drop(
            (0..4)
                .map(|_| acquire(&resources.textures))
                .collect::<Vec<_>>(),
        );
        assert_eq!(resources.textures.estimated_idle_bytes(), tile * 4);
        if history_first {
            delayed.reverse();
        }
        for lease in delayed {
            drop(lease);
            assert_eq!(
                resources.textures.estimated_idle_bytes()
                    + resources.persistent_textures.estimated_idle_bytes(),
                resources.idle_budget_bytes
            );
        }
        assert_eq!(resources.persistent_textures.estimated_idle_bytes(), tile);
        assert_eq!(resources.textures.estimated_idle_bytes(), tile * 3);
    }
}

#[test]
fn e01_e02_e03_oscillating_resolution_keeps_gpu_versions_and_all_domains() {
    use crate::{
        ImageRegion, ViewResolutionRequest, ViewTargetRole,
        gpu::{HistoryVersionPoolConfig, ReconstructionMode, TemporalReset},
    };
    let gpu = noop_gpu();
    let display = ImageRegion::full(Extent2d::new(64, 48).unwrap()).unwrap();
    for k in [1, 2] {
        let mut resources = GpuFrameResources::new(&gpu);
        let view = RenderViewId::try_acquire().unwrap();
        resources
            .journal
            .pools
            .insert(view, HistoryVersionPoolConfig { max_in_flight: k });
        let mut work = WgpuNativeWorkStats::default();
        let mut initial = HashSet::new();
        let mut previous = None;
        let mut phases = [0u32; 3];
        for ordinal in 0..672 {
            let index = (ordinal / 8 % 3) as usize;
            let requested_scale = [1., 0.75, 0.5][index];
            let r = ViewResolutionRequest {
                role: ViewTargetRole::MainImage,
                requested_scale,
                maximum_scale: 1.,
            }
            .resolve(display)
            .unwrap();
            let point = nara_render_frame::temporal_sampling_point(r, ordinal);
            assert_eq!(point.phase_count, [8, 14, 32][index]);
            assert_eq!(r.render_rect.physical_width, [64, 48, 32][index]);
            assert!((point.mip_lod_bias - (requested_scale.log2() - 1.)).abs() < 1e-5);
            phases[index] |= 1 << point.phase_index;
            let origin = if ordinal >= 337 { 50000. } else { 0. };
            let camera = ViewTemporalCamera {
                world_to_clip: Mat4::IDENTITY,
                relative_world_to_clip: Mat4::IDENTITY,
                projection: Some(Mat4::IDENTITY),
                position: Vec3::X * (-origin as f32),
                forward: Vec3::NEG_Z,
                right: Vec3::X,
                viewport: display.active,
                extent: display.allocation,
            };
            let sample = journal::Sample {
                capacity: None,
                point,
                mode: ReconstructionMode::BuiltinTier1,
                ordinal,
                cuts: Default::default(),
                camera,
                origin: [origin, 0., 0.],
                camera_origin_exempt: false,
                entity: Entity::PLACEHOLDER,
                layers: RenderLayerMask::DEFAULT,
            };
            assert_eq!(
                sample.reset(previous),
                if ordinal == 0 {
                    TemporalReset::ALL
                } else {
                    TemporalReset::NONE
                }
            );
            if ordinal == 337 {
                let exempt = journal::Sample {
                    camera_origin_exempt: true,
                    camera: previous.unwrap().camera,
                    ..sample
                };
                assert_eq!(
                    exempt.reset(Some(journal::Sample {
                        camera_origin_exempt: true,
                        ..previous.unwrap()
                    })),
                    TemporalReset::NONE
                );
            }
            previous = Some(sample);
            resources.begin_frame(gpu.epoch());
            for (slot, format, extent) in [
                (
                    "hdr",
                    wgpu::TextureFormat::Rgba16Float,
                    r.display_allocation,
                ),
                ("depth", wgpu::TextureFormat::R32Float, r.display_allocation),
                (
                    "lighting",
                    wgpu::TextureFormat::Rgba16Float,
                    r.render_allocation,
                ),
            ] {
                let key = PersistentTextureKey {
                    view,
                    slot,
                    target: RenderTarget::PrimaryWindow,
                };
                let pair = resources
                    .acquire_persistent_texture(
                        &gpu,
                        &mut work,
                        key,
                        PooledTextureDescriptor::target(extent, format),
                        false,
                    )
                    .unwrap();
                assert_eq!(pair.history_valid, ordinal != 0);
                assert_ne!(pair.prev_residency, Some(pair.current_residency));
            }
            commit(&gpu, &mut resources);
            let ids: HashSet<_> = resources
                .persistent
                .values()
                .flat_map(|e| e.textures.iter().map(|t| t.allocation_id()))
                .collect();
            if ordinal == 0 {
                initial = ids;
                assert_eq!(initial.len(), 3 * usize::from(k + 1));
            } else {
                assert_eq!(initial, ids);
            }
        }
        assert_eq!(phases, [0xff, 0x3fff, u32::MAX]);
        let sample = previous.unwrap();
        let mut next = sample;
        next.mode = ReconstructionMode::BuiltinTier0;
        assert_eq!(next.reset(previous), TemporalReset::UPSCALER_ONLY);
        next.cuts.lighting = Some(5);
        assert_eq!(next.reset(previous), TemporalReset::LIGHTING_AND_UPSCALER);
        next.cuts.geometry = Some(1);
        assert_eq!(next.reset(previous), TemporalReset::ALL);
    }
}

#[test]
fn mixed_view_journal_rollback_preserves_target_commit_and_prevents_underflow() {
    use crate::{
        ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration,
        RenderImagePacket, ViewLoadOp, ViewMapping2d,
        gpu::{HistoryVersionPoolConfig, RenderPassRegistry, TemporalReset, TemporalViewId},
    };
    use std::sync::atomic::AtomicU8;

    let gpu = noop_gpu();
    let mut resources = GpuFrameResources::new(&gpu);
    let mut passes = RenderPassRegistry::default();
    let mut work = WgpuNativeWorkStats::default();
    let extent = Extent2d::new(16, 16).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = crate::RenderImage2d::allocate_handle().unwrap();
    let target = RenderTarget::Image(image);
    let other_target = RenderTarget::PrimaryWindow;
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let desc = PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba8Unorm);

    let view_a = RenderViewId::try_acquire().unwrap();
    let view_b = RenderViewId::try_acquire().unwrap();
    let make_packet = |frame_index: u64, views_ids: &[RenderViewId]| {
        let mut views = ExtractedViews::default();
        for (i, &id) in views_ids.iter().enumerate() {
            views.push(ExtractedView {
                view_layers: Default::default(),
                id,
                camera_entity: Entity::PLACEHOLDER,
                target,
                viewport,
                mapping: ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2.0, viewport)
                    .unwrap()
                    .into(),
                order: i as i32,
                load: ViewLoadOp::Clear(crate::Color::BLACK),
            });
        }
        let mut builder = RenderFrameBuilder::new(source, frame_index, &views);
        builder.add_image(RenderImagePacket::new(image, extent).unwrap());
        builder.build().unwrap().packets()[0].clone()
    };
    let make_sample = |seq: u64| TemporalSample {
        target,
        submission_sequence: seq,
        ..manual_temporal_sample(Vec3::ZERO, Mat4::IDENTITY)
    };

    // Scenario 1: First submission on `target` has unjournaled View A + journaled View B.
    // Aborting View B must NOT remove `target_commits[target]` while View A survived.
    let packet1 = make_packet(1, &[view_a, view_b]);
    let tv_b = TemporalViewId {
        epoch: gpu.epoch(),
        source,
        target,
        view_id: view_b,
        registration_generation: 0,
    };
    resources.begin_frame(gpu.epoch());
    let tx_b1 = resources
        .journal
        .transactions
        .reserve(
            tv_b,
            HistoryVersionPoolConfig { max_in_flight: 2 },
            Vec::new(),
        )
        .unwrap();
    resources.journal.stage(
        tx_b1,
        tv_b,
        None,
        TemporalReset::ALL,
        &packet1,
        Arc::new(AtomicU8::new(0)),
    );
    let seq1 = resources.next_submission_sequence();
    resources.prepare_temporal(view_a, make_sample(seq1));
    resources.prepare_temporal(view_b, make_sample(seq1));
    let key_a = PersistentTextureKey {
        view: view_a,
        slot: "history.a",
        target,
    };
    let key_b = PersistentTextureKey {
        view: view_b,
        slot: "history.b",
        target,
    };
    resources
        .acquire_persistent_texture(&gpu, &mut work, key_a, desc, false)
        .unwrap();
    resources
        .acquire_persistent_texture(&gpu, &mut work, key_b, desc, false)
        .unwrap();
    resources.journal.recorded();
    let owner = gpu.owner().unwrap();
    let (ticket1, _) = gpu.submit_owned(&owner, [], Vec::new()).unwrap();
    resources
        .journal
        .submitted(&ticket1, [target].into_iter(), &mut passes);
    resources.end_frame(&gpu, &owner, Some(&ticket1), None);
    drop(owner);
    wait_for_submission(&gpu, &ticket1, GPU_TIMEOUT);

    // Abort View B only (View A is unjournaled on the same submission).
    resources.journal.reject_submission(&ticket1);
    resources.settle_views(&mut passes, false, false);
    assert!(
        resources.has_target_commit(target),
        "surviving View A must retain target_commits[target]"
    );
    assert_eq!(resources.target_commits[&target].sequence, seq1);
    assert!(resources.temporal.contains_key(&view_a));
    assert!(resources.persistent.contains_key(&key_a));
    assert!(!resources.temporal.contains_key(&view_b));
    assert!(!resources.persistent.contains_key(&key_b));

    // A subsequent submission on an unrelated target runs `finish_history` retention across all
    // targets and must not panic or evict View A.
    resources.begin_frame(gpu.epoch());
    resources.stage_target(other_target, 0, 1);
    commit(&gpu, &mut resources);
    assert!(resources.temporal.contains_key(&view_a));
    assert!(resources.persistent.contains_key(&key_a));

    // Scenario 2: Subsequent submission on `target` (now `seq3 > seq1`) where View A survives and
    // View B aborts. Rolling back View B must NOT regress `target_commits[target].sequence` below
    // View A's `seq3` (which would otherwise underflow `sequence - last_written`).
    let packet2 = make_packet(2, &[view_a, view_b]);
    resources.begin_frame(gpu.epoch());
    let tx_b2 = resources
        .journal
        .transactions
        .reserve(
            tv_b,
            HistoryVersionPoolConfig { max_in_flight: 2 },
            Vec::new(),
        )
        .unwrap();
    resources.journal.stage(
        tx_b2,
        tv_b,
        None,
        TemporalReset::ALL,
        &packet2,
        Arc::new(AtomicU8::new(0)),
    );
    let seq3 = resources.next_submission_sequence();
    assert!(seq3 > seq1);
    resources.prepare_temporal(view_a, make_sample(seq3));
    resources.prepare_temporal(view_b, make_sample(seq3));
    resources
        .acquire_persistent_texture(&gpu, &mut work, key_a, desc, false)
        .unwrap();
    resources
        .acquire_persistent_texture(&gpu, &mut work, key_b, desc, false)
        .unwrap();
    resources.journal.recorded();
    let owner = gpu.owner().unwrap();
    let (ticket2, _) = gpu.submit_owned(&owner, [], Vec::new()).unwrap();
    resources
        .journal
        .submitted(&ticket2, [target].into_iter(), &mut passes);
    resources.end_frame(&gpu, &owner, Some(&ticket2), None);
    drop(owner);
    wait_for_submission(&gpu, &ticket2, GPU_TIMEOUT);

    resources.journal.reject_submission(&ticket2);
    resources.settle_views(&mut passes, false, false);
    assert_eq!(resources.target_commits[&target].sequence, seq3);

    // Another submission must not underflow and must retain View A.
    resources.begin_frame(gpu.epoch());
    resources.stage_target(other_target, 0, 1);
    commit(&gpu, &mut resources);
    assert!(resources.temporal.contains_key(&view_a));
    assert!(resources.persistent.contains_key(&key_a));

    // Scenario 3: Two journaled views on a fresh target; aborting both in sequence unwinds
    // `target_commits` cleanly only once zero writers remain.
    let image2 = crate::RenderImage2d::allocate_handle().unwrap();
    let target2 = RenderTarget::Image(image2);
    let view_c = RenderViewId::try_acquire().unwrap();
    let view_d = RenderViewId::try_acquire().unwrap();
    let mut views2 = ExtractedViews::default();
    for (i, id) in [view_c, view_d].into_iter().enumerate() {
        views2.push(ExtractedView {
            view_layers: Default::default(),
            id,
            camera_entity: Entity::PLACEHOLDER,
            target: target2,
            viewport,
            mapping: ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2.0, viewport)
                .unwrap()
                .into(),
            order: i as i32,
            load: ViewLoadOp::Clear(crate::Color::BLACK),
        });
    }
    let mut builder2 = RenderFrameBuilder::new(source, 3, &views2);
    builder2.add_image(RenderImagePacket::new(image2, extent).unwrap());
    let packet3 = builder2.build().unwrap().packets()[0].clone();
    let tv_c = TemporalViewId {
        epoch: gpu.epoch(),
        source,
        target: target2,
        view_id: view_c,
        registration_generation: 0,
    };
    let tv_d = TemporalViewId {
        epoch: gpu.epoch(),
        source,
        target: target2,
        view_id: view_d,
        registration_generation: 0,
    };
    resources.begin_frame(gpu.epoch());
    let tx_c = resources
        .journal
        .transactions
        .reserve(
            tv_c,
            HistoryVersionPoolConfig { max_in_flight: 2 },
            Vec::new(),
        )
        .unwrap();
    let tx_d = resources
        .journal
        .transactions
        .reserve(
            tv_d,
            HistoryVersionPoolConfig { max_in_flight: 2 },
            Vec::new(),
        )
        .unwrap();
    resources.journal.stage(
        tx_c,
        tv_c,
        None,
        TemporalReset::ALL,
        &packet3,
        Arc::new(AtomicU8::new(0)),
    );
    resources.journal.stage(
        tx_d,
        tv_d,
        None,
        TemporalReset::ALL,
        &packet3,
        Arc::new(AtomicU8::new(0)),
    );
    let seq_cd = resources.next_submission_sequence();
    for v in [view_c, view_d] {
        resources.prepare_temporal(
            v,
            TemporalSample {
                target: target2,
                submission_sequence: seq_cd,
                ..manual_temporal_sample(Vec3::ZERO, Mat4::IDENTITY)
            },
        );
    }
    resources.journal.recorded();
    let owner = gpu.owner().unwrap();
    let (ticket3, _) = gpu.submit_owned(&owner, [], Vec::new()).unwrap();
    resources
        .journal
        .submitted(&ticket3, [target2].into_iter(), &mut passes);
    resources.end_frame(&gpu, &owner, Some(&ticket3), None);
    drop(owner);
    wait_for_submission(&gpu, &ticket3, GPU_TIMEOUT);

    // Abort View D first while retaining its undo snapshot: View C survives, so target2 stays
    // committed and transfers commit writer ownership to View C.
    resources.journal.transactions.abort(tx_d, &mut passes);
    resources.settle_views(&mut passes, false, false);
    assert!(resources.has_target_commit(target2));
    assert!(resources.temporal.contains_key(&view_c));
    assert!(!resources.temporal.contains_key(&view_d));

    // Abort View C: now zero writers survive in that submission, so target2 unwinds completely.
    resources.journal.reject_submission(&ticket3);
    resources.settle_views(&mut passes, false, false);
    assert!(!resources.has_target_commit(target2));
    assert!(!resources.temporal.contains_key(&view_c));

    // Scenario 4: `finish_history` retention tolerates missing or lagging target commits without
    // panicking or underflowing.
    resources.target_commits.get_mut(&target).unwrap().sequence = 0;
    resources.begin_frame(gpu.epoch());
    resources.stage_target(other_target, 0, 1);
    commit(&gpu, &mut resources);
    resources.target_commits.remove(&target);
    resources.begin_frame(gpu.epoch());
    resources.stage_target(other_target, 0, 1);
    commit(&gpu, &mut resources);
    assert!(!resources.temporal.contains_key(&view_a));
    assert!(!resources.persistent.contains_key(&key_a));
}
