use super::*;
use crate::{
    ExtractedView, ExtractedViews, OverrideSnapshot, RenderFrameBuilder,
    RenderFrameSourceGeneration, RenderViewId, ViewMapping3d, ViewOverrides, ViewPipelineId,
    ViewportRect,
    gpu::{
        ReconstructionBinding, ReconstructionContext, ReconstructionHistory,
        ReconstructionHistoryBinding, ReconstructionMode, ReconstructionPass,
        ReconstructionRequirements, ReconstructionSources, RegionTexture, RenderViewPass,
        ResolvedViewPlan, TemporalExposure, ViewGraph, ViewPassResources, ViewStepId,
    },
    graph::PassId,
};
use nara_render_settings::{
    AdmissionPolicy, RenderScalePolicy, TemporalCameraRequest, UpscalerPreference, UpscalerRequest,
};
use std::{cell::RefCell, rc::Rc};
struct Scene {
    exposure: bool,
}
impl RenderViewPass for Scene {
    fn plan(&self, g: &mut ViewGraph<'_>, _: &ExtractedView) -> Result<(), WgpuRenderError> {
        let region = g.render_region();
        let color = g.next_version(g.scene_color());
        let mut source = |name, format| RegionTexture {
            texture: g.transient(
                GraphResourceKey::new("test", name),
                PooledTextureDescriptor::target(region.allocation, format),
            ),
            region,
        };
        let depth = source("depth", wgpu::TextureFormat::Depth32Float);
        let motion = source("motion", crate::gpu::TEMPORAL_VELOCITY_FORMAT);
        let one = Extent2d::new(1, 1).unwrap();
        let exposure = RegionTexture {
            region: crate::ImageRegion::full(one).unwrap(),
            texture: g.transient(
                GraphResourceKey::new("test", "exposure"),
                PooledTextureDescriptor {
                    usage: wgpu::TextureUsages::STORAGE_BINDING
                        | wgpu::TextureUsages::TEXTURE_BINDING
                        | wgpu::TextureUsages::COPY_SRC,
                    ..PooledTextureDescriptor::target(one, wgpu::TextureFormat::Rgba32Float)
                },
            ),
        };
        g.add_pass(
            PassId("test.scene"),
            ViewStepId::new("scene"),
            &[],
            &[color, depth.texture, motion.texture, exposure.texture],
        );
        g.set_scene_color(color);
        g.set_reconstruction_sources(ReconstructionSources {
            depth,
            motion,
            exposure: TemporalExposure {
                display_exposure: self.exposure.then_some(exposure),
                scene_pre_exposure: 1.,
                previous_pre_exposure: 2.,
            },
            previous: None,
        })
    }
    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        _: ViewStepId,
        _: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        let metadata = crate::gpu::ViewFrameContext3d::build(context, view, Default::default())?;
        if let Some(plan) = context.resolved_view_plan()
            && plan.sampling.current.phase_count > 1
        {
            assert_eq!(metadata.jitter_pixels, plan.sampling.current.jitter_pixels);
        }
        context.publish_view_frame_context_3d(view.id, metadata);
        context.clear(Color::BLACK);
        Ok(())
    }
}
#[derive(Default)]
struct Trace {
    plans: Vec<ResolvedViewPlan>,
    fail: bool,
    hooks: Vec<(&'static str, crate::gpu::HistoryTransactionId)>,
    attachments: Vec<Vec<wgpu::Texture>>,
    read: Option<wgpu::Texture>,
    colors: Vec<(wgpu::TextureView, Option<wgpu::TextureView>)>,
}
struct Kernel(Rc<RefCell<Trace>>);
impl crate::gpu::HistoryHook for Kernel {
    fn commit(&mut self, id: crate::gpu::HistoryTransactionId) {
        self.0.borrow_mut().hooks.push(("commit", id));
    }
    fn abort(&mut self, id: crate::gpu::HistoryTransactionId) {
        self.0.borrow_mut().hooks.push(("abort", id));
    }
    fn retire(&mut self, id: crate::gpu::HistoryTransactionId) {
        self.0.borrow_mut().hooks.push(("retire", id));
    }
}
impl ReconstructionPass for Kernel {
    fn clear_caches(&mut self) {
        // Readback textures belong to the device that recorded the copy.
        self.0.borrow_mut().read = None;
    }
    fn history_hook(&mut self) -> Option<&mut dyn crate::gpu::HistoryHook> {
        Some(self)
    }
    fn requirements(
        &self,
        p: &ResolvedViewPlan,
    ) -> Result<ReconstructionRequirements, WgpuRenderError> {
        use wgpu::TextureFormat::*;
        Ok(ReconstructionRequirements {
            output: Rgba16Float,
            usage: wgpu::TextureUsages::COPY_SRC,
            history: (p.reconstruction != ReconstructionMode::Spatial).then_some(
                ReconstructionHistory {
                    color: Rgba16Float,
                    depth: R32Float,
                    statistics: (p.reconstruction == ReconstructionMode::BuiltinTier1)
                        .then_some(Rg16Float),
                },
            ),
        })
    }
    fn record(
        &mut self,
        ctx: ReconstructionContext<'_>,
        b: ReconstructionBinding<'_>,
    ) -> Result<(), WgpuRenderError> {
        let mut trace = self.0.borrow_mut();
        trace.plans.push(b.plan);
        if let Some(t) = b.temporal {
            let ReconstructionHistoryBinding::Builtin {
                candidate,
                previous,
            } = t.history
            else {
                panic!()
            };
            assert_eq!(candidate.color.target.view, b.output.target.view);
            let layers = [
                Some(candidate.color),
                Some(candidate.depth),
                candidate.statistics,
            ];
            let marker = (trace.plans.len() % 1024) as f64;
            let mut allocations = Vec::new();
            for layer in layers.into_iter().flatten() {
                let view = layer.target.view;
                allocations.push(view.texture().clone());
                let _pass = ctx.encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: marker,
                                ..wgpu::Color::BLACK
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
            }
            trace.attachments.push(allocations);
            if let Some(prev) = previous {
                let src = prev.color.target.view.texture();
                let dst = trace.read.get_or_insert_with(|| {
                    ctx.device.create_texture(&wgpu::TextureDescriptor {
                        label: Some("history read audit"),
                        size: src.size(),
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: src.format(),
                        view_formats: &[],
                        usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::COPY_SRC,
                        texture_binding_view_dimension: None,
                    })
                });
                ctx.encoder.copy_texture_to_texture(
                    src.as_image_copy(),
                    dst.as_image_copy(),
                    src.size(),
                );
            }
            trace.colors.push((
                candidate.color.target.view.clone(),
                previous.as_ref().map(|p| p.color.target.view.clone()),
            ));
            assert_eq!(
                t.inputs.reactive.target.format,
                crate::gpu::REACTIVE_MASK_FORMAT
            );
            assert_eq!(t.inputs.depth.region, b.color.region);
            assert!(t.inputs.exposure.display_exposure.is_some());
            assert_eq!(t.inputs.exposure.previous_pre_exposure, 2.);
            assert_eq!(previous.is_some(), !b.plan.reset.upscaler);
            if let Some(prev) = previous {
                assert_ne!(candidate.depth.target.view, prev.depth.target.view);
            }
        }
        if trace.fail {
            return Err(WgpuRenderError::InvalidTarget("injected encode failure"));
        }
        Ok(())
    }
}
fn fixture() -> (Renderer, World, Rc<RefCell<Trace>>) {
    fixture_on(super::admission_tests::renderer())
}
fn fixture_on(mut r: Renderer) -> (Renderer, World, Rc<RefCell<Trace>>) {
    let trace = Rc::new(RefCell::new(Trace::default()));
    r.passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, Scene { exposure: true })
        .unwrap();
    r.passes_mut()
        .register_reconstruction(Kernel(trace.clone()))
        .unwrap();
    let mut world = World::new();
    world.insert_resource(RenderMemoryBudget::desktop());
    (r, world, trace)
}
fn views(targets: &[(RenderViewId, RenderTarget)], policy: AdmissionPolicy) -> ExtractedViews {
    backend_views(targets, policy, UpscalerPreference::Builtin)
}
fn backend_views(
    targets: &[(RenderViewId, RenderTarget)],
    policy: AdmissionPolicy,
    backend: UpscalerPreference,
) -> ExtractedViews {
    let mut views = ExtractedViews::default();
    let mut snapshot = OverrideSnapshot::new(1);
    let mut requests = ViewOverrides::default();
    requests.begin(1);
    let mut cameras = ViewOverrides::default();
    cameras.begin(1);
    for &(id, target) in targets {
        views.push(ExtractedView {
            id,
            target,
            view_layers: Default::default(),
            camera_entity: nara_ecs::Entity::PLACEHOLDER,
            order: 0,
            viewport: ViewportRect::new(0, 0, 8, 8).unwrap(),
            mapping: ViewMapping3d::new(nara_core::Mat4::IDENTITY)
                .unwrap()
                .into(),
            load: ViewLoadOp::Clear(Color::BLACK),
        });
        requests.insert(
            id,
            UpscalerRequest::new(
                RenderScalePolicy::Dynamic { min: 0.5, max: 1. },
                backend,
                policy,
            )
            .unwrap(),
        );
        cameras.insert(
            id,
            TemporalCameraRequest {
                samples: 4,
                taa: Some(true),
                motion: true,
                jitter: true,
                sharpen_strength: 0.,
            },
        );
    }
    snapshot.capture(&requests);
    snapshot.capture(&cameras);
    views.set_overrides(snapshot);
    views
}
#[test]
fn auxiliary_hdr_reflection_follows_host_density_on_a_fixed_image() {
    let (mut renderer, mut world, _) = fixture();
    let image = super::admission_tests::image()
        .with_hdr()
        .with_post_process_mode(PostProcessMode::ReconstructOnly);
    let id = RenderViewId::try_acquire().unwrap();
    let views = backend_views(
        &[(id, RenderTarget::Image(image.image()))],
        AdmissionPolicy::Strict,
        UpscalerPreference::Spatial,
    );
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_image(image);
    let frame = builder.build().unwrap();
    for (scale, width) in [(0.75, 6), (0.5, 4)] {
        world.insert_resource(HostResolution {
            density: Some((scale, 1.)),
            ..Default::default()
        });
        renderer.render_frame(&world, &frame, &[]).unwrap();
        let report = &renderer.admission_reports()[0];
        assert_eq!(report.resolved.reconstruction, ReconstructionMode::Spatial);
        assert_eq!(report.resolution.render_rect.extent().width, width);
        assert_eq!(report.resolution.display_rect.extent().width, 8);
        renderer.poll_gpu().unwrap();
    }
}

