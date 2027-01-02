use nara_core::{Color, Mat4};
use nara_render_3d::{Camera, CameraProjection, RenderDebugView3d};
use nara_render_core::{
    Extent2d, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, ViewportRect,
};

use super::*;

#[test]
fn resolve_preserves_proxy_and_fallback_under_faint_screen_bounce() {
    let entries =
        nara_pbr_shader::binding_budget::assert_webgpu_core(RESOLVE, shader::DDGI_RESOLVE(), false);
    assert_eq!(entries[0].1, [6, 1, 0, 1, 1]);

    // Reference fractions for the two attribution modes, before environment masking.
    let weights = |proxy: f32, screen: f32, rgb: Vec3| {
        let peak = rgb.max_element().max(0.0);
        let x = proxy.clamp(0.0, 1.0);
        let y = screen.clamp(0.0, 1.0).max(peak / (peak + 0.05));
        let total = (x + y).max(1.0);
        [
            x / total,
            y / total,
            (1.0 - x / total - y / total).clamp(0.0, 1.0),
        ]
    };
    assert_eq!(weights(0.0, 0.0, Vec3::ZERO), [0.0, 0.0, 1.0]);
    let [proxy, screen, fallback] = weights(0.8, 0.0, Vec3::X * 0.001);
    assert_eq!(proxy, 0.8);
    assert!((0.019..0.020).contains(&screen));
    assert!((0.18..0.181).contains(&fallback));
    assert_eq!(weights(0.5, 0.25, Vec3::Y * 0.001), [0.5, 0.25, 0.25]);
    let [proxy, screen, fallback] = weights(1.0, 0.0, Vec3::Z * 50.0);
    assert!(proxy >= 0.5 && screen > 0.499 && fallback < 1e-6);
}

#[test]
fn camera_debug_flags_use_aligned_existing_uniform_lanes() {
    assert_eq!(GiDebugViewMode::default(), GiDebugViewMode::Off);
    assert_eq!(size_of::<Update>(), 464);
    assert_eq!(std::mem::offset_of!(Resolve, settings), 384);
    assert_eq!(std::mem::offset_of!(Resolve, environment), 400);
    assert_eq!(size_of::<Resolve>(), 400 + 16 + 16 * 64);
    for (index, mode) in [
        GiDebugViewMode::Off,
        GiDebugViewMode::SourceAttribution,
        GiDebugViewMode::ProbeIrradiance,
        GiDebugViewMode::FallbackOnly,
    ]
    .into_iter()
    .enumerate()
    {
        let settings = ViewSettings {
            mode,
            volume: DdgiVolume3d::default(),
            visibility: ViewVisibility::default(),
            camera_map: false,
        };
        assert_eq!(
            settings.needs_environment_when_active(),
            matches!(
                mode,
                GiDebugViewMode::SourceAttribution | GiDebugViewMode::FallbackOnly
            )
        );
        let active = settings.resolve_settings(true);
        assert_eq!(active[3], index as f32);
        assert_eq!(active[2], settings.volume.intensity);
        assert_eq!(settings.resolve_settings(false)[2..], [0., index as f32]);
    }
}

#[test]
fn render_diagnostics_disable_probes_and_contact_shadows_per_view() {
    let mut world = World::new();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    let mapping = CameraProjection::default()
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap();
    let mut views = ExtractedViews::default();
    for order in 0..2 {
        let camera = world
            .spawn((
                Camera::pbr_3d(),
                DdgiVolume3d::default(),
                crate::SscsSettings::default(),
            ))
            .id();
        views.push(ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            nara_render_core::RenderLayerMask::DEFAULT,
            RenderTarget::Image(image.image()),
            viewport,
            mapping,
            order,
            Some(Color::BLACK),
        ));
    }
    let frame = nara_render_core::build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let camera = frame.views()[0].camera_entity;
    let mut probes = DiffuseProbes::default();
    let mut shadows = crate::sscs::ContactShadows::default();
    for mode in [
        RenderDebugView3d::None,
        RenderDebugView3d::ShadowCascades,
        RenderDebugView3d::ClusterDensity,
        RenderDebugView3d::LodLevel,
        RenderDebugView3d::None,
    ] {
        world.entity_mut(camera).insert(mode);
        probes.extract(&world, &[&frame]);
        shadows.inspect_demand(&world, &[&frame]);
        for view in frame.views() {
            let active = view.camera_entity != camera || mode == RenderDebugView3d::None;
            assert_eq!(probes.is_active_for_view(view), active, "{mode:?}");
            assert_eq!(shadows.is_active_for_view(view), active, "{mode:?}");
        }
    }
}

