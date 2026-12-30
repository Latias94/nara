use super::{
    GpuShaderContract, PlatformLimitProfile, PlatformTier, RuntimeRenderProfile, WgpuRenderError,
};
use nara_render_frame::{
    DeviceCapabilityLimits, PipelineRequirementViolation, PipelineRequirements, StageRequirements,
};
use wgpu::{DownlevelFlags as Flags, Limits};

#[must_use]
pub fn device_capability_limits(
    limits: &Limits,
    flags: Flags,
    features: wgpu::Features,
) -> DeviceCapabilityLimits {
    DeviceCapabilityLimits {
        per_stage: StageRequirements {
            storage_buffers: limits.max_storage_buffers_per_shader_stage,
            sampled_textures: limits.max_sampled_textures_per_shader_stage,
            uniform_buffers: limits.max_uniform_buffers_per_shader_stage,
            samplers: limits.max_samplers_per_shader_stage,
            storage_textures: limits.max_storage_textures_per_shader_stage,
            ..Default::default()
        },
        combined_buffers: std::num::NonZeroU32::new(
            limits.max_buffers_and_acceleration_structures_per_shader_stage,
        )
        .map(Into::into),
        bind_groups: limits.max_bind_groups,
        color_attachments: limits.max_color_attachments,
        color_bytes_per_sample: limits.max_color_attachment_bytes_per_sample,
        dynamic_uniform_buffers: limits.max_dynamic_uniform_buffers_per_pipeline_layout,
        dynamic_storage_buffers: limits.max_dynamic_storage_buffers_per_pipeline_layout,
        vertex_buffers: limits.max_vertex_buffers,
        max_bind_groups_plus_vertex_buffers: limits.max_bind_groups_plus_vertex_buffers,
        max_bindings_per_bind_group: limits.max_bindings_per_bind_group,
        vertex_writable_storage: features.contains(wgpu::Features::VERTEX_WRITABLE_STORAGE),
        fragment_writable_storage: flags.contains(Flags::FRAGMENT_WRITABLE_STORAGE),
        vertex_storage: flags.contains(Flags::VERTEX_STORAGE),
        fragment_storage: flags.contains(Flags::FRAGMENT_STORAGE),
        compute: flags.contains(Flags::COMPUTE_SHADERS)
            && limits.max_compute_invocations_per_workgroup > 0,
    }
}

/// Keep the portable layout contract independent of WGPU.
pub trait PipelineRequirementsExt {
    fn check_against_device(
        &self,
        limits: &Limits,
        flags: Flags,
        features: wgpu::Features,
    ) -> Result<(), PipelineRequirementViolation>;
}
impl PipelineRequirementsExt for PipelineRequirements {
    fn check_against_device(
        &self,
        limits: &Limits,
        flags: Flags,
        features: wgpu::Features,
    ) -> Result<(), PipelineRequirementViolation> {
        self.check(&device_capability_limits(limits, flags, features))
    }
}

pub(super) fn lacks_compute_storage(flags: Flags, limits: &Limits) -> bool {
    !flags.contains(Flags::COMPUTE_SHADERS)
        || limits.max_compute_invocations_per_workgroup == 0
        || limits.max_storage_buffers_per_shader_stage == 0
}

pub(super) fn validate_core(limits: &Limits, flags: Flags) -> Result<(), WgpuRenderError> {
    let mut minimum = Limits::default();
    // Native descriptor heaps and combined buffer slots are outside the WebGPU ABI.
    minimum.zero_native_only();
    minimum.max_non_sampler_bindings = 0;
    let mut missing = Vec::new();
    minimum.check_limits_with_fail_fn(limits, false, |name, required, available| {
        missing.push(format!("{name} requires {required}, available {available}"));
    });
    let absent = (Flags::VERTEX_STORAGE
        | Flags::FRAGMENT_STORAGE
        | Flags::FRAGMENT_WRITABLE_STORAGE
        | Flags::COMPUTE_SHADERS)
        - flags;
    if !absent.is_empty() {
        missing.push(format!("missing {absent:?}"));
    }
    if missing.is_empty() {
        Ok(())
    } else {
        Err(WgpuRenderError::Device(format!(
            "PortableWebGpu minimums unmet: {}",
            missing.join(", ")
        )))
    }
}

