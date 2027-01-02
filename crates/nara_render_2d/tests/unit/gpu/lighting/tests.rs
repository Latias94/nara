use crate::shader::builtin::{
    LIGHTING_2D, LIGHTING_2D_RASTER, SHADOW_FIELD_2D, TILED_LIGHTS_2D, TRAIL_VERTEX_2D,
};
use nara_core::{Mat3, Vec2};
use nara_ecs::{Schedule, World};
use nara_render_core::{ViewMapping2d, ViewportRect};
use nara_scene::spatial::{Transform, Visibility, propagate_spatial, register_spatial};

use crate::{
    RenderLayers,
    lighting::{
        LightOccluder2d, LightingBudgetCount2d, LightingDiagnostics2d, LightingStats2d,
        PointLight2d, SpotLight2d, ViewLightingStats2d, capture_view_lighting_2d,
    },
};

use super::*;

#[test]
fn per_view_budget_counts_match_selection_and_recover() {
    let mut world = World::new();
    world.init_resource::<LightingDiagnostics2d>();
    let diagnostics = world.resource::<LightingDiagnostics2d>().clone();
    let spot_center = Vec2::new(20.0, 0.0);
    let point = PointLight2d {
        radius: 2.0,
        ..Default::default()
    };
    let spot = SpotLight2d {
        radius: 2.0,
        ..Default::default()
    };
    const LOCAL_COUNT: usize = MAX_LIGHTS_2D / 2 + 4;
    for _ in 0..LOCAL_COUNT {
        world.spawn(point);
    }
    let spots: Vec<_> = (0..LOCAL_COUNT)
        .map(|_| {
            world
                .spawn((spot, Transform::from_translation(spot_center.extend(0.0))))
                .id()
        })
        .collect();
    world.spawn((point, RenderLayers::layer(1)));
    world.spawn((point, Visibility::Hidden));
    world.spawn(SpotLight2d {
        enabled: false,
        ..spot
    });
    let camera = world.spawn_empty().id();
    let viewport = ViewportRect::new(0, 0, 8, 8).unwrap();
    let target = RenderTarget::PrimaryWindow;
    let views = [Vec2::ZERO, spot_center].map(|center| {
        ExtractedView::from_camera(
            RenderViewId::try_acquire().unwrap(),
            camera,
            nara_core::RenderLayerMask::DEFAULT,
            target,
            viewport,
            ViewMapping2d::orthographic(Mat3::from_translation(center), 2.0, viewport).unwrap(),
            0,
            None,
        )
    });
    register_spatial(&mut world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut world);
    let record =
        |pass: &mut LightPass2d, world: &World, submitted_spots, applied: [(usize, usize); 2]| {
            pass.begin_frame();
            assert!(diagnostics.views().is_empty());
            let expected: Vec<_> = views
                .into_iter()
                .zip(applied)
                .map(|(view, (points, spots))| {
                    let lighting = capture_view_lighting_2d(world, &view).unwrap();
                    assert_eq!(lighting.point_lights().len(), points);
                    assert_eq!(lighting.spot_lights().len(), spots);
                    pass.record_budget(
                        view.id,
                        target,
                        &lighting,
                        LightingTier::Tiled,
                        Default::default(),
                    );
                    ViewLightingStats2d {
                        view: view.id,
                        target,
                        counts: LightingStats2d {
                            point_lights: LightingBudgetCount2d {
                                submitted: LOCAL_COUNT,
                                applied: points,
                            },
                            spot_lights: LightingBudgetCount2d {
                                submitted: submitted_spots,
                                applied: spots,
                            },
                            ..Default::default()
                        },
                    }
                })
                .collect();
            assert_eq!(diagnostics.views(), expected);
        };
    let mut pass = LightPass2d::default();
    let other = MAX_LIGHTS_2D - LOCAL_COUNT;
    record(
        &mut pass,
        &world,
        LOCAL_COUNT,
        [(LOCAL_COUNT, other), (other, LOCAL_COUNT)],
    );
    assert_eq!(diagnostics.views()[0].counts.spot_lights.dropped(), 8);
    assert_eq!(diagnostics.views()[1].counts.point_lights.dropped(), 8);
    for entity in spots.into_iter().take(9) {
        assert!(world.despawn(entity));
    }
    schedule.run(&mut world);
    record(
        &mut pass,
        &world,
        LOCAL_COUNT - 9,
        [(LOCAL_COUNT, LOCAL_COUNT - 9); 2],
    );
    assert!(
        diagnostics
            .views()
            .iter()
            .all(|view| !view.counts.has_overflow())
    );
    pass.abort_frame();
    assert!(diagnostics.views().is_empty());
}