#[test]
fn ddgi_retires_replaced_and_empty_view_sets_on_commit() {
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    let target = RenderTarget::Image(image.image());
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    let mapping = CameraProjection::default()
        .view_mapping(nara_core::Mat4::IDENTITY, viewport)
        .unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let first = RenderViewId::try_acquire().unwrap();
    let replacement = RenderViewId::try_acquire().unwrap();
    let packet = |index, id| {
        let mut views = ExtractedViews::default();
        if let Some(id) = id {
            views.push(ExtractedView::from_camera(
                id,
                camera,
                nara_render_core::RenderLayerMask::DEFAULT,
                target,
                viewport,
                mapping,
                0,
                Some(Color::BLACK),
            ));
        }
        let mut builder = RenderFrameBuilder::new(source, index, &views);
        builder.add_image(image);
        builder.build().unwrap().packets()[0].clone()
    };
    let states = Layout::pair(DdgiVolume3d::default())
        .map(|layout| State::advance(layout, [0.0; 3], Vec3::ZERO, Vec3::ZERO, None, 0.9).0);
    let mut feature = DiffuseProbes::default();
    let status = DdgiRuntimeStatus::default();
    world.insert_resource(status.clone());
    let backend = DdgiTracingBackend::ScreenAndProxyFallback { reason: "test" };
    let mut settle = |frame: &RenderFramePacket, complete: bool, submitted: bool| {
        feature.begin_frame_extraction(&world, &[frame], complete);
        feature.extract(&world, &[frame]);
        let stamp = frame.presentation_stamp();
        for view in frame.views() {
            feature.committed.prepare(
                (target, view.id),
                stamp,
                |_| false,
                || Committed {
                    backend: if submitted {
                        backend
                    } else {
                        DdgiTracingBackend::HardwareRayQuery {
                            instance_count: 1,
                            blas_count: 1,
                        }
                    },
                    mode: GiDebugViewMode::Off,
                    camera,
                    stamp,
                    states,
                },
            );
        }
        if complete && !submitted {
            feature.finish_target(frame, false);
            feature.finish_frame_extraction(true);
        } else {
            feature.finish_frame_extraction(submitted);
            feature.finish_target(frame, submitted);
        }
        assert_eq!(status.backend(), Some(backend));
        feature.committed.keys().copied().collect::<Vec<_>>()
    };
    assert_eq!(
        settle(&packet(0, Some(first)), false, true),
        [(target, first)]
    );
    assert_eq!(
        settle(&packet(1, Some(replacement)), false, false),
        [(target, first)]
    );
    assert_eq!(
        settle(&packet(2, Some(replacement)), true, false),
        [(target, first)]
    );
    assert_eq!(
        settle(&packet(3, Some(replacement)), false, true),
        [(target, replacement)]
    );
    assert_eq!(
        settle(&packet(4, None), false, false),
        [(target, replacement)]
    );
    assert!(settle(&packet(5, None), false, true).is_empty());
}

#[test]
fn low_tier_fill_respects_visible_authored_lightmap_bindings() {
    use nara_render_data::RenderLayers;
    use nara_render_data_3d::Lightmap3dSource;
    let mut world = nara_ecs::World::new();
    let camera = world.spawn_empty().id();
    let receiver = world.spawn(Lightmap3dSource::default()).id();
    let mut extracted = ExtractedEnvironment::default();
    let mut fill = |world: &nara_ecs::World| {
        extracted.capture(world, true);
        extracted
            .pack(
                camera_has_environment(world, camera),
                &RenderLayers::DEFAULT.into(),
                nara_core::Vec3::ZERO,
                [0.; 3],
                nara_core::Vec3::ZERO,
            )
            .info[2]
    };
    assert!(fill(&world) > 0.);
    world.get_mut::<Lightmap3dSource>(receiver).unwrap().atlas =
        Some("0193f601-2100-7000-8000-000000000002".parse().unwrap());
    assert_eq!(fill(&world), 0.);
    world.entity_mut(receiver).insert(RenderLayers::NONE);
    assert!(fill(&world) > 0.);
    world.entity_mut(receiver).remove::<RenderLayers>();
    world
        .get_mut::<Lightmap3dSource>(receiver)
        .unwrap()
        .intensity = 0.;
    assert!(fill(&world) > 0.);
}