pub(super) fn effective_contract(limits: &Limits, flags: Flags) -> GpuShaderContract {
    let core = Limits::default();
    if validate_core(limits, flags).is_err() {
        GpuShaderContract::Restricted
    } else if limits.max_storage_buffers_per_shader_stage
        > core.max_storage_buffers_per_shader_stage
        || limits.max_storage_textures_per_shader_stage > core.max_storage_textures_per_shader_stage
        || limits.max_sampled_textures_per_shader_stage > core.max_sampled_textures_per_shader_stage
        || limits.max_bind_groups > core.max_bind_groups
        || limits.max_storage_buffer_binding_size > core.max_storage_buffer_binding_size
        || limits.max_texture_dimension_2d > core.max_texture_dimension_2d
    {
        GpuShaderContract::Native
    } else {
        GpuShaderContract::PortableWebGpu
    }
}

#[must_use]
pub fn resolve_device_limits(adapter: &wgpu::Adapter, tier: PlatformTier) -> Limits {
    resolve_device_limits_from_parts(
        &adapter.limits(),
        adapter.get_downlevel_capabilities().flags,
        adapter.get_info().backend,
        tier,
    )
}

#[must_use]
pub fn resolve_device_limits_from_parts(
    adapter: &Limits,
    flags: Flags,
    backend: wgpu::Backend,
    tier: PlatformTier,
) -> Limits {
    adaptive_limits(
        adapter,
        flags,
        backend,
        RuntimeRenderProfile::for_tier(tier).contract,
    )
}

/// Strict portable and native requests require the Core floor before native promotions.
pub fn resolve_device_limits_for_contract(
    adapter: &Limits,
    flags: Flags,
    backend: wgpu::Backend,
    contract: GpuShaderContract,
    strict_contract: bool,
) -> Result<Limits, WgpuRenderError> {
    if strict_contract && contract != GpuShaderContract::Restricted {
        validate_core(adapter, flags)?;
    }
    Ok(adaptive_limits(adapter, flags, backend, contract))
}

fn adaptive_limits(
    adapter: &Limits,
    flags: Flags,
    backend: wgpu::Backend,
    contract: GpuShaderContract,
) -> Limits {
    let mut limits = Limits::default();
    if contract == GpuShaderContract::Native {
        let profile = PlatformLimitProfile::DESKTOP;
        limits.max_texture_dimension_1d = profile.max_texture_dimension_2d;
        limits.max_texture_dimension_2d = profile.max_texture_dimension_2d;
        limits.max_texture_array_layers = profile.max_texture_array_layers;
        limits.max_buffer_size = profile.max_buffer_size;
        limits.max_storage_buffer_binding_size = profile.max_storage_buffer_binding_size;
        limits.max_non_sampler_bindings = profile.max_non_sampler_bindings;
        limits.max_storage_buffers_per_shader_stage = 16;
        limits.max_storage_textures_per_shader_stage = 8;
        limits.max_sampled_textures_per_shader_stage = 32;
        limits.max_buffers_and_acceleration_structures_per_shader_stage = 36;
    }
    if !flags.contains(Flags::COMPUTE_SHADERS) || adapter.max_compute_invocations_per_workgroup == 0
    {
        limits.max_compute_workgroup_storage_size = 0;
        limits.max_compute_invocations_per_workgroup = 0;
        limits.max_compute_workgroup_size_x = 0;
        limits.max_compute_workgroup_size_y = 0;
        limits.max_compute_workgroup_size_z = 0;
        limits.max_compute_workgroups_per_dimension = 0;
    }
    if backend == wgpu::Backend::Dx12 {
        limits.max_non_sampler_bindings = PlatformLimitProfile::DX12_MAX_NON_SAMPLER_BINDINGS;
    }
    limits.or_worse_values_from(adapter)
}