#[test]
fn overflow_warns_once_per_view_until_recovery_or_absence() {
    let mut pass = LightPass2d::default();
    let view = RenderViewId::try_acquire().unwrap();
    let overflow = ViewLightingStats2d {
        view,
        target: RenderTarget::PrimaryWindow,
        counts: LightingStats2d {
            point_lights: LightingBudgetCount2d {
                submitted: MAX_LIGHTS_2D + 1,
                applied: MAX_LIGHTS_2D,
            },
            ..Default::default()
        },
    };
    let other_view = ViewLightingStats2d {
        view: view.subview(0),
        ..overflow
    };
    let both_budgets = ViewLightingStats2d {
        counts: LightingStats2d {
            occluders: LightingBudgetCount2d {
                submitted: MAX_LIGHT_OCCLUDERS + 1,
                applied: MAX_LIGHT_OCCLUDERS,
            },
            ..overflow.counts
        },
        ..overflow
    };
    pass.begin_frame();
    assert!(pass.should_warn(overflow));
    assert!(!pass.should_warn(overflow));
    assert!(pass.should_warn(other_view));
    pass.finish_target(overflow.target);
    pass.begin_frame();
    let other_target = ViewLightingStats2d {
        target: RenderTarget::Window(nara_window::WindowId::new(2)),
        ..overflow
    };
    assert!(pass.should_warn(other_target));
    pass.finish_target(other_target.target);
    pass.begin_frame();
    assert!(!pass.should_warn(overflow));
    assert!(pass.should_warn(both_budgets));
    assert!(!pass.should_warn(both_budgets));
    assert!(!pass.should_warn(ViewLightingStats2d {
        counts: LightingStats2d::default(),
        ..overflow
    }));
    pass.finish_target(overflow.target);
    pass.begin_frame();
    assert!(pass.should_warn(overflow));
    assert!(pass.should_warn(other_view));
    assert!(!pass.should_warn(other_target));
}

#[test]
fn window_retirement_preserves_image_lighting_and_single_window_retirement_preserves_siblings() {
    let mut pass = LightPass2d::default();
    let view = RenderViewId::try_acquire().unwrap();
    let first = (RenderTarget::Window(WindowId::PRIMARY), view);
    let sibling = (RenderTarget::Window(WindowId::new(2)), view);
    let image = (
        RenderTarget::Image(nara_render_core::RenderImage2d::allocate_handle().unwrap()),
        view,
    );
    for key in [first, sibling, image] {
        pass.views.insert(key, Vec::new());
        pass.overflowing_views.insert(
            key,
            LightingOverflow {
                frame: 1,
                lights: true,
                occluders: false,
                bvh_occluders: false,
                cookies: false,
            },
        );
    }
    pass.retire_windows(Some(WindowId::PRIMARY));
    assert!(!pass.views.contains_key(&first));
    assert!(!pass.overflowing_views.contains_key(&first));
    assert!(pass.views.contains_key(&sibling));
    assert!(pass.overflowing_views.contains_key(&sibling));
    pass.retire_windows(None);
    assert_eq!(pass.views.keys().copied().collect::<Vec<_>>(), [image]);
    assert_eq!(
        pass.overflowing_views.keys().copied().collect::<Vec<_>>(),
        [image]
    );
}

