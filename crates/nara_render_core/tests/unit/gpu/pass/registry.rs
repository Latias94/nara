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

#[test]
fn external_image_history_retires_oldest_outputs_once() {
    use crate::{
        Extent2d, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration,
        RenderImagePacket,
    };
    let world = World::new();
    let mut registry = RenderPassRegistry::default();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let views = ExtractedViews::default();
    let extent = Extent2d::new(8, 8).unwrap();
    let capacity = RenderPassRegistry::MAX_RETAINED_IMAGE_OUTPUTS;
    let mut handles = Vec::new();
    for index in 0..capacity + 3 {
        let handle = RenderImage2d::allocate_handle().unwrap();
        handles.push(handle);
        let mut builder = RenderFrameBuilder::new(source, index as u64, &views);
        builder.add_image(RenderImagePacket::new(handle, extent).unwrap());
        registry.on_submitted(&world, &builder.build().unwrap().packets()[0], None);
    }
    let mut retired = Vec::new();
    for _ in 0..2 {
        registry.prune_image_presentations(&world, |image| retired.push(image));
    }
    assert_eq!(retired, handles[..3]);
    assert!(
        registry
            .image_outputs
            .iter()
            .map(|p| p.image)
            .eq(handles[3..].iter().copied())
    );
}

#[test]
fn overlay_coverage_pipeline_is_keyed_by_scene_format_and_epoch() {
    use wgpu::TextureFormat;

    let noop_gpu = || {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::NOOP;
        desc.backend_options.noop.enable = true;
        GpuContext::request(wgpu::Instance::new(desc), None).unwrap()
    };
    let gpu1 = noop_gpu();
    let gpu2 = noop_gpu();
    let device = gpu1.device();
    let mut registry = RenderPassRegistry::default();
    let epoch1 = gpu1.epoch();
    let epoch2 = gpu2.epoch();
    assert_ne!(epoch1, epoch2);

    for format in [
        TextureFormat::Rgba8Unorm,
        TextureFormat::Bgra8Unorm,
        TextureFormat::Rgba16Float,
    ] {
        let targets = execution::coverage_color_targets(format);
        assert_eq!(targets[0].as_ref().map(|t| t.format), Some(format));
        assert_eq!(
            targets[1].as_ref().map(|t| t.format),
            Some(crate::gpu::REACTIVE_MASK_FORMAT)
        );
    }

    let mut created = 0usize;
    let p_rgba8 = OverlayMaskCache::get_or_insert_with(
        &mut registry.overlay_mask,
        epoch1,
        TextureFormat::Rgba8Unorm,
        || {
            created += 1;
            execution::coverage_pipeline(device, TextureFormat::Rgba8Unorm, None)
        },
    )
    .0
    .clone();
    let p_bgra8 = OverlayMaskCache::get_or_insert_with(
        &mut registry.overlay_mask,
        epoch1,
        TextureFormat::Bgra8Unorm,
        || {
            created += 1;
            execution::coverage_pipeline(device, TextureFormat::Bgra8Unorm, None)
        },
    )
    .0
    .clone();
    let p_rgba8_cached = OverlayMaskCache::get_or_insert_with(
        &mut registry.overlay_mask,
        epoch1,
        TextureFormat::Rgba8Unorm,
        || {
            created += 1;
            execution::coverage_pipeline(device, TextureFormat::Rgba8Unorm, None)
        },
    )
    .0
    .clone();
    assert_eq!(created, 2);
    assert_eq!(p_rgba8, p_rgba8_cached);
    assert_ne!(p_rgba8, p_bgra8);
    assert_eq!(registry.overlay_mask.as_ref().unwrap().entries.len(), 2);

    // Epoch change invalidates cached format pipelines.
    let p_rgba8_new_epoch = OverlayMaskCache::get_or_insert_with(
        &mut registry.overlay_mask,
        epoch2,
        TextureFormat::Rgba8Unorm,
        || {
            created += 1;
            execution::coverage_pipeline(device, TextureFormat::Rgba8Unorm, None)
        },
    )
    .0
    .clone();
    assert_eq!(created, 3);
    assert_ne!(p_rgba8, p_rgba8_new_epoch);
    assert_eq!(registry.overlay_mask.as_ref().unwrap().entries.len(), 1);

    registry.clear_caches(epoch2);
    assert!(registry.overlay_mask.is_none());
}
