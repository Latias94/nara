use std::task::{Poll, Waker};
#[cfg(any(target_family = "wasm", test))]
use std::{future::Future, pin::Pin, task::Context};

use nara_render_core::gpu::WgpuRenderError;
#[cfg(not(target_family = "wasm"))]
use nara_render_core::gpu::validate_custom_pipeline;

#[cfg(any(target_family = "wasm", test))]
pub(in crate::gpu) type Validation = Pin<Box<dyn Future<Output = Result<(), WgpuRenderError>>>>;

pub(super) enum ValidationState<T> {
    Ready(Result<T, WgpuRenderError>),
    #[cfg(any(target_family = "wasm", test))]
    Pending(T, Validation),
}

impl<T> ValidationState<T> {
    pub(super) fn start(
        device: &wgpu::Device,
        create: impl FnOnce() -> Result<T, WgpuRenderError>,
    ) -> Self {
        #[cfg(not(target_family = "wasm"))]
        {
            Self::Ready(validate_custom_pipeline(device, create).and_then(|result| result))
        }
        #[cfg(target_family = "wasm")]
        {
            let scope = device.push_error_scope(wgpu::ErrorFilter::Validation);
            let result = create();
            let validation = scope.pop();
            match result {
                Ok(group) => Self::Pending(
                    group,
                    Box::pin(async move {
                        validation.await.map_or(Ok(()), |error| {
                            Err(WgpuRenderError::Validation(error.to_string()))
                        })
                    }),
                ),
                Err(error) => Self::Ready(Err(error)),
            }
        }
    }

    pub(super) fn poll(self, waker: Option<&Waker>) -> Self {
        match self {
            #[cfg(any(target_family = "wasm", test))]
            Self::Pending(value, mut validation) => {
                let mut context = Context::from_waker(waker.unwrap_or_else(|| Waker::noop()));
                match validation.as_mut().poll(&mut context) {
                    Poll::Pending => Self::Pending(value, validation),
                    Poll::Ready(result) => Self::Ready(result.map(|()| value)),
                }
            }
            ready => {
                let _ = waker;
                ready
            }
        }
    }
}

/// One entity's last draw-ready material. Validation belongs to the shared pipeline cache.
pub(super) struct Promotion<T> {
    pub(super) active: Option<T>,
    pub(super) rejection: Option<WgpuRenderError>,
}

impl<T> Default for Promotion<T> {
    fn default() -> Self {
        Self {
            active: None,
            rejection: None,
        }
    }
}

impl<T> Promotion<T> {
    pub(super) fn apply(&mut self, candidate: Poll<Result<T, WgpuRenderError>>) {
        self.rejection = None;
        match candidate {
            Poll::Ready(Ok(ready)) => self.active = Some(ready),
            Poll::Ready(Err(error)) => self.rejection = Some(error),
            Poll::Pending => {}
        }
    }
}

pub(super) fn resource_readiness<T>(
    result: Result<T, WgpuRenderError>,
) -> Poll<Result<T, WgpuRenderError>> {
    match result {
        Err(WgpuRenderError::TargetsBusy) => Poll::Pending,
        ready => Poll::Ready(ready),
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/gpu/pipeline/promotion/inline_tests.rs"]
mod tests;
