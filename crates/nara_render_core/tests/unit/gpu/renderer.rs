use super::*;
use crate::{
    Extent2d, ExtractedViews, RenderFrameTarget, RenderImage2d, RenderImagePacket, RenderTarget,
    RenderTargetDependency,
    gpu::post_process::{BloomMode, HdrSettings, ToneMapping},
};

impl Renderer {
    fn compile_frame_plan(
        &mut self,
        world: &World,
        frame: &RenderInput,
        format: wgpu::TextureFormat,
    ) -> Result<TargetPlan, WgpuRenderError> {
        self.compile_target_plan(
            world,
            frame,
            format,
            None,
            FrameRequirements::inspect(world, frame, &self.context, &self.passes),
        )
    }
}

#[test]
fn surface_texture_budget_honors_explicit_idle_ceiling() {
    let mut budget = RenderMemoryBudget::default();
    let hd = 1920 * 1080;
    let uhd = 3840 * 2160;
    assert_eq!(budget.for_surfaces(hd), budget.idle_texture_budget_bytes);
    assert_eq!(budget.for_surfaces(uhd), budget.idle_texture_budget_bytes);
    let desktop = RenderMemoryBudget::desktop();
    assert_eq!(
        desktop.for_surfaces(hd),
        RenderMemoryBudget::DEFAULT_IDLE_BUDGET_BYTES
    );
    assert_eq!(desktop.for_surfaces(uhd), uhd * 128);
    assert_eq!(
        desktop.for_surfaces(u64::MAX),
        desktop.idle_texture_budget_bytes
    );
    budget.idle_texture_budget_bytes = 512 << 20;
    assert_eq!(budget.for_surfaces(uhd), 512 << 20);
    budget.idle_texture_budget_bytes = 0;
    assert_eq!(budget.for_surfaces(0), 0);
}

#[test]
fn render_input_defaults_hdr_by_view_dimension_and_preserves_camera_overrides() {
    let extent = Extent2d::new(4, 4).unwrap();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let two_d = window_camera_packet(extent, None, Color::BLACK, camera);
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(crate::ExtractedView {
        target: RenderTarget::Image(image.image()),
        mapping: crate::ViewMapping3d::new(nara_core::Mat4::IDENTITY)
            .unwrap()
            .into(),
        ..two_d.views()[0]
    });
    let three_d = crate::build_image_render_frame_packet(
        crate::RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
        image,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        RenderInput::capture(&world, two_d.clone())
            .camera_post_process(0)
            .tone_mapping,
        ToneMapping::None
    );
    assert_eq!(
        RenderInput::capture(&world, three_d.clone())
            .camera_post_process(0)
            .tone_mapping,
        ToneMapping::AgX
    );
    world.entity_mut(camera).insert(HdrSettings::aces());
    for packet in [&two_d, &three_d] {
        assert_eq!(
            RenderInput::capture(&world, packet.clone())
                .camera_post_process(0)
                .tone_mapping,
            ToneMapping::Aces
        );
    }
    world.entity_mut(camera).insert(HdrSettings::pbr_neutral());
    for packet in [two_d, three_d] {
        assert_eq!(
            RenderInput::capture(&world, packet)
                .camera_post_process(0)
                .tone_mapping,
            ToneMapping::PbrNeutral
        );
    }
}

