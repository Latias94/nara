use nara_core::Vec2;
use nara_render_3d::{MotionVectors3d, TemporalJitter3d, halton_2_3};

#[test]
fn halton_samples_are_centered_bounded_and_cyclic() {
    assert_eq!(halton_2_3(0, 8), Vec2::new(0.0, 1.0 / 3.0 - 0.5));
    assert_eq!(halton_2_3(1, 8), Vec2::new(-0.25, 2.0 / 3.0 - 0.5));
    assert_eq!(halton_2_3(2, 8), Vec2::new(0.25, 1.0 / 9.0 - 0.5));
    for count in 1..=128 {
        let cycle: Vec<_> = (0..count).map(|index| halton_2_3(index, count)).collect();
        for (index, &sample) in cycle.iter().enumerate() {
            assert!(sample.abs().max_element() <= 0.5);
            assert!(!cycle[..index].contains(&sample));
            assert_eq!(sample, halton_2_3(index as u32 + count, count));
        }
    }
    assert_eq!(halton_2_3(u32::MAX, 0), halton_2_3(0, 1));
    assert_eq!(halton_2_3(u32::MAX, u32::MAX), halton_2_3(0, 1));
    assert_eq!(TemporalJitter3d::default().sample_count, 8);
    assert_eq!(TemporalJitter3d::default().scale, 1.0);
    assert!(MotionVectors3d::default().enabled);
}

#[test]
fn taa_required_components_preserve_explicit_camera_overrides() {
    use nara_ecs::World;
    use nara_render_3d::{Camera, MotionBlurSettings, TaaSettings};
    use nara_render_core::prelude::{HdrSettings, ToneMapping};

    let mut world = World::new();
    let required = world.spawn((Camera::pbr_3d(), TaaSettings::default()));
    let jitter = required.get::<TemporalJitter3d>().unwrap();
    assert!(jitter.enabled && jitter.taa_only);
    assert_eq!(jitter.sample_count, 8);
    assert!(required.get::<MotionVectors3d>().is_none());
    assert_eq!(
        required.get::<HdrSettings>().unwrap().tone_mapping,
        ToneMapping::Auto
    );

    let explicit = world.spawn((
        TaaSettings::default(),
        MotionBlurSettings::default(),
        HdrSettings::linear(),
        TemporalJitter3d {
            enabled: false,
            ..Default::default()
        },
        MotionVectors3d { enabled: false },
    ));
    assert!(!explicit.get::<TemporalJitter3d>().unwrap().enabled);
    assert!(!explicit.get::<MotionVectors3d>().unwrap().enabled);
    assert_eq!(
        *explicit.get::<HdrSettings>().unwrap(),
        HdrSettings::linear()
    );
}

#[test]
fn culling_and_raster_share_effective_jitter() {
    use nara_render_data_3d::{TaaSettings, TemporalUpscaler, UpscalerPreference};
    let mut world = nara_ecs::World::new();
    let id = world
        .spawn(TemporalUpscaler {
            backend: UpscalerPreference::Spatial,
            ..Default::default()
        })
        .id();
    assert!(TemporalJitter3d::for_camera(&world, id).is_none());
    world.entity_mut(id).insert(TaaSettings::default());
    assert!(TemporalJitter3d::for_camera(&world, id).is_some());
    world.entity_mut(id).remove::<TaaSettings>();
    assert!(TemporalJitter3d::for_camera(&world, id).is_none());
    world.entity_mut(id).insert(TemporalJitter3d::default());
    assert!(TemporalJitter3d::for_camera(&world, id).is_some());
}

#[cfg(feature = "wgpu")]
#[test]
fn two_packets_keep_distinct_requests_from_one_camera() {
    use nara_render_core::{
        ExtractedViews, OverrideSnapshot, RenderFrameSourceGeneration, RenderImage2d,
        RenderImagePacket, RenderTarget, ViewDimension, ViewportRect,
        build_image_render_frame_packet, gpu::UpscalerRequest,
    };
    use nara_render_data_3d::{RenderScalePolicy, TemporalUpscaler, install_pbr_view_extraction};
    let mut app = nara_app::App::new();
    app.add_plugin(nara_scene::spatial::SpatialPlugin).unwrap();
    install_pbr_view_extraction(&mut app).unwrap();
    let target = RenderImage2d::allocate_handle().unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let rect = ViewportRect::new(0, 0, 64, 32).unwrap();
    let mut camera = nara_render_3d::Camera::pbr_3d().with_viewport(rect);
    camera.target = RenderTarget::Image(target);
    camera.clear_color = Some(nara_core::Color::BLACK);
    let entity = app.world_mut().unwrap().spawn(camera).id();
    let mut capture = |generation, scale| {
        app.world_mut()
            .unwrap()
            .entity_mut(entity)
            .insert(TemporalUpscaler {
                scale: RenderScalePolicy::Fixed(scale),
                ..Default::default()
            });
        app.update().unwrap();
        let mut views = ExtractedViews::default();
        views.push(
            app.world()
                .resource::<nara_render_core::view::AdditionalViews>()
                .views(ViewDimension::ThreeD)
                .unwrap()[0],
        );
        views.set_overrides(app.world().resource::<OverrideSnapshot>().clone());
        build_image_render_frame_packet(
            source,
            generation,
            &views,
            RenderImagePacket::new(target, rect.extent()).unwrap(),
        )
        .unwrap()
        .unwrap()
    };
    let first = capture(1, 0.5);
    let second = capture(2, 0.75);
    let id = first.views()[0].id;
    for (packet, scale) in [(first, 0.5), (second, 0.75)] {
        assert_eq!(
            packet.view_override::<UpscalerRequest>(id).unwrap().scale(),
            RenderScalePolicy::Fixed(scale)
        );
    }
}

use nara_core::{Color, Mat4, Vec3, ViewportRect};
use nara_ecs::{Entity, World};
use nara_render_3d::Camera;
use nara_render_core::{
    ExtractedView, ExtractedViews, RenderFrameBuilder, RenderFramePacket,
    RenderFrameSourceGeneration, RenderTarget, RenderViewId, ViewMapping3d,
    gpu::ViewTemporalContext,
};
use nara_window::{Window, WindowId, WindowResolution};

include!("../common/jitter_frame.rs");

#[test]
fn view_retirement_during_extraction_requires_a_commit() {
    let world = &mut World::new();
    let target = RenderTarget::Window(WindowId::PRIMARY);
    let view = view(world.spawn(Camera::pbr_3d()).id(), target);
    let packet = window_packet(view, RenderFrameSourceGeneration::try_acquire().unwrap());
    let mut history = nara_render_core::gpu::ViewHistory::default();
    history.stage(&packet, &view, temporal(target, 0), 42);
    history.finish(&packet, true);

    history.stage_retirements(|camera| world.get::<Camera>(camera).is_some(), &[], true);
    assert_eq!(
        history.previous(&packet, &view, temporal(target, 1)),
        Some(&42)
    );
    history.finish_retirements(false);
    assert_eq!(
        history.previous(&packet, &view, temporal(target, 1)),
        Some(&42)
    );

    history.stage_retirements(|camera| world.get::<Camera>(camera).is_some(), &[], true);
    history.finish_retirements(true);
    assert_eq!(history.previous(&packet, &view, temporal(target, 1)), None);
}