#[test]
fn offset_dispatch_preserves_global_lighting_coordinates() {
    for (x, y, width, height, groups) in [
        (1920, 1080, 1920, 1080, [240, 135, 1]),
        (3520, 1980, 320, 180, [40, 23, 1]),
    ] {
        let viewport = ViewportRect::new(x, y, width, height).unwrap();
        let view = ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            Entity::PLACEHOLDER,
            Default::default(),
            RenderTarget::PrimaryWindow,
            viewport,
            CameraProjection::default()
                .view_mapping(nara_core::Mat4::IDENTITY, viewport)
                .unwrap(),
            0,
            None,
        );
        assert_eq!(viewport_extent(&view), Extent2d::new(3840, 2160));
        let local = crate::screen::dispatch_extent(&view).unwrap();
        for workgroup in [
            shader::DDGI_RESOLVE_MAIN_WORKGROUP_SIZE,
            shader::SSCS_MAIN_WORKGROUP_SIZE,
        ] {
            assert_eq!(
                shader::dispatch::dispatch_workgroups_2d([local.width, local.height], workgroup),
                groups
            );
        }
        assert_eq!([x + local.width - 1, y + local.height - 1], [3839, 2159]);
    }
    for source in [
        include_str!("../../shaders/gi/ddgi_resolve.wesl"),
        include_str!("../../shaders/gi/sscs.wesl"),
        include_str!("../../shaders/gi/sscs_rt.wesl"),
    ] {
        assert!(source.contains("viewport.xy + id.xy") && source.contains("id.xy >= viewport.zw"));
    }
}

#[test]
fn lighting_sanitizes_each_channel_before_upload() {
    assert_eq!(radiance(Vec3::new(f32::NAN, 1., -1.)), Vec3::Y);
    assert_eq!(
        radiance(Vec3::new(f32::INFINITY, f32::NEG_INFINITY, f32::MAX)),
        Vec3::Z * nara_core::MAX_HALF_FLOAT
    );
}

#[test]
fn probe_tile_scratch_matches_sanitized_oct_limit() {
    use wgpu::naga::{self, AddressSpace, ArraySize, TypeInner};
    let volume = DdgiVolume3d {
        irradiance_oct_size: u32::MAX,
        distance_oct_size: u32::MAX,
        ..Default::default()
    }
    .sanitized();
    assert_eq!(
        [volume.irradiance_oct_size, volume.distance_oct_size],
        [MAX_OCT_SIZE; 2]
    );
    for source in [
        shader::DDGI_UPDATE(),
        #[cfg(not(target_family = "wasm"))]
        shader::DDGI_UPDATE_RT(),
    ] {
        let module = naga::front::wgsl::parse_str(source).unwrap();
        let scratch = module
            .global_variables
            .iter()
            .map(|(_, v)| v)
            .find(|v| v.name.as_deref() == Some("tile_scratch"))
            .unwrap();
        assert_eq!(scratch.space, AddressSpace::WorkGroup);
        let TypeInner::Array {
            size: ArraySize::Constant(count),
            stride,
            ..
        } = module.types[scratch.ty].inner
        else {
            panic!("expected fixed tile scratch")
        };
        assert_eq!(stride, 16);
        assert_eq!(count.get(), MAX_OCT_SIZE.pow(2));
    }
}

