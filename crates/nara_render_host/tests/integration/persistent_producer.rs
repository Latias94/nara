use super::*;
use nara_render_core::{
    RenderFramePacket,
    gpu::{
        GpuSubmission, ImagePlanContext, ImageProducerContext, ImageProducerPlan, ImageProduction,
        PersistentImageProducer, TextureLease,
    },
};
use std::{cell::RefCell, sync::Arc};

#[derive(Default, PartialEq, Clone, Copy)]
enum Mode {
    #[default]
    Waiting,
    Update,
    Reuse,
}

#[derive(Default)]
struct State {
    mode: Cell<Mode>,
    commits: Cell<usize>,
    aborts: Cell<usize>,
    clears: Cell<usize>,
    fail: Cell<bool>,
    read: RefCell<Option<wgpu::Buffer>>,
}
struct Source(Rc<State>, Vec<Arc<TextureLease>>);
impl PersistentImageProducer for Source {
    fn plan(&self, ctx: &ImagePlanContext<'_>) -> Result<ImageProducerPlan, WgpuRenderError> {
        Ok(ImageProducerPlan::outputs(
            ctx.image,
            usize::from(self.0.mode.get() == Mode::Update && self.1.len() < 2),
        ))
    }

    fn record(
        &mut self,
        ctx: &mut ImageProducerContext<'_>,
    ) -> Result<ImageProduction, WgpuRenderError> {
        match self.0.mode.get() {
            Mode::Waiting => return Ok(ImageProduction::NotReady),
            Mode::Reuse => {
                return Ok(ImageProduction::ReuseCommitted(
                    ctx.committed.unwrap().clone(),
                ));
            }
            Mode::Update => {}
        }
        if self.1.len() < 2 {
            self.1.push(ctx.acquire_output(true)?);
        }
        let slot = self
            .1
            .iter()
            .find(|slot| Arc::strong_count(slot) == 1)
            .ok_or(WgpuRenderError::TargetsBusy)?;
        let output = ctx.writable_output(slot)?;
        assert!(
            slot.descriptor()
                .usage
                .contains(wgpu::TextureUsages::COPY_DST)
        );
        drop(begin_color_pass(
            ctx.encoder,
            output.native_view().unwrap(),
            "producer",
            wgpu::LoadOp::Clear(wgpu::Color::GREEN),
        ));
        Ok(ImageProduction::Updated(output))
    }

    fn commit(&mut self, _: &GpuSubmission) {
        self.0.commits.update(|n| n + 1);
    }

    fn abort(&mut self) {
        self.0.aborts.update(|n| n + 1);
    }

    fn clear_caches(&mut self) {
        self.1.clear();
        self.0.clears.update(|n| n + 1);
    }
}
struct Consumer(RenderImagePacket, Rc<State>);
impl RenderPass for Consumer {
    fn frame_image_reads(
        &self,
        _: &nara_ecs::World,
        _: &RenderFramePacket,
        read: &mut dyn FnMut(nara_asset::Handle<RenderImage2d>),
    ) -> Result<(), WgpuRenderError> {
        read(self.0.image());
        Ok(())
    }

