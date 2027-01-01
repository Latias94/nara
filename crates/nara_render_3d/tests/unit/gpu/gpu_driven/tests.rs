use nara_core::{Aabb3d, Vec2, Vec3};
use nara_render_core::RenderImage2d;
use nara_scene::spatial::Frustum;

use super::*;

#[test]
fn cull_limits_require_reflected_compaction_storage() {
    const CULL_WORKGROUP_BYTES: u32 =
        crate::shader::builtin::culling::PBR_CULL_COMPACT_MAIN_REFLECTION.workgroup_storage_bytes;
    assert_eq!(CULL_WORKGROUP_BYTES, 544);
    let supported = |bytes| {
        let limits = wgpu::Limits {
            max_compute_workgroup_storage_size: bytes,
            ..Default::default()
        };
        CullLimits::new(
            &limits,
            wgpu::DownlevelFlags::all(),
            DepthPyramid::USAGE,
            Default::default(),
        )
        .is_some()
    };
    assert!(!supported(CULL_WORKGROUP_BYTES - 1));
    assert!(supported(CULL_WORKGROUP_BYTES));
}

#[test]
fn mode_resolves_against_device_limits_and_downlevel_capabilities() {
    let mut limits = wgpu::Limits::default();
    let flags = wgpu::DownlevelFlags::all();
    let supported = CullLimits::new(&limits, flags, DepthPyramid::USAGE, Default::default());
    assert_eq!(
        active_mode(GpuDrivenConfig::default().mode, supported),
        GpuDrivenMode::Indirect
    );
    assert_eq!(
        active_mode(GpuDrivenMode::Indirect, supported),
        GpuDrivenMode::Indirect
    );
    assert_eq!(
        active_mode(GpuDrivenMode::CpuDirect, supported),
        GpuDrivenMode::CpuDirect
    );
    let no_compute = CullLimits::new(
        &limits,
        flags - wgpu::DownlevelFlags::COMPUTE_SHADERS,
        DepthPyramid::USAGE,
        Default::default(),
    );
    assert_eq!(
        active_mode(GpuDrivenMode::Indirect, no_compute),
        GpuDrivenMode::CpuDirect
    );
    assert!(
        CullLimits::new(
            &limits,
            flags,
            wgpu::TextureUsages::TEXTURE_BINDING,
            Default::default()
        )
        .is_none()
    );
    limits.max_bind_groups_plus_vertex_buffers = 4;
    assert_eq!(
        active_mode(
            GpuDrivenMode::Indirect,
            CullLimits::new(&limits, flags, DepthPyramid::USAGE, Default::default())
        ),
        GpuDrivenMode::CpuDirect
    );
    limits.max_bind_groups_plus_vertex_buffers = 5;
    assert_eq!(
        active_mode(
            GpuDrivenMode::Indirect,
            CullLimits::new(&limits, flags, DepthPyramid::USAGE, Default::default())
        ),
        GpuDrivenMode::Indirect
    );
    limits.max_storage_buffers_per_shader_stage = 5;
    assert_eq!(
        active_mode(
            GpuDrivenMode::Auto,
            CullLimits::new(&limits, flags, DepthPyramid::USAGE, Default::default())
        ),
        GpuDrivenMode::CpuDirect
    );
    limits.max_storage_buffers_per_shader_stage = 6;
    assert_eq!(
        active_mode(
            GpuDrivenMode::Auto,
            CullLimits::new(&limits, flags, DepthPyramid::USAGE, Default::default())
        ),
        GpuDrivenMode::Indirect
    );
    limits.max_bindings_per_bind_group = 7;
    assert_eq!(
        active_mode(
            GpuDrivenMode::Indirect,
            CullLimits::new(&limits, flags, DepthPyramid::USAGE, Default::default())
        ),
        GpuDrivenMode::CpuDirect
    );
    limits.max_bindings_per_bind_group = 8;
    assert_eq!(
        active_mode(
            GpuDrivenMode::Indirect,
            CullLimits::new(&limits, flags, DepthPyramid::USAGE, Default::default())
        ),
        GpuDrivenMode::Indirect
    );
}