#[test]
fn matching_entity_bits_in_another_world_cannot_reuse_probe_history() {
    let mut a = World::new();
    let mut b = World::new();
    let camera = a.spawn(Camera::pbr_3d()).id();
    assert_eq!(camera, b.spawn(Camera::pbr_3d()).id());
    let mut feature = DiffuseProbes::default();
    feature.begin_frame_extraction(&a, &[], false);
    let stamp = RenderPresentationStamp {
        source_generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        frame_index: 1,
        submission_id: None,
    };
    let key = (
        RenderTarget::PrimaryWindow,
        RenderViewId::try_acquire().unwrap(),
    );
    feature.committed.prepare(
        key,
        stamp,
        |_| false,
        || Committed {
            backend: DdgiTracingBackend::ScreenAndProxyFallback { reason: "test" },
            mode: GiDebugViewMode::Off,
            camera,
            stamp,
            states: Layout::pair(DdgiVolume3d::default())
                .map(|layout| State::advance(layout, [0.; 3], Vec3::ZERO, Vec3::ZERO, None, 0.9).0),
        },
    );
    feature.committed.finish(key, stamp, true);
    feature.finish_frame_extraction(true);
    assert_eq!(feature.committed.len(), 1);
    feature.begin_frame_extraction(&b, &[], false);
    assert!(feature.committed.is_empty());
}

#[test]
fn scene_bounce_rejects_ten_centimeters_in_both_projections() {
    let viewport = ViewportRect::new(0, 0, 800, 600).unwrap();
    for camera in [
        CameraProjection::Perspective {
            fov_y: 1.,
            near: 0.1,
            far: None,
        },
        CameraProjection::Orthographic {
            zoom: 1.,
            height: 8.,
            near: 0.1,
            far: 1000.,
        },
    ] {
        let projection = camera
            .view_mapping(nara_core::Mat4::IDENTITY, viewport)
            .unwrap()
            .view_to_clip_matrix()
            .unwrap();
        let row_z = projection.row(2).truncate();
        let row_w = projection.row(3).truncate();
        for distance in [1., 10., 100.] {
            let depth = projection.project_point3(-Vec3::Z * distance).z;
            let scale = (row_z - depth * row_w).length();
            for (gap, accepted) in [(0., true), (0.04, true), (0.1, false), (-0.1, false)] {
                let clip = projection * (-Vec3::Z * (distance + gap)).extend(1.);
                for shader in [
                    shader::DDGI_UPDATE(),
                    #[cfg(not(target_family = "wasm"))]
                    shader::DDGI_UPDATE_RT(),
                ] {
                    let comparison = shader
                        .split_once("fn depth_matches(")
                        .unwrap()
                        .1
                        .split_once("scale > 0.0 && ")
                        .unwrap()
                        .1
                        .split_once(';')
                        .unwrap()
                        .0;
                    let check = format!(
                        "const depth = {depth:?}f; const scale = {scale:?}f; const clip = vec4f(0.,0.,{:?},{:?}); const_assert (({comparison}) == {accepted});",
                        clip.z, clip.w
                    );
                    wgpu::naga::front::wgsl::parse_str(&check).unwrap();
                }
            }
        }
    }
}

