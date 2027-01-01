//! A single outstanding ownership transfer. The reply occupies the slot until reclaimed.
use nara_render_core::gpu::{
    RenderFrameOutput, Renderer, WgpuRenderError,
    post_process::{ExtractedPipelinedFrame, ThreadPasses},
};
use std::{
    sync::mpsc::{self, Receiver, SyncSender},
    thread::{self, JoinHandle, ThreadId},
};

/// Insert before a synchronous pick or capture to force the next submission onto the host.
#[derive(nara_ecs::Resource, Default)]
pub struct SyncRenderBarrier;

#[cfg(any(
    feature = "offscreen-runtime",
    all(feature = "winit", feature = "gpu-resource-stats")
))]
pub(crate) fn active_status() -> nara_render_settings::RenderThreadingStatus {
    use nara_render_settings::{RenderThreadingMode::Pipelined, RenderThreadingStatus};
    RenderThreadingStatus {
        requested: Pipelined,
        effective: Pipelined,
        fallback_reason: None,
        parallel_encoders: 1,
        pipelined_depth: 1,
    }
}

#[cfg(all(
    feature = "gpu-resource-stats",
    any(feature = "winit", feature = "offscreen-runtime")
))]
pub(crate) fn publish_dispatch(world: &mut nara_ecs::World) {
    world
        .get_resource_or_init::<nara_render_core::gpu::GpuTelemetry>()
        .threading_status = active_status();
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flight {
    Idle,
    Pending,
    Disconnected,
}

struct SingleFlight<J, T> {
    sender: Option<SyncSender<J>>,
    replies: Receiver<T>,
    thread: Option<JoinHandle<()>>,
    state: Flight,
}
impl<J, T> SingleFlight<J, T> {
    fn join(&mut self) -> Result<(), WgpuRenderError> {
        drop(self.sender.take());
        // The one-slot channel always has room for the only outstanding reply.
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| WgpuRenderError::DeviceUnavailable)?;
        }
        Ok(())
    }
}
impl<J, T> Drop for SingleFlight<J, T> {
    fn drop(&mut self) {
        // Join before discarding the final reply on the host. Both a panic
        // payload and a returned pass can have user-defined destructors.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = self.join();
            drop(self.replies.try_recv());
        }));
    }
}
impl<J: Send + 'static, T: Send + 'static> SingleFlight<J, T> {
    fn new(run: fn(J) -> T) -> Result<Self, WgpuRenderError> {
        let (sender, jobs) = mpsc::sync_channel::<J>(1);
        let (completed, replies) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("nara-render-thread".into())
            .spawn(move || {
                while let Ok(job) = jobs.recv() {
                    if completed.send(run(job)).is_err() {
                        break;
                    }
                }
            })
            .map_err(|err| WgpuRenderError::Device(err.to_string()))?;
        Ok(Self {
            sender: Some(sender),
            replies,
            thread: Some(thread),
            state: Flight::Idle,
        })
    }
    fn send(&mut self, job: J) -> Result<(), J> {
        debug_assert!(self.state == Flight::Idle);
        if let Err(mpsc::SendError(job)) = self.sender.as_ref().expect("live worker").send(job) {
            self.state = Flight::Disconnected;
            return Err(job);
        }
        self.state = Flight::Pending;
        Ok(())
    }
    fn drain(&mut self) -> Result<Option<T>, WgpuRenderError> {
        match self.state {
            Flight::Idle => Ok(None),
            Flight::Disconnected => Err(WgpuRenderError::DeviceUnavailable),
            Flight::Pending => match self.replies.recv() {
                Ok(reply) => {
                    self.state = Flight::Idle;
                    Ok(Some(reply))
                }
                Err(_) => {
                    // Losing the renderer is terminal. A later flush must not
                    // report success and expose the vacant handoff renderer.
                    self.state = Flight::Disconnected;
                    Err(WgpuRenderError::DeviceUnavailable)
                }
            },
        }
    }

    fn shutdown(mut self) -> Result<Option<T>, WgpuRenderError> {
        self.join()?;
        self.drain()
    }
}

pub type PipelinedRenderJob = ExtractedPipelinedFrame;
type ThreadRenderer = Renderer<ThreadPasses>;
/// The renderer comes back even when validation or device submission failed.
pub struct CompletedPipelinedFrame<T = ()> {
    pub renderer: Renderer,
    pub output: Result<RenderFrameOutput, WgpuRenderError>,
    pub presentation: T,
}
struct Reply<T> {
    renderer: Box<ThreadRenderer>,
    output: Result<RenderFrameOutput, WgpuRenderError>,
    presentation: T,
}
impl<T> Reply<T> {
    fn unpack(self) -> CompletedPipelinedFrame<T> {
        CompletedPipelinedFrame {
            renderer: self.renderer.unpack(),
            output: self.output,
            presentation: self.presentation,
        }
    }
}

