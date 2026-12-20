//! Adapter observations, CPU-only descriptors, and evidence-first launch gates
//! for optional acceleration structures.
use std::fmt;

use super::{GpuContext, GpuDeviceRequirements};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RayTracingCapabilities {
    pub supported: bool,
    pub ray_query: bool,
    pub ray_tracing_pipeline: bool,
    pub max_blas_geometry_count: u32,
    pub max_tlas_instance_count: u32,
}

impl RayTracingCapabilities {
    #[must_use]
    pub fn from_adapter(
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

    /// Returns `true` when device creation keeps experimental ray-tracing features disabled.
    #[must_use]
    pub fn experimental_features_disabled(requirements: &GpuDeviceRequirements) -> bool {
        !requirements.required_features.intersects(
            wgpu::Features::EXPERIMENTAL_RAY_QUERY
                | wgpu::Features::EXPERIMENTAL_RAY_TRACING_PIPELINES,
        )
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

/// Explicit off-screen lighting/visibility need justifying optional hardware ray tracing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RayTracingUseCase {
    OffScreenReflections,
    OffScreenOcclusion,
    HybridReflectionsAndOcclusion,
}

/// Measured workload evidence and fallback verification status for the hardware RT launch gate.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RayTracingWorkloadEvidence {
    pub use_case: Option<RayTracingUseCase>,
    pub requires_ray_tracing_pipeline: bool,
    pub required_blas_geometries: u32,
    pub required_tlas_instances: u32,
    /// Fraction (`0.0..=1.0`) of target hardware supporting the requested RT path.
    pub hardware_support_coverage: f32,
    /// Non-RT fallbacks (SSR, reflection probes, GTAO, shadows) verified with zero regressions.
    pub non_rt_fallback_verified: bool,
    /// Non-RT backends (WebGPU, GL, non-RT native adapters) remain 100% green by default.
    pub non_rt_backends_green: bool,
    pub rt_pass_cost_ms: f32,
    pub acceleration_structure_vram_bytes: u64,
}

/// Evidence-first launch thresholds for promoting optional hardware ray tracing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RayTracingLaunchCriteria {
    pub min_hardware_support_coverage: f32,
    pub max_rt_pass_cost_ms: f32,
    pub max_acceleration_structure_vram_bytes: u64,
    pub require_non_rt_fallback: bool,
}

impl Default for RayTracingLaunchCriteria {
    fn default() -> Self {
        Self {
            min_hardware_support_coverage: 0.50,
            max_rt_pass_cost_ms: 2.0,
            max_acceleration_structure_vram_bytes: 256 * 1024 * 1024,
            require_non_rt_fallback: true,
        }
    }
}

impl RayTracingLaunchCriteria {
    #[must_use]
    pub fn evaluate(
        &self,
        capabilities: RayTracingCapabilities,
        workload_evidence: &RayTracingWorkloadEvidence,
    ) -> RayTracingLaunchDecision {
        evaluate_rt_launch_gate(capabilities, workload_evidence, self)
    }
}

/// Structured reason explaining why hardware ray tracing remains deferred.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RayTracingGateReason {
    AdapterUnsupported,
    RayQueryUnsupported,
    RayTracingPipelineUnsupported,
    BlasGeometryLimitExceeded {
        required: u32,
        limit: u32,
    },
    TlasInstanceLimitExceeded {
        required: u32,
        limit: u32,
    },
    MissingOffScreenNeed,
    InsufficientHardwareCoverage {
        min_percent: u32,
        observed_percent: u32,
    },
    NonRtFallbackUnverified,
    NonRtBackendsNotGreen,
    FrameBudgetExceeded {
        max_cost_us: u32,
        observed_cost_us: u32,
    },
    VramBudgetExceeded {
        max_bytes: u64,
        observed_bytes: u64,
    },
    InvalidMetric,
}

impl fmt::Display for RayTracingGateReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::AdapterUnsupported => {
                write!(f, "adapter does not support native hardware ray tracing")
            }
            Self::RayQueryUnsupported => write!(f, "adapter does not support inline ray queries"),
            Self::RayTracingPipelineUnsupported => {
                write!(f, "adapter does not support ray-tracing pipelines")
            }
            Self::BlasGeometryLimitExceeded { required, limit } => {
                write!(
                    f,
                    "required {required} BLAS geometries exceed limit {limit}"
                )
            }
            Self::TlasInstanceLimitExceeded { required, limit } => {
                write!(f, "required {required} TLAS instances exceed limit {limit}")
            }
            Self::MissingOffScreenNeed => {
                write!(
                    f,
                    "no explicit off-screen reflection or occlusion need demonstrated"
                )
            }
            Self::InsufficientHardwareCoverage {
                min_percent,
                observed_percent,
            } => write!(
                f,
                "hardware support coverage {observed_percent}% is below required {min_percent}%"
            ),
            Self::NonRtFallbackUnverified => {
                write!(f, "mandatory non-RT fallback parity has not been verified")
            }
            Self::NonRtBackendsNotGreen => {
                write!(
                    f,
                    "non-RT backends are not confirmed green with experimental RT disabled"
                )
            }
            Self::FrameBudgetExceeded {
                max_cost_us,
                observed_cost_us,
            } => write!(
                f,
                "RT pass cost {observed_cost_us} us exceeds ceiling {max_cost_us} us"
            ),
            Self::VramBudgetExceeded {
                max_bytes,
                observed_bytes,
            } => write!(
                f,
                "acceleration-structure VRAM {observed_bytes} B exceeds ceiling {max_bytes} B"
            ),
            Self::InvalidMetric => write!(f, "non-finite or out-of-range RT telemetry metric"),
        }
    }
}

