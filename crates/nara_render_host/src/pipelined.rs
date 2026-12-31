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

type Task<T> = Box<dyn FnOnce() -> T + Send>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flight {
    Idle,
    Pending,
    Disconnected,
}

// Dropping the sender closes the queue. The JoinHandle then detaches, so unwinding
// never waits on driver work or propagates a second panic. Hosts that must reclaim
// a surface before returning use shutdown, which joins the one outstanding job.
struct SingleFlight<T> {
    sender: SyncSender<Task<T>>,
    replies: Receiver<T>,
    thread: JoinHandle<()>,
    state: Flight,
}
impl<T: Send + 'static> SingleFlight<T> {
    fn new() -> Result<Self, WgpuRenderError> {
        let (sender, jobs) = mpsc::sync_channel::<Task<T>>(1);
        let (completed, replies) = mpsc::sync_channel(1);
        let thread = thread::Builder::new()
            .name("nara-render-thread".into())
            .spawn(move || {
                while let Ok(run) = jobs.recv() {
                    if completed.send(run()).is_err() {
                        break;
                    }
                }
            })
            .map_err(|err| WgpuRenderError::Device(err.to_string()))?;
        Ok(Self {
            sender,
            replies,
            thread,
            state: Flight::Idle,
        })
    }
    fn submit(&mut self, job: Task<T>) -> Result<Option<T>, WgpuRenderError> {
        let prior = self.drain()?;
        if self.sender.send(job).is_err() {
            self.state = Flight::Disconnected;
            return Err(WgpuRenderError::DeviceUnavailable);
        }
        self.state = Flight::Pending;
        Ok(prior)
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

    #[cfg(any(feature = "winit", feature = "offscreen-runtime"))]
    fn shutdown(self) -> Result<Option<T>, WgpuRenderError> {
        drop(self.sender);
        // The reply channel has capacity one. Even the final job can finish
        // before we receive its reply. Joining also waits for thread-local cleanup.
        self.thread
            .join()
            .map_err(|_| WgpuRenderError::DeviceUnavailable)?;
        if self.state == Flight::Pending {
            self.replies
                .recv()
                .map(Some)
                .map_err(|_| WgpuRenderError::DeviceUnavailable)
        } else {
            Ok(None)
        }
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

pub struct PipelinedRenderWorker<T = ()> {
    slot: SingleFlight<Reply<T>>,
}
impl<T: Send + 'static> PipelinedRenderWorker<T> {
    pub fn new() -> Result<Self, WgpuRenderError> {
        Ok(Self {
            slot: SingleFlight::new()?,
        })
    }
    pub fn in_flight_depth(&self) -> u32 {
        u32::from(self.slot.state == Flight::Pending)
    }
    pub fn worker_thread_id(&self) -> ThreadId {
        self.slot.thread.thread().id()
    }
    /// An idle worker holds no renderer. Both resources travel in a single reply.
    pub fn flush_and_sync(
        &mut self,
    ) -> Result<Option<CompletedPipelinedFrame<T>>, WgpuRenderError> {
        Ok(self.slot.drain()?.map(Reply::unpack))
    }
    /// One outstanding job and a one-slot reply channel guarantee that the
    /// worker can exit before we receive its final reply. A panic during teardown
    /// must not unwind past the owner's remaining surface releases.
    #[cfg(any(feature = "winit", feature = "offscreen-runtime"))]
    pub(crate) fn shutdown(self) -> Result<Option<CompletedPipelinedFrame<T>>, WgpuRenderError> {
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
        // Execute validation inside the ownership transfer so every failure returns the renderer.
        let renderer = Box::new(renderer.into_thread_renderer());
        self.slot
            .submit(Box::new(move || {
                let mut renderer = renderer.unpack();
                let output = renderer.execute_extracted_frame(job);
                let presentation = present(&renderer, &output);
                Reply {
                    renderer: Box::new(renderer.into_thread_renderer()),
                    output,
                    presentation,
                }
            }))
            .map(|prior| prior.map(Reply::unpack))
    }
}
impl PipelinedRenderWorker {
    /// Invalid jobs are returned immediately as a failed completion. A foreign
    /// extraction can be rolled back explicitly on its owner with cancel_extraction.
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
    #[test]
    fn invalid_job_returns_renderer_and_preserves_thread_affine_pass() {
        use nara_render_core::{
            gpu::{GpuContext, RenderPass, RenderPassContext},
            graph::PassId,
            *,
        };
        struct Local;
        impl RenderPass for Local {
            fn execute(&mut self, _: &mut RenderPassContext<'_>) -> Result<(), WgpuRenderError> {
                Ok(())
            }
        }
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        desc.backends = wgpu::Backends::NOOP;
        desc.backend_options.noop = wgpu::NoopBackendOptions::enabled();
        desc.backend_options.noop.features = Some(wgpu::Features::empty());
        let gpu = GpuContext::request(wgpu::Instance::new(desc), None).unwrap();
        let mut worker = PipelinedRenderWorker::new().unwrap();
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
        let mut worker = SingleFlight::new().unwrap();
        let main = thread::current().id();
        let (started, ready) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        assert_eq!(
            worker
                .submit(Box::new(move || {
                    assert_eq!(thread::current().name(), Some("nara-render-thread"));
                    started.send(thread::current().id()).unwrap();
                    wait.recv().unwrap()
                }))
                .unwrap(),
            None
        );
        assert_ne!(main, ready.recv().unwrap());
        assert!(worker.state == Flight::Pending);
        let simulated = (1..=100).sum::<u32>();
        thread::scope(|scope| {
            let (enter, entered) = mpsc::sync_channel(0);
            let worker = &mut worker;
            let next = scope.spawn(move || {
                enter.send(()).unwrap();
                worker.submit(Box::new(|| 2)).unwrap()
            });
            entered.recv().unwrap();
            assert!(!next.is_finished());
            release.send(simulated).unwrap();
            assert_eq!(next.join().unwrap(), Some(5050));
        });
        assert!(worker.state == Flight::Pending);
        assert_eq!(worker.drain().unwrap(), Some(2));
        assert!(worker.state == Flight::Idle);
        assert_eq!(worker.drain().unwrap(), None);
    }
    #[cfg(any(feature = "winit", feature = "offscreen-runtime"))]
    #[test]
    fn shutdown_reclaims_the_final_reply_or_reports_worker_failure() {
        let mut slot = SingleFlight::new().unwrap();
        slot.submit(Box::new(|| 42)).unwrap();
        assert_eq!(slot.shutdown().unwrap(), Some(42));
        for drain in [true, false] {
            let mut worker = PipelinedRenderWorker::<()>::new().unwrap();
            worker
                .slot
                .submit(Box::new(|| panic!("render failed")))
                .unwrap();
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
                let mut slot = SingleFlight::<()>::new().unwrap();
                slot.submit(Box::new(|| panic!("render failed"))).unwrap();
                assert!(slot.replies.recv().is_err());
                if unwind {
                    panic!("owner failed");
                }
                drop(slot);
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

    #[test]
    fn implicit_drop_does_not_wait_for_a_blocked_worker() {
        let (started, ready) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let (finished, done) = mpsc::channel();
        let mut slot = SingleFlight::new().unwrap();
        slot.submit(Box::new(move || {
            started.send(()).unwrap();
            let result = wait.recv_timeout(std::time::Duration::from_secs(5));
            finished.send(result).unwrap();
        }))
        .unwrap();
        ready.recv().unwrap();
        drop(slot);
        release.send(()).unwrap();
        assert_eq!(done.recv().unwrap(), Ok(()));
    }
}
