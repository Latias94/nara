//! Adapter observations and CPU-only descriptors for optional acceleration structures.
use super::GpuContext;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RayTracingCapabilities {
    pub supported: bool,
    pub ray_query: bool,
    pub ray_tracing_pipeline: bool,
    pub max_blas_geometry_count: u32,
    pub max_tlas_instance_count: u32,
}

impl RayTracingCapabilities {
    fn from_adapter(
        backend: wgpu::Backend,
        features: wgpu::Features,
        limits: &wgpu::Limits,
    ) -> Self {
        if !matches!(
            backend,
            wgpu::Backend::Vulkan | wgpu::Backend::Metal | wgpu::Backend::Dx12
        ) || !features.contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY)
        {
            return Self::default();
        }
        let supported = limits.max_blas_geometry_count > 0
            && limits.max_tlas_instance_count > 0
            && limits.max_blas_primitive_count > 0;
        Self {
            supported,
            ray_query: supported,
            ray_tracing_pipeline: supported
                && features.contains(wgpu::Features::EXPERIMENTAL_RAY_TRACING_PIPELINES),
            max_blas_geometry_count: limits.max_blas_geometry_count,
            max_tlas_instance_count: limits.max_tlas_instance_count,
        }
    }
}

impl GpuContext {
    /// Reports adapter potential. Device creation does not enable experimental RT features.
    pub fn ray_tracing_capabilities(&self) -> RayTracingCapabilities {
        let adapter = self.adapter();
        RayTracingCapabilities::from_adapter(
            adapter.get_info().backend,
            adapter.features(),
            &adapter.limits(),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum RayTracingDescriptorError {
    #[error("expected nonempty indexed triangles within the vertex and u32 index bounds")]
    InvalidTriangles,
    #[error("unknown or conflicting acceleration structure flags")]
    InvalidFlags,
    #[error("instance transform must be finite and its visibility mask nonzero")]
    InvalidInstance,
}

/// One indexed triangle list, validated before its indices are uploaded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlasGeometryDesc {
    vertex_count: u32,
    index_count: u32,
    flags: u8,
}
impl BlasGeometryDesc {
    pub const OPAQUE: u8 = 1;
    pub const NO_DUPLICATE_ANY_HIT: u8 = 2;
    pub fn new(
        vertex_count: u32,
        indices: &[u32],
        flags: u8,
    ) -> Result<Self, RayTracingDescriptorError> {
        if flags & !(Self::OPAQUE | Self::NO_DUPLICATE_ANY_HIT) != 0 {
            return Err(RayTracingDescriptorError::InvalidFlags);
        }
        let index_count = u32::try_from(indices.len())
            .map_err(|_| RayTracingDescriptorError::InvalidTriangles)?;
        if vertex_count < 3
            || index_count == 0
            || !index_count.is_multiple_of(3)
            || indices.iter().any(|&i| i >= vertex_count)
        {
            return Err(RayTracingDescriptorError::InvalidTriangles);
        }
        Ok(Self {
            vertex_count,
            index_count,
            flags,
        })
    }
    pub const fn vertex_count(self) -> u32 {
        self.vertex_count
    }
    pub const fn index_count(self) -> u32 {
        self.index_count
    }
    pub const fn triangle_count(self) -> u32 {
        self.index_count / 3
    }
    pub const fn flags(self) -> u8 {
        self.flags
    }
}

/// Row-major affine transform and instance visibility for one BLAS.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TlasInstanceDesc {
    transform: [[f32; 4]; 3],
    mask: u8,
    flags: u8,
}
impl TlasInstanceDesc {
    pub const DISABLE_CULLING: u8 = 1;
    pub const FLIP_FACING: u8 = 2;
    pub const FORCE_OPAQUE: u8 = 4;
    pub const FORCE_NON_OPAQUE: u8 = 8;
    pub fn new(
        transform: [[f32; 4]; 3],
        mask: u8,
        flags: u8,
    ) -> Result<Self, RayTracingDescriptorError> {
        if mask == 0 || !transform.as_flattened().iter().all(|x| x.is_finite()) {
            return Err(RayTracingDescriptorError::InvalidInstance);
        }
        let opacity = Self::FORCE_OPAQUE | Self::FORCE_NON_OPAQUE;
        if flags & !(Self::DISABLE_CULLING | Self::FLIP_FACING | opacity) != 0
            || flags & opacity == opacity
        {
            return Err(RayTracingDescriptorError::InvalidFlags);
        }
        Ok(Self {
            transform,
            mask,
            flags,
        })
    }
    pub const fn transform(self) -> [[f32; 4]; 3] {
        self.transform
    }
    pub const fn mask(self) -> u8 {
        self.mask
    }
    pub const fn flags(self) -> u8 {
        self.flags
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/ray_tracing.rs"]
mod tests;
