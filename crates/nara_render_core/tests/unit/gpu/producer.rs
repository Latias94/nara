use super::*;

#[test]
fn delayed_failed_web_proof_preserves_verified_output_and_aborts_once() {
    #[derive(Default)]
    struct Probe {
        commits: u32,
        aborts: u32,
    }
    impl PersistentImageProducer for Probe {
        fn plan(&self, _: &ImagePlanContext<'_>) -> Result<ImageProducerPlan, WgpuRenderError> {
            unreachable!()
        }
        fn record(
            &mut self,
            _: &mut ImageProducerContext<'_>,
        ) -> Result<ImageProduction, WgpuRenderError> {
            unreachable!()
        }
        fn clear_caches(&mut self) {}
        fn commit(&mut self, _: &GpuSubmission) {
            self.commits += 1;
        }
        fn abort(&mut self) {
            self.aborts += 1;
        }
    }
    let hub = crate::gpu::GpuCallbackHub::new(GpuEpoch::next().unwrap());
    let owner = hub.owner().unwrap();
    let mut probe = Probe::default();
    let mut committed = None;
    for (candidate, ok, expected) in [('A', true, 'A'), ('B', false, 'A'), ('C', true, 'C')] {
        let ticket = owner.reserve_submission(vec![]).unwrap();
        let mut queued = Some(Queued {
            candidate,
            ticket: ticket.clone(),
            updated: true,
        });
        let previous = committed;
        settle(&mut queued, &mut committed, &mut probe);
        assert_eq!(committed, previous);
        owner.verify_for_test(ticket.ticket(), ok);
        owner.check_live().unwrap();
        settle(&mut queued, &mut committed, &mut probe);
        settle(&mut queued, &mut committed, &mut probe);
        assert_eq!(committed, Some(expected));
    }
    assert_eq!((probe.commits, probe.aborts), (2, 1));
}

#[cfg(all(test, not(target_family = "wasm")))]
#[test]
#[ignore = "requires a native Vulkan adapter"]
fn failed_proof_keeps_live_lease_for_reuse_and_not_ready() {
    use crate::{
        Extent2d, ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration, RenderImage2d,
    };
    use std::{cell::Cell, rc::Rc};
    struct Source(Rc<Cell<u32>>, Rc<Cell<u32>>);
    impl PersistentImageProducer for Source {
        fn plan(&self, _: &ImagePlanContext<'_>) -> Result<ImageProducerPlan, WgpuRenderError> {
            Ok(ImageProducerPlan { new_leases: 1 })
        }
        fn record(
            &mut self,
            ctx: &mut ImageProducerContext<'_>,
        ) -> Result<ImageProduction, WgpuRenderError> {
            match self.0.get() {
                0 => Ok(ImageProduction::Updated(WgpuImageOutput::new(
                    ctx.acquire_output(false)?,
                )?)),
                1 => Ok(ImageProduction::ReuseCommitted(
                    ctx.committed.unwrap().clone(),
                )),
                _ => Ok(ImageProduction::NotReady),
            }
        }
        fn clear_caches(&mut self) {}
        fn commit(&mut self, _: &GpuSubmission) {
            self.0.set(1);
        }
        fn abort(&mut self) {
            self.1.update(|n| n + 1);
        }
    }
    let gpu = crate::prepare_tests::gpu::shared_gpu(Some(wgpu::Backends::VULKAN));
    let mut renderer = crate::gpu::Renderer::new(gpu.clone());
    let world = World::new();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(4, 4).unwrap(),
    )
    .unwrap();
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_image(image);
    let frame = builder.build().unwrap();
    let mode = Rc::new(Cell::new(0));
    let aborts = Rc::new(Cell::new(0));
    renderer
        .passes_mut()
        .register_image_producer(image.image(), Source(mode.clone(), aborts.clone()))
        .unwrap();
    let first = renderer.render_frame(&world, &frame, &[]).unwrap();
    crate::prepare_tests::gpu::wait_for_submission(
        &gpu,
        &first.report.ticket,
        std::time::Duration::from_secs(5),
    );
    let old = first.images[0].1.clone();
    drop(first);
    let cache = crate::gpu::TextureCache::default();
    let lease = cache
        .acquire(
            &gpu,
            PooledTextureDescriptor::target(image.extent(), WgpuImageOutput::format_for(image)),
            &mut Default::default(),
        )
        .unwrap();
    let candidate = WgpuImageOutput::new(lease).unwrap();
    let packet = frame.packets()[0].clone();
    let ticket = gpu
        .callbacks()
        .owner()
        .unwrap()
        .reserve_submission(vec![])
        .unwrap();
    candidate.mark_produced(&ticket, packet.presentation_stamp());
    let entry = renderer
        .passes_mut()
        .producers
        .get_mut(&image.image())
        .unwrap();
    entry.await_verification((candidate.clone(), packet), &ticket, true);
    assert_eq!(
        renderer.render_frame(&world, &frame, &[]).unwrap().images[0].1,
        old
    );
    gpu.callbacks()
        .owner()
        .unwrap()
        .verify_for_test(ticket.ticket(), false);
    renderer.poll_gpu().unwrap();
    assert_eq!(aborts.get(), 1);
    assert!(matches!(
        candidate.texture_for_submission(&gpu),
        Err(WgpuRenderError::StaleSubmission)
    ));
    for kind in [1, 2] {
        mode.set(kind);
        let next = renderer.render_frame(&world, &frame, &[]).unwrap();
        assert_eq!(next.images[0].1, old);
        assert!(next.images[0].1.texture_for_submission(&gpu).is_ok());
    }
}