#[test]
fn camera_optics_and_color_grading_activity_rules_are_ssot() {
    use crate::gpu::post_process::{
        ChromaticAberrationSettings, ColorGradingSettings, FilmGrainSettings,
        LensDistortionSettings,
    };

    assert!(!ColorGradingSettings::default().is_active());
    assert!(
        ColorGradingSettings {
            hue_shift: 15.0,
            ..Default::default()
        }
        .is_active()
    );
    assert!(
        ColorGradingSettings {
            lift: nara_core::Vec3::new(0.1, 0.0, 0.0),
            ..Default::default()
        }
        .is_active()
    );
    assert!(
        ColorGradingSettings {
            gamma: nara_core::Vec3::new(1.0, 1.5, 1.0),
            ..Default::default()
        }
        .is_active()
    );
    assert!(
        ColorGradingSettings {
            gain: nara_core::Vec3::new(1.0, 1.0, 0.8),
            ..Default::default()
        }
        .is_active()
    );
    assert!(
        !ColorGradingSettings {
            enabled: false,
            hue_shift: 90.0,
            ..Default::default()
        }
        .is_active()
    );
    assert!(
        !ColorGradingSettings {
            hue_shift: f32::NAN,
            lift: nara_core::Vec3::splat(f32::NAN),
            gamma: nara_core::Vec3::splat(f32::NAN),
            gain: nara_core::Vec3::splat(f32::NAN),
            ..Default::default()
        }
        .is_active()
    );

    assert!(!LensDistortionSettings::default().is_active());
    assert!(
        LensDistortionSettings {
            intensity: -0.25,
            ..Default::default()
        }
        .is_active()
    );
    assert!(
        LensDistortionSettings {
            scale: 1.2,
            ..Default::default()
        }
        .is_active()
    );
    assert!(!ChromaticAberrationSettings::default().is_active());
    assert!(
        ChromaticAberrationSettings {
            intensity: 0.2,
            ..Default::default()
        }
        .is_active()
    );
    assert!(!FilmGrainSettings::default().is_active());
    assert!(
        FilmGrainSettings {
            intensity: 0.1,
            ..Default::default()
        }
        .is_active()
    );

    let extent = Extent2d::new(8, 8).unwrap();
    let mut world = World::new();
    let camera = world.spawn_empty().id();
    let packet = window_camera_packet(extent, None, Color::BLACK, camera);
    assert!(!RenderInput::capture(&world, packet.clone()).has_camera_post_process());

    world.entity_mut(camera).insert((
        LensDistortionSettings {
            intensity: 0.3,
            ..Default::default()
        },
        ChromaticAberrationSettings {
            intensity: 0.4,
            start_offset: 0.1,
            ..Default::default()
        },
        FilmGrainSettings {
            intensity: 0.2,
            ..Default::default()
        },
    ));
    let captured = RenderInput::capture(&world, packet);
    assert!(captured.has_camera_post_process());
    let effects = captured.camera_post_process(0);
    assert!(effects.lens_distortion.is_some());
    assert!(effects.chromatic_aberration.is_some());
    assert!(effects.film_grain.is_some());
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn frame_plan_cache_reuses_plan_when_fused_grading_parameters_change() {
    use crate::gpu::{
        CompositeParameters, GradingSnapshot,
        post_process::{
            ColorGradingSettings, PostProcessInvocation, PostProcessPass, PostProcessStage,
        },
    };

    struct StubGrading;
    impl PostProcessPass for StubGrading {
        fn overwrites_viewport(&self) -> bool {
            true
        }
        fn composite_parameters(
            &self,
            world: &World,
            _: &RenderFramePacket,
            invocation: PostProcessInvocation<'_>,
        ) -> Option<CompositeParameters> {
            let settings = invocation
                .view
                .and_then(|v| world.get::<ColorGradingSettings>(v.camera_entity))
                .cloned()
                .unwrap_or_default();
            Some(CompositeParameters::ColorGrading(Arc::new(
                GradingSnapshot {
                    settings,
                    images: [None, None],
                },
            )))
        }
        fn record(
            &mut self,
            _: &mut RenderPassContext<'_>,
            _: crate::gpu::GraphPass<'_>,
        ) -> Result<(), WgpuRenderError> {
            unreachable!("fused into composite")
        }
    }

    let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
    desc.backends = wgpu::Backends::NOOP;
    desc.backend_options.noop.enable = true;
    let mut renderer = Renderer::new(GpuContext::request(wgpu::Instance::new(desc), None).unwrap());
    renderer
        .passes_mut()
        .register_post_process(
            PassId("nara.color_grading"),
            PostProcessStage::AfterToneMapping,
            StubGrading,
        )
        .unwrap();

    let extent = Extent2d::new(16, 16).unwrap();
    let mut world = World::new();
    let camera = world
        .spawn(ColorGradingSettings {
            hue_shift: 10.0,
            ..Default::default()
        })
        .id();
    let packet = window_camera_packet(extent, None, Color::BLACK, camera);
    let mut input_a = RenderInput::capture(&world, packet.clone());
    let req_a = FrameRequirements::inspect(&world, &input_a, renderer.context(), renderer.passes());
    req_a.capture_grading(&world, &mut input_a, renderer.context(), renderer.passes());
    let plan_a = renderer
        .compile_target_plan(
            &world,
            &input_a,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            None,
            req_a,
        )
        .unwrap();
    assert_eq!(renderer.plans.len(), 1);
    let CompositeParameters::ColorGrading(snap_a) = &input_a.grading[&0].parameters else {
        panic!("expected captured grading snapshot");
    };
    assert_eq!(snap_a.settings.hue_shift, 10.0);

    world
        .get_mut::<ColorGradingSettings>(camera)
        .unwrap()
        .hue_shift = 90.0;
    let mut input_b = RenderInput::capture(&world, packet);
    let req_b = FrameRequirements::inspect(&world, &input_b, renderer.context(), renderer.passes());
    req_b.capture_grading(&world, &mut input_b, renderer.context(), renderer.passes());
    let plan_b = renderer
        .compile_target_plan(
            &world,
            &input_b,
            wgpu::TextureFormat::Rgba8UnormSrgb,
            None,
            req_b,
        )
        .unwrap();
    assert_eq!(
        renderer.plans.len(),
        1,
        "float grading changes must hit FramePlanCache without recompiling"
    );
    assert!(std::ptr::eq(
        plan_a.graph().unwrap(),
        plan_b.graph().unwrap()
    ));
    let CompositeParameters::ColorGrading(snap_b) = &input_b.grading[&0].parameters else {
        panic!("expected captured grading snapshot");
    };
    assert_eq!(snap_b.settings.hue_shift, 90.0);
}

#[test]
fn same_frame_retry_skips_consumers_of_replaced_or_retired_images() {
    let mut world = World::new();
    let image = |size| {
        RenderImagePacket::new(
            RenderImage2d::allocate_handle().unwrap(),
            Extent2d::new(size, size).unwrap(),
        )
        .unwrap()
    };
    let (producer, consumer, unrelated) = (image(8), image(8), image(8));
    let mut targets = crate::RenderImageTargets::default();
    for target in [producer, consumer, unrelated] {
        targets.insert(target);
    }
    targets.add_dependency(RenderTargetDependency {
        producer: producer.image(),
        consumer: RenderTarget::Image(consumer.image()),
    });
    world.insert_resource(targets);
    let views = ExtractedViews::default();
    let mut builder = crate::RenderFrameBuilder::new(
        crate::RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    builder.add_image_targets(world.resource::<crate::RenderImageTargets>());
    let frame = builder.build().unwrap();
    let inputs: Vec<_> = frame
        .packets()
        .iter()
        .map(|packet| RenderInput::capture(&world, packet.clone()))
        .collect();
    let jobs: Vec<_> = inputs.iter().map(|input| (input, None)).collect();
    let selected = HashSet::from([consumer.image(), unrelated.image()]);
    assert_eq!(
        retry_jobs(&world, &jobs, &selected, &mut HashSet::new()).len(),
        3
    );
    world
        .resource_mut::<crate::RenderImageTargets>()
        .remove(producer.image());
    for replace in [false, true] {
        if replace {
            world
                .resource_mut::<crate::RenderImageTargets>()
                .insert(producer);
        }
        let mut deferred = HashSet::new();
        let ready = retry_jobs(&world, &jobs, &selected, &mut deferred);
        assert_eq!(
            deferred,
            HashSet::from([
                RenderTarget::Image(producer.image()),
                RenderTarget::Image(consumer.image())
            ])
        );
        assert_eq!(ready.len(), 1);
        assert_eq!(
            ready[0].0.packet().target(),
            RenderFrameTarget::Image(unrelated)
        );
    }
}

use crate::{
    RenderFrameBuilder, RenderFrameSourceGeneration,
    gpu::{BloomSettings, RenderPass, RenderPassContext, WgpuNativeWorkStats},
    graph::PassId,
};
use nara_window::{Window, WindowResolution};
use std::{cell::Cell, rc::Rc, sync::mpsc, time::Duration};

fn gpu() -> Renderer {
    Renderer::new(crate::prepare_tests::gpu::shared_gpu(None))
}

fn window_camera_packet(
    extent: Extent2d,
    canvas: Option<crate::WorldCanvas>,
    clear: Color,
    camera_entity: nara_ecs::Entity,
) -> RenderFramePacket {
    let window = Window::new(
        "test target",
        WindowResolution::new(extent.width, extent.height),
    );
    let scene_extent = canvas.map_or(extent, crate::WorldCanvas::extent);
    let viewport = crate::ViewportRect::from_extent(scene_extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(crate::ExtractedView {
        view_layers: Default::default(),
        id: crate::RenderViewId::try_acquire().unwrap(),
        camera_entity,
        target: RenderTarget::Window(window.id),
        order: 0,
        viewport,
        mapping: crate::ViewMapping2d::orthographic(nara_core::Mat3::IDENTITY, 2.0, viewport)
            .unwrap()
            .into(),
        load: crate::ViewLoadOp::Clear(clear),
    });
    crate::frame::build_render_frame_packet_for_source(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        Some(window.id),
        [&window],
        &views,
        None,
        canvas,
    )
    .unwrap()
    .unwrap()
}

fn size(extent: Extent2d) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width: extent.width,
        height: extent.height,
        depth_or_array_layers: 1,
    }
}

fn wait(device: &wgpu::Device, submission: Option<wgpu::SubmissionIndex>) {
    let _ = device.poll(wgpu::PollType::Wait {
        submission_index: submission,
        timeout: Some(Duration::from_secs(10)),
    });
}

fn copy_to_readback(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    extent: Extent2d,
) -> (wgpu::Buffer, wgpu::SubmissionIndex) {
    let row_bytes = extent.width * 4;
    let align = wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let padded_row = row_bytes.div_ceil(align) * align;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("whitebox test readback"),
        size: u64::from(padded_row) * u64::from(extent.height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&Default::default());
    encoder.copy_texture_to_buffer(
        texture.as_image_copy(),
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded_row),
                rows_per_image: Some(extent.height),
            },
        },
        size(extent),
    );
    (buffer, queue.submit([encoder.finish()]))
}