#[test]
fn lod_history_tracks_layout_publish_discard_abort_and_target_isolation() {
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let extent = Extent2d {
        width: 7,
        height: 9,
    };
    let key = HistoryKey {
        camera_origin_exempt: false,
        source,
        camera: Entity::PLACEHOLDER,
        viewport: ViewportRect::from_extent(extent).unwrap(),
        extent,
        multisampled: false,
    };
    let stamp1 = RenderPresentationStamp {
        source_generation: source,
        frame_index: 1,
        submission_id: None,
    };
    let stamp2 = RenderPresentationStamp {
        frame_index: 2,
        ..stamp1
    };
    let target_a = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let target_b = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let id = RenderViewId::try_acquire().unwrap();
    let mut driven = GpuDriven::default();
    for (target, sig) in [(target_a, 111u64), (target_b, 222u64)] {
        let entry = driven
            .views
            .prepare((target, id), stamp1, |_| true, CullView::default);
        entry.lod_history.pending = Some((stamp1, key, sig, 1));
        assert!(!entry.lod_history.is_valid(key, sig, 1));
        let packet = cull_frame(target, id, stamp1);
        driven.publish(&packet, packet.views(), (0, 0), |_| Default::default());
    }
    assert!(
        driven.views[&(target_a, id)]
            .lod_history
            .is_valid(key, 111, 1)
    );
    assert!(
        !driven.views[&(target_a, id)]
            .lod_history
            .is_valid(key, 999, 1),
        "layout signature change must invalidate LOD history"
    );
    assert!(
        !driven.views[&(target_a, id)]
            .lod_history
            .is_valid(key, 111, 2),
        "buffer generation change must invalidate LOD history"
    );
    assert!(
        driven.views[&(target_b, id)]
            .lod_history
            .is_valid(key, 222, 1)
    );

    // Aborted frame without reallocation clears pending without invalidating already-published GPU history.
    driven
        .views
        .get_mut(&(target_a, id))
        .unwrap()
        .lod_history
        .pending = Some((stamp2, key, 111, 1));
    driven.abort_frame();
    assert!(
        driven.views[&(target_a, id)]
            .lod_history
            .is_valid(key, 111, 1)
    );

    // Discarded (submitted-but-unpresented) target conservatively resets published history on that target only.
    driven.discard(&cull_frame(target_a, id, stamp2));
    assert!(
        !driven.views[&(target_a, id)]
            .lod_history
            .is_valid(key, 111, 1)
    );
    assert!(
        driven.views[&(target_b, id)]
            .lod_history
            .is_valid(key, 222, 1)
    );

    // Explicit reset_history and target retirement isolate target_b cleanly.
    driven.reset_history(target_b, id);
    assert!(
        !driven.views[&(target_b, id)]
            .lod_history
            .is_valid(key, 222, 1)
    );
    assert!(driven.retire_target(target_b, Some(stamp1)));
    assert!(!driven.has_view(target_b, id));
}

#[test]
fn lod_history_reallocation_then_abort_frame_invalidates_stale_published_state() {
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let extent = Extent2d {
        width: 7,
        height: 9,
    };
    let key = HistoryKey {
        camera_origin_exempt: false,
        source,
        camera: Entity::PLACEHOLDER,
        viewport: ViewportRect::from_extent(extent).unwrap(),
        extent,
        multisampled: false,
    };
    let stamp1 = RenderPresentationStamp {
        source_generation: source,
        frame_index: 1,
        submission_id: None,
    };
    let stamp2 = RenderPresentationStamp {
        frame_index: 2,
        ..stamp1
    };
    let stamp3 = RenderPresentationStamp {
        frame_index: 3,
        ..stamp1
    };
    let target = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let id = RenderViewId::try_acquire().unwrap();
    let mut driven = GpuDriven::default();

    // Frame 1 publishes valid history backed by buffer generation 1.
    let entry = driven
        .views
        .prepare((target, id), stamp1, |_| true, CullView::default);
    entry.lod_history.pending = Some((stamp1, key, 111, 1));
    let packet = cull_frame(target, id, stamp1);
    driven.publish(&packet, packet.views(), (0, 0), |_| Default::default());
    assert!(
        driven.views[&(target, id)]
            .lod_history
            .is_valid(key, 111, 1)
    );

    // Frame 2 reallocates `lod_history` (generation 2, zero-initialized GPU buffer),
    // invalidates published state, and then hits `abort_frame()` before submission.
    {
        let entry = driven.views.get_mut(&(target, id)).unwrap();
        entry.lod_history.invalidate_buffer();
        entry.lod_history.pending = Some((stamp2, key, 222, 2));
    }
    driven.abort_frame();

    // Frame 3 returns to the old instance count and layout signature (111) on buffer gen 2:
    // the zero-initialized reallocated buffer must NOT be treated as valid history!
    assert!(
        !driven.views[&(target, id)]
            .lod_history
            .is_valid(key, 111, 2)
    );
    assert!(
        !driven.views[&(target, id)]
            .lod_history
            .is_valid(key, 111, 1)
    );

    // Once frame 3 completes and publishes on buffer generation 2, history becomes valid again.
    driven
        .views
        .get_mut(&(target, id))
        .unwrap()
        .lod_history
        .pending = Some((stamp3, key, 111, 2));
    let packet = cull_frame(target, id, stamp3);
    driven.publish(&packet, packet.views(), (0, 0), |_| Default::default());
    assert!(
        driven.views[&(target, id)]
            .lod_history
            .is_valid(key, 111, 2)
    );
}