#[test]
fn ambient_diagnostics_yield_to_probes_only_on_the_same_submission() {
    let mut world = World::new();
    let active = world
        .spawn((
            Camera::pbr_3d(),
            DdgiVolume3d {
                enabled: true,
                intensity: 1.,
                ..Default::default()
            },
        ))
        .id();
    let debug = world
        .spawn((Camera::pbr_3d(), GiDebugViewMode::FallbackOnly))
        .id();
    let status = DdgiRuntimeStatus::default();
    world.insert_resource(status.clone());
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    let target = RenderTarget::Image(image.image());
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    let mapping = CameraProjection::default()
        .view_mapping(nara_core::Mat4::IDENTITY, viewport)
        .unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let hardware = DdgiTracingBackend::HardwareRayQuery {
        instance_count: 1,
        blas_count: 1,
    };
    let disabled = DdgiTracingBackend::ScreenAndProxyFallback {
        reason: "probe updates disabled",
    };
    let states = Layout::pair(DdgiVolume3d::default())
        .map(|layout| State::advance(layout, [0.0; 3], Vec3::ZERO, Vec3::ZERO, None, 0.9).0);
    let mut features = [DiffuseProbes::default(), DiffuseProbes::ambient()];
    for (index, cameras) in [[active, debug].as_slice(), &[debug], &[debug, active]]
        .into_iter()
        .enumerate()
    {
        let mut views = ExtractedViews::default();
        for (order, &camera) in cameras.iter().enumerate() {
            views.push(ExtractedView::from_camera(
                RenderViewId::try_acquire().unwrap(),
                camera,
                nara_render_core::RenderLayerMask::DEFAULT,
                target,
                viewport,
                mapping,
                order as i32,
                Some(Color::BLACK),
            ));
        }
        let mut builder = RenderFrameBuilder::new(source, index as u64, &views);
        builder.add_image(image);
        let packets = builder.build().unwrap();
        let frame = &packets.packets()[0];
        let stamp = frame.presentation_stamp();
        if index == 2 {
            features.reverse();
        }
        for feature in &mut features {
            feature.begin_frame_extraction(&world, &[frame], false);
            feature.extract(&world, &[frame]);
            for view in frame.views() {
                if !feature.is_active_for_view(view) {
                    continue;
                }
                let camera = view.camera_entity;
                assert_eq!(feature.ambient_only, camera == debug);
                let backend = if camera == active { hardware } else { disabled };
                feature.committed.prepare(
                    (target, view.id),
                    stamp,
                    |_| false,
                    || Committed {
                        backend,
                        mode: feature.settings[&view.id].mode,
                        camera,
                        stamp,
                        states,
                    },
                );
            }
            feature.finish_frame_extraction(true);
            feature.finish_target(frame, true);
        }
        assert_eq!(
            status.backend(),
            Some(if cameras.contains(&active) {
                hardware
            } else {
                disabled
            })
        );
    }
    // Multi-target single submission sharing one presentation stamp: ambient-only secondary target
    // must not clobber active probe status from the primary target in the same submission.
    let shared_stamp = RenderPresentationStamp {
        source_generation: source,
        frame_index: 99,
        submission_id: std::num::NonZeroU64::new(7),
    };
    status.publish(shared_stamp, false, hardware);
    status.publish(shared_stamp, true, disabled);
    assert_eq!(status.backend(), Some(hardware));
    // Subsequent submission with a new stamp and only ambient diagnostics must update cleanly.
    let next_stamp = RenderPresentationStamp {
        frame_index: 100,
        submission_id: std::num::NonZeroU64::new(8),
        ..shared_stamp
    };
    status.publish(next_stamp, true, disabled);
    assert_eq!(status.backend(), Some(disabled));
}

#[test]
fn rotating_bind_groups_and_idle_retained_targets_avoid_ttl_churn() {
    use nara_render_core::gpu::{GpuAllocation, ResidencyBindGroupCache};

    let main_image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    let main_target = RenderTarget::Image(main_image.image());
    let rtt_image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    let rtt_target = RenderTarget::Image(rtt_image.image());
    let viewport = ViewportRect::from_extent(rtt_image.extent()).unwrap();
    let mapping = CameraProjection::default()
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let main_view = RenderViewId::try_acquire().unwrap();
    let rtt_view = RenderViewId::try_acquire().unwrap();
    let stamp = RenderPresentationStamp {
        source_generation: source,
        frame_index: 1,
        submission_id: None,
    };

    let mut views = ViewResourceMap::<ViewKey, ResidencyBindGroupCache<u32, u32>>::default();
    for key in [(main_target, main_view), (rtt_target, rtt_view)] {
        views.prepare(
            key,
            stamp,
            |_| false,
            || ResidencyBindGroupCache::rotating(12),
        );
        views.finish(key, stamp, true);
    }

    let live = GpuAllocation::default();
    let mut retired = Some(GpuAllocation::default());
    let retired_id = retired.as_ref().unwrap().id();
    let mut rtt_builds = 0u32;
    for slot in 0..6 {
        let cache = views.get_mut(&(rtt_target, rtt_view)).unwrap();
        cache.get(slot, &[live.id()], || {
            rtt_builds += 1;
            slot
        });
    }
    views
        .get_mut(&(rtt_target, rtt_view))
        .unwrap()
        .get(99, &[retired_id], || 99);
    assert_eq!(rtt_builds, 6);
    assert_eq!(views.get(&(rtt_target, rtt_view)).unwrap().len(), 7);
    assert!(
        views
            .get(&(rtt_target, rtt_view))
            .unwrap()
            .binds(retired_id)
    );

    // 20 unrelated main-window submissions must not burn the idle RTT target's TTL.
    let mut main_views = ExtractedViews::default();
    main_views.push(ExtractedView::from_camera(
        main_view,
        Entity::PLACEHOLDER,
        nara_render_core::RenderLayerMask::DEFAULT,
        main_target,
        viewport,
        mapping,
        0,
        Some(Color::BLACK),
    ));
    let main_frame =
        nara_render_core::build_image_render_frame_packet(source, 2, &main_views, main_image)
            .unwrap()
            .unwrap();

    let mut main_builds = 0u32;
    for step in 0..20u32 {
        if step == 5 {
            // Dropping a retired allocation must evict from the idle retained RTT on the
            // very next unrelated submission, without waiting for the RTT to render again.
            retired.take();
        }
        prune_targets(
            &mut views,
            ViewTarget::Temporal,
            &[&main_frame],
            |cache| cache.begin_frame(),
            |cache| cache.prune_retired(),
        );
        if step == 5 {
            let rtt_cache = views.get(&(rtt_target, rtt_view)).unwrap();
            assert!(!rtt_cache.binds(retired_id));
            assert_eq!(rtt_cache.len(), 6);
        }
        let slot = step % 6;
        views
            .get_mut(&(main_target, main_view))
            .unwrap()
            .get(slot, &[live.id()], || {
                main_builds += 1;
                slot
            });
    }
    // Rotating(12) absorbs a 6-slot working set with zero rebuilds after warm-up.
    assert_eq!(main_builds, 6);

    // All 6 live RTT entries survived >12 unrelated submissions with zero TTL eviction.
    let rtt_cache = views.get_mut(&(rtt_target, rtt_view)).unwrap();
    for slot in 0..6 {
        assert_eq!(
            rtt_cache.get(slot, &[live.id()], || panic!("idle RTT cache evicted")),
            slot
        );
    }
    assert!(!rtt_cache.binds(retired_id));
    assert_eq!(rtt_cache.len(), 6);
}