#[test]
fn native_taa_ignores_host_density_and_legacy_depth_pass_requires_common_grid() {
    struct Legacy(bool);
    impl PostProcessPass for Legacy {
        fn render_domain(&self) -> Option<crate::gpu::RenderDomain> {
            self.0.then_some(crate::gpu::RenderDomain::Display)
        }
        fn required_view_transients(&self) -> &[&'static str] {
            &["3d.depth", "3d.velocity", "3d.normal"]
        }
        fn record(
            &mut self,
            _: &mut RenderPassContext<'_>,
            _: GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }
    let (mut r, mut w, trace) = fixture();
    let image = super::admission_tests::image();
    let id = RenderViewId::try_acquire().unwrap();
    let ids = [(id, RenderTarget::Image(image.image()))];
    w.insert_resource(HostResolution {
        main_image: Some(image.image()),
        density: Some((0.5, 0.75)),
        ..Default::default()
    });
    let frame = |v: &ExtractedViews| {
        let mut b =
            RenderFrameBuilder::new(RenderFrameSourceGeneration::try_acquire().unwrap(), 1, v);
        b.add_image(image);
        b.build().unwrap()
    };
    let mut native = views(&ids, AdmissionPolicy::PreferTemporal);
    let mut overrides = OverrideSnapshot::new(1);
    let mut cameras = ViewOverrides::default();
    cameras.begin(1);
    cameras.insert(
        id,
        TemporalCameraRequest {
            samples: 1,
            taa: Some(true),
            motion: true,
            jitter: true,
            sharpen_strength: 0.,
        },
    );
    overrides.capture(&cameras);
    native.set_overrides(overrides);
    r.render_frame(&w, &frame(&native), &[]).unwrap();
    let size = trace.borrow().plans[0].resolution;
    assert_eq!(size.render_rect, size.display_rect);
    assert_eq!(size.render_allocation, size.display_allocation);
    let (mut display, _, _) = fixture();
    display
        .passes_mut()
        .register_post_process(
            PassId("display.depth"),
            PostProcessStage::AfterToneMapping,
            Legacy(true),
        )
        .unwrap();
    let pair = views(
        &[ids[0], (RenderViewId::try_acquire().unwrap(), ids[0].1)],
        AdmissionPolicy::PreferTemporal,
    );
    display.render_frame(&w, &frame(&pair), &[]).unwrap();
    assert_eq!(display.admission_reports().len(), 2);
    assert!(
        display
            .admission_reports()
            .iter()
            .all(|report| report.resolved.reconstruction == ReconstructionMode::Identity)
    );
    r.passes_mut()
        .register_post_process(
            PassId("legacy.depth"),
            PostProcessStage::BeforeToneMapping,
            Legacy(false),
        )
        .unwrap();
    for policy in [AdmissionPolicy::PreferTemporal, AdmissionPolicy::Strict] {
        let result = r.render_frame(&w, &frame(&views(&ids, policy)), &[]);
        if policy == AdmissionPolicy::Strict {
            assert!(matches!(
                result,
                Err(WgpuRenderError::Admission {
                    reason: crate::gpu::FallbackReason::IncompatiblePass,
                    ..
                })
            ));
        } else {
            result.unwrap();
            assert_eq!(
                r.admission_reports()[0].resolved.reconstruction,
                ReconstructionMode::Identity
            );
        }
    }
}
#[test]
fn e08_e18_real_graph_rolls_back_encode_and_resets_re_registered_image() {
    let (mut renderer, mut world, trace) = fixture();
    let id = RenderViewId::try_acquire().unwrap();
    let image = super::admission_tests::image();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let views = views(
        &[(id, RenderTarget::Image(image.image()))],
        AdmissionPolicy::PreferTemporal,
    );
    for (i, scale) in [1., 0.75, 0.5, 1., 0.75].into_iter().enumerate() {
        if i == 0 || i == 4 {
            let mut targets = crate::RenderImageTargets::default();
            targets.insert(image);
            world.insert_resource(targets);
        }
        world.insert_resource(HostResolution {
            main_image: Some(image.image()),
            density: Some((scale, 1.)),
            ..Default::default()
        });
        let mut b = RenderFrameBuilder::new(source, i as u64 + 1, &views);
        b.add_image_targets(world.resource());
        trace.borrow_mut().fail = i == 1;
        let result = renderer.render_frame(&world, &b.build().unwrap(), &[]);
        if i == 1 {
            assert!(matches!(
                result,
                Err(WgpuRenderError::InvalidTarget("injected encode failure"))
            ));
        } else {
            let output = result.unwrap();
            renderer.poll_gpu().unwrap();
            assert_eq!(
                output
                    .report
                    .recorded_packet(RenderFrameTarget::Image(image))
                    .unwrap()
                    .history_outcome(),
                Some(true)
            );
        }
        let plan = trace.borrow().plans[i];
        assert_eq!(plan.sampling.current.phase_index, [0, 1, 1, 2, 0][i]);
        assert_eq!(plan.reset.geometry, i == 0 || i == 4);
        assert_eq!(
            plan.resolution.render_rect.physical_width,
            (8. * scale) as u32
        );
    }
}
#[test]
fn e17_two_target_budget_degrades_before_recording_and_strict_rejects() {
    let (mut r, mut world, trace) = fixture();
    let images = [
        super::admission_tests::image(),
        super::admission_tests::image(),
    ];
    let ids = images.map(|i| {
        (
            RenderViewId::try_acquire().unwrap(),
            RenderTarget::Image(i.image()),
        )
    });
    let frame = |policy| {
        let views = views(&ids, policy);
        let mut b = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        for image in images {
            b.add_image(image);
        }
        b.build().unwrap()
    };
    let mut limit = 0;
    for (index, image) in images.iter().enumerate() {
        let (mut single, w, _) = fixture();
        let v = views(&ids[index..=index], AdmissionPolicy::Strict);
        let mut b =
            RenderFrameBuilder::new(RenderFrameSourceGeneration::try_acquire().unwrap(), 1, &v);
        b.add_image(*image);
        single.render_frame(&w, &b.build().unwrap(), &[]).unwrap();
        limit = limit.max(single.admission_reports()[0].bytes);
    }
    world.insert_resource(RenderMemoryBudget {
        max_active_texture_bytes: Some(limit),
        ..RenderMemoryBudget::desktop()
    });
    assert!(matches!(
        r.render_frame(&world, &frame(AdmissionPolicy::Strict), &[]),
        Err(WgpuRenderError::ByteBudget { limit:l, .. }) if l==limit
    ));
    assert!(trace.borrow().plans.is_empty());
    r.render_frame(&world, &frame(AdmissionPolicy::PreferTemporal), &[])
        .unwrap();
    assert_eq!(r.admission_reports().len(), 2);
    for report in r.admission_reports() {
        assert_eq!(report.requested.sample_count, 4);
        let steps = r.admission_steps(report.view_id);
        assert!(!steps.is_empty());
        assert_eq!(steps[0].reason, crate::gpu::FallbackReason::ByteBudget);
        assert_ne!(report.requested, report.resolved);
        assert!(report.bytes <= limit);
        assert_eq!(report.reason, Some(crate::gpu::FallbackReason::ByteBudget));
    }
}

#[test]
fn e18_surface_skip_and_discard_keep_the_accepted_ordinal() {
    let (mut r, mut world, trace) = fixture();
    let window = nara_window::Window::new("history", nara_window::WindowResolution::new(8, 8));
    let id = RenderViewId::try_acquire().unwrap();
    let v = views(
        &[(id, RenderTarget::PrimaryWindow)],
        AdmissionPolicy::PreferTemporal,
    );
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut builder = RenderFrameBuilder::new(source, 1, &v);
    builder.primary_window(Some(window.id));
    builder.add_window(&window, true);
    let frame = builder.build().unwrap();
    let packet = &frame.packets()[0];
    let input = RenderInput::capture(&world, packet.clone());
    let deferred = JobTarget::Deferred {
        window: window.id,
        format: WgpuImageOutput::FORMAT,
    };
    let skipped = r
        .prepare_with_acquire(
            &world,
            &[(&input, Some(deferred))],
            Some(&frame),
            None,
            (None, &mut None),
            |_, _| Ok::<_, ()>(()),
        )
        .unwrap();
    assert!(skipped.0.is_none());
    assert!(trace.borrow().plans.is_empty());
    let extent = window.resolution;
    let desc = PooledTextureDescriptor::target(
        Extent2d::new(extent.physical_width, extent.physical_height).unwrap(),
        WgpuImageOutput::FORMAT,
    );
    let target = r
        .resources
        .textures
        .acquire(r.context(), desc, &mut Default::default())
        .unwrap();
    for (i, expected) in [0, 0, 1].into_iter().enumerate() {
        let mut report = r.render_to_view(&world, &input, target.target()).unwrap();
        let packet = report.recorded_packet(packet.target()).unwrap().clone();
        r.poll_gpu().unwrap();
        assert_eq!(packet.history_outcome(), None);
        if i == 0 {
            r.passes_mut()
                .discard_window_submission(window.id, packet.presentation_stamp());
            r.poll_gpu().unwrap();
        } else {
            r.present_window(&mut world, &mut report, packet.target())
                .unwrap();
        }
        assert_eq!(packet.history_outcome(), Some(i != 0));
        assert_eq!(
            trace.borrow().plans[i].sampling.current.phase_index,
            expected
        );
    }
}

#[test]
fn e17_e18_e20_e24_pending_window_rollback_protects_the_last_committed_texture() {
    let (mut r, mut world, trace) = fixture();
    let limit = 1 << 16;
    world.insert_resource(RenderMemoryBudget {
        max_active_texture_bytes: Some(limit),
        ..RenderMemoryBudget::desktop()
    });
    let window = nara_window::Window::new("pending", nara_window::WindowResolution::new(8, 8));
    let id = RenderViewId::try_acquire().unwrap();
    let v = views(
        &[(id, RenderTarget::PrimaryWindow)],
        AdmissionPolicy::PreferTemporal,
    );
    let mut b = RenderFrameBuilder::new(RenderFrameSourceGeneration::try_acquire().unwrap(), 1, &v);
    b.primary_window(Some(window.id));
    b.add_window(&window, true);
    let frame = b.build().unwrap();
    let packet = &frame.packets()[0];
    let input = RenderInput::capture(&world, packet.clone());
    let target = packet.target();
    let desc = PooledTextureDescriptor::target(target.extent(), WgpuImageOutput::FORMAT);
    let acquire = |r: &Renderer| {
        r.resources
            .textures
            .acquire(r.context(), desc, &mut Default::default())
            .unwrap()
    };
    let image = acquire(&r);
    let mut first = r.render_to_view(&world, &input, image.target()).unwrap();
    let cold = r.admission_reports()[0];
    assert_eq!(cold.resolved.history.max_in_flight, 2);
    assert!(cold.bytes <= limit);
    r.present_window(&mut world, &mut first, target).unwrap();
    r.poll_gpu().unwrap();
    let parent = r.render_to_view(&world, &input, image.target()).unwrap();
    let warm = r.admission_reports()[0];
    assert!(warm.bytes == cold.bytes && warm.resident_peak_bytes >= cold.bytes);
    let mut child = r.render_to_view(&world, &input, image.target()).unwrap();
    assert_eq!(r.admission_reports()[0].bytes, warm.bytes);
    r.poll_gpu().unwrap();
    assert!(matches!(
        r.render_to_view(&world, &input, image.target()),
        Err(WgpuRenderError::TargetsBusy)
    ));
    let p = parent.recorded_packet(target).unwrap();
    r.present_window(&mut world, &mut child, target).unwrap();
    let c = child.recorded_packet(target).unwrap();
    assert_eq!(c.history_outcome(), None);
    r.passes_mut()
        .discard_window_submission(window.id, p.presentation_stamp());
    r.poll_gpu().unwrap();
    assert_eq!(p.history_outcome(), Some(false));
    assert_eq!(c.history_outcome(), Some(false));
    let mut retry = r.render_to_view(&world, &input, image.target()).unwrap();
    {
        let t = trace.borrow();
        assert_eq!(
            t.plans
                .iter()
                .map(|p| p.sampling.current.phase_index)
                .collect::<Vec<_>>(),
            [0, 1, 2, 1]
        );
        assert_eq!(
            t.colors[..3]
                .iter()
                .map(|(w, _)| w)
                .collect::<HashSet<_>>()
                .len(),
            3
        );
        for (i, previous) in [(1, 0), (2, 1), (3, 0)] {
            assert_eq!(t.colors[i].1.as_ref(), Some(&t.colors[previous].0));
            assert_ne!(t.colors[i].0, t.colors[previous].0);
        }
    }
    let old_epoch = r.context().epoch();
    r.replace_lost_device(super::admission_tests::renderer().context().clone());
    assert_ne!(r.context().epoch(), old_epoch);
    assert_eq!(
        retry.recorded_packet(target).unwrap().history_outcome(),
        Some(false)
    );
    let fresh = acquire(&r);
    let mut receipt = r.render_to_view(&world, &input, fresh.target()).unwrap();
    assert_eq!(r.admission_reports()[0].bytes, cold.bytes);
    assert!(matches!(
        r.present_window(&mut world, &mut retry, target),
        Err(WgpuRenderError::StaleSubmission)
    ));
    r.poll_gpu().unwrap();
    assert_eq!(
        receipt.recorded_packet(target).unwrap().history_outcome(),
        None
    );
    r.present_window(&mut world, &mut receipt, target).unwrap();
    assert_eq!(
        receipt.recorded_packet(target).unwrap().history_outcome(),
        Some(true)
    );
    assert_eq!(trace.borrow().plans[4].sampling.current.phase_index, 0);
    let key = trace.borrow().plans[4].transaction.unwrap().view();
    assert!(r.resources.journal.previous(key).is_some());
    let late = r.render_to_view(&world, &input, fresh.target()).unwrap();
    r.resources.journal.retire_views(&|v| v == key);
    assert!(r.resources.journal.previous(key).is_none());
    r.resources
        .journal
        .publish(late.recorded_packet(target).unwrap(), true);
    r.poll_gpu().unwrap();
    assert!(r.resources.journal.previous(key).is_none());
}

#[test]
fn late_old_source_discard_preserves_new_history_and_clock() {
    let (mut r, mut world, trace) = fixture();
    let window = nara_window::Window::new("generation", nara_window::WindowResolution::new(8, 8));
    let id = RenderViewId::try_acquire().unwrap();
    let v = views(
        &[(id, RenderTarget::PrimaryWindow)],
        AdmissionPolicy::PreferTemporal,
    );
    let capture = || {
        let mut b =
            RenderFrameBuilder::new(RenderFrameSourceGeneration::try_acquire().unwrap(), 1, &v);
        b.primary_window(Some(window.id));
        b.add_window(&window, true);
        RenderInput::capture(&world, b.build().unwrap().packets()[0].clone())
    };
    let old = capture();
    let new = capture();
    let target = new.packet().target();
    let image = r
        .resources
        .textures
        .acquire(
            r.context(),
            PooledTextureDescriptor::target(target.extent(), WgpuImageOutput::FORMAT),
            &mut Default::default(),
        )
        .unwrap();
    let pending = r.render_to_view(&world, &old, image.target()).unwrap();
    let mut current = r.render_to_view(&world, &new, image.target()).unwrap();
    r.poll_gpu().unwrap();
    r.present_window(&mut world, &mut current, target).unwrap();
    assert_eq!(
        current.recorded_packet(target).unwrap().history_outcome(),
        Some(true)
    );
    r.passes_mut().discard_window_submission(
        window.id,
        pending
            .recorded_packet(target)
            .unwrap()
            .presentation_stamp(),
    );
    r.poll_gpu().unwrap();
    assert_eq!(
        pending.recorded_packet(target).unwrap().history_outcome(),
        Some(false)
    );
    r.render_to_view(&world, &new, image.target()).unwrap();
    let t = trace.borrow();
    assert_eq!(t.plans[2].sampling.current.phase_index, 1);
    assert_eq!(t.colors[2].1.as_ref(), Some(&t.colors[1].0));
}
#[test]
fn e08_separate_targets_keep_their_own_ordinals_when_reordered() {
    let (mut r, mut world, trace) = fixture();
    let [a, b] = [
        super::admission_tests::image(),
        super::admission_tests::image(),
    ];
    let ids = [a, b].map(|i| {
        (
            RenderViewId::try_acquire().unwrap(),
            RenderTarget::Image(i.image()),
        )
    });
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    world.insert_resource(HostResolution {
        main_image: Some(a.image()),
        density: Some((0.5, 1.)),
        ..Default::default()
    });
    let replacement = RenderViewId::try_acquire().unwrap();
    for (i, images) in [vec![a, b], vec![b], vec![b, a], vec![a, b]]
        .into_iter()
        .enumerate()
    {
        let mut current: Vec<_> = ids
            .iter()
            .copied()
            .filter(|(_, target)| {
                images
                    .iter()
                    .any(|i| *target == RenderTarget::Image(i.image()))
            })
            .collect();
        if i == 2 {
            current.reverse();
        } else if i == 3 {
            current[0].0 = replacement;
        }
        let v = views(&current, AdmissionPolicy::PreferTemporal);
        let mut builder = RenderFrameBuilder::new(source, i as u64 + 1, &v);
        for image in images {
            builder.add_image(image);
        }
        let output = r
            .render_frame(&world, &builder.build().unwrap(), &[])
            .unwrap();
        r.poll_gpu().unwrap();
        assert_eq!(output.images.len(), current.len());
    }
    for p in &trace.borrow().plans {
        let key = p.transaction.unwrap().view();
        assert_eq!(
            p.resolution.render_rect.physical_width,
            if key.target == ids[0].1 { 4 } else { 8 }
        );
        if key.view_id == replacement {
            assert!(p.reset.geometry && p.sampling.previous.is_none());
        }
    }
    for (id, expected) in [
        (ids[0].0, vec![0, 1]),
        (ids[1].0, vec![0, 1, 2, 3]),
        (replacement, vec![0]),
    ] {
        let phases: Vec<_> = trace
            .borrow()
            .plans
            .iter()
            .filter(|p| p.transaction.unwrap().view().view_id == id)
            .map(|p| p.sampling.current.phase_index)
            .collect();
        assert_eq!(phases, expected);
    }
}
use crate::gpu::{
    CompositeParameters, GradingSnapshot, GraphPass, PostProcessInvocation, PostProcessPass,
    PostProcessStage,
};
struct Grade;
impl PostProcessPass for Grade {
    fn overwrites_viewport(&self) -> bool {
        true
    }
    fn composite_parameters(
        &self,
        _: &World,
        _: &RenderFramePacket,
        _: PostProcessInvocation<'_>,
    ) -> Option<CompositeParameters> {
        use nara_render_settings::{ColorGradingLut, LutDomain};
        let a = ColorGradingLut::try_new(2, [[255, 0, 0, 255]; 8]).unwrap();
        let mut b = ColorGradingLut::try_new(2, [[0, 255, 0, 255]; 8]).unwrap();
        b.domain = LutDomain::Linear;
        let images = [&a, &b].map(|lut| lut.image().inline_asset().map(|im| (**im).clone()));
        Some(CompositeParameters::ColorGrading(Arc::new(
            GradingSnapshot {
                settings: nara_render_settings::ColorGradingSettings {
                    lut: Some(a),
                    secondary_lut: Some(b),
                    lut_blend: 0.5,
                    ..Default::default()
                },
                images,
            },
        )))
    }
    fn record(
        &mut self,
        _: &mut RenderPassContext<'_>,
        _: GraphPass<'_>,
    ) -> Result<(), WgpuRenderError> {
        panic!("eligible grade was materialized")
    }
}
#[test]
fn e16_fusion_executes_camera_chain_with_a_retained_dual_lut_snapshot() {
    check_camera_fusion(super::admission_tests::renderer());
}
fn check_camera_fusion(renderer: Renderer) {
    let (mut r, world, _) = fixture_on(renderer);
    r.passes_mut()
        .register_post_process(
            crate::gpu::post_process::COLOR_GRADING_PASS,
            PostProcessStage::AfterToneMapping,
            Grade,
        )
        .unwrap();
    let image = super::admission_tests::image();
    let v = views(
        &[(
            RenderViewId::try_acquire().unwrap(),
            RenderTarget::Image(image.image()),
        )],
        AdmissionPolicy::PreferTemporal,
    );
    let mut b = RenderFrameBuilder::new(RenderFrameSourceGeneration::try_acquire().unwrap(), 1, &v);
    b.add_image(image);
    let frame = b.build().unwrap();
    let mut inputs = RenderInput::capture_batch(&world, &frame);
    let camera = &mut inputs[0].cameras[0];
    camera.bloom = Some(Default::default());
    camera.vignette = Some(Default::default());
    camera.fade = Some(nara_render_settings::ScreenFadeSettings {
        alpha: 0.25,
        ..Default::default()
    });
    let (job, ()) = r
        .prepare_with_acquire(
            &world,
            &[(&inputs[0], None)],
            Some(&frame),
            None,
            (None, &mut None),
            |_, _| Ok::<_, ()>(()),
        )
        .unwrap();
    let job = job.unwrap().unwrap();
    let run = job.jobs[0].0.composite_plans().next().unwrap();
    let CompositeParameters::Tonemap {
        exposure: Some(exposure),
        bloom: Some(_),
        ..
    } = run.invocations[0].parameters
    else {
        panic!("missing graph exposure")
    };
    assert_eq!(exposure.region.allocation, Extent2d::new(1, 1).unwrap());
    let CompositeParameters::ColorGrading(grade) = &run.invocations[1].parameters else {
        panic!("missing grade")
    };
    assert!(matches!(
        run.invocations[2].parameters,
        CompositeParameters::Vignette(_)
    ));
    assert!(matches!(
        run.invocations[3].parameters,
        CompositeParameters::Fade(_)
    ));
    assert!(matches!(
        run.invocations[4].parameters,
        CompositeParameters::Dither { .. }
    ));
    assert!(matches!(
        run.invocations[5].parameters,
        CompositeParameters::OutputTransfer { .. }
    ));
    let [Some(a), Some(b)] = &grade.images else {
        panic!("missing LUT")
    };
    assert_ne!(a.content_hash(), b.content_hash());
    assert_ne!(
        grade.settings.lut.as_ref().unwrap().domain,
        grade.settings.secondary_lut.as_ref().unwrap().domain
    );
    let output = r.run_prepared(job, &world).unwrap();
    r.poll_gpu().unwrap();
    assert_eq!(output.images.len(), 1);
}

#[test]
fn quantization_precedes_screen_and_surface_transfer_barriers() {
    struct Screen;
    impl crate::gpu::RenderPass for Screen {
        fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }
    for overlay in [false, true] {
        for format in [
            wgpu::TextureFormat::Rgba8Unorm,
            wgpu::TextureFormat::Rgba8UnormSrgb,
        ] {
            let (mut r, world, _) = fixture();
            r.passes_mut()
                .register_post_process(
                    crate::gpu::post_process::COLOR_GRADING_PASS,
                    PostProcessStage::AfterToneMapping,
                    Grade,
                )
                .unwrap();
            if overlay {
                r.passes_mut()
                    .register_overlay(PassId("screen"), Screen)
                    .unwrap();
            }
            let window =
                nara_window::Window::new("transfer", nara_window::WindowResolution::new(8, 8));
            let v = views(
                &[(
                    RenderViewId::try_acquire().unwrap(),
                    RenderTarget::PrimaryWindow,
                )],
                AdmissionPolicy::PreferTemporal,
            );
            let mut b =
                RenderFrameBuilder::new(RenderFrameSourceGeneration::try_acquire().unwrap(), 1, &v);
            b.primary_window(Some(window.id));
            b.add_window(&window, true);
            let frame = b.build().unwrap();
            let inputs = RenderInput::capture_batch(&world, &frame);
            let lease = r
                .resources
                .textures
                .acquire(
                    r.context(),
                    PooledTextureDescriptor::target(frame.packets()[0].target().extent(), format),
                    &mut Default::default(),
                )
                .unwrap();
            let (job, ()) = r
                .prepare_with_acquire(
                    &world,
                    &[(&inputs[0], Some(JobTarget::Attached(lease.target())))],
                    Some(&frame),
                    None,
                    (None, &mut None),
                    |_, _| Ok::<_, ()>(()),
                )
                .unwrap();
            let job = job.unwrap().unwrap();
            let transfer = job.jobs[0]
                .0
                .composite_plans()
                .flat_map(|p| p.invocations.iter())
                .filter(|i| matches!(i.parameters, CompositeParameters::OutputTransfer { .. }))
                .count();
            assert_eq!(transfer, 1, "{overlay} {format:?}");
            assert_eq!(
                job.jobs[0]
                    .0
                    .composite_plans()
                    .flat_map(|p| p.invocations.iter())
                    .filter(|i| matches!(
                        i.parameters,
                        CompositeParameters::Dither {
                            quantization_bits: 8
                        }
                    ))
                    .count(),
                1
            );
            let graph = job.active_plans[0].plan.graph().unwrap();
            assert_eq!(
                matches!(
                    graph.graph.passes().last().unwrap().node,
                    FrameNode::PresentSrgb
                ),
                !format.has_srgb_suffix()
            );
        }
    }
}

#[test]
fn e18_e20_native_adapter_settles_and_retires_on_its_own_device() {
    use crate::gpu::{GpuEpoch, external_upscaler::*};
    #[derive(Default)]
    struct Adapter(
        Rc<RefCell<Vec<&'static str>>>,
        Rc<std::cell::Cell<Option<ExternalUpscalerError>>>,
        Rc<std::cell::Cell<bool>>,
    );
    impl NativeReconstructionDispatcher for Adapter {
        fn explicit_recovery(
            &self,
            _: crate::gpu::TemporalViewId,
            backend: u64,
        ) -> Option<UpscalerRecovery> {
            (backend == 7).then_some(UpscalerRecovery::SerialReset)
        }
        fn backend(&mut self, id: u64) -> Option<&mut dyn ExternalUpscalerBackend> {
            (id == 7).then_some(self)
        }
        fn reset_device(&mut self, epoch: GpuEpoch) {
            ExternalUpscalerBackend::reset_device(self, epoch);
        }
    }
    impl ExternalUpscalerBackend for Adapter {
        fn id(&self) -> u64 {
            7
        }
        fn probe(
            &self,
            request: &ExternalUpscalerRequest,
        ) -> Result<ExternalUpscalerSupport, ExternalUpscalerError> {
            self.0.borrow_mut().push("probe");
            if self.2.get() {
                return Err(ExternalUpscalerError::DeviceLost);
            }
            if let Some(exposure) = request.resources.exposure {
                assert_eq!(exposure.format, wgpu::TextureFormat::Rgba32Float);
                assert!(
                    exposure
                        .usage
                        .contains(wgpu::TextureUsages::STORAGE_BINDING)
                );
            }
            let read = wgpu::TextureUsages::TEXTURE_BINDING;
            let min = Extent2d::new(1, 1).unwrap();
            Ok(ExternalUpscalerSupport {
                min_display: min,
                max_display: request.display,
                min_render: min,
                max_render: request.max_render,
                scale: 0.25..=1.,
                required_usage: UpscalerResources {
                    color: read,
                    depth: read,
                    motion: read,
                    reactive: read,
                    exposure: request.resources.exposure.map(|_| read),
                    output: wgpu::TextureUsages::RENDER_ATTACHMENT,
                },
                max_private_bytes: 8192,
                max_in_flight: 2,
                recovery: UpscalerRecovery::SerialReset,
            })
        }
        fn prepare(
            &mut self,
            _: &wgpu::Device,
            plan: &ExternalUpscalerPlan,
        ) -> Result<ExternalUpscalerInstance, ExternalUpscalerError> {
            self.0.borrow_mut().push("prepare");
            assert_eq!(plan.max_in_flight, 1);
            Ok(ExternalUpscalerInstance {
                epoch: plan.view.epoch,
                backend_generation: plan.backend_generation,
                id: 3,
            })
        }
        fn encode(
            &mut self,
            instance: ExternalUpscalerInstance,
            _: &mut wgpu::CommandEncoder,
            frame: ExternalUpscalerFrame<'_>,
        ) -> Result<ExternalUpscalerAttempt, ExternalUpscalerError> {
            self.0.borrow_mut().push("encode");
            if let Some(exposure) = frame.exposure {
                assert_eq!(exposure.format, wgpu::TextureFormat::Rgba32Float);
                assert_eq!(exposure.region.allocation, Extent2d::new(1, 1).unwrap());
            } else {
                self.0.borrow_mut().push("unexposed");
            }
            if let Some(error) = self.1.take() {
                return Err(error);
            }
            assert_eq!(frame.motion.region, frame.color.region);
            Ok(ExternalUpscalerAttempt { instance, id: 9 })
        }
        fn settle(&mut self, _: ExternalUpscalerAttempt, outcome: ExternalUpscalerOutcome) {
            self.0.borrow_mut().push(match outcome {
                ExternalUpscalerOutcome::Committed(_) => "commit",
                ExternalUpscalerOutcome::Aborted(_) => "abort",
            });
        }
        fn retire_view(&mut self, _: ExternalUpscalerInstance) {
            self.0.borrow_mut().push("retire");
        }
        fn reset_device(&mut self, _: GpuEpoch) {
            self.0.borrow_mut().push("reset");
        }
    }
    let (mut r, mut world, trace) = fixture();
    let adapter = Adapter::default();
    let log = adapter.0.clone();
    let encode_error = adapter.1.clone();
    let lost = adapter.2.clone();
    r.passes_mut()
        .install_native_reconstruction(adapter)
        .unwrap();
    let id = RenderViewId::try_acquire().unwrap();
    let window = nara_window::Window::new("native", nara_window::WindowResolution::new(8, 8));
    let v = backend_views(
        &[(id, RenderTarget::PrimaryWindow)],
        AdmissionPolicy::PreferTemporal,
        UpscalerPreference::External(7),
    );
    let mut b = RenderFrameBuilder::new(RenderFrameSourceGeneration::try_acquire().unwrap(), 1, &v);
    b.primary_window(Some(window.id));
    b.add_window(&window, true);
    let frame = b.build().unwrap();
    let packet = &frame.packets()[0];
    let desc =
        PooledTextureDescriptor::target(Extent2d::new(8, 8).unwrap(), WgpuImageOutput::FORMAT);
    let target = r
        .resources
        .textures
        .acquire(r.context(), desc, &mut Default::default())
        .unwrap();
    for i in 0..3 {
        let mut report = r
            .render_to_view(
                &world,
                &RenderInput::capture(&world, packet.clone()),
                target.target(),
            )
            .unwrap();
        assert!(r.admission_reports()[0].resident_peak_bytes >= 8192);
        if i == 1 {
            r.passes_mut().discard_window_submission(
                window.id,
                report
                    .recorded_packet(packet.target())
                    .unwrap()
                    .presentation_stamp(),
            );
        } else {
            r.present_window(&mut world, &mut report, packet.target())
                .unwrap();
        }
        r.poll_gpu().unwrap();
    }
    assert!(trace.borrow().plans.is_empty());
    assert_eq!(
        *log.borrow(),
        [
            "probe", "prepare", "encode", "commit", "probe", "encode", "abort", "retire", "probe",
            "prepare", "encode", "commit"
        ]
    );
    let input = RenderInput::capture(&world, packet.clone());
    lost.set(true);
    assert!(matches!(
        r.render_to_view(&world, &input, target.target()),
        Err(WgpuRenderError::DeviceLost)
    ));
    lost.set(false);
    encode_error.set(Some(ExternalUpscalerError::DeviceLost));
    assert!(matches!(
        r.render_to_view(&world, &input, target.target()),
        Err(WgpuRenderError::DeviceLost)
    ));
    encode_error.set(Some(ExternalUpscalerError::EncodeFailed));
    assert!(matches!(
        r.render_to_view(&world, &input, target.target()),
        Err(WgpuRenderError::External(
            ExternalUpscalerError::EncodeFailed
        ))
    ));
    let mut report = r.render_to_view(&world, &input, target.target()).unwrap();
    assert_eq!(
        trace.borrow().plans.last().unwrap().reconstruction,
        ReconstructionMode::BuiltinTier0
    );
    r.present_window(&mut world, &mut report, packet.target())
        .unwrap();
    r.poll_gpu().unwrap();
    r.on_surface_invalidated(&mut world, window.id);
    r.retire_lost();
    assert_eq!(log.borrow().last(), Some(&"reset"));

    // An independent strict capture retries after a transient encode error, without exposure.
    let mut r = super::admission_tests::renderer();
    r.passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, Scene { exposure: false })
        .unwrap();
    let adapter = Adapter::default();
    let log = adapter.0.clone();
    adapter.1.set(Some(ExternalUpscalerError::EncodeFailed));
    r.passes_mut()
        .install_native_reconstruction(adapter)
        .unwrap();
    let image = super::admission_tests::image();
    let v = backend_views(
        &[(id, RenderTarget::Image(image.image()))],
        AdmissionPolicy::Strict,
        UpscalerPreference::External(7),
    );
    let mut b = RenderFrameBuilder::new(RenderFrameSourceGeneration::try_acquire().unwrap(), 1, &v);
    b.add_image(image);
    let frame = b.build().unwrap();
    let input = || RenderInput::capture(&world, frame.packets()[0].clone());
    assert!(matches!(
        r.render_to_image(&world, &input()),
        Err(WgpuRenderError::External(
            ExternalUpscalerError::EncodeFailed
        ))
    ));
    r.render_to_image(&world, &input()).unwrap();
    r.poll_gpu().unwrap();
    assert_eq!(
        log.borrow().iter().filter(|&&e| e == "unexposed").count(),
        2
    );
    assert_eq!(log.borrow().last(), Some(&"commit"));

    // The serial slot must be assigned before either camera begins encoding.
    let (mut r, world, trace) = fixture();
    let adapter = Adapter::default();
    let log = adapter.0.clone();
    r.passes_mut()
        .install_native_reconstruction(adapter)
        .unwrap();
    let image = super::admission_tests::image();
    let destination = RenderTarget::Image(image.image());
    let strict_id = RenderViewId::try_acquire().unwrap();
    let mut pair = backend_views(
        &[(id, destination), (strict_id, destination)],
        AdmissionPolicy::PreferTemporal,
        UpscalerPreference::External(7),
    );
    let mut snapshot = OverrideSnapshot::new(1);
    let mut policies = ViewOverrides::default();
    policies.begin(1);
    for (view, policy) in [
        (id, AdmissionPolicy::PreferTemporal),
        (strict_id, AdmissionPolicy::Strict),
    ] {
        policies.insert(
            view,
            UpscalerRequest::new(
                RenderScalePolicy::Dynamic { min: 0.5, max: 1. },
                UpscalerPreference::External(7),
                policy,
            )
            .unwrap(),
        );
    }
    snapshot.capture(&policies);
    pair.set_overrides(snapshot);
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &pair,
    );
    builder.add_image(image);
    let batch = builder.build().unwrap();
    let inputs = RenderInput::capture_batch(&world, &batch);
    // A fixed serial view and a strict automatic view cannot share this backend.
    let mut tx = crate::gpu::HistoryTransactions::new(r.context().epoch());
    let key = crate::gpu::TemporalViewId {
        view_id: id,
        epoch: r.context().epoch(),
        target: destination,
        source: inputs[0].packet().source_generation(),
        registration_generation: 0,
    };
    let transaction = tx
        .reserve(
            key,
            crate::gpu::HistoryVersionPoolConfig { max_in_flight: 1 },
            vec![],
        )
        .unwrap();
    let mut explicit = inputs[0].view_plan(id).unwrap();
    explicit.transaction = tx.handle(transaction);
    explicit.reconstruction = ReconstructionMode::External(7);
    let mixed = inputs[0].clone().with_view_plan(id, explicit).unwrap();
    assert!(
        matches!(r.render_to_image(&world,&mixed),Err(WgpuRenderError::Admission{view,reason:crate::gpu::FallbackReason::BackendUnavailable}) if view==strict_id)
    );
    let lease = r.passes_mut().serial_slots().acquire(7).unwrap();
    assert!(matches!(
        r.render_to_image(&world, &mixed),
        Err(WgpuRenderError::GpuBoundaryBusy)
    ));
    drop(lease);
    assert!(!log.borrow().contains(&"encode"));
    r.render_to_image(&world, &inputs[0]).unwrap();
    r.poll_gpu().unwrap();
    assert_eq!(log.borrow().iter().filter(|&&e| e == "encode").count(), 1);
    assert_eq!(log.borrow().iter().filter(|&&e| e == "commit").count(), 1);
    assert_eq!(trace.borrow().plans.len(), 1);
    assert_eq!(
        trace.borrow().plans[0].reconstruction,
        ReconstructionMode::BuiltinTier0
    );
}