/// Go/no-go decision produced by [`evaluate_rt_launch_gate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RayTracingLaunchDecision {
    Ready { use_case: RayTracingUseCase },
    Defer { reasons: Vec<RayTracingGateReason> },
}

impl RayTracingLaunchDecision {
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    #[must_use]
    pub fn reasons(&self) -> &[RayTracingGateReason] {
        match self {
            Self::Ready { .. } => &[],
            Self::Defer { reasons } => reasons,
        }
    }
}

fn rt_ms_to_us(ms: f32) -> u32 {
    (f64::from(ms) * 1_000.0)
        .round()
        .clamp(0.0, f64::from(u32::MAX)) as u32
}

fn rt_share_to_percent(share: f32) -> u32 {
    (f64::from(share).clamp(0.0, 1.0) * 100.0).round() as u32
}

/// Evaluates whether an adapter and workload meet hardware RT launch criteria while keeping
/// non-RT fallbacks verified and default device creation free of experimental RT features.
#[must_use]
pub fn evaluate_rt_launch_gate(
    capabilities: RayTracingCapabilities,
    workload_evidence: &RayTracingWorkloadEvidence,
    criteria: &RayTracingLaunchCriteria,
) -> RayTracingLaunchDecision {
    let mut reasons = Vec::new();

    if !capabilities.supported {
        reasons.push(RayTracingGateReason::AdapterUnsupported);
    }
    if !capabilities.ray_query {
        reasons.push(RayTracingGateReason::RayQueryUnsupported);
    }
    if workload_evidence.requires_ray_tracing_pipeline && !capabilities.ray_tracing_pipeline {
        reasons.push(RayTracingGateReason::RayTracingPipelineUnsupported);
    }
    if capabilities.supported {
        if workload_evidence.required_blas_geometries > capabilities.max_blas_geometry_count {
            reasons.push(RayTracingGateReason::BlasGeometryLimitExceeded {
                required: workload_evidence.required_blas_geometries,
                limit: capabilities.max_blas_geometry_count,
            });
        }
        if workload_evidence.required_tlas_instances > capabilities.max_tlas_instance_count {
            reasons.push(RayTracingGateReason::TlasInstanceLimitExceeded {
                required: workload_evidence.required_tlas_instances,
                limit: capabilities.max_tlas_instance_count,
            });
        }
    }

    if workload_evidence.use_case.is_none() {
        reasons.push(RayTracingGateReason::MissingOffScreenNeed);
    }

    let coverage_valid = workload_evidence.hardware_support_coverage.is_finite()
        && (0.0..=1.0).contains(&workload_evidence.hardware_support_coverage)
        && criteria.min_hardware_support_coverage.is_finite()
        && (0.0..=1.0).contains(&criteria.min_hardware_support_coverage);
    if !coverage_valid {
        reasons.push(RayTracingGateReason::InvalidMetric);
    } else if workload_evidence.hardware_support_coverage < criteria.min_hardware_support_coverage {
        reasons.push(RayTracingGateReason::InsufficientHardwareCoverage {
            min_percent: rt_share_to_percent(criteria.min_hardware_support_coverage),
            observed_percent: rt_share_to_percent(workload_evidence.hardware_support_coverage),
        });
    }

    if criteria.require_non_rt_fallback && !workload_evidence.non_rt_fallback_verified {
        reasons.push(RayTracingGateReason::NonRtFallbackUnverified);
    }
    if !workload_evidence.non_rt_backends_green {
        reasons.push(RayTracingGateReason::NonRtBackendsNotGreen);
    }

    let cost_valid = workload_evidence.rt_pass_cost_ms.is_finite()
        && workload_evidence.rt_pass_cost_ms >= 0.0
        && criteria.max_rt_pass_cost_ms.is_finite()
        && criteria.max_rt_pass_cost_ms >= 0.0;
    if !cost_valid {
        if coverage_valid {
            reasons.push(RayTracingGateReason::InvalidMetric);
        }
    } else if workload_evidence.rt_pass_cost_ms > criteria.max_rt_pass_cost_ms {
        reasons.push(RayTracingGateReason::FrameBudgetExceeded {
            max_cost_us: rt_ms_to_us(criteria.max_rt_pass_cost_ms),
            observed_cost_us: rt_ms_to_us(workload_evidence.rt_pass_cost_ms),
        });
    }

    if workload_evidence.acceleration_structure_vram_bytes
        > criteria.max_acceleration_structure_vram_bytes
    {
        reasons.push(RayTracingGateReason::VramBudgetExceeded {
            max_bytes: criteria.max_acceleration_structure_vram_bytes,
            observed_bytes: workload_evidence.acceleration_structure_vram_bytes,
        });
    }

    if reasons.is_empty()
        && let Some(use_case) = workload_evidence.use_case
    {
        RayTracingLaunchDecision::Ready { use_case }
    } else {
        RayTracingLaunchDecision::Defer { reasons }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/gpu/ray_tracing.rs"]
mod tests;
