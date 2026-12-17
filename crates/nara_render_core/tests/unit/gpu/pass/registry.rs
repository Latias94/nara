use crate::gpu::ViewGraph;

use super::*;

struct DummyViewPass(&'static str);

impl RenderViewPass for DummyViewPass {
    fn plan(
        &self,
        _graph: &mut ViewGraph<'_>,
        _view: &ExtractedView,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }

    fn record(
        &mut self,
        _context: &mut RenderPassContext<'_>,
        _view: &ExtractedView,
        _step: crate::gpu::ViewStepId,
        _pass: crate::gpu::ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        Ok(())
    }
}

#[test]
fn pending_window_submissions_are_bounded_and_consumed_by_exact_stamp() {
    use std::num::NonZeroU64;

    use nara_window::{Window, WindowResolution};

    use crate::{ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration};

    let mut registry = RenderPassRegistry::default();
    let mut world = World::new();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let views = ExtractedViews::default();
    let window = WindowId::new(1);
    let other = WindowId::new(2);
    let packet = |id, submission| {
        let mut window = Window::new("pending presentation", WindowResolution::new(64, 64));
        window.id = id;
        let mut builder = RenderFrameBuilder::new(source, 7, &views);
        builder.add_window(&window, true);
        let mut packet = builder.build().unwrap().packets()[0].clone();
        packet.set_submission(
            NonZeroU64::new(submission).unwrap(),
            crate::frame::PresentationEpoch::new(std::sync::Weak::new()),
        );
        packet
    };
    let other_packet = packet(other, 1);
    registry.on_submitted(&world, &other_packet, None);
    for index in 1..=MAX_PENDING_WINDOW_SUBMISSIONS as u64 + 1 {
        registry.on_submitted(&world, &packet(window, index), None);
    }
    let pending = &registry.windows[&window];
    assert_eq!(pending.len(), MAX_PENDING_WINDOW_SUBMISSIONS);
    assert_eq!(
        pending.front().map(|entry| entry.stamp),
        Some(packet(window, 2).presentation_stamp())
    );
    registry
        .on_presented(&mut world, &packet(window, 1))
        .unwrap();
    assert_eq!(
        registry.windows[&window].len(),
        MAX_PENDING_WINDOW_SUBMISSIONS
    );
    registry
        .on_presented(&mut world, &packet(window, 2))
        .unwrap();
    registry.discard_window_submission(window, packet(window, 3).presentation_stamp());
    registry
        .on_presented(&mut world, &packet(window, 3))
        .unwrap();
    assert_eq!(
        registry.windows[&window].front().map(|entry| entry.stamp),
        Some(packet(window, 4).presentation_stamp())
    );
    registry.on_surface_invalidated(&mut world, window);
    assert!(!registry.windows.contains_key(&window));
    assert_eq!(
        registry.windows[&other].front().map(|entry| entry.stamp),
        Some(other_packet.presentation_stamp())
    );
    registry.on_presented(&mut world, &other_packet).unwrap();
    assert!(registry.windows.is_empty());
}

#[test]
fn remove_view_pass_replaces_dimension_owner() {
    let mut registry = RenderPassRegistry::default();
    assert!(
        registry
            .remove_view_pass(crate::ViewPipelineId::RENDER_3D)
            .is_none()
    );

    registry
        .register_view_pass(crate::ViewPipelineId::RENDER_3D, DummyViewPass("stock"))
        .unwrap();
    assert!(
        registry
            .register_view_pass(crate::ViewPipelineId::RENDER_3D, DummyViewPass("duplicate"))
            .is_err()
    );

    let removed = registry.remove_view_pass(crate::ViewPipelineId::RENDER_3D);
    assert!(removed.is_some());
    assert!(
        registry
            .view_pass_mut::<DummyViewPass>(crate::ViewPipelineId::RENDER_3D)
            .is_none()
    );

    registry
        .register_view_pass(crate::ViewPipelineId::RENDER_3D, DummyViewPass("custom"))
        .unwrap();
    assert_eq!(
        registry
            .view_pass_mut::<DummyViewPass>(crate::ViewPipelineId::RENDER_3D)
            .map(|pass| pass.0),
        Some("custom")
    );
}
