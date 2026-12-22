use nara_core::{Color, Mat4, Vec3, ViewportRect};
use nara_render_core::{
    ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration, RenderImage2d,
    RenderImagePacket, ViewMapping3d, gpu::RenderPassRegistry,
};
use nara_window::{Window, WindowId, WindowResolution};

use crate::{Camera, Gpu3dPass};

use super::*;
use nara_ecs::{Entity, World};
use nara_render_core::RenderTarget;

#[test]
fn taa_required_components_preserve_explicit_camera_overrides() {
    use crate::{MotionBlurSettings, MotionVectors3d, TaaSettings};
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

fn view(camera: Entity, target: RenderTarget) -> ExtractedView {
    ExtractedView::from_camera(
        RenderViewId::try_acquire().unwrap(),
        camera,
        nara_render_core::RenderLayerMask::DEFAULT,
        target,
        ViewportRect::new(0, 0, 64, 64).unwrap(),
        ViewMapping3d::new(Mat4::IDENTITY).unwrap(),
        0,
        Some(Color::BLACK),
    )
}

fn temporal(target: RenderTarget, index: u32) -> ViewTemporalContext {
    ViewTemporalContext {
        prev_world_to_clip: Mat4::IDENTITY,
        prev_relative_world_to_clip: Mat4::IDENTITY,
        prev_origin: Vec3::ZERO,
        prev_forward: Vec3::NEG_Z,
        world_origin_offset: [0.0; 3],
        time_seconds: 0.0,
        delta_seconds: 0.0,
        frame_index: index,
        reset_geometry: index == 0,
        reset_lighting: index == 0,
        target,
        target_sequence: u64::from(index) + 1,
    }
}

fn window_packet(view: ExtractedView, source: RenderFrameSourceGeneration) -> RenderFramePacket {
    let mut views = ExtractedViews::default();
    views.push(view);
    let window = Window {
        id: view.target.window_id(None).unwrap(),
        resolution: WindowResolution::new(64, 64),
        ..Window::default()
    };
    let mut builder = RenderFrameBuilder::new(source, 0, &views);
    builder.add_window(&window, true);
    builder.build().unwrap().packets()[0].clone()
}

#[test]
fn second_disabled_frame_publishes_zero_during_recording() {
    let world = &mut World::new();
    let target = RenderTarget::Window(WindowId::PRIMARY);
    let view = view(world.spawn(Camera::pbr_3d()).id(), target);
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let packet = window_packet(view, source);
    let jitters = ViewJitters3d::default();

    jitters.record(
        &packet,
        &view,
        temporal(target, 0),
        Some(TemporalJitter3d::default()),
    );
    jitters.lock().finish(&packet, true);
    let active = jitters.get(view.id).unwrap();
    assert_ne!(active.current_ndc, Vec2::ZERO);

    assert!(jitters.needs_sample(view.id, false));
    jitters.record(&packet, &view, temporal(target, 1), None);
    jitters.lock().finish(&packet, true);
    let transition = jitters.get(view.id).unwrap();
    assert_eq!(transition.current_ndc, Vec2::ZERO);
    assert_eq!(transition.previous_ndc, active.current_ndc);

    assert!(jitters.needs_sample(view.id, false));
    jitters.record(&packet, &view, temporal(target, 2), None);
    assert_eq!(jitters.get(view.id), Some(ViewJitter3d::default()));
    jitters.lock().abort();
    assert_eq!(jitters.get(view.id), Some(transition));

    jitters.record(&packet, &view, temporal(target, 2), None);
    jitters.lock().finish(&packet, true);
    assert_eq!(jitters.get(view.id), None);
    assert!(!jitters.needs_sample(view.id, false));
}

#[test]
fn view_retirement_during_extraction_requires_a_commit() {
    let world = &mut World::new();
    let target = RenderTarget::Window(WindowId::PRIMARY);
    let view = view(world.spawn(Camera::pbr_3d()).id(), target);
    let packet = window_packet(view, RenderFrameSourceGeneration::try_acquire().unwrap());
    let mut history = ViewHistory::default();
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

#[test]
fn detaching_surfaces_and_removing_the_pass_clear_published_jitter() {
    let mut world = World::new();
    let camera = world.spawn(Camera::pbr_3d()).id();
    let window = view(camera, RenderTarget::Window(WindowId::PRIMARY));
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        window.viewport.extent(),
    )
    .unwrap();
    let image_view = view(camera, RenderTarget::Image(image.image()));
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut views = ExtractedViews::default();
    views.push(image_view);
    let mut builder = RenderFrameBuilder::new(source, 0, &views);
    builder.add_image(image);
    let images = builder.build().unwrap();
    let pass = Gpu3dPass::default();
    let jitters = pass.view_jitters().clone();
    for (packet, view) in [
        (&window_packet(window, source), &window),
        (&images.packets()[0], &image_view),
    ] {
        jitters.record(
            packet,
            view,
            temporal(view.target, 0),
            Some(TemporalJitter3d::default()),
        );
        jitters.lock().finish(packet, true);
    }
    let mut registry = RenderPassRegistry::default();
    registry
        .register_view_pass(nara_render_core::ViewPipelineId::RENDER_3D, pass)
        .unwrap();
    assert!(jitters.get(window.id).is_some());
    registry.on_surface_detached(&mut world);
    assert!(jitters.get(window.id).is_none());
    assert!(jitters.get(image_view.id).is_some());

    let removed = registry
        .remove_view_pass(nara_render_core::ViewPipelineId::RENDER_3D)
        .unwrap();
    registry
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            Gpu3dPass::default(),
        )
        .unwrap();
    assert!(jitters.get(image_view.id).is_none());
    drop(removed);
}