#[test]
fn e10_overlay_loads_mask_once_and_uses_active_render_region() {
    check_overlay(super::admission_tests::renderer());
}
mod gpu_native {
    use super::*;
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn e01_e03_real_history_readback_and_attachment_ids() {
        check_oscillation(
            Renderer::new(crate::prepare_tests::gpu::shared_gpu(None)),
            true,
        );
    }
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn e16_fusion_records_the_complete_camera_chain() {
        check_camera_fusion(Renderer::new(crate::prepare_tests::gpu::shared_gpu(None)));
    }
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn e10_native_overlay_coverage_and_fused_composite() {
        check_overlay(Renderer::new(
            crate::prepare_tests::gpu::shared_gpu(None).clone(),
        ));
    }
    #[test]
    #[ignore = "requires a native WGPU adapter"]
    fn e18_cancel_skip_retire_cascade_preserves_committed_pixels() {
        let gpu = crate::prepare_tests::gpu::shared_gpu(None);
        eprintln!("{:?}", gpu.adapter().get_info());
        let mut r = Renderer::new(gpu.clone());
        let trace = Rc::new(RefCell::new(Trace::default()));
        r.passes_mut()
            .register_view_pass(ViewPipelineId::RENDER_3D, Scene { exposure: true })
            .unwrap();
        r.passes_mut()
            .register_reconstruction(Kernel(trace.clone()))
            .unwrap();
        let mut world = World::new();
        world.insert_resource(RenderMemoryBudget::desktop());
        let window = nara_window::Window::new("retry", nara_window::WindowResolution::new(8, 8));
        let views = views(
            &[(
                RenderViewId::try_acquire().unwrap(),
                RenderTarget::PrimaryWindow,
            )],
            AdmissionPolicy::PreferTemporal,
        );
        let mut b = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        b.primary_window(Some(window.id));
        b.add_window(&window, true);
        let frame = b.build().unwrap();
        let packet = &frame.packets()[0];
        let target = packet.target();
        let input = RenderInput::capture(&world, packet.clone());
        let image = r
            .resources
            .textures
            .acquire(
                &gpu,
                PooledTextureDescriptor::target(target.extent(), WgpuImageOutput::FORMAT),
                &mut Default::default(),
            )
            .unwrap();
        let submit =
            |r: &mut Renderer, w: &World| r.render_to_view(w, &input, image.target()).unwrap();
        let wait = || crate::gpu::poll_gpu(&gpu, None, std::time::Duration::from_secs(10)).unwrap();
        let mut first = submit(&mut r, &world);
        wait();
        r.present_window(&mut world, &mut first, target).unwrap();
        assert_eq!(
            first.recorded_packet(target).unwrap().history_outcome(),
            Some(true)
        );
        let manual = &gpu.callbacks().manual_completion;
        manual.store(true, std::sync::atomic::Ordering::Release);
        let fail = |report: &RenderReport| {
            gpu.owner()
                .unwrap()
                .verify_for_test(report.ticket.ticket(), false)
        };
        let cancelled = submit(&mut r, &world);
        fail(&cancelled);
        r.poll_gpu().unwrap();
        assert!(!cancelled.ticket.retired());
        let id = trace.borrow().plans[1].transaction.unwrap().id();
        assert!(trace.borrow().hooks.contains(&("abort", id)));
        assert!(!trace.borrow().hooks.contains(&("retire", id)));
        let retry = submit(&mut r, &world);
        wait();
        gpu.callbacks()
            .ingress
            .enqueue(crate::gpu::work::GpuEvent::QueueDrained(
                cancelled.ticket.ticket(),
            ));
        r.poll_gpu().unwrap();
        assert!(trace.borrow().hooks.contains(&("retire", id)));
        let child = submit(&mut r, &world);
        fail(&retry);
        r.poll_gpu().unwrap();
        for report in [&retry, &child] {
            assert_eq!(
                report.recorded_packet(target).unwrap().history_outcome(),
                Some(false)
            );
        }
        wait();
        gpu.owner()
            .unwrap()
            .verify_for_test(child.ticket.ticket(), true);
        gpu.callbacks()
            .ingress
            .enqueue(crate::gpu::work::GpuEvent::QueueDrained(
                retry.ticket.ticket(),
            ));
        manual.store(false, std::sync::atomic::Ordering::Release);
        let _last = submit(&mut r, &world);
        let t = trace.borrow();
        for layer in 0..3 {
            let slots = t.attachments.iter().map(|v| &v[layer]).collect::<Vec<_>>();
            assert_eq!(slots[..3].iter().collect::<HashSet<_>>().len(), 3);
            assert_eq!(slots[3], slots[1]);
            assert_ne!(slots[4], slots[0]);
        }
        let pixels = crate::gpu::FrameReadback::default()
            .read_texture(
                &gpu,
                t.read.as_ref().unwrap(),
                std::time::Duration::from_secs(10),
            )
            .unwrap();
        assert_eq!(
            pixels
                .as_chunks::<8>()
                .0
                .iter()
                .filter(|p| p[..2] == [0, 0x3c])
                .count(),
            64
        );
        drop(t);
        manual.store(true, std::sync::atomic::Ordering::Release);
        let pending = submit(&mut r, &world);
        let pending_id = trace
            .borrow()
            .plans
            .last()
            .unwrap()
            .transaction
            .unwrap()
            .id();
        r.discard_caches();
        assert!(trace.borrow().hooks.contains(&("abort", pending_id)));
        assert!(!trace.borrow().hooks.contains(&("retire", pending_id)));
        wait();
        gpu.owner()
            .unwrap()
            .verify_for_test(pending.ticket.ticket(), true);
        manual.store(false, std::sync::atomic::Ordering::Release);
        r.poll_gpu().unwrap();
        assert!(trace.borrow().hooks.contains(&("retire", pending_id)));
    }
}
fn check_overlay(mut r: Renderer) {
    struct Overlay(Rc<std::cell::Cell<u32>>);
    impl crate::gpu::RenderPass for Overlay {
        fn reactive_alpha_layer(&self) -> bool {
            true
        }
        fn writes_reactive_mask(&self, _: &ResolvedViewPlan) -> bool {
            true
        }
        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            let (write, mask) = context.overlay_reactive_mask().unwrap();
            assert!(matches!(
                write,
                crate::gpu::ReactiveMaskWrite::LoadMax { .. }
            ));
            assert_eq!(
                write.output().region.active.extent(),
                Extent2d::new(4, 4).unwrap()
            );
            assert_eq!(mask.extent, Extent2d::new(8, 8).unwrap());
            assert_ne!(
                context.target.view,
                context.overlay_backdrop().unwrap().view
            );
            context.clear(Color::BLACK);
            self.0.set(self.0.get() + 1);
            Ok(())
        }
    }
    let mut world = World::new();
    let calls = Rc::new(std::cell::Cell::new(0));
    let registry = r.passes_mut();
    registry
        .register_view_pass(ViewPipelineId::RENDER_3D, Scene { exposure: true })
        .unwrap();
    registry
        .register_reconstruction(Kernel(Default::default()))
        .unwrap();
    registry
        .register_view_overlay(
            crate::ViewDimension::ThreeD,
            PassId("test.overlay"),
            Overlay(calls.clone()),
        )
        .unwrap();
    registry
        .register_post_process(
            crate::gpu::post_process::COLOR_GRADING_PASS,
            crate::gpu::PostProcessStage::AfterToneMapping,
            Grade,
        )
        .unwrap();
    let image = super::admission_tests::image();
    world.insert_resource(HostResolution {
        main_image: Some(image.image()),
        density: Some((0.5, 1.)),
        ..Default::default()
    });
    let v = views(
        &[(
            RenderViewId::try_acquire().unwrap(),
            RenderTarget::Image(image.image()),
        )],
        AdmissionPolicy::PreferTemporal,
    );
    let mut b = RenderFrameBuilder::new(RenderFrameSourceGeneration::try_acquire().unwrap(), 1, &v);
    b.add_image(image);
    let output = r.render_frame(&world, &b.build().unwrap(), &[]).unwrap();
    r.context()
        .device()
        .poll(wgpu::PollType::wait_indefinitely())
        .unwrap();
    r.check_errors().unwrap();
    assert_eq!(output.images.len(), 1);
    assert_eq!(calls.get(), 1);
}