#[test]
fn lighting_kernels_validate_without_extensions() {
    for source in [
        LIGHTING_2D(),
        LIGHTING_2D_RASTER(),
        TILED_LIGHTS_2D(),
        SHADOW_FIELD_2D(),
        TRAIL_VERTEX_2D(),
    ] {
        let module = naga::front::wgsl::parse_str(source).unwrap();
        naga::valid::Validator::new(
            naga::valid::ValidationFlags::all(),
            naga::valid::Capabilities::empty(),
        )
        .validate(&module)
        .unwrap();
    }
}

#[test]
fn shadow_grid_bounds_world_texels_under_shear_and_rejects_an_oversized_field() {
    let viewport = ViewportRect::new(0, 0, 32, 32).unwrap();
    let mapping = |slope| {
        ViewMapping2d::orthographic(
            Mat3::from_cols(
                Vec2::ONE.extend(0.0),
                Vec2::new(1.0, slope).extend(0.0),
                nara_core::Vec3::Z,
            ),
            2.0,
            viewport,
        )
        .unwrap()
    };
    let moderate = mapping(1.5);
    let grid = crate::lighting::ShadowGrid::new(moderate, viewport.extent()).unwrap();
    assert!(grid.extent.width > 64 && grid.extent.height > 80);
    let largest_texel = grid.coordinates[2].max(grid.coordinates[3]);
    for direction in [Vec2::X, Vec2::Y, Vec2::new(1.0, -1.0).normalize()] {
        let pixels = moderate.world_vector_to_clip(direction * largest_texel) * 16.0;
        assert!(pixels.length() <= 1.0 + 1e-5, "{pixels:?}");
    }
    assert!(crate::lighting::ShadowGrid::new(mapping(1.125), viewport.extent()).is_none());
}

#[test]
fn shadow_grid_includes_world_margin_and_halves_to_one() {
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    world.spawn((PointLight2d::default(), Transform::from_xy(6.0, 0.0)));
    world.spawn((
        LightOccluder2d {
            half_extents: Vec2::splat(0.5),
        },
        Transform::from_xy(5.75, 0.0),
    ));
    register_spatial(&mut world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut world);
    let viewport = ViewportRect::new(17, 9, 80, 80).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_core::RenderLayerMask::DEFAULT,
        RenderTarget::PrimaryWindow,
        viewport,
        ViewMapping2d::orthographic(Mat3::IDENTITY, 10.0, viewport).unwrap(),
        0,
        None,
    );
    let capture = capture_view_lighting_2d(&world, &view).unwrap();
    assert_eq!(capture.occluders().len(), 1);
    let grid = ShadowGrid::for_view(&view, &capture).unwrap();
    let limits = wgpu::Limits::default();
    let select = |limits: &wgpu::Limits, raster_available| {
        LightingTier::Tiled.with_view_limits(limits, &view, &capture, || raster_available)
    };
    assert_eq!(select(&limits, true), LightingTier::Tiled);
    // The light records, masks and BVH fit. The actual JFA seed array does not.
    let storage_limited = wgpu::Limits {
        max_storage_buffer_binding_size: 64 * 1024,
        ..limits.clone()
    };
    assert_eq!(select(&storage_limited, true), LightingTier::Raster);
    assert_eq!(select(&storage_limited, false), LightingTier::Unlit);
    let buffer_limited = wgpu::Limits {
        max_buffer_size: 64 * 1024,
        ..limits.clone()
    };
    assert_eq!(select(&buffer_limited, true), LightingTier::Raster);
    let moved = |x| {
        let mapping =
            ViewMapping2d::orthographic(Mat3::from_translation(Vec2::new(x, 0.)), 10., viewport)
                .unwrap();
        let shifted = ExtractedView {
            mapping: mapping.into(),
            ..view
        };
        let grid = ShadowGrid::for_view(&shifted, &capture).unwrap();
        let data = super::resources::ViewData::capture(
            &shifted,
            &capture,
            Some(grid),
            LightingTier::Tiled,
            8192,
        )
        .unwrap();
        (grid, data)
    };
    let (initial, base) = moved(0.);
    let (_, subpixel) = moved(0.03125);
    assert!(base.same_field(&subpixel));
    let (moved, far) = moved(7.03);
    assert!(!base.same_field(&far));
    assert_ne!(initial.coordinates, moved.coordinates);
    let [x, y, dx, dy] = moved.coordinates;
    assert!(x <= 2.03 && x + dx * moved.extent.width as f32 >= 12.03);
    assert!(y <= -5. && y + dy * moved.extent.height as f32 >= 5.);
    assert_eq!(grid.extent.width, 112);
    assert_eq!(grid.extent.height, 112);
    assert_eq!(grid.jumps().collect::<Vec<_>>(), [64, 32, 16, 8, 4, 2, 1]);
    for descriptor in ShadowGrid::descriptors(grid.extent) {
        assert!(
            descriptor
                .format
                .guaranteed_format_features(wgpu::Features::empty())
                .allowed_usages
                .contains(descriptor.usage)
        );
    }
    assert_eq!(
        resources::tile_grid(ViewportRect::new(13, 31, 33, 17).unwrap()),
        [3, 2]
    );
}