fn read_pixels(
    device: &wgpu::Device,
    buffer: wgpu::Buffer,
    submission: wgpu::SubmissionIndex,
    extent: Extent2d,
) -> Vec<[u8; 4]> {
    let (tx, rx) = mpsc::channel();
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |r| tx.send(r).unwrap());
    wait(device, Some(submission));
    rx.recv_timeout(Duration::from_secs(10)).unwrap().unwrap();
    let row_stride = (buffer.size() / u64::from(extent.height)) as usize;
    buffer
        .slice(..)
        .get_mapped_range()
        .unwrap()
        .chunks_exact(row_stride)
        .flat_map(|row| row[..extent.width as usize * 4].as_chunks::<4>().0.iter())
        .copied()
        .collect()
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn busy_two_image_batch_preserves_idle_textures_and_skips_uploads() {
    struct UploadOverlay {
        buffer: wgpu::Buffer,
        descriptors: [PooledTextureDescriptor; 2],
        prepares: Rc<Cell<usize>>,
        aborts: Rc<Cell<usize>>,
        prepared: Option<RenderFrameTarget>,
    }

    impl RenderPass for UploadOverlay {
        fn prepare(&mut self, _: &World, frame: &RenderFramePacket) {
            self.prepares.set(self.prepares.get() + 1);
            self.prepared = Some(frame.target());
        }

        fn abort_frame(&mut self) {
            self.aborts.set(self.aborts.get() + 1);
            self.prepared = None;
        }

        fn scratch_textures(
            &self,
            _: &GpuContext,
            _: &World,
            _: &RenderFramePacket,
            _: Extent2d,
            _: wgpu::TextureFormat,
        ) -> Vec<PooledTextureDescriptor> {
            assert_eq!(self.prepares.get(), 0);
            self.descriptors.to_vec()
        }

        fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            assert_eq!(self.prepared.take(), Some(context.frame.target()));
            context.write_buffer(&self.buffer, 0, &[1, 2, 3, 4]);
            Ok(())
        }
    }

    let extent = Extent2d::new(8, 8).unwrap();
    let views = ExtractedViews::default();
    let mut builder = RenderFrameBuilder::new(
        RenderFrameSourceGeneration::try_acquire().unwrap(),
        1,
        &views,
    );
    for _ in 0..2 {
        builder.add_image(
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap(),
        );
    }
    let batch = builder.build().unwrap();

    const TEST_ACTIVE_CAP: usize = 16;
    let mut world = World::new();
    world.insert_resource(RenderMemoryBudget {
        max_active_textures: Some(TEST_ACTIVE_CAP),
        ..Default::default()
    });
    let mut renderer = gpu();
    renderer
        .resources
        .textures
        .set_max_active(Some(TEST_ACTIVE_CAP));
    let gpu = renderer.context().clone();
    let device = gpu.device();
    let output = PooledTextureDescriptor::target(extent, WgpuImageOutput::FORMAT);
    let scratch = PooledTextureDescriptor::target(extent, wgpu::TextureFormat::Rgba8Unorm);
    let upload = PooledTextureDescriptor {
        usage: scratch.usage | wgpu::TextureUsages::COPY_DST,
        ..scratch
    };
    let held_descriptor =
        PooledTextureDescriptor::target(Extent2d::new(1, 1).unwrap(), WgpuImageOutput::FORMAT);
    let mut cache_work = WgpuNativeWorkStats::default();
    let mut held: Vec<_> = (0..TEST_ACTIVE_CAP - 4)
        .map(|_| {
            renderer
                .resources
                .textures
                .acquire(&gpu, held_descriptor, &mut cache_work)
                .unwrap()
        })
        .collect();
    // Four leases are available. The two outputs, one reusable scratch and two upload
    // scratches need five. The first target could take all three of these idle textures.
    let idle = [output, scratch, upload].map(|descriptor| {
        renderer
            .resources
            .textures
            .acquire(&gpu, descriptor, &mut cache_work)
            .unwrap()
    });
    drop(idle);
    let cache = renderer.texture_cache_stats();
    assert_eq!(cache.idle, 3);

    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("batch upload sentinel"),
        size: 4,
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let prepares = Rc::new(Cell::new(0));
    let aborts = Rc::new(Cell::new(0));
    renderer
        .passes_mut()
        .register_overlay(
            PassId("test.upload"),
            UploadOverlay {
                buffer: buffer.clone(),
                descriptors: [scratch, upload],
                prepares: Rc::clone(&prepares),
                aborts: Rc::clone(&aborts),
                prepared: None,
            },
        )
        .unwrap();

    assert!(matches!(
        renderer.render_frame(&world, &batch, &[]),
        Err(WgpuRenderError::TargetsBusy)
    ));
    assert_eq!(aborts.get(), 1);
    assert_eq!(renderer.texture_cache_stats(), cache);
    assert_eq!(prepares.get(), 0);
    gpu.queue().submit([]);
    let (mapped, received) = mpsc::channel();
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| {
            mapped.send(result).unwrap()
        });
    wait(device, None);
    received
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert_eq!(&*buffer.slice(..).get_mapped_range().unwrap(), &[0; 4]);
    buffer.unmap();

    drop(held.pop().unwrap());
    let retry = renderer.render_frame(&world, &batch, &[]).unwrap();
    assert_eq!(retry.images.len(), 2);
    assert_eq!(prepares.get(), 2);
    assert_eq!(
        retry.report.work.issued_buffer_write_calls,
        if cfg!(feature = "gpu-resource-stats") {
            2
        } else {
            0
        }
    );
    assert_eq!(retry.report.work.created_texture_calls, 2);
    wait(device, Some(retry.report.submission));
    renderer.check_errors().unwrap();
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn offscreen_bloom_pool_reuses_separate_4k_and_5k_working_sets() {
    let context = gpu().context().clone();
    let sample_extent = Extent2d::new(1, 1).unwrap();
    for (width, height, frames) in [(3840, 2160, 2), (5120, 2880, 1)] {
        let extent = Extent2d::new(width, height).unwrap();
        let image =
            RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
        let mut world = World::new();
        let camera = world
            .spawn(BloomSettings {
                enabled: true,
                soft_knee: 0.0,
                mode: BloomMode::Classic,
                threshold: 0.25,
                intensity: 1.0,
                radius: 8.0,
            })
            .id();
        let packet = window_camera_packet(extent, None, Color::rgb(0.5, 0.0, 0.0), camera);
        let input = RenderInput::capture(&world, packet.with_image_target(image).unwrap());
        let mut renderer = Renderer::new(context.clone());

        for expected_creates in [4, 0] {
            let mut intermediate_leases = Vec::new();
            let mut outputs = Vec::new();
            for frame in 0..frames {
                let (output, report) = renderer.render_to_image(&world, &input).unwrap();
                assert_eq!(
                    report.work.created_texture_calls, expected_creates,
                    "{width}x{height} frame {frame}"
                );
                if frame + 1 < frames {
                    wait(context.device(), Some(report.submission));
                    renderer.poll_gpu().unwrap();
                    // Keep the first working set leased even if its producer finishes before
                    // the next render polls WGPU.
                    let mut work = WgpuNativeWorkStats::default();
                    let plan = renderer
                        .compile_frame_plan(&world, &input, WgpuImageOutput::FORMAT)
                        .unwrap();
                    intermediate_leases.extend(
                        plan.graph()
                            .unwrap()
                            .graph
                            .slot_descriptors()
                            .iter()
                            .map(|&descriptor| {
                                renderer
                                    .resources
                                    .textures
                                    .acquire(&context, descriptor, &mut work)
                                    .unwrap()
                            }),
                    );
                    assert_eq!(work.created_texture_calls, 0);
                }
                outputs.push(output);
            }
            for held in outputs.windows(2) {
                assert_ne!(held[0].native_texture(), held[1].native_texture());
            }
            for output in outputs {
                let (readback, sampled) = copy_to_readback(
                    context.device(),
                    context.queue(),
                    output.native_texture().unwrap(),
                    sample_extent,
                );
                context.queue().on_submitted_work_done(move || drop(output));
                let pixel = read_pixels(context.device(), readback, sampled, sample_extent)[0];
                assert!(pixel[0].abs_diff(225) <= 1 && pixel[1..] == [0, 0, 255]);
            }
            drop(intermediate_leases);
            wait(context.device(), None);
            renderer.poll_gpu().unwrap();
            assert_eq!(
                renderer.texture_cache_stats().idle,
                frames * 4,
                "{width}x{height}"
            );
        }
    }
}

