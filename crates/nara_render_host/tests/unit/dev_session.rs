use super::*;
use nara_dev_runtime::DevRuntimeOutputDriver;

#[test]
fn submissions_do_not_change_generation_until_the_surface_or_device_changes() {
    let mut presentation = SupervisedPresentation::default();
    let output = presentation.output.clone();
    let world = World::new();
    let surface = Some((WindowId::PRIMARY, 7));
    assert_eq!(output.output_status(&world).renderer_generation, None);
    for index in [3, 4, 2] {
        presentation.observe_renderer(10, surface, Some(index));
        let status = output.output_status(&world);
        assert_eq!(status.presented_frame, None);
        assert_eq!(status.renderer_generation, Some(1));
        assert_eq!(status.submitted_frame, Some(if index == 3 { 3 } else { 4 }));
    }
    presentation.observe_renderer(10, None, None);
    presentation.observe_renderer(10, Some((WindowId::PRIMARY, 8)), None);
    assert_eq!(output.output_status(&world).renderer_generation, Some(2));
    presentation.observe_renderer(11, Some((WindowId::PRIMARY, 9)), Some(5));
    assert_eq!(output.output_status(&world).renderer_generation, Some(3));
}

#[test]
fn camera_view_returns_the_matching_extracted_identity_even_with_multiple_cameras() {
    use nara_render_core::{ExtractedView, RenderViewId, ViewLoadOp, ViewMapping2d, ViewportRect};
    let mut world = World::new();
    let mut views = ExtractedViews::default();
    let viewport = ViewportRect::new(1, 2, 256, 128).unwrap();
    let cameras = [world.spawn_empty().id(), world.spawn_empty().id()];
    let ids = [
        RenderViewId::try_acquire().unwrap(),
        RenderViewId::try_acquire().unwrap(),
    ];
    for (camera_entity, id) in cameras.into_iter().zip(ids) {
        views.push(ExtractedView {
            view_layers: Default::default(),
            id,
            camera_entity,
            target: RenderTarget::PrimaryWindow,
            viewport,
            mapping: ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2., viewport)
                .unwrap()
                .into(),
            order: 0,
            load: ViewLoadOp::Load,
        });
    }
    world.insert_resource(views);
    let view = DesktopOutput::default()
        .camera_view(&world, cameras[1])
        .unwrap();
    assert_eq!(view.id.downcast_ref::<RenderViewId>(), Some(&ids[1]));
    assert_eq!(view.viewport, viewport);
}