#[test]
fn lighting_pipeline_preflight_checks_workgroup_axes_and_dynamic_uniforms() {
    assert_eq!(resources::TILE_WORDS, 32);
    assert_eq!(
        crate::shader::builtin::TILED_LIGHTS_2D_BIN_LIGHTS_WORKGROUP_SIZE,
        [1, 1, resources::TILE_WORDS]
    );
    let supported = wgpu::Limits::default();
    let select = |limits: &wgpu::Limits| {
        LightingTier::select(
            limits,
            &nara_render_core::gpu::device_capability_limits(
                limits,
                wgpu::DownlevelFlags::all(),
                wgpu::Features::empty(),
            ),
            |f| f.guaranteed_format_features(wgpu::Features::empty()),
        )
    };
    assert_eq!(select(&supported), LightingTier::Tiled);
    for constrained in [
        wgpu::Limits {
            max_dynamic_uniform_buffers_per_pipeline_layout: 1,
            ..supported.clone()
        },
        wgpu::Limits {
            max_uniform_buffer_binding_size: 64,
            ..supported.clone()
        },
    ] {
        assert_eq!(select(&constrained), LightingTier::Unlit);
    }
    for constrained in [
        wgpu::Limits {
            max_compute_workgroup_size_x: 7,
            ..supported.clone()
        },
        wgpu::Limits {
            max_compute_workgroup_size_y: 7,
            ..supported.clone()
        },
        wgpu::Limits {
            max_compute_workgroup_size_z: resources::TILE_WORDS - 1,
            ..supported.clone()
        },
        wgpu::Limits {
            max_compute_invocations_per_workgroup: 63,
            ..supported.clone()
        },
    ] {
        assert_eq!(select(&constrained), LightingTier::Raster);
    }
}