#[test]
#[ignore = "requires a native WGPU adapter"]
fn feature_pipeline_records_sorted_callbacks_and_distinct_fullscreen_targets() {
    use crate::gpu::{
        ComputeFeatureSpec, DepthUsage, FEATURE_DEPTH, FeaturePipeline, FullscreenEffectSpec,
        GeometryFeatureSpec, GraphResourceKey, RenderGraphPassKind, RenderPhase::*,
    };
    use std::sync::Mutex;
    let mut renderer = gpu();
    let extent = Extent2d::new(16, 16).unwrap();
    let mut world = World::new();
    let pipeline = crate::ViewPipelineId::new("test.features");
    let camera = world.spawn(pipeline).id();
    let packet = window_camera_packet(extent, None, Color::BLACK, camera);
    let image = RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), extent).unwrap();
    let mut views = ExtractedViews::default();
    views.push(crate::ExtractedView {
        target: RenderTarget::Image(image.image()),
        ..packet.views()[0]
    });
    let mut features = FeaturePipeline::default();
    let events = Arc::new(Mutex::new(Vec::new()));
    let aux = GraphResourceKey::new("test", "storage");
    let counter = GraphResourceKey::new("test", "counter");
    let buffer = crate::gpu::ComputeBuffer::new(
        renderer.context(),
        "nara_feature_counter",
        4,
        wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
    )
    .unwrap();
    features.storage(counter, buffer.clone()).unwrap();
    assert!(features.storage(counter, buffer.clone()).is_err());
    let device = renderer.context().device();
    let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("nara_feature_test"),
        source: wgpu::ShaderSource::Wgsl(
            "
            @group(0) @binding(0) var<storage, read_write> counter: u32;
            @group(0) @binding(1) var image: texture_storage_2d<rgba8unorm, write>;
            @compute @workgroup_size(1) fn main() {
                counter += 1u;
                textureStore(image, vec2i(0), vec4f(1.0));
            }"
            .into(),
        ),
    });
    let dispatch = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some("nara_feature_test"),
        layout: None,
        module: &module,
        entry_point: Some("main"),
        compilation_options: Default::default(),
        cache: None,
    });
    let color = GraphResourceKey::SCENE_COLOR;
    let log = events.clone();
    features
        .fullscreen(
            FullscreenEffectSpec::after("grade", Transparent)
                .depth()
                .aux(aux),
            move |ctx, r| {
                log.lock().unwrap().push("grade");
                assert!(r.has_read(FEATURE_DEPTH) && r.has_read(aux));
                assert_ne!(r.read(color)?.allocation_id, r.write(color)?.allocation_id);
                assert_eq!(ctx.target.view, r.write(color)?.target.view);
                ctx.clear(Color::BLACK);
                Ok(())
            },
        )
        .unwrap();
    let log = events.clone();
    features
        .geometry(
            GeometryFeatureSpec::new("draw", Opaque)
                .depth(DepthUsage::Write)
                .read(counter)
                .read(aux),
            move |ctx, r| {
                log.lock().unwrap().push("draw");
                assert_eq!(
                    r.write(FEATURE_DEPTH)?.target.format,
                    wgpu::TextureFormat::Depth32Float
                );
                assert!(r.has_read(aux));
                assert_eq!(
                    ctx.view_depth().unwrap().view,
                    r.write(FEATURE_DEPTH)?.target.view
                );
                assert_eq!(r.storage(counter)?.size(), 4);
                ctx.clear(Color::BLACK);
                Ok(())
            },
        )
        .unwrap();
    let log = events.clone();
    features
        .compute(
            ComputeFeatureSpec::before("seed", Opaque)
                .read(counter)
                .write_buffer(counter)
                .write(aux, wgpu::TextureFormat::Rgba8Unorm),
            move |ctx, r| {
                log.lock().unwrap().push("seed");
                let group = ctx.device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("nara_feature_test"),
                    layout: &dispatch.get_bind_group_layout(0),
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: r.storage(counter)?.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(r.write(aux)?.target.view),
                        },
                    ],
                });
                crate::gpu::dispatch_compute(
                    ctx.encoder,
                    Some("nara_feature_test"),
                    &dispatch,
                    &group,
                    [1; 3],
                );
                assert!(
                    r.write(aux)?
                        .target
                        .view
                        .texture()
                        .usage()
                        .contains(wgpu::TextureUsages::STORAGE_BINDING)
                );
                Ok(())
            },
        )
        .unwrap();
    renderer
        .passes_mut()
        .register_view_pass(pipeline, features)
        .unwrap();
    let source = RenderFrameSourceGeneration::try_acquire().unwrap();
    for frame in 1..=2 {
        let packet = crate::build_image_render_frame_packet(source, frame, &views, image)
            .unwrap()
            .unwrap();
        let target = packet.target();
        let (_, report) = renderer
            .render_to_image(&world, &RenderInput::capture(&world, packet))
            .unwrap();
        assert_eq!(
            std::mem::take(&mut *events.lock().unwrap()),
            ["seed", "draw", "grade"]
        );
        let bytes = crate::gpu::readback_compute_buffer(
            renderer.context(),
            &buffer,
            Duration::from_secs(10),
        )
        .unwrap();
        assert_eq!(bytes, (frame as u32).to_le_bytes());
        renderer.check_errors().unwrap();
        let info = report.graph_inspection(target).unwrap();
        assert_eq!(info.passes.len(), report.pass_count(target));
        let kinds: Vec<_> = info
            .passes
            .iter()
            .filter(|p| ["seed", "draw", "grade"].contains(&p.name))
            .map(|p| p.kind)
            .collect();
        assert_eq!(
            kinds,
            [
                RenderGraphPassKind::Compute,
                RenderGraphPassKind::Geometry,
                RenderGraphPassKind::Fullscreen
            ]
        );
    }
}

