use super::*;
use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
use nara_core::MemoryPressureLevel::{self, *};
use nara_render_core::{
    RenderFrameBuilder,
    gpu::{
        GpuSubmission, ImagePlanContext, ImageProducerContext, ImageProducerPlan, ImageProduction,
        PersistentImageProducer, PooledTextureDescriptor, RenderMemoryBudget, RenderMemoryPressure,
        Renderer, WgpuImageOutput,
    },
    graph::PassId,
};
use std::cell::Cell;
use std::rc::Rc;

fn device() -> GpuContext {
    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    desc.backend_options.noop.features = Some(wgpu::Features::empty());
    GpuContext::request(wgpu::Instance::new(desc), None).unwrap()
}

struct Producer(Rc<Cell<usize>>);
impl PersistentImageProducer for Producer {
    fn plan(&self, ctx: &ImagePlanContext<'_>) -> Result<ImageProducerPlan, WgpuRenderError> {
        Ok(ImageProducerPlan::outputs(
            ctx.image,
            usize::from(ctx.committed.is_none()),
        ))
    }
    fn record(
        &mut self,
        ctx: &mut ImageProducerContext<'_>,
    ) -> Result<ImageProduction, WgpuRenderError> {
        if let Some(old) = ctx.committed {
            return Ok(ImageProduction::ReuseCommitted(old.clone()));
        }
        self.0.set(self.0.get() + 1);
        Ok(ImageProduction::Updated(WgpuImageOutput::new(
            ctx.acquire_output(false)?,
        )?))
    }
    fn commit(&mut self, _: &GpuSubmission) {}
    fn abort(&mut self) {}
    fn clear_caches(&mut self) {}
}

// Peak at a cold epoch: two 64x48 outputs with two history halves each,
// a single 8x8 producer lease, and the decoded 8x8 R8 image.
const ACTIVE: u64 = 2 * 64 * 48 * (4 + 8) + 8 * 8 * 4 + 64;

struct History {
    view: RenderViewId,
    image: ImageAsset,
    pressure: MemoryPressureLevel,
    writes: Rc<Cell<usize>>,
}
impl RenderPass for History {
    fn prepare(&mut self, world: &World, _: &RenderFramePacket) {
        self.pressure = world.resource::<RenderMemoryPressure>().0;
    }
    fn execute(&mut self, ctx: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let before = ctx.remaining_attachment_bytes().unwrap();
        let frame = self.writes.get() / 2;
        let first = self.writes.get().is_multiple_of(2);
        let cold = frame.is_multiple_of(64);
        let new_image = cold || frame % 16 == 12;
        if self.pressure == Nominal {
            let a = ctx.sampled_image(&self.image)?;
            let remaining = ctx.remaining_attachment_bytes();
            assert_eq!(a, ctx.sampled_image(&self.image)?);
            assert_eq!(remaining, ctx.remaining_attachment_bytes());
        }
        let desc =
            PooledTextureDescriptor::target(ctx.target.extent, wgpu::TextureFormat::Rgba8Unorm);
        let pair = ctx.acquire_persistent_texture(self.view, "pressure.history", desc, false)?;
        let view = pair.current.clone();
        let valid = pair.history_valid;
        let after = ctx.remaining_attachment_bytes().unwrap();
        let pair_bytes = 8 * u64::from(desc.size.width) * u64::from(desc.size.height);
        let added = if valid { 0 } else { pair_bytes };
        let resized = matches!(frame % 16, 4 | 8 | 12);
        assert_eq!(valid, !resized && !cold);
        assert_eq!(before - after, added + u64::from(first && new_image) * 64);
        // Both outputs are planned up front. Late histories and decoded backing
        // must be charged exactly once, including the first frame after recovery.
        let outputs = 2 * 4 * u64::from(desc.size.width) * u64::from(desc.size.height);
        let leases = outputs + u64::from(cold) * 256;
        let histories = if first { added } else { 2 * added };
        assert_eq!(
            ACTIVE - after,
            leases + histories + u64::from(new_image) * 64
        );
        drop(ctx.encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &view,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        }));
        self.writes.set(self.writes.get() + 1);
        Ok(())
    }
}