#[test]
fn reset_lighting_short_circuits_scene_history_and_interior_proxies_preserve_visibility() {
    assert!(!should_read_scene_history(
        true,
        GiDebugViewMode::Off,
        Some(GiDebugViewMode::Off)
    ));
    assert!(should_read_scene_history(
        false,
        GiDebugViewMode::Off,
        Some(GiDebugViewMode::Off)
    ));
    assert!(!should_read_scene_history(
        false,
        GiDebugViewMode::SourceAttribution,
        Some(GiDebugViewMode::SourceAttribution)
    ));
    assert!(!should_read_scene_history(
        false,
        GiDebugViewMode::Off,
        Some(GiDebugViewMode::FallbackOnly)
    ));

    // Mirror closest_hit: separate interior radiance ordering from Chebyshev visibility distance.
    let evaluate_proxy = |enter: f32,
                          leave: f32,
                          range: f32,
                          geom_hit: Option<f32>,
                          max_distance: f32|
     -> (bool, f32) {
        let geom_vis = geom_hit.unwrap_or(max_distance).min(max_distance);
        let mut closest_order = geom_hit.unwrap_or(-1.0);
        let mut closest_vis = geom_vis;
        let mut proxy_hit = false;
        if leave > 0.0 {
            let interior = enter <= 0.0;
            let t_order = if interior {
                leave.min(0.01f32.min(range))
            } else {
                enter
            };
            if t_order > 0.0
                && t_order <= range
                && t_order <= max_distance
                && (closest_order < 0.0 || t_order < closest_order)
            {
                closest_order = t_order;
                closest_vis = if interior {
                    leave.min(geom_vis)
                } else {
                    t_order
                };
                proxy_hit = true;
            }
        }
        let _ = closest_order;
        (proxy_hit, (closest_vis / max_distance).clamp(0.001, 1.0))
    };

    // Interior hit with no surrounding geometry: proxy wins radiance, visibility uses exit (not 0.01).
    let (hit, vis) = evaluate_proxy(-2.0, 4.0, 10.0, None, 10.0);
    assert!(hit);
    assert_eq!(vis, 0.4);
    assert!(vis > 0.01 / 10.0);

    // Interior hit with a real wall at 1.5 m: proxy wins radiance, wall still occludes at 1.5 m.
    let (hit, vis) = evaluate_proxy(-2.0, 4.0, 10.0, Some(1.5), 10.0);
    assert!(hit);
    assert_eq!(vis, 0.15);

    // Interior proxy with tiny range (< 0.01) still registers when probe is inside.
    let (hit, vis) = evaluate_proxy(-1.0, 2.0, 0.004, None, 10.0);
    assert!(hit);
    assert_eq!(vis, 0.2);

    // Interior proxy with zero range is rejected.
    let (hit, vis) = evaluate_proxy(-1.0, 2.0, 0.0, None, 10.0);
    assert!(!hit);
    assert_eq!(vis, 1.0);

    // Exterior proxy records its entry surface for both ordering and visibility.
    let (hit, vis) = evaluate_proxy(1.5, 3.5, 10.0, Some(5.0), 10.0);
    assert!(hit);
    assert_eq!(vis, 0.15);

    // Proxy wholly behind probe misses cleanly.
    let (hit, vis) = evaluate_proxy(-3.0, -0.5, 10.0, None, 10.0);
    assert!(!hit);
    assert_eq!(vis, 1.0);

    for source in [
        shader::DDGI_UPDATE(),
        #[cfg(not(target_family = "wasm"))]
        shader::DDGI_UPDATE_RT(),
    ] {
        assert!(source.contains("min(span.y, min(0.01, proxy.parameters.w))"));
        assert!(source.contains("select(t_order, min(span.y, geom_vis), interior)"));
        let module = wgpu::naga::front::wgsl::parse_str(source).unwrap();
        wgpu::naga::valid::Validator::new(
            wgpu::naga::valid::ValidationFlags::all(),
            wgpu::naga::valid::Capabilities::all(),
        )
        .validate(&module)
        .unwrap();
    }
}