#[test]
fn frame_plan_cache_keeps_nine_plus_targets_hot_and_evicts_lru() {
    let mut cache = FramePlanCache::<u32>::default();
    let targets = 12_u32;
    for target in 0..targets {
        assert!(cache.get(&target).is_none());
        cache.insert(Arc::new(target), Arc::new(target));
    }
    assert_eq!(cache.len(), targets as usize);

    // Repeatedly alternating 12 (> 8) targets hits 100% without thrashing.
    for _ in 0..5 {
        for target in 0..targets {
            let hit = cache.get(&target);
            assert_eq!(hit.as_deref(), Some(&target));
        }
    }

    // Fill to the minimum default capacity (32), touch target 0 (making it MRU),
    // and insert one more plan; target 1 (the true LRU) must be evicted while target 0 stays hot.
    for target in targets..(PLAN_CACHE_MIN_CAPACITY as u32) {
        cache.insert(Arc::new(target), Arc::new(target));
    }
    assert_eq!(cache.len(), PLAN_CACHE_MIN_CAPACITY);
    assert_eq!(cache.get(&0).as_deref(), Some(&0));
    cache.insert(Arc::new(999), Arc::new(999));
    assert_eq!(cache.len(), PLAN_CACHE_MIN_CAPACITY);
    assert_eq!(cache.get(&0).as_deref(), Some(&0));
    assert!(cache.get(&1).is_none());

    // Larger active submissions grow capacity so all active targets remain cached.
    let mut wide = FramePlanCache::<u32>::default();
    let active = 40_u32;
    wide.ensure_capacity(active as usize);
    for target in 0..active {
        wide.insert(Arc::new(target), Arc::new(target));
    }
    for _ in 0..3 {
        for target in 0..active {
            assert_eq!(wide.get(&target).as_deref(), Some(&target));
        }
    }
}