#[test]
fn multi_surface_pressure_cycles_recover_the_same_working_set() {
    let mut renderer = Renderer::new(device());
    let mut world = World::new();
    let mut ui = Ui::default();
    let handles = [(); 3].map(|_| RenderImage2d::allocate_handle().unwrap());
    let ids = [handles[0], handles[1]].map(|image| {
        ui.mount(
            UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud")
                .unwrap(),
            UiSurfaceMode::Offscreen(image),
        )
    });
    ui.install_overlays(renderer.passes_mut()).unwrap();
    let writes = Rc::new(Cell::new(0));
    let leases = Rc::new(Cell::new(0));
    renderer
        .passes_mut()
        .register_image_producer(handles[2], Producer(leases.clone()))
        .unwrap();
    renderer
        .passes_mut()
        .register_overlay(
            PassId("pressure.history"),
            History {
                view: RenderViewId::try_acquire().unwrap(),
                image: ImageAsset::new(
                    ImageExtent::new(8, 8),
                    ImageFormat::Bc4,
                    ImageColorSpace::Linear,
                    vec![0; 32],
                )
                .unwrap(),
                pressure: Nominal,
                writes: writes.clone(),
            },
        )
        .unwrap();
    const ATLAS: u64 = 8 << 20;
    const IDLE: u64 = 128 << 10;
    let budget = RenderMemoryBudget {
        max_total_ui_atlas_bytes: Some(ATLAS),
        idle_texture_budget_bytes: IDLE,
        max_active_texture_bytes: Some(ACTIVE),
        sampled_image_budget_bytes: Some(64),
        staging_bytes_per_frame: Some(2048),
        max_history_pairs: Some(4),
        ..RenderMemoryBudget::desktop()
    };
    world.insert_resource(budget);
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let views = ExtractedViews::default();
    for frame in 0..256 {
        if frame > 0 && frame % 64 == 0 {
            let old = renderer.context().epoch();
            renderer.replace_lost_device(device());
            assert_ne!(renderer.context().epoch(), old);
            assert_eq!(renderer.mip_residency_stats().active_bytes, 0);
            assert_eq!(renderer.estimated_idle_texture_bytes(), 0);
        }
        let phase = (frame / 4) % 4;
        let (pressure, scale, width, idle) = [
            (Nominal, 1, 64, IDLE),
            (Elevated, 2, 48, IDLE / 4),
            (Critical, 4, 32, 0),
            (Nominal, 1, 64, IDLE),
        ][phase];
        world.insert_resource(RenderMemoryPressure(pressure));
        let mut builder = RenderFrameBuilder::new(source, frame as u64 + 1, &views);
        for (i, handle) in handles.into_iter().enumerate() {
            let extent = if i == 2 {
                Extent2d::new(8, 8)
            } else {
                Extent2d::new(width, 48)
            }
            .unwrap();
            builder.add_image(RenderImagePacket::new(handle, extent).unwrap());
        }
        let output = renderer
            .render_frame(&world, &builder.build().unwrap(), &[])
            .unwrap();
        assert_eq!(output.images.len(), 3);
        drop(output);
        renderer
            .context()
            .device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        renderer.poll_gpu().unwrap();
        assert_eq!(writes.get(), 2 * (frame + 1));
        assert_eq!(leases.get(), 1 + frame / 64);
        assert_eq!(renderer.effective_memory_pressure(), pressure);
        assert!(renderer.estimated_idle_texture_bytes() <= idle);
        let shares = ids.map(|id| ui.effective_glyph_atlas_budget(id).unwrap().max_bytes);
        assert_eq!(shares, [ATLAS / scale / 2; 2]);
        let stats = renderer.mip_residency_stats();
        assert_eq!(
            stats.pending_upload_bytes + stats.pending_migration_bytes + stats.unretired_bytes,
            0
        );
        assert!(stats.active_bytes <= 64);
        if pressure == Nominal {
            assert_eq!((stats.active_bytes, stats.resident_images), (64, 1));
        }
        if pressure == Critical {
            assert_eq!((stats.active_bytes, stats.resident_images), (0, 0));
        }
    }
    renderer.check_errors().unwrap();
}