#[test]
fn e18_rtt_rejection_rolls_back_main_but_commits_independent_image() {
    check_late_registration(false);
    check_late_registration(true);
}
fn check_late_registration(viewless: bool) {
    let (mut renderer, mut world, trace) = fixture();
    let [a, b, c] = std::array::from_fn(|_| super::admission_tests::image());
    let ids = [a, b, c].map(|image| {
        (
            RenderViewId::try_acquire().unwrap(),
            RenderTarget::Image(image.image()),
        )
    });
    let views = views(
        &ids[usize::from(viewless)..],
        AdmissionPolicy::PreferTemporal,
    );
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let mut registry = crate::RenderImageTargets::default();
    for image in [b, c, a] {
        registry.insert(image);
    }
    world.insert_resource(registry);
    world.insert_resource(HostResolution {
        main_image: Some(b.image()),
        ..Default::default()
    });
    for frame_index in 1..=5 {
        let mut builder = RenderFrameBuilder::new(source, frame_index, &views);
        builder.add_image_targets(world.resource());
        builder.add_dependency(RenderTargetDependency {
            producer: a.image(),
            consumer: RenderTarget::Image(b.image()),
        });
        let frame = builder.build().unwrap();
        let inputs = RenderInput::capture_batch(&world, &frame);
        let jobs: Vec<_> = inputs.iter().map(|input| (input, None)).collect();
        let (job, ()) = renderer
            .prepare_with_acquire(
                &world,
                &jobs,
                Some(&frame),
                None,
                (None, &mut None),
                |_, _| Ok::<_, ()>(()),
            )
            .unwrap();
        let mut output = renderer
            .run_prepared(job.unwrap().unwrap(), &world)
            .unwrap();
        let packets = [a, b, c].map(|image| {
            output
                .report
                .recorded_packet(RenderFrameTarget::Image(image))
                .unwrap()
                .clone()
        });
        assert_eq!(packets[1].image_inputs(), &[a.image()]);
        let transactions = &renderer.resources.journal.transactions;
        let tx = |index: usize| {
            let id = ids[index].0;
            trace
                .borrow()
                .plans
                .iter()
                .rev()
                .find_map(|plan| plan.transaction.filter(|t| t.view().view_id == id))
                .unwrap()
                .id()
        };
        let deps = &transactions.get(tx(1)).unwrap().publish_dependencies;
        assert_eq!(deps.len(), 1);
        if !viewless {
            assert_eq!(deps[0], tx(0));
        }
        assert!(
            transactions
                .get(tx(2))
                .unwrap()
                .publish_dependencies
                .is_empty()
        );
        renderer.poll_gpu().unwrap();
        assert!(packets.iter().all(|p| p.history_outcome().is_none()));
        // Frame 2 loses registration before publication. On frame 4 all targets
        // have a positive publication receipt when the producer is withdrawn.
        if frame_index == 4 {
            for packet in &packets {
                renderer.resources.journal.publish(packet, true);
            }
        }
        if matches!(frame_index, 2 | 4) {
            let mut targets = world.resource_mut::<crate::RenderImageTargets>();
            targets.remove(a.image());
            targets.insert(a);
        }
        if frame_index == 4 {
            renderer.poll_gpu().unwrap();
            assert_eq!(
                packets.each_ref().map(|p| p.history_outcome()),
                [Some(false), Some(false), Some(true)]
            );
        }
        renderer
            .finish_submission(&world, &mut output, false)
            .unwrap();
        for (i, packet) in packets.iter().enumerate() {
            let ok = !matches!(frame_index, 2 | 4) || i == 2;
            assert_eq!(output.report.published(packet.target()), ok);
            assert_eq!(packet.history_outcome(), Some(ok));
        }
    }
    for ((id, _), expected) in ids
        .into_iter()
        .zip([[0, 1, 0, 1, 0], [0, 1, 1, 2, 2], [0, 1, 2, 3, 4]])
        .skip(usize::from(viewless))
    {
        let phases: Vec<_> = trace
            .borrow()
            .plans
            .iter()
            .filter(|p| p.transaction.unwrap().view().view_id == id)
            .map(|p| p.sampling.current.phase_index)
            .collect();
        assert_eq!(phases, expected);
    }
}