#[test]
fn pre_record_error_aborts_frame_and_discards_caches_when_invalidated() {
    struct LifecycleProbe {
        aborts: Rc<Cell<usize>>,
        clears: Rc<Cell<usize>>,
    }

    impl RenderPass for LifecycleProbe {
        fn abort_frame(&mut self) {
            self.aborts.set(self.aborts.get() + 1);
        }

        fn clear_caches(&mut self) {
            self.clears.set(self.clears.get() + 1);
        }

        fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
            Ok(())
        }
    }

    struct Harness {
        passes: RenderPassRegistry,
        signal: Option<WgpuRenderError>,
        discard_calls: usize,
    }

    let aborts = Rc::new(Cell::new(0));
    let clears = Rc::new(Cell::new(0));
    let mut passes = RenderPassRegistry::default();
    passes
        .register_overlay(
            PassId("test.pre_record_lifecycle"),
            LifecycleProbe {
                aborts: Rc::clone(&aborts),
                clears: Rc::clone(&clears),
            },
        )
        .unwrap();

    let mut harness = Harness {
        passes,
        signal: None,
        discard_calls: 0,
    };

    // Recoverable planning failure (TargetsBusy) still aborts pass frame state without wiping caches.
    let error = finish_pre_record_error(
        &mut harness,
        WgpuRenderError::TargetsBusy,
        |h| h.passes.abort_frame(),
        |h| h.signal.take().map_or(Ok(()), Err),
        |h| {
            h.discard_calls += 1;
            h.passes.clear_caches(crate::gpu::GpuEpoch::next().unwrap());
        },
    );
    assert!(matches!(error, WgpuRenderError::TargetsBusy));
    assert_eq!(aborts.get(), 1);
    assert_eq!(harness.discard_calls, 0);
    assert_eq!(clears.get(), 0);

    // Recoverable error superseded by a DeviceLost signal aborts AND discards caches.
    harness.signal = Some(WgpuRenderError::DeviceLost);
    let error = finish_pre_record_error(
        &mut harness,
        WgpuRenderError::TargetsBusy,
        |h| h.passes.abort_frame(),
        |h| h.signal.take().map_or(Ok(()), Err),
        |h| {
            h.discard_calls += 1;
            h.passes.clear_caches(crate::gpu::GpuEpoch::next().unwrap());
        },
    );
    assert!(matches!(error, WgpuRenderError::DeviceLost));
    assert_eq!(aborts.get(), 2);
    assert_eq!(harness.discard_calls, 1);
    assert_eq!(clears.get(), 1);

    // Prewarm/pipeline preparation Device error aborts AND discards caches.
    let error = finish_pre_record_error(
        &mut harness,
        WgpuRenderError::Device("out of memory".into()),
        |h| h.passes.abort_frame(),
        |h| h.signal.take().map_or(Ok(()), Err),
        |h| {
            h.discard_calls += 1;
            h.passes.clear_caches(crate::gpu::GpuEpoch::next().unwrap());
        },
    );
    assert!(matches!(error, WgpuRenderError::Device(_)));
    assert_eq!(aborts.get(), 3);
    assert_eq!(harness.discard_calls, 2);
    assert_eq!(clears.get(), 2);
}