#[test]
fn tiled_bvh_overflow_is_reported_without_jfa_overflow() {
    use crate::lighting::LightOccluderOptions2d;

    let mut world = World::new();
    let diagnostics = LightingDiagnostics2d::default();
    world.insert_resource(diagnostics.clone());
    let camera = world.spawn_empty().id();
    world.spawn(PointLight2d::default());
    for _ in 0..=MAX_LIGHT_OCCLUDERS {
        world.spawn((
            LightOccluder2d::default(),
            LightOccluderOptions2d {
                top: Some(1.0),
                ..Default::default()
            },
        ));
    }
    register_spatial(&mut world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut world);
    let viewport = ViewportRect::new(0, 0, 64, 64).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_core::RenderLayerMask::DEFAULT,
        RenderTarget::PrimaryWindow,
        viewport,
        ViewMapping2d::orthographic(Mat3::IDENTITY, 8.0, viewport).unwrap(),
        0,
        None,
    );
    let lighting = capture_view_lighting_2d(&world, &view).unwrap();
    let mut pass = LightPass2d::default();
    pass.record_budget(
        view.id,
        view.target,
        &lighting,
        LightingTier::Tiled,
        Default::default(),
    );
    let stats = diagnostics.views()[0];
    assert_eq!(stats.counts.occluders, LightingBudgetCount2d::default());
    assert_eq!(
        stats.counts.bvh_occluders,
        LightingBudgetCount2d {
            submitted: MAX_LIGHT_OCCLUDERS + 1,
            applied: MAX_LIGHT_OCCLUDERS
        }
    );
    assert!(stats.counts.has_overflow());
    assert!(
        !pass.should_warn(stats),
        "the initial recording already warned for BVH overflow"
    );
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn standalone_lighting_slots_preserve_distinct_captures_in_one_submission() {
    check_standalone_lighting(false);
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn downlevel_standalone_lighting_is_analytical_without_storage() {
    check_standalone_lighting(true);
}

#[cfg(not(target_family = "wasm"))]
fn check_standalone_lighting(downlevel: bool) {
    use nara_ecs::Entity;
    use nara_render_core::{
        Color, Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, build_image_render_frame_packet,
        gpu::{GpuContext, GpuFrameResources, WgpuNativeWorkStats, begin_color_pass},
    };

    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    let mut requirements = nara_render_core::gpu::GpuDeviceRequirements::default();
    if downlevel {
        descriptor.backends = if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN
        };
        requirements.required_limits = wgpu::Limits::downlevel_webgl2_defaults();
    }
    let gpu =
        GpuContext::request_with_requirements(wgpu::Instance::new(descriptor), None, requirements)
            .unwrap();
    let device = gpu.device();
    let extent = Extent2d::new(1, 1).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        Entity::PLACEHOLDER,
        nara_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport).unwrap(),
        0,
        Some(Color::TRANSPARENT),
    );
    let mut views = ExtractedViews::default();
    views.push(view);
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    let texture = |format, usage| {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("nara.2d.test.lighting"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: usage | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
    };
    let source = texture(SOURCE_FORMAT, wgpu::TextureUsages::TEXTURE_BINDING);
    let source_view = source.create_view(&Default::default());
    let targets = [0, 1].map(|_| {
        texture(
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureUsages::COPY_SRC,
        )
    });
    let target_views = targets
        .each_ref()
        .map(|texture| texture.create_view(&Default::default()));
    let mut world = World::new();
    let snapshots = [0.25, 0.75].map(|value| {
        world.insert_resource(crate::lighting::LightingDefaults2d(
            crate::lighting::Lighting2d {
                ambient: Color::rgb(0.0, value, 0.0),
            },
        ));
        crate::lighting::capture_lighting_2d(&world).unwrap()
    });
    let mut lighting = LightPass2d::default();
    let mut resources = GpuFrameResources::new(&gpu);
    for frame in 0..2 {
        lighting.begin_frame();
        let mut work = WgpuNativeWorkStats::default();
        let mut encoder = gpu.create_command_encoder("nara.2d.test.lighting");
        begin_color_pass(
            &mut encoder,
            &source_view,
            LABEL,
            wgpu::LoadOp::Clear(wgpu::Color::WHITE),
        );
        for (target, snapshot) in target_views.iter().zip(&snapshots) {
            let mut ctx = RenderPassContext::new(
                &gpu,
                &mut encoder,
                RenderTargetView {
                    view: target,
                    extent,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                },
                &packet,
                &mut work,
                &mut resources,
            );
            lighting
                .execute(
                    &mut ctx,
                    &view,
                    RenderTargetView {
                        view: &source_view,
                        extent,
                        format: SOURCE_FORMAT,
                    },
                    snapshot,
                )
                .unwrap();
        }
        gpu.queue().submit([encoder.finish()]);
        let pixels = targets
            .each_ref()
            .map(|texture| crate::gpu::tests::read(device, gpu.queue(), texture, extent)[0]);
        if downlevel {
            assert!(!gpu.capabilities().compute_shaders);
            assert!(!gpu.capabilities().storage_buffers);
            assert_eq!(LightingTier::for_gpu(&gpu), LightingTier::Unlit);
            assert_eq!(
                LightingTier::for_composite(&gpu, &view, &snapshots[0]),
                LightingTier::Raster
            );
        }
        assert_eq!(pixels, [[0, 64, 0, 255], [0, 191, 0, 255]]);
        if frame == 1 {
            assert_eq!(work.created_buffer_calls, 0);
            assert_eq!(work.created_texture_calls, 0);
            assert_eq!(work.issued_buffer_write_calls, 0);
        }
    }
}

