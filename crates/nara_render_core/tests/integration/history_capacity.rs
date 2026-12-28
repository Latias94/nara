use std::{cell::RefCell, rc::Rc, sync::Arc};

use nara_core::{Color, Mat3, Mat4, RenderLayerMask, Vec3};
use nara_ecs::World;
use nara_render_core::{
    Extent2d, ExtractedView, ExtractedViews, PostProcessMode, RenderFrameBuilder,
    RenderFrameSourceGeneration, RenderImage2d, RenderImagePacket, RenderTarget, RenderViewId,
    ViewLoadOp, ViewMapping2d, ViewPipelineId, ViewportRect,
    gpu::{
        GpuContext, GpuDeviceErrors, GraphResourceKey, PooledTextureDescriptor, RenderPass,
        RenderPassContext, RenderViewPass, Renderer, ViewGraph, ViewPassResources, ViewStepId,
        WgpuRenderError, begin_color_pass, wgpu,
    },
    graph::PassId,
};

const EXTENT: Extent2d = Extent2d {
    width: 4,
    height: 4,
};
const PASS: PassId = PassId("test.history_capacity");
const COLOR: &str = "test.color";
const GEOMETRY: &str = "test.geometry";

type HistoryObservations = Rc<RefCell<Vec<(RenderTarget, &'static str, bool)>>>;

struct HistoryPass {
    requests: Vec<&'static str>,
    skip_geometry_write: Option<RenderTarget>,
    records: HistoryObservations,
    temporal: Option<nara_render_core::gpu::ViewTemporalContext>,
}

impl RenderViewPass for HistoryPass {
    fn plan(&self, graph: &mut ViewGraph<'_>, _: &ExtractedView) -> Result<(), WgpuRenderError> {
        graph.history_textures(
            self.requests.iter().map(|&slot| (slot, descriptor())),
            false,
        );
        let next = graph.next_version(graph.scene_color());
        graph.add_pass(PASS, ViewStepId::new("history"), &[], &[next]);
        graph.set_scene_color(next);
        Ok(())
    }

    fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        view: &ExtractedView,
        _: ViewStepId,
        pass: ViewPassResources<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.temporal = Some(context.prepare_view_temporal(
            view,
            RenderLayerMask::DEFAULT,
            nara_render_core::gpu::ViewTemporalCamera {
                world_to_clip: Mat4::IDENTITY,
                relative_world_to_clip: Mat4::IDENTITY,
                projection: Some(Mat4::IDENTITY),
                position: Vec3::ZERO,
                forward: Vec3::NEG_Z,
                right: Vec3::X,
                viewport: view.viewport,
                extent: EXTENT,
            },
            false,
            Default::default(),
        ));
        if self.requests == [COLOR, GEOMETRY] {
            let pairs = context.prepare_history_group(
                view.id,
                [COLOR, GEOMETRY].map(|slot| (slot, descriptor(), false)),
            )?;
            let pairs = pairs.map(|pair| (pair.current.clone(), pair.history_valid));
            for (slot, (texture, valid)) in [COLOR, GEOMETRY].into_iter().zip(pairs) {
                self.records.borrow_mut().push((view.target, slot, valid));
                if slot != GEOMETRY || self.skip_geometry_write != Some(view.target) {
                    drop(begin_color_pass(
                        context.encoder,
                        &texture,
                        slot,
                        wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                    ));
                    context.mark_history_written(view.id, slot);
                }
            }
        } else {
            for &slot in &self.requests {
                let [pair] =
                    context.prepare_history_group(view.id, [(slot, descriptor(), false)])?;
                let (texture, valid) = (pair.current.clone(), pair.history_valid);
                self.records.borrow_mut().push((view.target, slot, valid));
                drop(begin_color_pass(
                    context.encoder,
                    &texture,
                    slot,
                    wgpu::LoadOp::Clear(wgpu::Color::WHITE),
                ));
                context.mark_history_written(view.id, slot);
            }
        }
        let color = pass.write(GraphResourceKey::SCENE_COLOR)?.target.view;
        drop(begin_color_pass(
            context.encoder,
            color,
            PASS.0,
            wgpu::LoadOp::Clear(wgpu::Color::BLACK),
        ));
        Ok(())
    }
}

