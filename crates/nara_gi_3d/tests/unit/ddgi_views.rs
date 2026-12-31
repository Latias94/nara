use nara_core::Color;
use nara_render_3d::CameraProjection;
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
    assert_eq!(size_of::<Update>(), 416);
    assert_eq!(std::mem::offset_of!(Resolve, settings), 368);
    assert_eq!(std::mem::offset_of!(Resolve, environment), 384);
    assert_eq!(size_of::<Resolve>(), 384 + 16 + 16 * 64);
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
            layers: RenderLayers::default(),
            environment: Environment::default(),
        };
        let active = settings.resolve_settings(true);
        assert_eq!(active[3], index as f32);
        assert_eq!(active[2], settings.volume.intensity);
        assert_eq!(settings.resolve_settings(false)[2..], [0., index as f32]);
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
        .view_mapping(Mat4::IDENTITY, viewport)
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
    let mut settle = |frame: &RenderFramePacket, complete: bool, submitted: bool| {
        feature.begin_frame_extraction(&world, &[frame], complete);
        let stamp = frame.presentation_stamp();
        for view in frame.views() {
            feature.committed.prepare(
                (target, view.id),
                stamp,
                |_| false,
                || Committed {
                    hardware: false,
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
    let fill = |world: &nara_ecs::World| {
        super::Environment::capture(world, camera, RenderLayers::DEFAULT)
            .pack(nara_core::Vec3::ZERO, [0.; 3], nara_core::Vec3::ZERO)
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
                .view_mapping(Mat4::IDENTITY, viewport)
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