#[test]
fn diffuse_probes_extract_resets_cached_environment_queries_across_worlds() {
    let mut feature = DiffuseProbes::default();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(16, 16).unwrap(),
    )
    .unwrap();
    let viewport = ViewportRect::from_extent(image.extent()).unwrap();
    let mapping = CameraProjection::default()
        .view_mapping(Mat4::IDENTITY, viewport)
        .unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    for index in 0..2u64 {
        let mut world = World::new();
        let cam = world
            .spawn((Camera::pbr_3d(), DdgiVolume3d::default()))
            .id();
        world.spawn(crate::AmbientCubeGrid3d {
            min: Vec3::ZERO,
            max: Vec3::splat(4.0),
            ..Default::default()
        });
        let mut views = ExtractedViews::default();
        views.push(ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            cam,
            nara_render_core::RenderLayerMask::DEFAULT,
            RenderTarget::Image(image.image()),
            viewport,
            mapping,
            0,
            Some(Color::BLACK),
        ));
        let packet =
            nara_render_core::build_image_render_frame_packet(source, index, &views, image)
                .unwrap()
                .unwrap();
        feature.extract(&world, &[&packet]);
        assert!(feature.is_active_for_view(&packet.views()[0]));
    }
}

#[test]
fn interleaved_3d_probe_phase_separates_all_six_face_neighbors() {
    let phase = |x: u32, y: u32, z: u32| (x + 2 * y + 3 * z) & 3;
    let counts = nara_core::UVec3::new(16, 8, 16);
    let mut histogram = [0usize; 4];
    for z in 0..counts.z {
        for y in 0..counts.y {
            for x in 0..counts.x {
                let p = phase(x, y, z);
                histogram[p as usize] += 1;
                if x + 1 < counts.x {
                    assert_ne!(p, phase(x + 1, y, z));
                }
                if y + 1 < counts.y {
                    assert_ne!(p, phase(x, y + 1, z));
                }
                if z + 1 < counts.z {
                    assert_ne!(p, phase(x, y, z + 1));
                }
            }
        }
    }
    assert_eq!(histogram, [512; 4]);
    let source = shader::DDGI_UPDATE();
    assert!(source.contains("(slot.x + 2u * slot.y + 3u * slot.z) & 3u"));
    let module = wgpu::naga::front::wgsl::parse_str(source).unwrap();
    wgpu::naga::valid::Validator::new(
        wgpu::naga::valid::ValidationFlags::all(),
        wgpu::naga::valid::Capabilities::all(),
    )
    .validate(&module)
    .unwrap();
}