#[cfg(not(feature = "gpu-timestamps"))]
#[test]
#[ignore = "requires a native Vulkan adapter with timestamps"]
fn disabled_profiler_shared_device_has_zero_queries() {
    use crate::prepare_tests::gpu::{instance_descriptor, request_shared_gpu};
    let requested = if cfg!(feature = "timestamp-support") {
        "0"
    } else {
        "1"
    };
    if std::env::var_os("NARA_RENDER_STATS").as_deref() != Some(std::ffi::OsStr::new(requested)) {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "disabled_profiler_shared_device_has_zero_queries",
            ])
            .env("NARA_RENDER_STATS", requested)
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let external = request_shared_gpu(
        instance_descriptor(Some(wgpu::Backends::VULKAN)),
        Some(wgpu::Features::TIMESTAMP_QUERY),
    )
    .unwrap();
    let gpu = external.context();
    assert!(
        gpu.device()
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY)
    );
    let renderer = Renderer::new(gpu);
    let device = renderer.context().device();
    assert_eq!(device.get_internal_counters().hal.query_sets.read(), 0);
    // Positive control ensures the test is actually observing the HAL counter.
    let probe = device.create_query_set(&wgpu::QuerySetDescriptor {
        label: None,
        ty: wgpu::QueryType::Timestamp,
        count: 2,
    });
    assert_eq!(device.get_internal_counters().hal.query_sets.read(), 1);
    drop(probe);
    #[cfg(feature = "timestamp-support")]
    {
        let mut renderer = renderer;
        let reads = crate::gpu::device::STATS_READS.get();
        assert!(reads > 0);
        let frame = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &ExtractedViews::default(),
        )
        .build()
        .unwrap();
        let world = World::new();
        for _ in 0..8 {
            renderer.render_frame(&world, &frame, &[]).unwrap();
        }
        assert_eq!(crate::gpu::device::STATS_READS.get(), reads);
    }
}

