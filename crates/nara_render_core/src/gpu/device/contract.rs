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
        workgroup_size: [
            limits.max_compute_workgroup_size_x,
            limits.max_compute_workgroup_size_y,
            limits.max_compute_workgroup_size_z,
        ],
        workgroup_invocations: limits.max_compute_invocations_per_workgroup,
        workgroup_storage_bytes: limits.max_compute_workgroup_storage_size,
        vertex_attributes: limits.max_vertex_attributes,
        vertex_stride: limits.max_vertex_buffer_array_stride,
        shader_f16: features.contains(wgpu::Features::SHADER_F16),
        vertex_return: features.contains(wgpu::Features::EXPERIMENTAL_RAY_HIT_VERTEX_RETURN),
        per_stage: StageRequirements {
            acceleration_structures: limits.max_acceleration_structures_per_shader_stage,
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

/// Derive the portable contract from fixed bindings. Bindless descriptor arrays use separate native limits.
pub trait PipelineRequirementsExt {
    fn with_vertex_layouts(self, layouts: &[wgpu::VertexBufferLayout<'_>]) -> Self;
    fn from_bind_group_layouts(groups: &[&[wgpu::BindGroupLayoutEntry]]) -> Self;
    fn check_against_device(
        &self,
        limits: &Limits,
        flags: Flags,
        features: wgpu::Features,
    ) -> Result<(), PipelineRequirementViolation>;
}
impl PipelineRequirementsExt for PipelineRequirements {
    fn with_vertex_layouts(mut self, layouts: &[wgpu::VertexBufferLayout<'_>]) -> Self {
        self.vertex_buffers = layouts.len() as u32;
        for layout in layouts {
            self.vertex_stride = self.vertex_stride.max(layout.array_stride);
            self.vertex_attributes += layout.attributes.len() as u32;
            for attribute in layout.attributes {
                self.max_vertex_location = self
                    .max_vertex_location
                    .max(Some(attribute.shader_location));
            }
        }
        self
    }
    fn from_bind_group_layouts(groups: &[&[wgpu::BindGroupLayoutEntry]]) -> Self {
        use wgpu::{BindingType as B, BufferBindingType as Buffer, ShaderStages as S};
        let mut result = Self {
            bind_groups: groups.len() as u32,
            ..Self::default()
        };
        for entry in groups.iter().flat_map(|group| group.iter()) {
            result.max_binding_index = result.max_binding_index.max(Some(entry.binding));
            result.requires_compute |= entry.visibility.contains(S::COMPUTE);
            if entry.count.is_some() {
                continue;
            }
            if let B::Buffer {
                ty,
                has_dynamic_offset: true,
                ..
            } = entry.ty
            {
                match ty {
                    Buffer::Uniform => result.dynamic_uniform_buffers += 1,
                    Buffer::Storage { .. } => result.dynamic_storage_buffers += 1,
                }
            }
            for (stage, limits) in [
                (S::VERTEX, &mut result.vertex),
                (S::FRAGMENT, &mut result.fragment),
                (S::COMPUTE, &mut result.compute),
            ] {
                if !entry.visibility.contains(stage) {
                    continue;
                }
                let field = match entry.ty {
                    B::Buffer {
                        ty: Buffer::Uniform,
                        ..
                    } => &mut limits.uniform_buffers,
                    B::Buffer {
                        ty: Buffer::Storage { read_only: true },
                        ..
                    } => &mut limits.storage_buffers,
                    B::Buffer {
                        ty: Buffer::Storage { read_only: false },
                        ..
                    } => &mut limits.writable_storage_buffers,
                    B::Texture { .. } => &mut limits.sampled_textures,
                    B::Sampler(_) => &mut limits.samplers,
                    B::StorageTexture {
                        access: wgpu::StorageTextureAccess::ReadOnly,
                        ..
                    } => &mut limits.storage_textures,
                    B::StorageTexture { .. } => &mut limits.writable_storage_textures,
                    B::AccelerationStructure { vertex_return } => {
                        result.requires_vertex_return |= vertex_return;
                        &mut limits.acceleration_structures
                    }
                    B::ExternalTexture => {
                        limits.sampled_textures = limits.sampled_textures.saturating_add(4);
                        limits.samplers = limits.samplers.saturating_add(1);
                        &mut limits.uniform_buffers
                    }
                };
                *field = field.saturating_add(1);
            }
        }
        result
    }

    fn check_against_device(
        &self,
        limits: &Limits,
        flags: Flags,
        features: wgpu::Features,
    ) -> Result<(), PipelineRequirementViolation> {
        self.check(&device_capability_limits(limits, flags, features))
    }
}

/// Use the enabled device limits for prewarming. Recording also supplies adapter flags.
#[derive(Clone, Copy)]
pub struct PipelineDevice<'a> {
    device: &'a wgpu::Device,
    adapter: Option<&'a wgpu::Adapter>,
}
impl<'a> From<&'a super::GpuContext> for PipelineDevice<'a> {
    fn from(gpu: &'a super::GpuContext) -> Self {
        Self {
            device: gpu.device(),
            adapter: Some(gpu.adapter()),
        }
    }
}
impl<'a> From<&'a wgpu::Device> for PipelineDevice<'a> {
    fn from(device: &'a wgpu::Device) -> Self {
        Self {
            device,
            adapter: None,
        }
    }
}

/// Attachment and vertex inputs supplement the shared binding layout contract.
#[derive(Clone, Copy)]
pub enum PipelineTarget<'a> {
    Compute,
    Raster {
        colors: &'a [wgpu::TextureFormat],
        depth: Option<wgpu::TextureFormat>,
        samples: u32,
        vertex_buffers: u32,
    },
}

