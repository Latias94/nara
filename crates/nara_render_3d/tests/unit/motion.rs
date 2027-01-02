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

include!("../common/jitter_frame.rs");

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
