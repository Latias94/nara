#![cfg(not(target_family = "wasm"))]

use nara_ecs::World;
use nara_render_core as render_core;
use nara_render_core::{
    Extent2d, ExtractedViews, ImageTargetState, RenderFrame, RenderFrameBuilder,
    RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket, RenderImageTargets,
    gpu::{
        GpuSubmission, ImagePlanContext, ImageProducerContext, ImageProducerPlan, ImageProduction,
        PersistentImageProducer, PooledTextureDescriptor, RenderInput, Renderer, TextureCache,
        TextureLease, WgpuImageOutput, WgpuNativeWorkStats, WgpuRenderError, wgpu,
    },
};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::{Arc, Weak},
    time::Duration,
};
#[allow(dead_code)]
#[path = "support/gpu.rs"]
mod gpu;

#[derive(Default)]
struct Probe {
    plans: std::cell::Cell<usize>,
    updates: usize,
    commits: usize,
    aborts: usize,
    clears: usize,
    lease: Weak<TextureLease>,
}
struct Source(Rc<RefCell<Probe>>, Option<Arc<TextureLease>>);
impl PersistentImageProducer for Source {
    fn plan(&self, ctx: &ImagePlanContext<'_>) -> Result<ImageProducerPlan, WgpuRenderError> {
        self.0.borrow().plans.update(|n| n + 1);
        Ok(ImageProducerPlan::outputs(ctx.image, 1))
    }
    fn record(
        &mut self,
        ctx: &mut ImageProducerContext<'_>,
    ) -> Result<ImageProduction, WgpuRenderError> {
        let slot = ctx.acquire_output(false)?;
        let output = ctx.writable_output(&slot)?;
        let mut probe = self.0.borrow_mut();
        probe.updates += 1;
        probe.lease = Arc::downgrade(&slot);
        self.1 = Some(slot);
        Ok(ImageProduction::Updated(output))
    }
    fn commit(&mut self, _: &GpuSubmission) {
        self.0.borrow_mut().commits += 1;
    }
    fn abort(&mut self) {
        self.0.borrow_mut().aborts += 1;
    }
    fn clear_caches(&mut self) {
        self.1 = None;
        self.0.borrow_mut().clears += 1;
    }
}
struct Fixture {
    renderer: Renderer,
    world: World,
    image: RenderImagePacket,
    probe: Rc<RefCell<Probe>>,
}
impl Fixture {
    fn new() -> Self {
        let gpu = gpu::shared_gpu(Some(wgpu::Backends::VULKAN));
        let info = gpu.adapter().get_info();
        eprintln!("{} {:?}", info.name, info.backend);
        assert_eq!(info.backend, wgpu::Backend::Vulkan);
        let mut renderer = Renderer::new(gpu);
        let mut world = World::new();
        let mut targets = RenderImageTargets::default();
        let image = RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(8, 8).unwrap(),
        )
        .unwrap();
        targets.insert(image);
        world.insert_resource(targets);
        let probe = Rc::new(RefCell::new(Probe::default()));
        renderer
            .passes_mut()
            .register_image_producer(image.image(), Source(probe.clone(), None))
            .unwrap();
        Self {
            renderer,
            world,
            image,
            probe,
        }
    }
    fn frame(&self) -> RenderFrame {
        let views = ExtractedViews::default();
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        builder.add_image_targets(self.world.resource::<RenderImageTargets>());
        builder.build().unwrap()
    }
    fn submit(&mut self) -> nara_app::profiling::RuntimeBudgetSnapshot {
        let output = self
            .renderer
            .render_frame(&self.world, &self.frame(), &[])
            .unwrap();
        gpu::wait_for_submission(
            self.renderer.context(),
            &output.report.ticket,
            Duration::from_secs(5),
        );
        self.renderer.poll_gpu().unwrap();
        let mut snapshot = Default::default();
        let status = self
            .renderer
            .populate_gpu_budget(&mut snapshot, &output.report);
        if output.report.resource_work().is_none() {
            assert_eq!(status, render_core::gpu::GpuTimingState::NotCompiled);
            assert_eq!(output.report.work.created_texture_calls, 0);
            assert_eq!(output.report.work.created_buffer_calls, 0);
        } else {
            assert_eq!(
                snapshot.gpu_created_textures,
                output.report.work.created_texture_calls
            );
        }
        if let Some((_, image)) = output.images.first() {
            assert_eq!(
                image.producer().unwrap().ticket(),
                output.report.ticket.ticket()
            );
        }
        snapshot
    }
}
#[test]
#[ignore = "requires a native Vulkan adapter"]
fn external_attachment_rejected_before_any_producer_work() {
    let mut f = Fixture::new();
    let input = RenderInput::capture(&f.world, f.frame().packets()[0].clone());
    let cache = TextureCache::default();
    let mut work = WgpuNativeWorkStats::default();
    let target = cache
        .acquire(
            f.renderer.context(),
            PooledTextureDescriptor::target(f.image.extent(), WgpuImageOutput::format_for(f.image)),
            &mut work,
        )
        .unwrap();
    assert!(matches!(
        f.renderer.render_to_view(&f.world, &input, target.target()),
        Err(WgpuRenderError::InvalidTarget(
            "persistent producer cannot render to an external attachment"
        ))
    ));
    {
        let state = f.probe.borrow();
        assert_eq!(
            (
                state.plans.get(),
                state.updates,
                state.commits,
                state.aborts,
                state.clears
            ),
            (0, 0, 0, 0, 0)
        );
    }
    f.submit();
    let state = f.probe.borrow();
    assert_eq!((state.updates, state.commits, state.aborts), (1, 1, 0));
}
#[test]
#[ignore = "requires a native Vulkan adapter"]
fn dormant_and_removed_targets_release_slots_and_reactivate() {
    let mut f = Fixture::new();
    let handle = f.image.image();
    for (i, state) in [ImageTargetState::Dormant, ImageTargetState::Removed]
        .into_iter()
        .enumerate()
    {
        assert_eq!(f.submit().gpu_active_textures, 1);
        let lease = f.probe.borrow().lease.clone();
        assert!(lease.upgrade().is_some());
        f.world
            .resource_mut::<RenderImageTargets>()
            .set_state(handle, state);
        assert_eq!(f.submit().gpu_active_textures, 0);
        assert!(lease.upgrade().is_none());
        assert_eq!(f.probe.borrow().clears, i + 1);
        f.world.resource_mut::<RenderImageTargets>().insert(f.image);
    }
    f.submit();
    assert_eq!(f.probe.borrow().commits, 3);
}