fn cull_frame(
    target: RenderTarget,
    id: RenderViewId,
    stamp: RenderPresentationStamp,
) -> RenderFramePacket {
    use nara_render_core::{
        ExtractedViews, RenderImagePacket, ViewLoadOp, ViewMapping3d,
        build_image_render_frame_packet,
    };
    let RenderTarget::Image(image) = target else {
        unreachable!()
    };
    let extent = Extent2d::new(7, 9).unwrap();
    let mut views = ExtractedViews::default();
    views.push(ExtractedView {
        view_layers: nara_render_core::RenderLayerMask::DEFAULT,
        id,
        camera_entity: Entity::PLACEHOLDER,
        target,
        order: 0,
        viewport: ViewportRect::from_extent(extent).unwrap(),
        mapping: ViewMapping3d::new(Mat4::IDENTITY).unwrap().into(),
        load: ViewLoadOp::Clear(nara_core::Color::BLACK),
    });
    build_image_render_frame_packet(
        stamp.source_generation,
        stamp.frame_index,
        &views,
        RenderImagePacket::new(image, extent).unwrap(),
    )
    .unwrap()
    .unwrap()
}

#[test]
fn history_is_isolated_and_matches_the_submitted_camera_and_extent() {
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let extent = Extent2d {
        width: 7,
        height: 9,
    };
    let key = HistoryKey {
        camera_origin_exempt: false,
        source,
        camera: Entity::PLACEHOLDER,
        viewport: ViewportRect::from_extent(extent).unwrap(),
        extent,
        multisampled: false,
    };
    let stamp = RenderPresentationStamp {
        source_generation: source,
        frame_index: 1,
        submission_id: None,
    };
    let pending = Some((
        stamp,
        History {
            key,
            clip: Mat4::IDENTITY,
            origin: Vec3::ZERO,
            basis: [0.0; 3],
        },
    ));
    let target = || RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let first = target();
    let second = target();
    let id = RenderViewId::try_acquire().unwrap();
    let mut renderer = GpuDriven::default();
    for target in [first, second] {
        let entry = renderer
            .views
            .prepare((target, id), stamp, |_| true, CullView::default);
        entry.history.pending = pending;
        assert_eq!(entry.history.previous_clip(Vec3::ZERO, key, [0.0; 3]), None);
        entry.history.publish(stamp);
        assert_eq!(
            entry.history.previous_clip(Vec3::ZERO, key, [0.0; 3]),
            Some(Mat4::IDENTITY)
        );
        let delta = nara_core::Vec3::new(8192.25, -450.0, 22.0);
        assert_eq!(
            entry
                .history
                .previous_clip(-delta, key, delta.as_dvec3().to_array()),
            Some(Mat4::IDENTITY)
        );
        assert_eq!(
            entry
                .history
                .previous_clip(Vec3::ZERO, key, delta.as_dvec3().to_array()),
            Some(Mat4::from_translation(delta))
        );
        assert_eq!(
            entry.history.previous_clip(
                Vec3::ZERO,
                HistoryKey {
                    extent: Extent2d { width: 8, ..extent },
                    ..key
                },
                [0.0; 3],
            ),
            None
        );
        assert!(
            entry
                .history
                .previous_clip(
                    Vec3::ZERO,
                    HistoryKey {
                        camera_origin_exempt: true,
                        ..key
                    },
                    [0.0; 3]
                )
                .is_none()
        );
        assert_eq!(
            entry.history.previous_clip(
                Vec3::ZERO,
                HistoryKey {
                    multisampled: true,
                    ..key
                },
                [0.0; 3],
            ),
            None
        );
        assert_eq!(
            entry.history.previous_clip(
                Vec3::ZERO,
                HistoryKey {
                    source: RenderFrameSourceGeneration::try_acquire().unwrap(),
                    ..key
                },
                [0.0; 3],
            ),
            None
        );
        assert_eq!(
            entry.history.previous_clip(
                Vec3::ZERO,
                HistoryKey {
                    viewport: ViewportRect {
                        physical_x: 1,
                        ..key.viewport
                    },
                    ..key
                },
                [0.0; 3],
            ),
            None
        );
        renderer
            .views
            .finish_target(ViewTarget::Output, &cull_frame(target, id, stamp), true);
    }
    renderer.reset_history(first, id);
    assert_eq!(
        renderer.views[&(first, id)]
            .history
            .previous_clip(Vec3::ZERO, key, [0.0; 3]),
        None
    );
    assert_eq!(
        renderer.views[&(second, id)]
            .history
            .previous_clip(Vec3::ZERO, key, [0.0; 3]),
        Some(Mat4::IDENTITY)
    );
    let entry = renderer.views.get_mut(&(second, id)).unwrap();
    entry.history.pending = pending;
    entry.history.publish(RenderPresentationStamp {
        frame_index: 2,
        ..stamp
    });
    assert_eq!(entry.history.previous_clip(Vec3::ZERO, key, [0.0; 3]), None);
}

