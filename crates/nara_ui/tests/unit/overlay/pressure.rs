use super::*;
use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
use nara_core::MemoryPressureLevel::{self, *};
use nara_render_core::{
    PostProcessMode, RenderFrameBuilder,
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

// Fret admits attachments in whole megapixels. Leave one unit of headroom above
// both outputs and history pairs, world depth, the producer lease, and decoded R8 backing.
const ACTIVE: u64 = 8_000_000 + 2 * 64 * 48 * (4 + 8) + 64 * 48 * 4 + 8 * 8 * 4 + 64;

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
        let depth = 4 * u64::from(desc.size.width) * u64::from(desc.size.height);
        let leases = outputs + depth + u64::from(cold) * 256;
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
    let hud = || {
        UiDocument::from_fretb(include_bytes!("../../fixtures/overlay_text.fretb"), "Hud").unwrap()
    };
    let ids =
        [handles[0], handles[1]].map(|image| ui.mount(hud(), UiSurfaceMode::Offscreen(image)));
    ui.install_overlays(renderer.passes_mut()).unwrap();
    renderer
        .passes_mut()
        .register_view_pass(
            nara_render_core::ViewPipelineId::RENDER_3D,
            super::depth_clear::DepthClear,
        )
        .unwrap();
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
    const ATLAS: u64 = 96 << 10;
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
    let mut camera = view(Mat4::IDENTITY);
    camera.target = RenderTarget::Image(handles[0]);
    let screen = UiSurfaceMode::ScreenOverlay {
        target: camera.target,
    };
    let placed = panel(Mat4::from_translation(Vec3::Z * 0.5));
    let mut extra = None;
    let mut nominal_bytes = 0;
    let mut critical_bytes = 0;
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
        let tick = frame % 16;
        match tick {
            1 => extra = Some(ui.mount(hud(), screen)),
            3 => assert!(ui.set_surface(extra.unwrap(), placed)),
            13 => assert!(ui.set_surface(extra.unwrap(), screen)),
            15 => {
                let id = extra.take().unwrap();
                ui.unmount(id).unwrap();
                assert!(ui.work(id).is_none());
            }
            _ => {}
        }
        camera.viewport = ViewportRect::new(0, 0, width, 48).unwrap();
        let mut views = ExtractedViews::default();
        views.push(camera);
        world.insert_resource(RenderMemoryPressure(pressure));
        let mut builder = RenderFrameBuilder::new(source, frame as u64 + 1, &views);
        for (i, handle) in handles.into_iter().enumerate() {
            let extent = if i == 2 {
                Extent2d::new(8, 8)
            } else {
                Extent2d::new(width, 48)
            }
            .unwrap();
            // The Noop adapter exercises view and overlay recording without an HDR composite.
            builder.add_image(
                RenderImagePacket::new(handle, extent)
                    .unwrap()
                    .with_post_process_mode(PostProcessMode::Disabled),
            );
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
        let cap = ATLAS / scale;
        if extra.is_none() {
            assert_eq!(shares, [cap / 2; 2]);
        }
        let mut total = 0;
        let mut rasterized = 0;
        for id in ids.into_iter().chain(extra) {
            let work = ui.work(id).unwrap();
            let share = ui.effective_glyph_atlas_budget(id).unwrap().max_bytes;
            assert!(work.atlas_bytes <= share, "frame {frame}, {id:?}: {work:?}");
            if pressure == Nominal {
                assert!(
                    work.glyphs > 0
                        && work.atlas_bytes > 0
                        && work.draw_calls >= 2
                        && !work.has_deferred_glyphs,
                    "frame {frame}, {id:?}: {work:?}"
                );
            }
            if extra == Some(id) && matches!(tick, 1 | 3 | 13) {
                assert!(
                    work.atlas_rasterizations > 0,
                    "frame {frame}, {id:?}: {work:?}"
                );
            }
            total += work.atlas_bytes;
            rasterized += work.atlas_rasterizations;
        }
        assert!(
            total <= cap,
            "frame {frame}: {total} atlas bytes exceed {cap}"
        );
        if tick == 3 {
            nominal_bytes = total;
        }
        if pressure == Critical {
            assert!(
                total < nominal_bytes,
                "frame {frame}: atlas bytes {total} did not fall below {nominal_bytes}"
            );
            critical_bytes = total;
        }
        if tick == 12 {
            assert!(
                total > critical_bytes && rasterized > 0,
                "frame {frame}: atlas did not repopulate from {critical_bytes} bytes (now {total})"
            );
        }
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