type Present<T> =
    Box<dyn FnOnce(&Renderer, &Result<RenderFrameOutput, WgpuRenderError>) -> T + Send>;

// Keep the renderer recoverable from SendError, outside the callback.
struct Task<T> {
    renderer: ThreadRenderer,
    job: PipelinedRenderJob,
    present: Present<T>,
}
impl<T> Task<T> {
    fn run(self) -> Reply<T> {
        let mut renderer = self.renderer.unpack();
        let output = renderer.execute_extracted_frame(self.job);
        let presentation = (self.present)(&renderer, &output);
        Reply {
            renderer: Box::new(renderer.into_thread_renderer()),
            output,
            presentation,
        }
    }
}

/// Dropping this worker joins the render thread and discards its final reply.
pub struct PipelinedRenderWorker<T = ()> {
    slot: SingleFlight<Box<Task<T>>, Reply<T>>,
    // A failed send returns the rejected task immediately. Keep the drained
    // completion available to the owner until its next flush or shutdown.
    reclaimed: Option<Box<Reply<T>>>,
}
impl<T: Send + 'static> PipelinedRenderWorker<T> {
    pub fn new() -> Result<Self, WgpuRenderError> {
        Ok(Self {
            slot: SingleFlight::new(|task: Box<Task<T>>| task.run())?,
            reclaimed: None,
        })
    }
    pub fn in_flight_depth(&self) -> u32 {
        u32::from(self.slot.state == Flight::Pending || self.reclaimed.is_some())
    }
    pub fn worker_thread_id(&self) -> ThreadId {
        self.slot
            .thread
            .as_ref()
            .expect("live worker")
            .thread()
            .id()
    }
    /// A rejected send can leave the previous completion here. Drain it once
    /// before the worker reports its terminal disconnection.
    pub fn flush_and_sync(
        &mut self,
    ) -> Result<Option<CompletedPipelinedFrame<T>>, WgpuRenderError> {
        if let Some(prior) = self.reclaimed.take() {
            return Ok(Some(prior.unpack()));
        }
        Ok(self.slot.drain()?.map(Reply::unpack))
    }
    /// Close the queue, join the thread and reclaim its final reply. A worker
    /// panic returns [WgpuRenderError::DeviceUnavailable].
    pub fn shutdown(self) -> Result<Option<CompletedPipelinedFrame<T>>, WgpuRenderError> {
        if let Some(prior) = self.reclaimed {
            // Dropping the slot joins the disconnected worker.
            return Ok(Some(prior.unpack()));
        }
        Ok(self.slot.shutdown()?.map(Reply::unpack))
    }

    pub(crate) fn submit_with_present(
        &mut self,
        renderer: Renderer,
        job: PipelinedRenderJob,
        present: impl FnOnce(&Renderer, &Result<RenderFrameOutput, WgpuRenderError>) -> T
        + Send
        + 'static,
    ) -> Result<Option<CompletedPipelinedFrame<T>>, WgpuRenderError> {
        let prior = match self.slot.drain() {
            Ok(prior) => prior,
            Err(error) => return Ok(Some(rejected(renderer, present, error))),
        };
        let task = Box::new(Task {
            renderer: renderer.into_thread_renderer(),
            job,
            present: Box::new(present),
        });
        if let Err(task) = self.slot.send(task) {
            self.reclaimed = prior.map(Box::new);
            return Ok(Some(rejected(
                task.renderer.unpack(),
                task.present,
                WgpuRenderError::DeviceUnavailable,
            )));
        }
        Ok(prior.map(Reply::unpack))
    }
}