#[test]
fn image_invalidation_preserves_newer_cull_submissions() {
    let target = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let id = RenderViewId::try_acquire().unwrap();
    let old = RenderPresentationStamp {
        source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: None,
    };
    let new = RenderPresentationStamp {
        frame_index: 2,
        ..old
    };
    let mut driven = GpuDriven::default();
    let stats = driven.empty_stats();
    driven.views.prepare(
        (target, id),
        old,
        |_| true,
        || CullView {
            published: Some(old),
            recorded: Some((new, stats)),
            ..Default::default()
        },
    );
    driven
        .views
        .finish_target(ViewTarget::Output, &cull_frame(target, id, old), true);
    assert!(!driven.retire_target(target, Some(old)));
    let entry = driven.views.get_mut(&(target, id)).unwrap();
    entry.published = Some(new);
    entry.recorded = None;
    assert!(!driven.retire_target(target, Some(old)));
    assert!(driven.retire_target(target, Some(new)));
    assert!(driven.views.is_empty());
}

#[test]
fn retired_image_recording_keeps_the_current_cull_views() {
    use nara_render_core::{
        ExtractedViews, RenderFrameBuilder, RenderImagePacket, RenderImageTargets,
    };

    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(7, 9).unwrap(),
    )
    .unwrap();
    let target = RenderTarget::Image(image.image());
    let id = RenderViewId::try_acquire().unwrap();
    let old = RenderPresentationStamp {
        source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: None,
    };
    let current = RenderPresentationStamp {
        frame_index: 2,
        ..old
    };
    let mut views = ExtractedViews::default();
    views.push(cull_frame(target, id, old).views()[0]);
    let mut targets = RenderImageTargets::default();
    targets.insert(image);
    let mut builder = RenderFrameBuilder::new(old.source_generation, old.frame_index, &views);
    builder.add_image_targets(&targets);
    let expired = builder.build().unwrap();
    targets.remove(image.image());

    let mut driven = GpuDriven::default();
    let submission = crate::MaterialSubmissionStats {
        direct_draw_calls: 3,
        ..Default::default()
    };
    assert_eq!(driven.submission_stats(target, id), None);
    let packet = cull_frame(target, id, current);
    driven.publish(&packet, packet.views(), (0, 0), |_| submission);
    let key = (target, id);
    driven.views.prepare(key, old, |_| false, CullView::default);
    let expired = &expired.packets()[0];
    assert!(!expired.image_registration().unwrap().is_live());
    assert!(
        !driven
            .views
            .finish_target(ViewTarget::Output, expired, true)
    );
    assert_eq!(
        driven.views.recording(&key).unwrap().published,
        Some(current)
    );
    assert!(!driven.retire_target(target, Some(old)));
    assert_eq!(driven.submission_stats(target, id), Some(submission));
    assert!(driven.retire_target(target, Some(current)));
    assert_eq!(driven.submission_stats(target, id), None);
}