    fn execute(&mut self, ctx: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
        let view = ctx
            .frame_image(self.0.image())
            .expect("resolved same-submission read");
        if self.1.fail.get() {
            return Err(WgpuRenderError::InvalidTarget("consumer rejected image"));
        }
        let buffer = ctx.device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 4,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        ctx.encoder.copy_texture_to_buffer(
            view.texture().as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: Default::default(),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        self.1.read.replace(Some(buffer));
        Ok(())
    }
}

fn check_pixel(gpu: &GpuContext, state: &State, expected: [u8; 4]) {
    let buffer = state.read.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    buffer
        .slice(..)
        .map_async(wgpu::MapMode::Read, move |result| tx.send(result).unwrap());
    gpu.device()
        .poll(wgpu::PollType::Wait {
            submission_index: None,
            timeout: Some(Duration::from_secs(5)),
        })
        .unwrap();
    rx.recv_timeout(Duration::from_secs(5)).unwrap().unwrap();
    assert_eq!(&*buffer.slice(..).get_mapped_range().unwrap(), &expected);
}

fn start(
    gpu: GpuContext,
    source: RenderImagePacket,
    passes: RenderPassRegistry,
) -> OffscreenRunner {
    let mut app = App::new();
    app.add_plugins(RenderPlugin::default()).unwrap();
    let mut builder =
        OffscreenRunner::builder(gpu, app, source.extent(), Default::default()).unwrap();
    let world = builder.app_mut().world_mut().unwrap();
    world.resource_mut::<RenderImageTargets>().insert(source);
    world.insert_non_send(passes);
    builder.start().unwrap()
}

#[test]
#[ignore = "requires a native Vulkan adapter"]
fn vulkan_persistent_producer_lifecycle() {
    let (shared, gpu) = vulkan_gpu();
    let info = gpu.adapter().get_info();
    eprintln!("{} {:?}", info.name, info.backend);
    assert_eq!(info.backend, wgpu::Backend::Vulkan);
    let state = Rc::new(State::default());
    let mut passes = RenderPassRegistry::default();
    let source = RenderImagePacket::new(
        RenderImage2d::allocate_handle().unwrap(),
        Extent2d::new(8, 8).unwrap(),
    )
    .unwrap();
    passes
        .register_image_producer(source.image(), Source(state.clone(), vec![]))
        .unwrap();
    let mut duplicate = RenderPassRegistry::default();
    duplicate
        .register_image_producer(source.image(), Source(Default::default(), vec![]))
        .unwrap();
    duplicate
        .register_overlay(PassId("consumer"), Consumer(source, state.clone()))
        .unwrap();
    assert!(passes.append(&mut duplicate).is_err());
    assert!(!passes.has_overlays());
    duplicate.remove_image_producer(source.image()).unwrap();
    passes.append(&mut duplicate).unwrap();
    let mut runner = start(gpu.clone(), source, passes);
    let step = |runner: &mut OffscreenRunner| runner.step(Duration::ZERO);
    drop(step(&mut runner).unwrap());
    check_pixel(&gpu, &state, [0; 4]);
    assert_eq!(state.commits.get(), 0);
    state.mode.set(Mode::Update);
    let first = step(&mut runner).unwrap();
    check_pixel(&gpu, &state, [0, 255, 0, 255]);
    let ticket = first.report.ticket.ticket();
    let old = first.images[0].1.clone();
    drop(first);
    assert_eq!(old.producer().unwrap().ticket(), ticket);
    let stamp = old.presentation_stamp().unwrap();
    state.mode.set(Mode::Reuse);
    for _ in 0..3 {
        let next = step(&mut runner).unwrap();
        assert_eq!(next.report.work.created_texture_calls, 0);
        assert_eq!(next.images[0].1, old);
        assert_eq!(next.images[0].1.presentation_stamp(), Some(stamp));
        assert_eq!(
            next.report
                .presentation_stamp(nara_render_core::RenderFrameTarget::Image(source)),
            Some(stamp)
        );
        assert_ne!(next.report.ticket.ticket(), ticket);
    }
    state.mode.set(Mode::Waiting);
    let waiting = step(&mut runner).unwrap();
    assert_eq!(waiting.images[0].1, old);
    assert_eq!(waiting.report.work.created_texture_calls, 0);
    drop(waiting);
    assert_eq!(state.aborts.get(), 5);
    state.mode.set(Mode::Reuse);
    state.fail.set(true);
    assert!(step(&mut runner).is_err());
    assert!(old.native_texture().is_some());
    state.mode.set(Mode::Update);
    assert!(step(&mut runner).is_err());
    assert_eq!(state.commits.get(), 1);
    state.fail.set(false);
    state.mode.set(Mode::Reuse);
    assert_eq!(step(&mut runner).unwrap().images[0].1, old);
    state.mode.set(Mode::Update);
    drop(step(&mut runner).unwrap());
    assert_eq!(state.commits.get(), 2);
    assert!(matches!(
        step(&mut runner),
        Err(OffscreenRunnerError::Gpu(WgpuRenderError::TargetsBusy))
    ));
    assert_eq!(state.commits.get(), 2);
    // An unrelated producer still commits when the first ring is saturated.
    let sibling =
        RenderImagePacket::new(RenderImage2d::allocate_handle().unwrap(), source.extent()).unwrap();
    let other = Rc::new(State::default());
    other.mode.set(Mode::Update);
    runner
        .runtime_mut()
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world.resource_mut::<RenderImageTargets>().insert(sibling);
            })
        })
        .unwrap();
    runner
        .renderer_mut()
        .passes_mut()
        .register_image_producer(sibling.image(), Source(other.clone(), vec![]))
        .unwrap();
    assert!(step(&mut runner).is_err());
    assert_eq!(other.commits.get(), 1);
    assert_eq!(state.commits.get(), 2);
    assert!(
        runner
            .renderer_mut()
            .passes_mut()
            .remove_image_producer(sibling.image())
            .is_some()
    );
    runner
        .runtime_mut()
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world
                    .resource_mut::<RenderImageTargets>()
                    .remove(sibling.image());
            })
        })
        .unwrap();
    drop(old);
    drop(step(&mut runner).unwrap());
    assert_eq!(state.commits.get(), 3);
    let passes = runner.into_renderer().unwrap().retire_lost();
    assert!(state.clears.get() > 0);
    let next = shared.context();
    assert_ne!(next.epoch(), gpu.epoch());
    let mut runner = start(next.clone(), source, passes);
    let rebuilt = step(&mut runner).unwrap();
    assert_eq!(rebuilt.report.ticket.ticket().epoch, next.epoch());
    check_pixel(&next, &state, [0, 255, 0, 255]);
    assert_eq!(state.commits.get(), 4);
}
