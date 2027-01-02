use super::*;
use crate::gpu::{
    ImagePlanContext, ImageProducerContext, ImageProducerPlan, ImageProduction,
    PersistentImageProducer,
};
use crate::{ExtractedViews, RenderFrameBuilder, RenderFrameSourceGeneration};

pub(super) fn renderer() -> Renderer {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::NOOP;
    descriptor.backend_options.noop = wgpu::NoopBackendOptions::enabled();
    descriptor.backend_options.noop.features = Some(wgpu::Features::empty());
    Renderer::new(GpuContext::request(wgpu::Instance::new(descriptor), None).unwrap())
}

#[test]
fn pressure_sources_trim_and_recover_without_overwriting_game_policy() {
    use nara_core::MemoryPressureLevel::*;
    use nara_window::{
        LifecycleEvent, LifecycleStateMachine, MemoryPressureLevel as Platform,
        PlatformServiceState,
    };
    let mut world = World::new();
    let mut renderer = renderer();
    let slot = PooledTextureDescriptor::target(
        Extent2d::new(8, 8).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let populate = |r: &Renderer| {
        drop(
            (0..4)
                .map(|_| {
                    r.resources
                        .textures
                        .acquire(r.context(), slot, &mut Default::default())
                        .unwrap()
                })
                .collect::<Vec<_>>(),
        )
    };
    populate(&renderer);
    assert_eq!(renderer.estimated_idle_texture_bytes(), 1024);
    world.insert_resource(PlatformServiceState {
        memory_pressure: Platform::Warning,
        ..Default::default()
    });
    renderer.sync_memory_pressure(&world, false);
    assert_eq!(renderer.estimated_idle_texture_bytes(), 512);
    world.insert_resource(RenderMemoryPressure(Elevated));
    world.insert_resource(LifecycleStateMachine::default());
    let record = |world: &World, event| {
        world
            .resource::<LifecycleStateMachine>()
            .record(event)
            .unwrap();
    };
    record(&world, LifecycleEvent::ApplicationResumed);
    record(
        &world,
        LifecycleEvent::MemoryPressure {
            level: Platform::Critical,
        },
    );
    renderer.sync_memory_pressure(&world, false);
    populate(&renderer);
    assert_eq!(renderer.estimated_idle_texture_bytes(), 0);
    record(
        &world,
        LifecycleEvent::MemoryPressure {
            level: Platform::Normal,
        },
    );
    renderer.update_memory_pressure(&world);
    assert_eq!(renderer.effective_memory_pressure(), Elevated);
    assert_eq!(world.resource::<RenderMemoryPressure>().0, Elevated);
    world.remove_resource::<RenderMemoryPressure>();
    for (event, expected) in [
        (LifecycleEvent::ApplicationSuspended, 0),
        (LifecycleEvent::ApplicationResumed, 1024),
    ] {
        record(&world, event);
        renderer.sync_memory_pressure(&world, false);
        populate(&renderer);
        assert_eq!(renderer.estimated_idle_texture_bytes(), expected);
    }
}

#[test]
fn trim_peaks_are_once_per_renderer_and_service_writes_can_recover() {
    use nara_core::MemoryPressureLevel::*;
    use nara_window::{
        LifecycleEvent, LifecycleStateMachine, MemoryPressureLevel as Platform,
        PlatformServiceState,
    };
    let mut world = World::new();
    world.insert_resource(LifecycleStateMachine::default());
    world.insert_resource(PlatformServiceState::default());
    let mut first = renderer();
    let mut second = renderer();
    let slot = PooledTextureDescriptor::target(
        Extent2d::new(8, 8).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let warm = |r: &Renderer| {
        drop(
            r.resources
                .textures
                .acquire(r.context(), slot, &mut Default::default())
                .unwrap(),
        )
    };
    for r in [&mut first, &mut second] {
        r.update_memory_pressure(&world);
        warm(r);
        assert_eq!(r.estimated_idle_texture_bytes(), 256);
    }
    let record = |world: &World, level| {
        world
            .resource::<LifecycleStateMachine>()
            .record(LifecycleEvent::MemoryPressure { level })
            .unwrap()
    };
    record(&world, Platform::Critical);
    record(&world, Platform::Normal);
    for r in [&mut first, &mut second] {
        r.update_memory_pressure(&world);
        assert_eq!(r.estimated_idle_texture_bytes(), 0);
        assert_eq!(r.effective_memory_pressure(), Nominal);
        warm(r);
        r.update_memory_pressure(&world);
        assert_eq!(r.estimated_idle_texture_bytes(), 256);
    }
    world.resource_mut::<PlatformServiceState>().memory_pressure = Platform::Warning;
    first.update_memory_pressure(&world);
    assert_eq!(first.effective_memory_pressure(), Elevated);
    record(&world, Platform::Critical);
    first.update_memory_pressure(&world);
    assert_eq!(first.effective_memory_pressure(), Critical);
    world.resource_mut::<PlatformServiceState>().memory_pressure = Platform::Normal;
    first.update_memory_pressure(&world);
    assert_eq!(first.effective_memory_pressure(), Nominal);
    first.set_idle_texture_budget_bytes(0);
    first.set_memory_pressure(Elevated);
    first.replace_lost_device(second.context().clone());
    first.sync_memory_pressure(&world, false);
    assert_eq!(first.effective_memory_pressure(), Elevated);
    warm(&first);
    assert_eq!(first.estimated_idle_texture_bytes(), 0);
}

#[test]
fn replaced_registration_rejects_capture_and_async_dependents() {
    let mut renderer = renderer();
    let mut world = World::new();
    let mut targets = crate::RenderImageTargets::default();
    let make = || {
        RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(8, 8).unwrap(),
        )
        .unwrap()
    };
    let (a, b) = (make(), make());
    targets.insert(a);
    targets.insert(b);
    targets.add_dependency(RenderTargetDependency {
        producer: a.image(),
        consumer: RenderTarget::Image(b.image()),
    });
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_image_targets(&targets);
    let frame = builder.build().unwrap();
    world.insert_resource(targets);
    world.insert_resource(nara_render_settings::RenderThreadingConfig {
        mode: RenderThreadingMode::Pipelined,
    });
    let job = renderer
        .extract_pipelined_frame(&world, &frame, &[])
        .unwrap();
    let mut output = renderer.execute_extracted_frame(job).unwrap();
    world
        .resource_mut::<crate::RenderImageTargets>()
        .remove(a.image());
    world.resource_mut::<crate::RenderImageTargets>().insert(a);
    renderer
        .finish_pipelined_output(&mut world, &mut output)
        .unwrap();
    for image in [a, b] {
        let target = RenderFrameTarget::Image(image);
        assert!(output.report.includes_target(target));
        assert!(!output.report.published(target));
        assert!(
            output
                .report
                .needs_fresh_extraction
                .contains(&target.logical_id())
        );
    }
    assert!(
        matches!(renderer.render_frame(&world,&frame,&[]),Err(WgpuRenderError::IncompleteImage(id)) if id==a.image())
    );
}

pub(super) fn image() -> RenderImagePacket {
    RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(8, 8).unwrap(),
    )
    .unwrap()
}
fn pipeline_world() -> World {
    let mut world = World::new();
    world.insert_resource(nara_render_settings::RenderThreadingConfig {
        mode: RenderThreadingMode::Pipelined,
    });
    world
}
#[test]
fn completion_is_bound_to_owner_world_epoch_passes_and_outputs() {
    let mut world = pipeline_world();
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_image(image());
    builder.add_image(image());
    let frame = builder.build().unwrap();
    for case in 0..6 {
        let mut owner = renderer();
        let job = owner.extract_pipelined_frame(&world, &frame, &[]).unwrap();
        let mut out = owner.execute_extracted_frame(job).unwrap();
        match case {
            0 => {
                let mut foreign = Renderer::new(owner.context().clone());
                assert!(matches!(
                    foreign.finish_pipelined_output(&mut world, &mut out),
                    Err(WgpuRenderError::StaleSubmission)
                ));
            }
            1 => assert!(matches!(
                owner.finish_pipelined_output(&mut World::new(), &mut out),
                Err(WgpuRenderError::StaleSubmission)
            )),
            2 => owner.replace_lost_device(renderer().context().clone()),
            3 => {
                owner.passes_mut();
            }
            4 => {
                // Output and report share the same two leases. Rejection must
                // retire the report bindings even after the caller drops its copies.
                out.images.clear();
                assert_eq!(owner.resources.textures.active_limits().0, 2);
            }
            _ => out.images.reverse(),
        }
        assert!(matches!(
            owner.finish_pipelined_output(&mut world, &mut out),
            Err(WgpuRenderError::StaleSubmission)
        ));
        assert!(owner.unpublished.is_none());
        if case == 4 {
            owner.poll_gpu().unwrap();
            assert_eq!(owner.resources.textures.active_limits().0, 0);
            #[cfg(feature = "gpu-resource-stats")]
            assert_eq!(owner.resources.textures.tracked_bytes().0, 0);
        }
        for packet in frame.packets() {
            assert!(out.report.recorded_packet(packet.target()).is_some());
            assert!(out.report.presented_packet(packet.target()).is_none());
            assert!(out.report.presentation_stamp(packet.target()).is_none());
        }
    }
}
#[test]
fn removing_registry_rejects_sync_and_worker_captures_even_with_live_clones() {
    let mut world = pipeline_world();
    let mut owner = renderer();
    let a = image();
    let backing = image();
    let window = nara_window::Window::new("backed", nara_window::WindowResolution::new(8, 8));
    let mut registry = crate::RenderImageTargets::default();
    registry.insert(a);
    registry.add_dependency(RenderTargetDependency {
        producer: a.image(),
        consumer: RenderTarget::Window(window.id),
    });
    world.insert_resource(registry);
    let snapshot = world.resource::<crate::RenderImageTargets>().clone();
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_image_targets(&snapshot);
    builder.add_window(&window, true);
    let frame = builder
        .build()
        .unwrap()
        .with_window_backing(window.id, backing)
        .unwrap();
    let job = owner.extract_pipelined_frame(&world, &frame, &[]).unwrap();
    let mut output = owner.execute_extracted_frame(job).unwrap();
    assert!(
        owner
            .resources
            .has_target_commit(RenderTarget::Window(window.id))
    );
    let old = world
        .remove_resource::<crate::RenderImageTargets>()
        .unwrap();
    owner
        .finish_pipelined_output(&mut world, &mut output)
        .unwrap();
    for packet in frame.packets() {
        assert!(
            output
                .report
                .needs_fresh_extraction
                .contains(&packet.target().logical_id())
        );
        assert!(!output.report.awaiting_presentation(packet.target()));
        assert!(output.report.presentation_stamp(packet.target()).is_none());
    }
    assert!(matches!(
        owner.render_frame(&world, &frame, &[]),
        Err(WgpuRenderError::IncompleteImage(_))
    ));
    assert!(
        !owner
            .resources
            .has_target_commit(RenderTarget::Window(window.id))
    );
    assert_eq!(snapshot.get(a.image()), old.get(a.image()));
    assert!(!snapshot.registration(a).unwrap().is_live());
    world.insert_resource(old);
    assert!(
        world
            .resource::<crate::RenderImageTargets>()
            .registration(a)
            .unwrap()
            .is_live()
    );
    assert!(matches!(
        owner.render_frame(&world, &frame, &[]),
        Err(WgpuRenderError::IncompleteImage(_))
    ));
}
#[test]
fn expired_image_batch_retires_each_target_in_one_sweep() {
    let mut world = World::new();
    let mut owner = renderer();
    let mut registry = crate::RenderImageTargets::default();
    for _ in 0..32 {
        registry.insert(image());
    }
    world.insert_resource(registry);
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_image_targets(world.resource());
    let frame = builder.build().unwrap();
    let output = owner.render_frame(&world, &frame, &[]).unwrap();
    assert_eq!(output.images.len(), 32);
    world.remove_resource::<crate::RenderImageTargets>();
    let before = owner.resources.history_visits.get();
    owner.prune_image_presentations(&world);
    assert_eq!(owner.resources.history_visits.get() - before, 32);
    for packet in frame.packets() {
        assert!(!owner.resources.has_target_commit(packet.temporal_target()));
    }
}
#[test]
fn producer_cannot_reuse_manual_or_replaced_registration() {
    struct Source;
    impl PersistentImageProducer for Source {
        fn plan(&self, ctx: &ImagePlanContext<'_>) -> Result<ImageProducerPlan, WgpuRenderError> {
            Ok(ImageProducerPlan::outputs(ctx.image, 1))
        }
        fn record(
            &mut self,
            ctx: &mut ImageProducerContext<'_>,
        ) -> Result<ImageProduction, WgpuRenderError> {
            if let Some(old) = ctx.committed {
                return Ok(ImageProduction::ReuseCommitted(old.clone()));
            }
            Ok(ImageProduction::Updated(WgpuImageOutput::new(
                ctx.acquire_output(false)?,
            )?))
        }
        fn abort(&mut self) {}
        fn commit(&mut self, _: &GpuSubmission) {}
        fn clear_caches(&mut self) {}
    }
    let mut world = World::new();
    let mut owner = renderer();
    let a = image();
    owner
        .passes_mut()
        .register_image_producer(a.image(), Source)
        .unwrap();
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_image(a);
    let frame = builder.build().unwrap();
    let mut previous = owner.render_frame(&world, &frame, &[]).unwrap();
    for _ in 0..2 {
        let mut registry = crate::RenderImageTargets::default();
        registry.insert(a);
        world.insert_resource(registry);
        let current = owner.render_frame(&world, &frame, &[]).unwrap();
        assert_ne!(
            current.images[0].1.allocation_id(),
            previous.images[0].1.allocation_id()
        );
        assert!(current.report.published(RenderFrameTarget::Image(a)));
        previous = current;
    }
}
#[test]
fn queue_writes_survive_target_rollback_sibling_success_and_error_flush() {
    use crate::gpu::{
        DirtyRangePolicy, GpuByteBudget, RenderPass, RenderPassContext, ResidentBuffer,
    };
    struct WriteThenFail(Arc<GpuByteBudget>, bool, usize);
    impl RenderPass for WriteThenFail {
        fn execute(&mut self, ctx: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            self.2 += 1;
            if self.2 > 1 {
                assert_eq!(self.0.used(), 16);
                return Ok(());
            }
            let epoch = ctx.epoch;
            let mut uploads = ctx.uploads();
            let mut buffer = ResidentBuffer::new(
                "particle dispatch",
                wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::INDIRECT,
            )?
            .with_growth(crate::gpu::BufferGrowth::Exact);
            buffer.upload_metered(
                &mut uploads,
                &[0u32; 3],
                &mut DirtyRangePolicy::default(),
                Some(&self.0),
                |_| unreachable!(),
            )?;
            let size = wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            };
            let texture = uploads.create_texture(
                &wgpu::TextureDescriptor {
                    label: None,
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    usage: wgpu::TextureUsages::COPY_DST,
                    view_formats: &[],
                    texture_binding_view_dimension: None,
                },
                Some(&self.0),
            )?;
            uploads.retain_charge(&texture);
            uploads.write_texture(
                texture.get(epoch)?.as_image_copy(),
                &[0; 4],
                Default::default(),
                size,
            );
            if self.1 {
                Err(WgpuRenderError::InvalidTarget("record failure"))
            } else {
                Err(WgpuRenderError::TargetsBusy)
            }
        }
    }
    for (hard, sibling) in [(false, false), (false, true), (true, false)] {
        let mut owner = renderer();
        let budget = Arc::new(GpuByteBudget::new(16));
        owner
            .passes_mut()
            .register_overlay(
                crate::graph::PassId("budget"),
                WriteThenFail(budget.clone(), hard, 0),
            )
            .unwrap();
        let views = ExtractedViews::default();
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        builder.add_image(image());
        if sibling {
            builder.add_image(image());
        }
        let frame = builder.build().unwrap();
        let result = owner.render_frame(&World::new(), &frame, &[]);
        if hard {
            assert!(matches!(
                result,
                Err(WgpuRenderError::InvalidTarget("record failure"))
            ));
        } else {
            assert_eq!(result.unwrap().report.targets.len(), usize::from(sibling));
        }
        assert_eq!(budget.used(), 16);
        owner
            .context()
            .device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        owner.poll_gpu().unwrap();
        assert_eq!(budget.used(), 0);
    }
}
#[test]
fn decoded_uploads_share_graph_and_late_history_admission() {
    use crate::gpu::{RenderPass, RenderPassContext};
    use nara_asset::image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat};
    struct Sample(ImageAsset, crate::RenderViewId);
    impl RenderPass for Sample {
        fn execute(&mut self, ctx: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let desc =
                PooledTextureDescriptor::target(ctx.target.extent, wgpu::TextureFormat::Rgba8Unorm);
            ctx.prepare_history_group(self.1, [("late", desc, false)])?;
            ctx.charge_attachment_bytes(8)?;
            ctx.sampled_image(&self.0)?;
            ctx.sampled_image(&self.0)?;
            Ok(())
        }
    }
    let mut r = renderer();
    let mut world = World::new();
    let asset = ImageAsset::new(
        ImageExtent::new(8, 8),
        ImageFormat::Bc4,
        ImageColorSpace::Linear,
        vec![0; 32],
    )
    .unwrap();
    r.passes_mut()
        .register_overlay(
            crate::graph::PassId("sample"),
            Sample(asset, crate::RenderViewId::try_acquire().unwrap()),
        )
        .unwrap();
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_image(image());
    let frame = builder.build().unwrap();
    // Output + late pair + UI + physical R8. A single byte short must fail before staging.
    let required = 256 + 512 + 8 + 64;
    world.insert_resource(RenderMemoryBudget {
        max_active_texture_bytes: Some(required - 1),
        staging_bytes_per_frame: Some(1024),
        sampled_image_budget_bytes: Some(64),
        ..Default::default()
    });
    let err = r.render_frame(&world, &frame, &[]).err().unwrap();
    assert!(
        matches!(
            err,
            WgpuRenderError::ByteBudget {
                requested: 64,
                used: 776,
                limit: 839,
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(r.mip_residency_stats().pending_upload_bytes, 0);
    world
        .resource_mut::<RenderMemoryBudget>()
        .max_active_texture_bytes = Some(required);
    match r.render_frame(&world, &frame, &[]) {
        Ok(out) => assert!(out.images.is_empty()),
        Err(err) => assert!(matches!(err, WgpuRenderError::TargetsBusy), "{err:?}"),
    }
    assert_eq!(r.mip_residency_stats().pending_upload_bytes, 64);
    #[cfg(feature = "gpu-resource-stats")]
    assert_eq!(
        r.vram_ledger().sampled_images,
        nara_telemetry::Measurement::Measured(64)
    );
    world
        .resource_mut::<RenderMemoryBudget>()
        .max_active_texture_bytes = Some(required - 64);
    let output = r.render_frame(&world, &frame, &[]).unwrap();
    assert_eq!(output.images.len(), 1);
    assert_eq!(r.mip_residency_stats().active_bytes, 64);
    assert_eq!(r.mip_residency_stats().pending_upload_bytes, 0);

    // Reset with a live output. The old lease must never return to the new pool.
    r.discard_caches();
    let stats = r.mip_residency_stats();
    assert_eq!(
        stats.active_bytes
            + stats.pending_upload_bytes
            + stats.pending_migration_bytes
            + stats.unretired_bytes,
        0
    );
    assert_eq!(stats.resident_images, 0);
    assert_eq!(r.resources.textures.residency(), (0, 0));
    drop(output);
    r.poll_gpu().unwrap();
    assert_eq!(r.resources.textures.residency(), (0, 0));
}

struct Ring;
impl PersistentImageProducer for Ring {
    fn plan(&self, ctx: &ImagePlanContext<'_>) -> Result<ImageProducerPlan, WgpuRenderError> {
        Ok(ImageProducerPlan::outputs(ctx.image, 3))
    }
    fn record(
        &mut self,
        _: &mut ImageProducerContext<'_>,
    ) -> Result<ImageProduction, WgpuRenderError> {
        panic!("over-budget ring reached recording")
    }
    fn clear_caches(&mut self) {}
    fn commit(&mut self, _: &GpuSubmission) {
        unreachable!()
    }
    fn abort(&mut self) {}
}

fn reject_before_checkout(producer: bool, bytes: u64) {
    let mut renderer = renderer();
    let mut world = World::new();
    let image = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(3840, 2160).unwrap(),
    )
    .unwrap();
    if producer {
        renderer
            .passes_mut()
            .register_image_producer(image.image(), Ring)
            .unwrap();
    }
    let views = ExtractedViews::default();
    let mut frame = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    frame.add_image(image);
    world.insert_resource(RenderMemoryBudget {
        max_active_texture_bytes: Some(bytes - 1),
        ..Default::default()
    });
    let before = renderer.texture_cache_stats();
    let result = renderer.render_frame(&world, &frame.build().unwrap(), &[]);
    assert!(
        matches!(result, Err(WgpuRenderError::ByteBudget { requested, limit, .. }) if requested == bytes && limit == bytes - 1),
        "{:?}",
        result.err()
    );
    assert_eq!(renderer.texture_cache_stats(), before);
}

#[test]
fn offscreen_output_is_admitted_before_checkout() {
    reject_before_checkout(false, 3840 * 2160 * 4);
}

#[test]
fn producer_ring_is_admitted_before_recording() {
    reject_before_checkout(true, 3 * 3840 * 2160 * 4);
}

#[test]
fn explicit_zero_idle_survives_world_budget_refreshes() {
    let mut renderer = renderer();
    let mut world = World::new();
    world.insert_resource(RenderMemoryBudget::desktop());
    renderer.set_idle_texture_budget_bytes(0);
    let slot = PooledTextureDescriptor::target(
        Extent2d::new(8, 8).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    );
    for _ in 0..2 {
        renderer.refresh_memory_budget(world.get_resource());
        drop(
            renderer
                .resources
                .textures
                .acquire(renderer.context(), slot, &mut Default::default())
                .unwrap(),
        );
        assert_eq!(renderer.estimated_idle_texture_bytes(), 0);
    }
}

#[test]
fn invalidating_an_image_returns_history_within_the_shared_idle_limit() {
    let mut renderer = renderer();
    let mut world = World::new();
    let gpu = renderer.context().clone();
    let image = image().image();
    let desc = PooledTextureDescriptor::target(
        Extent2d::new(8, 8).unwrap(),
        wgpu::TextureFormat::Rgba8Unorm,
    );
    let tile = desc.backing_bytes(false);
    world.insert_resource(RenderMemoryBudget {
        idle_texture_budget_bytes: 8 * tile,
        ..RenderMemoryBudget::desktop()
    });
    renderer.refresh_memory_budget(world.get_resource());
    let resources = &mut renderer.resources;
    resources.begin_frame(gpu.epoch());
    resources
        .acquire_persistent_texture(
            &gpu,
            &mut Default::default(),
            crate::gpu::PersistentTextureKey {
                view: crate::RenderViewId::try_acquire().unwrap(),
                slot: "test.image",
                target: RenderTarget::Image(image),
            },
            desc,
            false,
        )
        .unwrap();
    let owner = gpu.owner().unwrap();
    let (ticket, _) = gpu.submit_owned(&owner, [], Vec::new()).unwrap();
    resources.end_frame(&gpu, &owner, Some(&ticket), None);
    drop(owner);
    drop(
        (0..8)
            .map(|_| {
                resources
                    .textures
                    .acquire(&gpu, desc, &mut Default::default())
                    .unwrap()
            })
            .collect::<Vec<_>>(),
    );
    assert_eq!(renderer.estimated_idle_texture_bytes(), 8 * tile);
    renderer.on_image_invalidated(&world, image);
    assert_eq!(renderer.resources.textures.estimated_idle_bytes(), 6 * tile);
    assert_eq!(renderer.estimated_idle_texture_bytes(), 8 * tile);
}

#[test]
fn retiring_targets_trims_idle_slots_without_another_submission() {
    for action in 0..3 {
        let mut renderer = renderer();
        let mut world = World::new();
        world.insert_resource(RenderMemoryBudget {
            idle_texture_budget_bytes: 1 << 30,
            ..RenderMemoryBudget::desktop()
        });
        renderer.refresh_memory_budget(world.get_resource());
        let gpu = renderer.context().clone();
        let image = image().image();
        let target = if action == 2 {
            RenderTarget::Image(image)
        } else {
            RenderTarget::Window(WindowId::PRIMARY)
        };
        let resources = &mut renderer.resources;
        resources.begin_frame(gpu.epoch());
        resources.stage_target(target, 640 << 20, if action == 2 { 0 } else { 3840 * 2160 });
        let desc = PooledTextureDescriptor::target(
            Extent2d::new(4096, 4096).unwrap(),
            wgpu::TextureFormat::Rgba8Unorm,
        );
        drop(
            resources
                .graph_textures(&gpu, &[desc; 10], &mut Default::default())
                .unwrap(),
        );
        let owner = gpu.owner().unwrap();
        let (ticket, _) = gpu.submit_owned(&owner, [], Vec::new()).unwrap();
        resources.end_frame(&gpu, &owner, Some(&ticket), None);
        drop(owner);
        assert_eq!(renderer.estimated_idle_texture_bytes(), 640 << 20);
        match action {
            0 => renderer.on_surface_invalidated(&mut world, WindowId::PRIMARY),
            1 => renderer.on_surface_detached(&mut world),
            _ => renderer.on_image_invalidated(&world, image),
        }
        assert!(!renderer.resources.has_target_commit(target));
        assert_eq!(renderer.estimated_idle_texture_bytes(), 512 << 20);
    }
}

#[test]
fn failed_or_missing_surface_acquisition_cannot_raise_idle_retention() {
    use nara_window::{Window, WindowResolution};
    let mut world = World::new();
    world.insert_resource(RenderMemoryBudget {
        idle_texture_budget_bytes: 1 << 30,
        ..RenderMemoryBudget::desktop()
    });
    let window = Window::new("acquisition", WindowResolution::new(3840, 2160));
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_window(&window, true);
    let frame = builder.build().unwrap();
    let input = RenderInput::capture(&world, frame.packets()[0].clone());
    let deferred = JobTarget::Deferred {
        window: window.id,
        format: WgpuImageOutput::FORMAT,
    };
    for acquire in [Err(()), Ok(())] {
        let mut renderer = renderer();
        let result = renderer.prepare_with_acquire(
            &world,
            &[(&input, Some(deferred))],
            Some(&frame),
            None,
            (None, &mut None),
            |_, needed| {
                assert_eq!(needed, [window.id]);
                acquire
            },
        );
        match acquire {
            Err(()) => assert!(result.is_err()),
            Ok(()) => assert!(matches!(result, Ok((None, ())))),
        }
        assert!(
            !renderer
                .resources
                .has_target_commit(input.packet().temporal_target())
        );
        let desc = PooledTextureDescriptor::target(
            Extent2d::new(4096, 4096).unwrap(),
            wgpu::TextureFormat::Rgba8Unorm,
        );
        drop(
            (0..10)
                .map(|_| {
                    renderer
                        .resources
                        .textures
                        .acquire(renderer.context(), desc, &mut Default::default())
                        .unwrap()
                })
                .collect::<Vec<_>>(),
        );
        assert_eq!(renderer.estimated_idle_texture_bytes(), 512 << 20);
    }
}