// Each level represents a partition of the base pixels. An odd tail belongs to
// the final cell even when the next level has already shrunk to one texel.
fn reduce(base: &[f32], width: usize, height: usize) -> Vec<f32> {
    let out = (width / 2).max(1);
    let rows = (height / 2).max(1);
    (0..rows)
        .flat_map(|y| {
            (0..out).map(move |x| {
                let end_x = if x + 1 == out { width } else { 2 * x + 2 };
                let end_y = if y + 1 == rows { height } else { 2 * y + 2 };
                (2 * y..end_y)
                    .flat_map(|row| &base[row * width + 2 * x..row * width + end_x])
                    .copied()
                    .fold(1.0, f32::min)
            })
        })
        .collect()
}

#[test]
fn reverse_z_mips_never_drop_an_odd_edge_or_one_pixel_axis() {
    for (width, height) in [(7, 5), (1, 9), (13, 1), (6, 9)] {
        for low in 0..width * height {
            let mut mip = vec![0.9; width * height];
            mip[low] = 0.0;
            let (mut w, mut h) = (width, height);
            let (mut x, mut y) = (low % w, low / w);
            while w > 1 || h > 1 {
                mip = reduce(&mip, w, h);
                (w, h) = ((w / 2).max(1), (h / 2).max(1));
                (x, y) = ((x / 2).min(w - 1), (y / 2).min(h - 1));
                assert_eq!(mip[y * w + x], 0.0);
                assert_eq!(mip.iter().filter(|&&depth| depth == 0.0).count(), 1);
            }
        }
    }
}

fn project_bounds(clip: Mat4, aabb: Aabb3d) -> Option<(Vec2, Vec2, f32)> {
    let mut lower = Vec2::ONE;
    let mut upper = Vec2::ZERO;
    let mut closest = 0.0f32;
    let (min, max) = (aabb.min().to_array(), aabb.max().to_array());
    for corner in 0..8 {
        let corner = Vec3::from_array(std::array::from_fn(|axis| {
            if corner & (1 << axis) == 0 {
                min[axis]
            } else {
                max[axis]
            }
        }));
        let p = clip * corner.extend(1.0);
        if p.w <= 1e-6 || p.z >= p.w * (1.0 - 1e-6) {
            return None;
        }
        let ndc = p.truncate() / p.w;
        let uv = ndc.truncate() * Vec2::new(0.5, -0.5) + Vec2::splat(0.5);
        if !uv.cmpge(Vec2::ZERO).all() || !uv.cmple(Vec2::ONE).all() {
            return None;
        }
        lower = lower.min(uv);
        upper = upper.max(uv);
        closest = closest.max(ndc.z);
    }
    Some((lower, upper, closest))
}