#[test]
fn shadow_grid_scales_cleanly_for_high_dpi_1080p_1440p_and_4k_viewports() {
    for (width, height) in [(1920, 1080), (2560, 1440), (3840, 2160)] {
        let viewport = ViewportRect::new(0, 0, width, height).unwrap();
        let mapping = ViewMapping2d::orthographic(Mat3::IDENTITY, 10.0, viewport).unwrap();
        let grid = crate::lighting::ShadowGrid::new_with_max_axis(
            mapping,
            viewport.extent(),
            crate::lighting::DESKTOP_MAX_FIELD_AXIS,
        )
        .unwrap_or_else(|| panic!("expected valid ShadowGrid for {width}x{height}"));
        assert!(
            grid.extent.width <= crate::lighting::DESKTOP_MAX_FIELD_AXIS
                && grid.extent.height <= crate::lighting::DESKTOP_MAX_FIELD_AXIS,
            "{width}x{height} -> {:?}",
            grid.extent
        );
        assert_eq!(
            grid.extent.width, 2048,
            "{width}x{height} -> {:?}",
            grid.extent
        );
        assert_eq!(
            grid.extent.height, 1152,
            "{width}x{height} -> {:?}",
            grid.extent
        );
        let (min, max) = grid.bounds();
        let (lo, hi) = crate::lighting::view_world_bounds(mapping, 0.0).unwrap();
        assert!(min.cmple(lo).all() && max.cmpge(hi).all());
        assert!(grid.jumps().count() <= resources::JUMP_COUNT as usize);
    }

    // Wasm axis ceiling (1024) scales 1080p proportionally too instead of disabling shadows.
    let vp_1080 = ViewportRect::new(0, 0, 1920, 1080).unwrap();
    let map_1080 = ViewMapping2d::orthographic(Mat3::IDENTITY, 10.0, vp_1080).unwrap();
    let wasm_grid = crate::lighting::ShadowGrid::new_with_max_axis(
        map_1080,
        vp_1080.extent(),
        crate::lighting::WASM_MAX_FIELD_AXIS,
    )
    .unwrap();
    assert_eq!(wasm_grid.extent.width, 1024);
    assert_eq!(wasm_grid.extent.height, 576);
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn standalone_lighting_1080p_jfa_shadow_renders_cleanly() {
    use nara_ecs::Entity;
    use nara_render_core::{
        Color, Extent2d, ExtractedViews, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, build_image_render_frame_packet,
        gpu::{
            GpuContext, GpuFrameResources, RenderTargetView, Renderer, WgpuNativeWorkStats,
            begin_color_pass,
        },
    };

    let descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    let gpu = GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap();
    let info = gpu.adapter().get_info();
    eprintln!(
        "1080p 2D JFA shadow test on {} ({:?})",
        info.name, info.backend
    );
    let mut error_tracker = Renderer::new(gpu.clone());
    let device = gpu.device();
    let extent = Extent2d::new(1920, 1080).unwrap();
    let viewport = ViewportRect::from_extent(extent).unwrap();
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mapping = ViewMapping2d::orthographic(Mat3::IDENTITY, 10.0, viewport).unwrap();
    let view = ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        Entity::PLACEHOLDER,
        nara_core::RenderLayerMask::DEFAULT,
        RenderTarget::Image(image.image()),
        viewport,
        mapping,
        0,
        Some(Color::TRANSPARENT),
    );
    let mut views = ExtractedViews::default();
    views.push(view);
    let packet = build_image_render_frame_packet(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();

    let mut world = World::new();
    world.insert_resource(crate::lighting::LightingDefaults2d(
        crate::lighting::Lighting2d {
            ambient: Color::rgb(0.05, 0.05, 0.05),
        },
    ));
    // Light on the left (-3, 0), solid occluder at (0, 0) casting shadow to the right (+3, 0).
    world.spawn((
        PointLight2d {
            color: Color::WHITE,
            intensity: 2.0,
            radius: 12.0,
        },
        Transform::from_xy(-3.0, 0.0),
    ));
    world.spawn((
        LightOccluder2d {
            half_extents: Vec2::new(0.4, 2.0),
        },
        Transform::from_xy(0.0, 0.0),
    ));
    register_spatial(&mut world);
    let mut schedule = Schedule::default();
    schedule.add_systems(propagate_spatial);
    schedule.run(&mut world);

    let snapshot = capture_view_lighting_2d(&world, &view).unwrap();
    assert!(
        snapshot.uses_shadow_field(),
        "1080p view must enable JFA shadow field"
    );
    let grid = ShadowGrid::for_view_with_limits(&view, &snapshot, Some(&device.limits())).unwrap();
    assert_eq!(grid.extent, Extent2d::new(2048, 1152).unwrap());
    assert_eq!(
        LightingTier::for_view(&gpu, &view, &snapshot),
        LightingTier::Tiled
    );

    let make_tex = |format, usage| {
        device.create_texture(&wgpu::TextureDescriptor {
            label: Some("nara.2d.test.1080p_jfa"),
            size: wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: usage | wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
            texture_binding_view_dimension: None,
        })
    };
    let source = make_tex(SOURCE_FORMAT, wgpu::TextureUsages::TEXTURE_BINDING);
    let source_view = source.create_view(&Default::default());
    let target = make_tex(
        wgpu::TextureFormat::Rgba8Unorm,
        wgpu::TextureUsages::COPY_SRC,
    );
    let target_view = target.create_view(&Default::default());

    let mut lighting = LightPass2d::default();
    let mut resources = GpuFrameResources::new(&gpu);
    let mut work = WgpuNativeWorkStats::default();
    lighting.begin_frame();
    let mut encoder = gpu.create_command_encoder("nara.2d.test.1080p_jfa");
    begin_color_pass(
        &mut encoder,
        &source_view,
        LABEL,
        wgpu::LoadOp::Clear(wgpu::Color::WHITE),
    );
    {
        let mut ctx = RenderPassContext::new(
            &gpu,
            &mut encoder,
            RenderTargetView {
                view: &target_view,
                extent,
                format: wgpu::TextureFormat::Rgba8Unorm,
            },
            &packet,
            &mut work,
            &mut resources,
        );
        lighting
            .execute(
                &mut ctx,
                &view,
                RenderTargetView {
                    view: &source_view,
                    extent,
                    format: SOURCE_FORMAT,
                },
                &snapshot,
            )
            .unwrap();
    }
    gpu.queue().submit([encoder.finish()]);
    let pixels = crate::gpu::tests::read(device, gpu.queue(), &target, extent);
    error_tracker.check_errors().unwrap();

    // Sample pixel on lit side (x = -2.0 -> ~768, y = 540) vs shadowed side (x = +3.0 -> ~1248, y = 540).
    let lit = pixels[540 * 1920 + 768];
    let shadowed = pixels[540 * 1920 + 1248];
    assert!(
        lit[0] > shadowed[0].saturating_add(80),
        "1080p JFA shadow must clearly darken occluded side: lit={lit:?} shadowed={shadowed:?}"
    );
}

#[cfg(not(target_family = "wasm"))]
#[test]
#[ignore = "requires a native WGPU adapter"]
fn standalone_lighting_retires_cookie_only_state_across_epochs() {
    use nara_render_core::gpu::GpuContext;
    let request = || {
        GpuContext::request(
            wgpu::Instance::new(wgpu::InstanceDescriptor::new_without_display_handle_from_env()),
            None,
        )
        .unwrap()
    };
    let first = request();
    let second = request();
    assert_ne!(first.epoch(), second.epoch());
    let mut pass = LightPass2d::default();
    pass.ensure_epoch(first.epoch());
    pass.cookies = Some(cookies::CookiePipelines::new(
        first.device(),
        first.pipeline_cache(),
    ));
    pass.unlit = Some(pipelines::UnlitComposite::new(first.device()));
    pass.views.insert(
        (
            RenderTarget::PrimaryWindow,
            RenderViewId::try_acquire().unwrap(),
        ),
        vec![GpuView::default()],
    );
    assert!(pass.pipelines.is_empty());
    pass.ensure_epoch(first.epoch());
    assert!(pass.cookies.is_some());
    pass.ensure_epoch(second.epoch());
    assert!(pass.cookies.is_none() && pass.unlit.is_none() && pass.views.is_empty());
    pass.pipelines.insert(
        LightingTier::Raster,
        Pipelines::new(
            second.device(),
            second.pipeline_cache(),
            LightingTier::Raster,
        ),
    );
    pass.ensure_epoch(first.epoch());
    assert!(pass.pipelines.is_empty());
}

// Share the existing native lighting GPU and software-adapter concurrency groups.
#[cfg(not(target_family = "wasm"))]
#[path = "../../../integration/gi_2d.rs"]
mod standalone_lighting_gi_2d;

#[test]
fn standalone_raster_composite_does_not_require_mesh_storage() {
    let limits = wgpu::Limits::downlevel_webgl2_defaults();
    let caps = nara_render_core::gpu::device_capability_limits(
        &limits,
        wgpu::DownlevelFlags::empty(),
        wgpu::Features::empty(),
    );
    let formats = |f: wgpu::TextureFormat| f.guaranteed_format_features(wgpu::Features::empty());
    assert_eq!(
        LightingTier::select(&limits, &caps, formats),
        LightingTier::Unlit
    );
    assert!(LightingTier::raster_records_supported(&limits, formats));
    assert!(pipelines::raster_composite_supported(&caps));
    let restricted = wgpu::Limits {
        max_uniform_buffer_binding_size: resources::LIGHTING_UNIFORM_BYTES - 1,
        ..limits
    };
    assert!(!LightingTier::raster_records_supported(
        &restricted,
        formats
    ));
}

#[test]
fn adr_022_lighting_matrix_and_missing_jfa_access() {
    use LightingTier::*;
    use wgpu::{DownlevelFlags as F, Features, TextureFormat as T};
    let formats = |f: T| f.guaranteed_format_features(Features::empty());
    for (name, limits) in crate::gpu::binding_budget::adapters() {
        let caps =
            nara_render_core::gpu::device_capability_limits(&limits, F::all(), Features::empty());
        let expected = if limits.max_storage_buffers_per_shader_stage >= 3 {
            Tiled
        } else {
            Raster
        };
        assert_eq!(
            LightingTier::select(&limits, &caps, formats),
            expected,
            "{name}"
        );
        for flag in [F::COMPUTE_SHADERS, F::FRAGMENT_STORAGE] {
            let caps = nara_render_core::gpu::device_capability_limits(
                &limits,
                F::all() - flag,
                Features::empty(),
            );
            assert_eq!(
                LightingTier::select(&limits, &caps, formats),
                Raster,
                "{name}"
            );
        }
        for format in [T::R32Float, T::Rgba32Float] {
            assert_eq!(
                LightingTier::select(&limits, &caps, |f| {
                    let mut features = formats(f);
                    if f == format {
                        features
                            .flags
                            .remove(wgpu::TextureFormatFeatureFlags::STORAGE_WRITE_ONLY);
                    }
                    features
                }),
                Raster,
                "{name}"
            );
        }
    }
}
