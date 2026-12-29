#[cfg(not(target_family = "wasm"))]
use super::NativePipelineJob;
use crate::gpu::WgpuRenderError;
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Wake, Waker},
};

#[cfg(not(target_family = "wasm"))]
pub type PipelineScope = Pin<Box<dyn Future<Output = Result<(), WgpuRenderError>> + Send>>;
#[cfg(target_family = "wasm")]
pub type PipelineScope = Pin<Box<dyn Future<Output = Result<(), WgpuRenderError>>>>;
/// Future wakeups make a scope pollable even when completion occurs in its first frame.
#[derive(Default)]
pub struct ValidationWake(Mutex<(Option<u64>, Option<Waker>)>);
impl Wake for ValidationWake {
    fn wake(self: Arc<Self>) {
        let (_, redraw) = std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if let Some(waker) = redraw {
            waker.wake();
        }
    }
}

/// Validation is shared by every draw using the candidate. Only a successful result can
/// replace the last known good pipeline. Native jobs yield their staging frame.
pub enum PipelineValidation<T> {
    Ready(Result<T, WgpuRenderError>),
    Pending(T, PipelineScope, Arc<ValidationWake>),
    #[cfg(not(target_family = "wasm"))]
    Compiling {
        job: NativePipelineJob<T>,
        last_poll: u64,
    },
}
impl<T: Clone> PipelineValidation<T> {
    pub fn pending(value: T, scope: PipelineScope) -> Self {
        Self::Pending(value, scope, Arc::default())
    }
    pub fn start(
        device: &wgpu::Device,
        create: impl FnOnce() -> Result<T, WgpuRenderError>,
    ) -> Self {
        #[cfg(not(target_family = "wasm"))]
        {
            Self::Ready(crate::gpu::validate_custom_pipeline(device, create).and_then(|r| r))
        }
        #[cfg(target_family = "wasm")]
        {
            let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
            let result = create();
            let future = scope.pop();
            match result {
                Err(err) => Self::Ready(Err(err)),
                Ok(value) => Self::pending(
                    value,
                    Box::pin(async move {
                        future
                            .await
                            .map_or(Ok(()), |e| Err(WgpuRenderError::Validation(e.to_string())))
                    }),
                ),
            }
        }
    }
    /// Queue saturation is retryable. Wake the renderer without caching a rejection.
    #[cfg(not(target_family = "wasm"))]
    pub fn queue(
        frame: u64,
        waker: Option<&Waker>,
        compile: impl FnOnce() -> Result<T, WgpuRenderError> + Send + 'static,
    ) -> Option<Self>
    where
        T: Send + 'static,
    {
        match NativePipelineJob::start(compile) {
            Ok(job) => {
                job.set_waker(waker);
                Some(Self::Compiling {
                    job,
                    last_poll: frame,
                })
            }
            Err(WgpuRenderError::TargetsBusy) => {
                if let Some(waker) = waker {
                    waker.wake_by_ref();
                }
                None
            }
            Err(error) => Some(Self::Ready(Err(error))),
        }
    }
    pub fn poll(
        &mut self,
        frame: u64,
        waker: Option<&Waker>,
    ) -> Poll<Result<&T, &WgpuRenderError>> {
        match self {
            Self::Pending(value, future, signal) => {
                let mut state = signal
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.1 = waker.cloned();
                if state.0.replace(frame) == Some(frame) {
                    return Poll::Pending;
                }
                drop(state);
                let wake = Waker::from(signal.clone());
                let mut cx = Context::from_waker(&wake);
                if let Poll::Ready(result) = future.as_mut().poll(&mut cx) {
                    *self = Self::Ready(result.map(|()| value.clone()));
                }
            }
            #[cfg(not(target_family = "wasm"))]
            Self::Compiling { job, last_poll } => {
                if *last_poll == frame {
                    job.set_waker(waker);
                } else {
                    *last_poll = frame;
                    if let Poll::Ready(result) = job.poll(waker) {
                        *self = Self::Ready(result);
                    }
                }
            }
            Self::Ready(_) => {}
        }
        match self {
            Self::Ready(result) => Poll::Ready(result.as_ref()),
            _ => Poll::Pending,
        }
    }
    pub fn is_pending(&self) -> bool {
        !matches!(self, Self::Ready(_))
    }
    pub fn result(&self) -> Poll<Result<T, WgpuRenderError>> {
        match self {
            Self::Ready(result) => Poll::Ready(result.clone()),
            _ => Poll::Pending,
        }
    }
}