#[test]
fn frustum_and_reverse_z_bounds_are_conservative_at_clip_edges() {
    let clip = nara_core::camera::rh::proj::directx::perspective_infinite_reverse(1.0, 1.0, 0.1);
    let frustum = Frustum::from_clip_matrix(clip).unwrap();
    let bounds = |x: f32, z_min: f32, z_max: f32| {
        Aabb3d::new(
            Vec3::new(x - 0.1, -0.1, z_min),
            Vec3::new(x + 0.1, 0.1, z_max),
        )
        .unwrap()
    };
    let centered = bounds(0.0, -4.0, -2.0);
    assert!(frustum.intersects_aabb(centered));
    assert!(!frustum.intersects_aabb(bounds(100.0, -4.0, -2.0)));
    let (lower, upper, closest) = project_bounds(clip, centered).unwrap();
    assert!((lower + upper - Vec2::ONE).length() < 1e-6);
    assert!((closest - 0.05).abs() < 1e-6);
    assert!(closest + 1e-6 < 0.09);
    assert!(closest + 1e-6 >= 0.0);
    assert!(project_bounds(clip, bounds(0.0, -1.0, -0.05)).is_none());
    assert!(project_bounds(clip, bounds(0.0, 0.2, 0.3)).is_none());
    assert!(project_bounds(clip, bounds(1.1, -4.0, -2.0)).is_none());
}

#[test]
fn webgpu_core_gpu_lod_shader_validates() {
    let source = crate::shader::builtin::culling::PBR_CULL();
    let module = naga::front::wgsl::parse_str(source)
        .unwrap_or_else(|e| panic!("{}", e.emit_to_string(source)));
    naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::empty(),
    )
    .validate(&module)
    .unwrap_or_else(|e| panic!("{}", e.emit_to_string(source)));
}

// Run wgpu's validation on CPU workers. Pixel parity requires the separate native test.
#[cfg(not(target_family = "wasm"))]
#[test]
fn bindless_lean_wgpu_validation_and_steady_state() {
    let gpu = validation_gpu();
    let active = gpu
        .capabilities()
        .material_submission
        .supports_bindless_materials();
    let env = nara_render_core::gpu::GpuEnvConfig::from_env().unwrap();
    assert_eq!(active, !env.force_tier1 && !env.force_no_compute);
    super::render_tests::bindless::validate_submission(gpu, active);
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn bindless_slot_growth_reuses_the_group_until_capacity_is_exceeded() {
    let gpu = validation_gpu();
    if crate::gpu::material::bindless_limits(&gpu).is_some() {
        super::render_tests::bindless::validate_slot_growth(gpu);
    }
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn noop_mega_indirect_separates_static_and_dynamic_csm() {
    super::render_tests::mega_indirect::validate_mobility(validation_gpu());
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn noop_mega_indirect_workload_matrix() {
    super::render_tests::mega_indirect::validate_matrix();
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn noop_mega_indirect_submission_profiles() {
    super::render_tests::mega_indirect::validate_profiles();
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn shared_stream_submission_validation() {
    super::render_tests::shared_stream::validate(validation_gpu());
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn shared_stream_spans_local_shadow_tiles() {
    super::render_tests::shared_stream::validate_atlas(validation_gpu());
}

#[cfg(not(target_family = "wasm"))]
fn validation_gpu() -> GpuContext {
    noop_gpu(None)
}

#[cfg(not(target_family = "wasm"))]
pub(in crate::gpu) fn noop_gpu(features: Option<wgpu::Features>) -> GpuContext {
    use std::sync::Arc;
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop.enable = true;
    descriptor.backend_options.noop.features = features;
    descriptor.backend_options.noop.limits = Some(wgpu::Limits {
        max_binding_array_elements_per_shader_stage: 4096,
        max_binding_array_sampler_elements_per_shader_stage: 16,
        ..Default::default()
    });
    let gpu = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    gpu.device()
        .on_uncaptured_error(Arc::new(|e: wgpu::Error| panic!("{e}")));
    gpu
}

#[test]
fn publication_prunes_views_owned_by_a_sibling_pipeline() {
    let target = RenderTarget::Image(RenderImage2d::allocate_handle().unwrap());
    let id = RenderViewId::try_acquire().unwrap();
    let stamp = RenderPresentationStamp {
        source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: None,
    };
    let frame = cull_frame(target, id, stamp);
    let mut driven = GpuDriven::default();
    driven.publish(&frame, frame.views(), (1, 64), |_| Default::default());
    assert!(driven.submission_stats(target, id).is_some());
    let next = cull_frame(
        target,
        id,
        RenderPresentationStamp {
            frame_index: 2,
            ..stamp
        },
    );
    driven.publish(&next, &[], (0, 0), |_| panic!("sibling stats overwritten"));
    assert!(driven.submission_stats(target, id).is_none());
}