impl PipelineTarget<'_> {
    pub fn requirements(self, groups: &[&[wgpu::BindGroupLayoutEntry]]) -> PipelineRequirements {
        let mut req = PipelineRequirements::from_bind_group_layouts(groups);
        match self {
            Self::Compute => req.requires_compute = true,
            Self::Raster {
                colors,
                vertex_buffers,
                ..
            } => {
                req.vertex_buffers = vertex_buffers;
                req.color_attachments = colors.len() as u32;
                for format in colors {
                    req.color_bytes_per_sample = req
                        .color_bytes_per_sample
                        .next_multiple_of(format.target_component_alignment().unwrap_or(1))
                        .saturating_add(format.target_pixel_byte_cost().unwrap_or_default());
                }
            }
        }
        req
    }

    pub fn admit<'a>(
        self,
        device: impl Into<PipelineDevice<'a>>,
        label: &'static str,
        groups: &[&[wgpu::BindGroupLayoutEntry]],
    ) -> Result<(), WgpuRenderError> {
        self.validate(device.into(), label, groups, self.requirements(groups))
    }

    pub fn admit_compute<'a>(
        device: impl Into<PipelineDevice<'a>>,
        label: &'static str,
        groups: &[&[wgpu::BindGroupLayoutEntry]],
        size: [u32; 3],
        storage: u32,
    ) -> Result<(), WgpuRenderError> {
        let req = PipelineRequirements {
            workgroup_size: Some(size),
            workgroup_storage_bytes: Some(storage),
            ..Self::Compute.requirements(groups)
        };
        Self::Compute.validate(device.into(), label, groups, req)
    }

    pub fn admit_with_vertices<'a>(
        self,
        device: impl Into<PipelineDevice<'a>>,
        label: &'static str,
        groups: &[&[wgpu::BindGroupLayoutEntry]],
        layouts: &[wgpu::VertexBufferLayout<'_>],
    ) -> Result<(), WgpuRenderError> {
        self.validate(
            device.into(),
            label,
            groups,
            self.requirements(groups).with_vertex_layouts(layouts),
        )
    }

    /// Admit authored stages against the same layout and attachment checks as stock shaders.
    pub fn admit_wgsl<'a>(
        self,
        device: impl Into<PipelineDevice<'a>>,
        label: &'static str,
        groups: &[&[wgpu::BindGroupLayoutEntry]],
        source: &str,
    ) -> Result<(), WgpuRenderError> {
        self.validate(
            device.into(),
            label,
            groups,
            self.requirements(groups).with_wgsl(source),
        )
    }

    pub(crate) fn validate(
        self,
        gpu: PipelineDevice<'_>,
        label: &'static str,
        groups: &[&[wgpu::BindGroupLayoutEntry]],
        req: PipelineRequirements,
    ) -> Result<(), WgpuRenderError> {
        let PipelineDevice { device, adapter } = gpu;
        let flags = adapter.map_or_else(Flags::all, |a| a.get_downlevel_capabilities().flags);
        let limits = device.limits();
        let features = device.features();
        let formats = |format: wgpu::TextureFormat| {
            adapter.map_or_else(
                || format.guaranteed_format_features(features),
                |a| super::super::texture_cache::device_format_features(a, features, format),
            )
        };
        for entry in groups.iter().flat_map(|g| g.iter()) {
            if entry.count.is_some() {
                return Err(WgpuRenderError::Device(format!(
                    "{label} requires bindless descriptor array admission"
                )));
            }
            match entry.ty {
                wgpu::BindingType::AccelerationStructure { .. }
                    if !features.contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY) =>
                {
                    return Err(WgpuRenderError::Device(format!(
                        "{label} requires ray queries"
                    )));
                }
                wgpu::BindingType::StorageTexture { format, access, .. }
                    if !storage_access_supported(formats(format), access) =>
                {
                    return Err(WgpuRenderError::Device(format!(
                        "{label} unsupported {format:?} storage access {access:?}"
                    )));
                }
                _ => {}
            }
        }
        req.check_against_device(&limits, flags, features)
            .map_err(|violation| WgpuRenderError::PipelineRequirements { label, violation })?;
        if let Self::Raster {
            colors,
            depth,
            samples,
            ..
        } = self
        {
            for format in colors.iter().copied().chain(depth) {
                let caps = formats(format);
                if !super::supports_attachment(samples, features, format, caps) {
                    return Err(WgpuRenderError::Device(format!(
                        "{label} unsupported attachment {format:?} at {samples} samples"
                    )));
                }
            }
        }
        Ok(())
    }
}

pub fn storage_access_supported(
    caps: wgpu::TextureFormatFeatures,
    access: wgpu::StorageTextureAccess,
) -> bool {
    use wgpu::{StorageTextureAccess as A, TextureFormatFeatureFlags as F};
    caps.allowed_usages
        .contains(wgpu::TextureUsages::STORAGE_BINDING)
        && caps.flags.contains(match access {
            A::ReadOnly => F::STORAGE_READ_ONLY,
            A::WriteOnly => F::STORAGE_WRITE_ONLY,
            A::ReadWrite => F::STORAGE_READ_WRITE,
            A::Atomic => F::STORAGE_ATOMIC,
        })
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
        limits.max_bind_groups = 8;
        limits.max_bind_groups_plus_vertex_buffers = 24;
        limits.max_storage_buffers_per_shader_stage = 16;
        limits.max_storage_buffers_in_vertex_stage = 16;
        limits.max_storage_buffers_in_fragment_stage = 16;
        limits.max_storage_textures_per_shader_stage = 8;
        limits.max_storage_textures_in_vertex_stage = 8;
        limits.max_storage_textures_in_fragment_stage = 8;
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
