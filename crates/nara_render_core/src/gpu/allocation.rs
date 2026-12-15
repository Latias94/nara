pub use nara_render_settings::{
    GpuAllocation, GpuAllocationId, GpuByteBudget, GpuByteReservation, SubmissionSequence,
};

/// Bind group residency tracked by exact resource keys and live allocation identities.
pub type ResidencyBindGroupCache<
    K = (wgpu::BindGroupLayout, Vec<GpuAllocationId>),
    V = wgpu::BindGroup,
> = nara_render_settings::ResidencyCache<K, V>;