#[test]
fn e01_e02_e03_e17_accepted_batch_keeps_capacity_until_resize() {
    check_oscillation(super::admission_tests::renderer(), false);
}
fn check_oscillation(renderer: Renderer, readback: bool) {
    let (mut r, mut world, trace) = fixture_on(renderer);
    let mut audit = crate::gpu::FrameReadback::default();
    let mut allocated = HashSet::new();
    let limit = 1 << 16;
    world.insert_resource(RenderMemoryBudget {
        max_active_texture_bytes: Some(limit),
        ..RenderMemoryBudget::desktop()
    });
    let image = super::admission_tests::image();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    let id = RenderViewId::try_acquire().unwrap();
    let v = views(
        &[(id, RenderTarget::Image(image.image()))],
        AdmissionPolicy::PreferTemporal,
    );
    let mut registry = crate::RenderImageTargets::default();
    registry.insert(image);
    world.insert_resource(registry);
    let private_pool = crate::gpu::TextureCache::default();
    let private = private_pool
        .acquire(
            r.context(),
            PooledTextureDescriptor::target(
                Extent2d::new(128, 128).unwrap(),
                wgpu::TextureFormat::Rgba8Unorm,
            ),
            &mut Default::default(),
        )
        .unwrap();
    let mut previous = None;
    let mut cold = 0;
    let mut warm = 0;
    for i in 0..=672 {
        let resize = i == 672;
        if resize {
            let resized =
                RenderImagePacket::new(image.image(), Extent2d::new(13, 9).unwrap()).unwrap();
            world
                .resource_mut::<crate::RenderImageTargets>()
                .insert(resized);
        }
        let scale = [1., 0.75, 0.5][i / 8 % 3];
        world.insert_resource(HostResolution {
            main_image: Some(image.image()),
            density: Some((scale, 1.)),
            ..Default::default()
        });
        let mut b = RenderFrameBuilder::new(source, i as u64 + 1, &v);
        b.add_image_targets(world.resource());
        let output = r.render_frame(&world, &b.build().unwrap(), &[]).unwrap();
        if readback {
            let timeout = std::time::Duration::from_secs(10);
            crate::gpu::poll_gpu(r.context(), None, timeout).unwrap();
            if i > 0 && !resize {
                let t = trace.borrow();
                let bytes = audit
                    .read_texture(r.context(), t.read.as_ref().unwrap(), timeout)
                    .unwrap();
                // Positive integers through 672 are exactly representable in binary16.
                let expected = (((i as f32).to_bits() - (112 << 23)) >> 13) as u16;
                assert_eq!(
                    bytes
                        .as_chunks::<8>()
                        .0
                        .iter()
                        .filter(|p| u16::from_le_bytes([p[0], p[1]]) == expected)
                        .count(),
                    64,
                    "frame {i}"
                );
            }
        }
        r.poll_gpu().unwrap();
        let ids = r.resources.history_ids_for_test(id);
        if i == 0 {
            assert_eq!(ids.len(), 9);
            allocated = ids;
        } else if resize {
            assert!(ids.is_disjoint(&allocated));
        } else {
            assert_eq!(ids, allocated);
        }
        assert_eq!(
            output.report.targets[0].packet.history_outcome(),
            Some(true)
        );
        let report = r.admission_reports()[0];
        assert!(report.bytes <= limit && report.resident_peak_bytes >= report.bytes);
        assert!(report.resident_peak_bytes >= private.descriptor().backing_bytes(false) + 3072);
        match i {
            0 => cold = report.bytes,
            1 => {
                warm = report.bytes;
                assert_eq!(warm, cold);
            }
            672 => assert!(report.bytes > cold),
            _ => assert_eq!(report.bytes, warm),
        }
        let plan = trace.borrow().plans[i];
        let reset = i == 0 || resize;
        assert_eq!(
            plan.reset,
            if reset {
                crate::gpu::TemporalReset::ALL
            } else {
                crate::gpu::TemporalReset::NONE
            }
        );
        assert_eq!(plan.sampling.previous, if reset { None } else { previous });
        let point = plan.sampling.current;
        assert_eq!(
            point.phase_index,
            if resize {
                0
            } else {
                i as u32 % point.phase_count
            }
        );
        assert_eq!(
            point.resolution.render_rect.physical_width,
            (8. * scale) as u32
        );
        assert_eq!(point.resolution.render_allocation, image.extent());
        previous = Some(point);
    }
    let t = trace.borrow();
    for (index, (current, prior)) in t.colors[..672].iter().enumerate() {
        assert_eq!(*current, t.colors[index % 3].0);
        if index > 0 {
            assert_eq!(prior.as_ref(), Some(&t.colors[index - 1].0));
        }
    }
    for i in 0..3 {
        assert_ne!(t.colors[i].0, t.colors[(i + 1) % 3].0);
        assert_ne!(t.colors[i].0, t.colors[672].0);
    }
}

