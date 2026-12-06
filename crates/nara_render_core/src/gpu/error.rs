#[derive(Clone, Debug, thiserror::Error)]
pub enum WgpuRenderError {
    #[error("WGPU device was lost")]
    DeviceLost,
    #[error("the GPU epoch is not admitting work")]
    DeviceUnavailable,
    #[error("another operation owns the GPU boundary")]
    GpuBoundaryBusy,
    #[error("the submission does not belong to the live GPU epoch")]
    StaleSubmission,
    #[error("WGPU device error: {0}")]
    Device(String),
    #[error("invalid render target: {0}")]
    InvalidTarget(&'static str),
    #[error("render resource exceeds capacity: {0}")]
    Capacity(&'static str),
    #[error("all pooled render targets are still in use")]
    TargetsBusy,
    #[error("WGPU validation failed: {0}")]
    Validation(String),
    #[error(transparent)]
    Material3dResource(#[from] crate::material::Material3dResourceError),
    #[error(transparent)]
    Graph(#[from] crate::graph::GraphError),
    #[error(transparent)]
    Frame(#[from] crate::RenderFramePacketError),
}