fn descriptor() -> PooledTextureDescriptor {
    PooledTextureDescriptor::target(EXTENT, wgpu::TextureFormat::Rgba8Unorm)
}

struct BusyOnce(Option<RenderTarget>);

impl RenderPass for BusyOnce {
    fn execute(&mut self, context: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        if self.0 == Some(context.frame.logical_target()) {
            self.0 = None;
            return Err(WgpuRenderError::TargetsBusy);
        }
        Ok(())
    }
}

struct Harness {
    renderer: Renderer,
    world: World,
    targets: Vec<RenderImagePacket>,
    views: ExtractedViews,
    records: HistoryObservations,
    generation: RenderFrameSourceGeneration,
}

impl Harness {
    fn new(target_count: usize, requests: Vec<&'static str>) -> Self {
        struct DeviceErrors;
        impl GpuDeviceErrors for DeviceErrors {
            fn observe_error(&self, _: &mut u64) -> Option<String> {
                None
            }

            fn on_device_lost(&self, _: &Arc<dyn Fn() + Send + Sync>) {}
        }

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: if cfg!(target_os = "macos") {
                wgpu::Backends::METAL
            } else {
                wgpu::Backends::VULKAN
            },
            ..wgpu::InstanceDescriptor::new_without_display_handle_from_env()
        });
        let adapter = pollster::block_on(instance.request_adapter(&Default::default())).unwrap();
        // Renderer isolates targets on devices that need deferred BC uploads.
        let (device, queue) =
            pollster::block_on(adapter.request_device(&Default::default())).unwrap();
        let gpu = GpuContext::from_shared(instance, adapter, device, queue, Arc::new(DeviceErrors));
        assert_eq!(
            gpu.adapter().get_info().backend,
            if cfg!(target_os = "macos") {
                wgpu::Backend::Metal
            } else {
                wgpu::Backend::Vulkan
            }
        );
        assert!(
            !gpu.device()
                .features()
                .contains(wgpu::Features::TEXTURE_COMPRESSION_BC)
        );
        let mut world = World::new();
        let mut views = ExtractedViews::default();
        let viewport = ViewportRect::from_extent(EXTENT).unwrap();
        let targets: Vec<_> = (0..target_count)
            .map(|_| {
                let image =
                    RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), EXTENT)
                        .unwrap()
                        .with_post_process_mode(PostProcessMode::Disabled);
                views.push(ExtractedView {
                    view_layers: Default::default(),
                    id: RenderViewId::try_acquire().unwrap(),
                    camera_entity: world.spawn_empty().id(),
                    target: RenderTarget::Image(image.image()),
                    viewport,
                    mapping: ViewMapping2d::orthographic(Mat3::IDENTITY, 2.0, viewport)
                        .unwrap()
                        .into(),
                    order: 0,
                    load: ViewLoadOp::Clear(Color::BLACK),
                });
                image
            })
            .collect();
        let records = HistoryObservations::default();
        let mut renderer = Renderer::new(gpu);
        renderer
            .passes_mut()
            .register_view_pass(
                ViewPipelineId::RENDER_2D,
                HistoryPass {
                    requests,
                    skip_geometry_write: targets
                        .get(1)
                        .map(|image| RenderTarget::Image(image.image())),
                    records: records.clone(),
                    temporal: None,
                },
            )
            .unwrap();
        Self {
            renderer,
            world,
            targets,
            views,
            records,
            generation: RenderFrameSourceGeneration::try_acquire().unwrap(),
        }
    }

    fn render(&mut self, stamp: u64) -> Result<usize, WgpuRenderError> {
        let mut frame = RenderFrameBuilder::new(self.generation, stamp, &self.views);
        for &target in &self.targets {
            frame.add_image(target);
        }
        let output = self
            .renderer
            .render_frame(&self.world, &frame.build().unwrap(), &[])?;
        self.renderer
            .context()
            .device()
            .poll(wgpu::PollType::wait_indefinitely())
            .unwrap();
        self.renderer.check_errors().unwrap();
        Ok(output.images.len())
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn history_capacity_grows_through_1024_pairs_and_rejects_1025_before_recording() {
    let slots = (0..1025)
        .map(|index| Box::leak(format!("test.history.{index}").into_boxed_str()) as &str)
        .collect::<Vec<_>>();
    let mut harness = Harness::new(1, slots[..63].to_vec());
    let mut previous = 0;
    for count in [63, 64, 65, 96, 1024, 1025] {
        harness
            .renderer
            .passes_mut()
            .view_pass_mut::<HistoryPass>(ViewPipelineId::RENDER_2D)
            .unwrap()
            .requests = slots[..count].to_vec();
        harness.records.borrow_mut().clear();
        let result = harness.render(count as u64);
        if count == 1025 {
            assert!(matches!(
                result,
                Err(WgpuRenderError::Capacity(
                    "render submission history texture pairs"
                ))
            ));
            assert!(harness.records.borrow().is_empty());
        } else {
            assert_eq!(result.unwrap(), 1);
            let records = harness.records.borrow();
            assert_eq!(records.len(), count);
            assert_eq!(
                records.iter().filter(|(_, _, valid)| *valid).count(),
                previous
            );
            previous = count;
        }
    }
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn history_capacity_publishes_written_slots_only_from_retained_targets() {
    let mut harness = Harness::new(2, vec![COLOR, GEOMETRY]);
    let [first, second] = harness.targets.as_slice() else {
        unreachable!()
    };
    let (first, second) = (
        RenderTarget::Image(first.image()),
        RenderTarget::Image(second.image()),
    );
    harness
        .renderer
        .passes_mut()
        .register_overlay(PassId("test.busy_once"), BusyOnce(Some(first)))
        .unwrap();
    assert_eq!(harness.render(0).unwrap(), 1);
    assert_eq!(harness.records.borrow().len(), 4);
    harness.records.borrow_mut().clear();
    assert_eq!(harness.render(1).unwrap(), 2);
    let records = harness.records.borrow();
    assert_eq!(records.len(), 4);
    assert!(
        records
            .iter()
            .all(|&(target, slot, valid)| valid == (target == second && slot == COLOR))
    );
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn failed_world_preflight_keeps_committed_history_until_a_successful_switch() {
    use nara_render_core::gpu::RenderMemoryBudget;
    let mut harness = Harness::new(1, vec![COLOR, GEOMETRY]);
    assert_eq!(harness.render(1).unwrap(), 1);
    let temporal = |harness: &mut Harness| {
        harness
            .renderer
            .passes_mut()
            .view_pass_mut::<HistoryPass>(ViewPipelineId::RENDER_2D)
            .unwrap()
            .temporal
            .unwrap()
    };
    assert_eq!(temporal(&mut harness).frame_index, 0);
    let mut other = World::new();
    other.spawn_empty();
    other.insert_resource(RenderMemoryBudget {
        max_history_pairs: Some(0),
        ..Default::default()
    });
    std::mem::swap(&mut other, &mut harness.world);
    harness.records.borrow_mut().clear();
    assert!(matches!(
        harness.render(2),
        Err(WgpuRenderError::Capacity(_))
    ));
    assert!(harness.records.borrow().is_empty());
    std::mem::swap(&mut other, &mut harness.world);
    assert_eq!(harness.render(3).unwrap(), 1);
    let resumed = temporal(&mut harness);
    assert_eq!((resumed.frame_index, resumed.target_sequence), (1, 2));
    assert!(!resumed.reset_geometry);
    assert_eq!(harness.records.borrow().len(), 2);
    assert!(harness.records.borrow().iter().all(|record| record.2));
    std::mem::swap(&mut other, &mut harness.world);
    harness
        .renderer
        .passes_mut()
        .view_pass_mut::<HistoryPass>(ViewPipelineId::RENDER_2D)
        .unwrap()
        .requests = vec![COLOR];
    harness.records.borrow_mut().clear();
    assert_eq!(harness.render(4).unwrap(), 1);
    let switched = temporal(&mut harness);
    assert_eq!((switched.frame_index, switched.target_sequence), (0, 1));
    assert!(switched.reset_geometry);
    assert_eq!(harness.records.borrow().len(), 1);
    assert!(!harness.records.borrow()[0].2);
}
