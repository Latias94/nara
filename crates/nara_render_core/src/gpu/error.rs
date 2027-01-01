#[cfg(not(target_family = "wasm"))]
impl From<super::external_upscaler::ExternalUpscalerError> for WgpuRenderError {
    fn from(error: super::external_upscaler::ExternalUpscalerError) -> Self {
        match error {
            super::external_upscaler::ExternalUpscalerError::DeviceLost => Self::DeviceLost,
            other => Self::External(other),
        }
    }
}
#[derive(Clone, Debug, thiserror::Error)]
pub enum WgpuRenderError {
    #[cfg(not(target_family = "wasm"))]
    #[error(transparent)]
    External(super::external_upscaler::ExternalUpscalerError),
    #[error("view {view:?} cannot satisfy {reason:?}")]
    Admission {
        view: crate::RenderViewId,
        reason: super::FallbackReason,
    },
    #[error("duplicate render view {0:?} in submission")]
    DuplicateView(crate::RenderViewId),
    #[error("WGPU device was lost")]
    DeviceLost,
    #[error("pipeline {label} exceeds the device contract: {violation:?}")]
    PipelineRequirements {
        label: &'static str,
        violation: nara_render_frame::PipelineRequirementViolation,
    },
    #[error("the GPU epoch is not admitting work")]
    DeviceUnavailable,
    #[error("another operation owns the GPU boundary")]
    GpuBoundaryBusy,
    #[error("the submission does not belong to the live GPU epoch")]
    StaleSubmission,
    #[error("extracted frame belongs to a different renderer, epoch or pass revision")]
    StaleExtraction,
    #[error("WGPU device error: {0}")]
    Device(String),
    #[error("GPU requirements cannot be satisfied: {0}")]
    DeviceRequirements(String),
    #[error("invalid render target: {0}")]
    InvalidTarget(&'static str),
    #[error("render resource exceeds capacity: {0}")]
    Capacity(&'static str),
    #[error("{resource} needs {requested} bytes with {used} of {limit} bytes already reserved")]
    ByteBudget {
        resource: &'static str,
        requested: u64,
        used: u64,
        limit: u64,
    },
    #[error("all pooled render targets are still in use")]
    TargetsBusy,
    #[error("incomplete submission, missing image {0:?}")]
    IncompleteImage(nara_asset::Handle<crate::RenderImage2d>),
    #[error("WGPU validation failed: {0}")]
    Validation(String),
    #[error(transparent)]
    Pass(std::sync::Arc<dyn std::error::Error + Send + Sync>),
    #[error(transparent)]
    Graph(#[from] crate::graph::GraphError),
    #[error(transparent)]
    Frame(#[from] crate::RenderFramePacketError),
}

impl From<crate::graph::FrameGraphError> for WgpuRenderError {
    fn from(error: crate::graph::FrameGraphError) -> Self {
        Self::Graph(error.into())
    }
}

impl From<crate::material::MaterialBindingError> for WgpuRenderError {
    fn from(error: crate::material::MaterialBindingError) -> Self {
        Self::Pass(std::sync::Arc::new(error))
    }
}