#[test]
fn e17_missing_kernel_rejects_strict_before_acquire_and_elides_identity() {
    let mut r = super::admission_tests::renderer();
    r.passes_mut()
        .register_view_pass(ViewPipelineId::RENDER_3D, Scene { exposure: true })
        .unwrap();
    let world = World::new();
    let image = super::admission_tests::image();
    let id = RenderViewId::try_acquire().unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    for policy in [AdmissionPolicy::Strict, AdmissionPolicy::PreferTemporal] {
        let v = views(&[(id, RenderTarget::Image(image.image()))], policy);
        let mut b = RenderFrameBuilder::new(source, 1, &v);
        b.add_image(image);
        let frame = b.build().unwrap();
        let input = RenderInput::capture(&world, frame.packets()[0].clone());
        let mut acquired = false;
        let (prepared, ()) = r
            .prepare_with_acquire(
                &world,
                &[(&input, None)],
                Some(&frame),
                None,
                (None, &mut None),
                |_, _| {
                    acquired = true;
                    Ok::<_, ()>(())
                },
            )
            .unwrap();
        let prepared = prepared.unwrap();
        if policy == AdmissionPolicy::Strict {
            assert!(
                matches!(prepared,Err(WgpuRenderError::Admission { view, reason:crate::gpu::FallbackReason::IncompatiblePass }) if view==id)
            );
            assert!(!acquired && r.admission_reports().is_empty());
        } else {
            let job = prepared.unwrap();
            let graph = job.active_plans[0].plan.graph().unwrap();
            assert!(acquired);
            assert!(
                graph
                    .graph
                    .passes()
                    .iter()
                    .all(|p| !matches!(p.node, FrameNode::Reconstruct { .. }))
            );
            assert_eq!(
                r.admission_reports()[0].resolved.reconstruction,
                ReconstructionMode::Identity
            );
            assert_eq!(
                r.admission_reports()[0].reason,
                Some(crate::gpu::FallbackReason::IncompatiblePass)
            );
            let packet = job.jobs[0].0.packet().clone();
            r.cancel_extraction();
            assert_eq!(packet.history_outcome(), Some(false));
        }
    }
}
