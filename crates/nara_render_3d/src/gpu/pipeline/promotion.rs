use nara_render_core::gpu::WgpuRenderError;
#[cfg(test)]
pub(in crate::gpu) use nara_render_core::shader::PipelineScope as Validation;
pub(super) use nara_render_core::shader::PipelineValidation as ValidationState;
use std::task::Poll;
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
