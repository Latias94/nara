use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, PoisonError,
        mpsc::{SyncSender, TrySendError, sync_channel},
    },
    task::{Poll, Waker},
};

use crate::gpu::WgpuRenderError;

type Work = Box<dyn FnOnce() + Send>;

// Serialize native driver compilation and bound the number of queued candidates. Only the
// worker waits for jobs. A discarded receiver lets the worker skip any queued work for it.
static QUEUE: Mutex<Option<SyncSender<Work>>> = Mutex::new(None);

fn start_worker() -> Result<SyncSender<Work>, WgpuRenderError> {
    let (sender, receiver) = sync_channel::<Work>(32);
    std::thread::Builder::new()
        .name("nara-pipeline-compiler".into())
        .spawn(move || {
            for work in receiver {
                let _ = catch_unwind(AssertUnwindSafe(work));
            }
        })
        .map_err(|error| WgpuRenderError::Device(format!("start shader compiler: {error}")))?;
    Ok(sender)
}

struct JobState<T> {
    result: Option<Result<T, WgpuRenderError>>,
    waker: Option<Waker>,
}

/// Native pipeline creation owned and polled by the renderer.
pub struct NativePipelineJob<T>(Arc<Mutex<JobState<T>>>);

impl<T> NativePipelineJob<T> {
    /// Requests a redraw for a job that must first yield to the current frame.
    pub fn set_waker(&self, waker: Option<&Waker>) {
        let ready = {
            let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            state.waker = waker.cloned();
            state.result.is_some()
        };
        if ready && let Some(waker) = waker {
            waker.wake_by_ref();
        }
    }

    /// Takes a completed result or registers the latest redraw waker.
    pub fn poll(&self, waker: Option<&Waker>) -> Poll<Result<T, WgpuRenderError>> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(result) = state.result.take() {
            Poll::Ready(result)
        } else {
            state.waker = waker.cloned();
            Poll::Pending
        }
    }
}

impl<T: Send + 'static> NativePipelineJob<T> {
    /// Queues work without waiting. A full queue can be retried on the next frame.
    pub fn start(
        compile: impl FnOnce() -> Result<T, WgpuRenderError> + Send + 'static,
    ) -> Result<Self, WgpuRenderError> {
        let state = Arc::new(Mutex::new(JobState {
            result: None,
            waker: None,
        }));
        let receiver = Arc::downgrade(&state);
        let work = Box::new(move || {
            if receiver.strong_count() == 0 {
                return;
            }
            let result = catch_unwind(AssertUnwindSafe(compile)).unwrap_or_else(|_| {
                Err(WgpuRenderError::Device(
                    "native shader compilation panicked".into(),
                ))
            });
            if let Some(receiver) = receiver.upgrade() {
                let wake = {
                    let mut state = receiver.lock().unwrap_or_else(PoisonError::into_inner);
                    state.result = Some(result);
                    state.waker.take()
                };
                if let Some(waker) = wake {
                    waker.wake();
                }
            }
        });
        let sent = {
            let mut queue = QUEUE.lock().unwrap_or_else(PoisonError::into_inner);
            if queue.is_none() {
                *queue = Some(start_worker()?);
            }
            let sent = queue.as_ref().expect("compiler started").try_send(work);
            if matches!(sent, Err(TrySendError::Disconnected(_))) {
                *queue = None;
            }
            sent
        };
        sent.map_err(|error| match error {
            TrySendError::Full(_) => WgpuRenderError::TargetsBusy,
            TrySendError::Disconnected(_) => {
                WgpuRenderError::Device("shader compiler stopped".into())
            }
        })?;
        Ok(Self(state))
    }
}