#[cfg(feature = "gpu-resource-stats")]
#[test]
fn stale_packet_redraw_and_post_rollback_keep_extraction_key() {
    nara_app::with_telemetry!({
        use nara_app::{App, FixedTime, RuntimeGeneration, RuntimeTelemetry};
        let mut app = App::new();
        app.add_plugins(crate::RenderPlugin::default()).unwrap();
        app.update_with_delta(Duration::ZERO).unwrap();
        let world = app.world();
        let generation = *world.resource::<RuntimeGeneration>();
        let expected = world.resource::<RuntimeTelemetry>().frame.unwrap();
        let views = world.resource::<ExtractedViews>();
        let mut builder = RenderFrameBuilder::new(generation.into(), 77, views);
        builder.add_image(
            RenderImagePacket::new(
                RenderImage2d::allocate_handle().unwrap(),
                Extent2d::new(4, 4).unwrap(),
            )
            .unwrap(),
        );
        let frame = builder.build().unwrap();
        let check = |world: &World| {
            assert_eq!(
                RenderInput::capture_batch(world, &frame)[0].frame_key,
                Some(expected)
            );
        };
        check(world);
        app.step_fixed_simulation_batch(
            FixedTime::DEFAULT_TIMESTEP,
            std::num::NonZeroU32::new(3).unwrap(),
        )
        .unwrap();
        assert_ne!(
            app.world().resource::<RuntimeTelemetry>().frame,
            Some(expected)
        );
        check(app.world());
        app.update_with_delta(Duration::ZERO).unwrap();
        check(app.world());
    });
}

#[cfg(feature = "gpu-resource-stats")]
#[test]
#[ignore = "requires a native Vulkan adapter and nara_app/telemetry"]
fn shared_world_renderers_and_live_pool_during_allocator_throttle() {
    nara_app::with_telemetry!({
        use nara_app::{App, RuntimeInstance, RuntimeTelemetry};
        use nara_telemetry::{Measurement, ReasonCode};
        let mut runtime = RuntimeInstance::start(App::new()).unwrap();
        let mut a = gpu();
        let b = Renderer::new(a.context().clone());
        let c = gpu();
        assert_ne!(a.context().epoch(), c.context().epoch());
        let generation = runtime.generation();
        let views = ExtractedViews::default();
        let frame = |index| {
            let mut builder = RenderFrameBuilder::new(generation.into(), index, &views);
            builder.add_image(
                RenderImagePacket::new(
                    RenderImage2d::allocate_handle().unwrap(),
                    Extent2d::new(8, 8).unwrap(),
                )
                .unwrap(),
            );
            builder.build().unwrap()
        };
        runtime.drive(Duration::ZERO).unwrap();
        let first = a.render_frame(runtime.world(), &frame(1), &[]).unwrap();
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    b.publish_submission(world, &first.report, false);
                    assert!(world.resource::<RuntimeTelemetry>().submissions.is_empty());
                    a.publish_submission(world, &first.report, false);
                    let t = world.resource::<RuntimeTelemetry>();
                    assert_eq!(t.submissions.len(), 1);
                    b.publish_telemetry(world);
                    c.publish_telemetry(world);
                    assert_eq!(
                        world.resource::<RuntimeTelemetry>().submissions[0].2,
                        Measurement::Pending
                    );
                    b.retire_telemetry(world);
                    assert_eq!(
                        world.resource::<RuntimeTelemetry>().submissions[0].2,
                        Measurement::Pending
                    );
                })
            })
            .unwrap();
        runtime.drive(Duration::ZERO).unwrap();
        let spike = a.render_frame(runtime.world(), &frame(2), &[]).unwrap();
        let stale = a.render_frame(runtime.world(), &frame(1), &[]).unwrap();
        runtime
            .with_driver_scope(|scope| {
                scope.with_world_mut(|world| {
                    a.publish_submission(world, &spike.report, false);
                    let t = world.resource::<RuntimeTelemetry>();
                    let base = t.history[0].vram;
                    let live = t.history[1].vram;
                    assert_eq!(live.sample_age_frames, 1);
                    assert_eq!(live.allocator_reserved, base.allocator_reserved);
                    assert!(
                        live.transient_targets.value().unwrap()
                            > base.transient_targets.value().unwrap()
                    );
                    assert!(
                        live.nara_tracked_bytes.value().unwrap()
                            > base.nara_tracked_bytes.value().unwrap()
                    );
                    a.publish_submission(world, &stale.report, false);
                    a.retire_telemetry(world);
                    assert_eq!(
                        world.resource::<RuntimeTelemetry>().submissions[0].2,
                        Measurement::Expired(ReasonCode::EpochReplaced)
                    );
                })
            })
            .unwrap();
        runtime.finish().unwrap();
    });
}