fn rejected<T>(
    mut renderer: Renderer,
    present: impl FnOnce(&Renderer, &Result<RenderFrameOutput, WgpuRenderError>) -> T,
    error: WgpuRenderError,
) -> CompletedPipelinedFrame<T> {
    renderer.cancel_extraction();
    let output = Err(error);
    let presentation = present(&renderer, &output);
    CompletedPipelinedFrame {
        renderer,
        output,
        presentation,
    }
}
impl PipelinedRenderWorker {
    /// After a send failure, collect any earlier completion with [Self::flush_and_sync]
    /// or [Self::shutdown].
    /// Invalid jobs and disconnected submissions return the unexecuted renderer
    /// immediately in a failed completion. Use cancel_extraction on the owner
    /// to roll back a foreign extraction.
    pub fn submit_extracted(
        &mut self,
        mut renderer: Renderer,
        job: PipelinedRenderJob,
    ) -> Result<Option<CompletedPipelinedFrame>, WgpuRenderError> {
        // Rejected jobs never enter the worker. The caller may have installed a
        // thread-affine pass since extraction. Preserve any older in-flight reply.
        if let Err(error) = renderer.validate_extracted_frame(&job) {
            return Ok(Some(CompletedPipelinedFrame {
                renderer,
                output: Err(error),
                presentation: (),
            }));
        }
        self.submit_with_present(renderer, job, |_, _| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_render_core::{
        gpu::{GpuContext, RenderPass, RenderPassContext},
        graph::PassId,
        *,
    };

    fn fixture() -> (GpuContext, nara_ecs::World, RenderFrame) {
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::NOOP;
        desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
        desc.backend_options.noop.features = Some(wgpu::Features::empty());
        let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();
        let mut world = nara_ecs::World::new();
        world.insert_resource(nara_render_settings::RenderThreadingConfig {
            mode: nara_render_settings::RenderThreadingMode::Pipelined,
        });
        let views = ExtractedViews::default();
        let mut builder = RenderFrameBuilder::new(
            RenderFrameSourceGeneration::try_acquire().unwrap(),
            1,
            &views,
        );
        builder.add_image(
            RenderImagePacket::new(
                RenderImage2d::allocate_handle().unwrap(),
                Extent2d::new(8, 8).unwrap(),
            )
            .unwrap(),
        );
        let frame = builder.build().unwrap();
        (gpu, world, frame)
    }

    #[test]
    fn invalid_job_returns_renderer_and_preserves_thread_affine_pass() {
        struct Local;
        impl RenderPass for Local {
            fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
                Ok(())
            }
        }
        let (gpu, world, frame) = fixture();
        let mut worker = PipelinedRenderWorker::new().unwrap();
        for foreign in [true, false] {
            let mut owner = Renderer::new(gpu.clone());
            let job = owner.extract_pipelined_frame(&world, &frame, &[]).unwrap();
            let mut destination = if foreign {
                owner.cancel_extraction();
                Renderer::new(gpu.clone())
            } else {
                owner
            };
            destination
                .passes_mut()
                .register_overlay(PassId("local"), Local)
                .unwrap();
            let reply = worker.submit_extracted(destination, job).unwrap().unwrap();
            assert!(matches!(
                reply.output,
                Err(WgpuRenderError::StaleExtraction)
            ));
            assert_eq!(worker.in_flight_depth(), 0);
            let mut restored = reply.renderer;
            assert!(
                restored
                    .passes()
                    .overlay_ids()
                    .any(|id| id == PassId("local"))
            );
            assert_eq!(
                restored
                    .render_frame(&world, &frame, &[])
                    .unwrap()
                    .images
                    .len(),
                1
            );
        }
    }
    #[test]
    fn capacity_one_overlaps_simulation_and_drains_in_order() {
        let (gpu, world, frame) = fixture();
        let mut worker = PipelinedRenderWorker::new().unwrap();
        let mut a = Renderer::new(gpu.clone());
        let mut b = Renderer::new(gpu);
        let first = a.extract_pipelined_frame(&world, &frame, &[]).unwrap();
        let second = b.extract_pipelined_frame(&world, &frame, &[]).unwrap();
        let (started, ready) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        assert!(
            worker
                .submit_with_present(a, first, move |_, _| {
                    assert_eq!(thread::current().name(), Some("nara-render-thread"));
                    started.send(thread::current().id()).unwrap();
                    wait.recv().unwrap()
                })
                .unwrap()
                .is_none()
        );
        assert_eq!(worker.worker_thread_id(), ready.recv().unwrap());
        assert_eq!(worker.in_flight_depth(), 1);
        let simulated = (1..=100).sum::<u32>();
        release.send(simulated).unwrap();
        let prior = worker
            .submit_with_present(b, second, |_, _| 2)
            .unwrap()
            .unwrap();
        assert_eq!(prior.presentation, 5050);
        assert_eq!(worker.in_flight_depth(), 1);
        assert_eq!(worker.shutdown().unwrap().unwrap().presentation, 2);
    }

    fn panicking_worker() -> PipelinedRenderWorker {
        let (gpu, world, frame) = fixture();
        let mut worker = PipelinedRenderWorker::new().unwrap();
        let mut renderer = Renderer::new(gpu);
        let job = renderer
            .extract_pipelined_frame(&world, &frame, &[])
            .unwrap();
        assert!(
            worker
                .submit_with_present(renderer, job, |_, _| panic!("render failed"))
                .unwrap()
                .is_none()
        );
        worker
    }

    #[test]
    fn submission_after_panic_returns_the_unexecuted_renderer_and_passes() {
        assert_rejected_renderer(panicking_worker());
    }

    #[test]
    fn send_failure_preserves_the_drained_renderer_and_presentation() {
        for shutdown in [false, true] {
            let (gpu, world, frame) = fixture();
            let mut worker = PipelinedRenderWorker::new().unwrap();
            let mut first = Renderer::new(gpu);
            let epoch = first.context().epoch();
            let job = first.extract_pipelined_frame(&world, &frame, &[]).unwrap();
            assert!(
                worker
                    .submit_with_present(first, job, |_, _| 1)
                    .unwrap()
                    .is_none()
            );
            let (sender, receiver) = mpsc::sync_channel(1);
            drop(receiver);
            worker.slot.sender = Some(sender);
            let (gpu, world, frame) = fixture();
            let mut second = Renderer::new(gpu);
            let job = second.extract_pipelined_frame(&world, &frame, &[]).unwrap();
            let rejected = worker
                .submit_with_present(second, job, |_, _| 2)
                .unwrap()
                .unwrap();
            assert_eq!(rejected.presentation, 2);
            assert!(matches!(
                rejected.output,
                Err(WgpuRenderError::DeviceUnavailable)
            ));
            let prior = if shutdown {
                worker.shutdown().unwrap().unwrap()
            } else {
                let prior = worker.flush_and_sync().unwrap().unwrap();
                assert!(worker.flush_and_sync().is_err());
                prior
            };
            assert_eq!(prior.presentation, 1);
            assert_eq!(prior.renderer.context().epoch(), epoch);
        }
    }

    #[test]
    fn send_failure_returns_the_unexecuted_renderer_and_passes() {
        let mut worker = PipelinedRenderWorker::new().unwrap();
        // Disconnect the input while the slot is still idle, after a successful drain.
        let (sender, jobs) = mpsc::sync_channel(1);
        drop(jobs);
        worker.slot.sender = Some(sender);
        assert_rejected_renderer(worker);
    }

    fn assert_rejected_renderer(mut worker: PipelinedRenderWorker) {
        struct Overlay;
        impl RenderPass for Overlay {
            fn pipelined_transfer(
                &self,
            ) -> Option<nara_render_core::gpu::post_process::RenderPassTransfer> {
                Some(|pass| {
                    let pass: Box<dyn std::any::Any> = pass;
                    pass.downcast::<Self>().unwrap()
                })
            }
            fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
                panic!("rejected job must never run")
            }
        }
        let (gpu, world, frame) = fixture();
        let epoch = gpu.epoch();
        let mut b = Renderer::new(gpu);
        #[cfg(feature = "gpu-resource-stats")]
        let identity = b.telemetry_owner();
        b.passes_mut()
            .register_overlay(PassId("B"), Overlay)
            .unwrap();
        // Exercise both the initial failure and the terminal disconnected state.
        for _ in 0..2 {
            let job = b.extract_pipelined_frame(&world, &frame, &[]).unwrap();
            let reply = worker.submit_extracted(b, job).unwrap().unwrap();
            assert!(matches!(
                reply.output,
                Err(WgpuRenderError::DeviceUnavailable)
            ));
            b = reply.renderer;
            assert_eq!(b.context().epoch(), epoch);
            #[cfg(feature = "gpu-resource-stats")]
            assert_eq!(b.telemetry_owner(), identity);
            assert!(b.passes().overlay_ids().eq([PassId("B")]));
        }
        assert_eq!(worker.in_flight_depth(), 0);
        assert!(matches!(
            worker.flush_and_sync(),
            Err(WgpuRenderError::DeviceUnavailable)
        ));
    }

    #[test]
    fn shutdown_reports_worker_failure_before_and_after_drain() {
        for drain in [true, false] {
            let mut worker = panicking_worker();
            if drain {
                for _ in 0..2 {
                    assert!(matches!(
                        worker.flush_and_sync(),
                        Err(WgpuRenderError::DeviceUnavailable)
                    ));
                }
                assert_eq!(worker.in_flight_depth(), 0);
            }
            assert!(matches!(
                worker.shutdown(),
                Err(WgpuRenderError::DeviceUnavailable)
            ));
        }
    }

    #[test]
    fn dropping_a_panicked_worker_preserves_the_owners_unwind() {
        for unwind in [false, true] {
            let outcome = std::panic::catch_unwind(|| {
                let worker = panicking_worker();
                assert!(worker.slot.replies.recv().is_err());
                if unwind {
                    panic!("owner failed");
                }
                drop(worker);
            });
            if unwind {
                assert_eq!(
                    outcome.unwrap_err().downcast_ref::<&str>(),
                    Some(&"owner failed")
                );
            } else {
                outcome.unwrap();
            }
        }
    }
}
