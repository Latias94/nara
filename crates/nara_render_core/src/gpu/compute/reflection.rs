use crate::shader::{ComputeShaderBinding, ComputeShaderBindingKind, ComputeShaderStorageAccess};
use std::collections::BTreeMap;

#[cfg(feature = "shader-reflect")]
use nara_shader_build::compute;

use super::{ComputePipelineSpec, WgpuRenderError, core_limits, invalid};
#[cfg(feature = "shader-reflect")]
use crate::shader::wgsl::{parse_wgsl, validate_authored};
use crate::{
    ComputeBindingKind, ComputeBindingReflection, ComputeEntryReflection, ComputeStorageAccess,
};

/// Per-entry reflection with device group slots and Core resource budgets.
#[derive(Debug)]
pub struct ReflectedComputeEntry {
    pub workgroup_size: [u32; 3],
    pub workgroup_storage_bytes: u32,
    pub groups: BTreeMap<u32, BTreeMap<u32, ComputeBindingKind>>,
    pub resources: BTreeMap<(u32, u32), ComputeShaderBindingKind>,
}

/// Entry metadata and exact handle layouts emitted from the same validated module.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypedComputeEntry {
    entry: ComputeEntryReflection,
    pub module_bind_groups: u32,
    // Const consumers cannot use Deref in a constant expression.
    pub workgroup_storage_bytes: u32,
    pub resources: &'static [ComputeShaderBinding],
}
impl TypedComputeEntry {
    pub const fn new(
        entry: ComputeEntryReflection,
        resources: &'static [ComputeShaderBinding],
        module_bind_groups: u32,
    ) -> Self {
        Self {
            module_bind_groups,
            workgroup_storage_bytes: entry.workgroup_storage_bytes,
            entry,
            resources,
        }
    }
}

impl std::ops::Deref for TypedComputeEntry {
    type Target = ComputeEntryReflection;
    fn deref(&self) -> &Self::Target {
        &self.entry
    }
}

pub trait StaticComputeEntry {
    fn module_bind_groups(&self, source: &str) -> Result<u32, WgpuRenderError>;
    fn entry(&self) -> &ComputeEntryReflection;
    fn resources(&self) -> &[ComputeShaderBinding];
}
impl StaticComputeEntry for TypedComputeEntry {
    fn module_bind_groups(&self, _: &str) -> Result<u32, WgpuRenderError> {
        Ok(self.module_bind_groups)
    }
    fn entry(&self) -> &ComputeEntryReflection {
        &self.entry
    }
    fn resources(&self) -> &[ComputeShaderBinding] {
        self.resources
    }
}
impl StaticComputeEntry for ComputeEntryReflection {
    fn module_bind_groups(&self, source: &str) -> Result<u32, WgpuRenderError> {
        nara_render_frame::literal_bind_group_count(source)
            .ok_or_else(|| invalid("nonliteral group requires typed module reflection"))
    }
    fn entry(&self) -> &ComputeEntryReflection {
        self
    }
    fn resources(&self) -> &[ComputeShaderBinding] {
        &[]
    }
}

fn handle_layout(kind: ComputeShaderBindingKind) -> Result<wgpu::BindingType, WgpuRenderError> {
    use ComputeShaderBindingKind as K;
    use wgpu::{
        BindingType as B, TextureFormat as F, TextureSampleType as S, TextureViewDimension as V,
    };
    let dimension = |view| match view {
        K::D1 => V::D1,
        K::D2 => V::D2,
        K::D2_ARRAY => V::D2Array,
        K::D3 => V::D3,
        K::CUBE => V::Cube,
        K::CUBE_ARRAY => V::CubeArray,
    };
    Ok(match kind {
        K::Sampler { comparison } => B::Sampler(if comparison {
            wgpu::SamplerBindingType::Comparison
        } else {
            wgpu::SamplerBindingType::Filtering
        }),
        K::SampledTexture {
            view,
            sample,
            multisampled,
        } => {
            if (multisampled && (view != K::D2 || sample == K::FILTERABLE_FLOAT))
                || (sample == K::DEPTH && matches!(view, K::D1 | K::D3))
            {
                return Err(invalid("invalid compute texture view or sample type"));
            }
            B::Texture {
                view_dimension: dimension(view),
                multisampled,
                sample_type: match sample {
                    K::FLOAT => S::Float { filterable: false },
                    K::FILTERABLE_FLOAT => S::Float { filterable: true },
                    K::UINT => S::Uint,
                    K::SINT => S::Sint,
                    K::DEPTH => S::Depth,
                },
            }
        }
        K::StorageTexture {
            view,
            access,
            format,
        } => {
            if matches!(view, K::CUBE | K::CUBE_ARRAY) {
                return Err(invalid("invalid compute storage texture view"));
            }
            B::StorageTexture {
                view_dimension: dimension(view),
                access: match access {
                    ComputeShaderStorageAccess::ReadOnly => wgpu::StorageTextureAccess::ReadOnly,
                    ComputeShaderStorageAccess::WriteOnly => wgpu::StorageTextureAccess::WriteOnly,
                    ComputeShaderStorageAccess::ReadWrite => wgpu::StorageTextureAccess::ReadWrite,
                },
                format: match format {
                    K::R8UNORM => F::R8Unorm,
                    K::R8SNORM => F::R8Snorm,
                    K::R8UINT => F::R8Uint,
                    K::R8SINT => F::R8Sint,
                    K::R16UINT => F::R16Uint,
                    K::R16SINT => F::R16Sint,
                    K::R16FLOAT => F::R16Float,
                    K::RG8UNORM => F::Rg8Unorm,
                    K::RG8SNORM => F::Rg8Snorm,
                    K::RG8UINT => F::Rg8Uint,
                    K::RG8SINT => F::Rg8Sint,
                    K::R32UINT => F::R32Uint,
                    K::R32SINT => F::R32Sint,
                    K::R32FLOAT => F::R32Float,
                    K::RG16UINT => F::Rg16Uint,
                    K::RG16SINT => F::Rg16Sint,
                    K::RG16FLOAT => F::Rg16Float,
                    K::RGBA8UNORM => F::Rgba8Unorm,
                    K::RGBA8SNORM => F::Rgba8Snorm,
                    K::RGBA8UINT => F::Rgba8Uint,
                    K::RGBA8SINT => F::Rgba8Sint,
                    K::BGRA8UNORM => F::Bgra8Unorm,
                    K::RGB10A2UINT => F::Rgb10a2Uint,
                    K::RGB10A2UNORM => F::Rgb10a2Unorm,
                    K::RG11B10UFLOAT => F::Rg11b10Ufloat,
                    K::R64UINT => F::R64Uint,
                    K::RG32UINT => F::Rg32Uint,
                    K::RG32SINT => F::Rg32Sint,
                    K::RG32FLOAT => F::Rg32Float,
                    K::RGBA16UINT => F::Rgba16Uint,
                    K::RGBA16SINT => F::Rgba16Sint,
                    K::RGBA16FLOAT => F::Rgba16Float,
                    K::RGBA32UINT => F::Rgba32Uint,
                    K::RGBA32SINT => F::Rgba32Sint,
                    K::RGBA32FLOAT => F::Rgba32Float,
                    K::R16UNORM => F::R16Unorm,
                    K::R16SNORM => F::R16Snorm,
                    K::RG16UNORM => F::Rg16Unorm,
                    K::RG16SNORM => F::Rg16Snorm,
                    K::RGBA16UNORM => F::Rgba16Unorm,
                    K::RGBA16SNORM => F::Rgba16Snorm,
                },
            }
        }
        _ => return Err(invalid("expected a compute texture or sampler")),
    })
}

impl ReflectedComputeEntry {
    pub(super) fn layouts(
        &self,
    ) -> Result<BTreeMap<u32, Vec<wgpu::BindGroupLayoutEntry>>, WgpuRenderError> {
        let mut result = BTreeMap::new();
        for (&group, bindings) in &self.groups {
            let mut entries = Vec::with_capacity(bindings.len());
            for (&binding, &kind) in bindings {
                let buffer = |ty, size: u32| wgpu::BindingType::Buffer {
                    ty,
                    has_dynamic_offset: false,
                    min_binding_size: wgpu::BufferSize::new(u64::from(size)),
                };
                let ty =
                    match kind {
                        ComputeBindingKind::UniformBuffer { min_size } => {
                            buffer(wgpu::BufferBindingType::Uniform, min_size)
                        }
                        ComputeBindingKind::StorageBuffer {
                            read_only,
                            min_size,
                        } => buffer(wgpu::BufferBindingType::Storage { read_only }, min_size),
                        _ => handle_layout(*self.resources.get(&(group, binding)).ok_or_else(
                            || invalid(format!("missing compute resource ABI {group}:{binding}")),
                        )?)?,
                    };
                entries.push(wgpu::BindGroupLayoutEntry {
                    binding,
                    ty,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    count: None,
                });
            }
            result.insert(group, entries);
        }
        Ok(result)
    }
}

impl ComputePipelineSpec<'_> {
    /// Checks WGSL, workgroup uniformity, the selected entry point and core/device limits on the CPU.
    /// Workgroup dimensions and workgroup storage sizes must be fixed at shader creation.
    #[cfg(feature = "shader-reflect")]
    pub fn validate(&self, limits: &wgpu::Limits) -> Result<[u32; 3], WgpuRenderError> {
        self.reflect(limits).map(|entry| entry.workgroup_size)
    }

    /// Checks trusted metadata generated from this exact source without parsing WGSL.
    /// Use validate for dynamically supplied or untrusted source.
    pub fn validate_prereflected(
        &self,
        limits: &wgpu::Limits,
        reflection: &impl StaticComputeEntry,
    ) -> Result<[u32; 3], WgpuRenderError> {
        self.check_static(limits, reflection)
            .map(|entry| entry.workgroup_size)
    }

    /// Parses and validates dynamic WGSL, returning the selected entry's resource layout.
    #[cfg(feature = "shader-reflect")]
    pub fn reflect(&self, limits: &wgpu::Limits) -> Result<ReflectedComputeEntry, WgpuRenderError> {
        self.reflect_with_requirements(limits)
            .map(|(entry, _)| entry)
    }

    #[cfg(feature = "shader-reflect")]
    pub(super) fn reflect_with_requirements(
        &self,
        limits: &wgpu::Limits,
    ) -> Result<(ReflectedComputeEntry, crate::gpu::PipelineRequirements), WgpuRenderError> {
        let module = parse_wgsl(self.source).map_err(WgpuRenderError::Validation)?;
        let requirements = self.shader_requirements().with_module(&module);
        let info = validate_authored(&module, self.source, |_| None)
            .map_err(WgpuRenderError::Validation)?;
        let entry = compute::reflect(&module, &info, self.entry_point)
            .map_err(WgpuRenderError::Validation)?;
        check_module_groups(limits, entry.module_bind_groups)?;
        let bindings = entry
            .bindings
            .into_iter()
            .map(ComputeShaderBinding::try_from)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| invalid(e.to_string()))?;
        let reflected = self.check_entry(
            limits,
            entry.entry_point,
            entry.workgroup_size,
            entry.workgroup_storage_bytes,
            bindings.iter().copied().map(Into::into),
            &bindings,
        )?;
        Ok((reflected, requirements))
    }

    pub fn check_static(
        &self,
        limits: &wgpu::Limits,
        reflection: &impl StaticComputeEntry,
    ) -> Result<ReflectedComputeEntry, WgpuRenderError> {
        check_module_groups(limits, reflection.module_bind_groups(self.source)?)?;
        let entry = reflection.entry();
        self.check_entry(
            limits,
            entry.entry_point,
            entry.workgroup_size,
            entry.workgroup_storage_bytes,
            entry.bindings.iter().copied(),
            reflection.resources(),
        )
    }

    pub fn check_asset_entry(
        &self,
        limits: &wgpu::Limits,
        entry: &crate::shader::ComputeShaderEntry,
    ) -> Result<ReflectedComputeEntry, WgpuRenderError> {
        check_module_groups(limits, entry.module_bind_groups)?;
        self.check_entry(
            limits,
            &entry.entry_point,
            entry.workgroup_size,
            entry.workgroup_storage_bytes,
            entry.bindings.iter().copied().map(Into::into),
            &entry.bindings,
        )
    }

    fn check_entry(
        &self,
        limits: &wgpu::Limits,
        name: &str,
        size: [u32; 3],
        workgroup_storage_bytes: u32,
        bindings: impl Iterator<Item = ComputeBindingReflection>,
        typed: &[ComputeShaderBinding],
    ) -> Result<ReflectedComputeEntry, WgpuRenderError> {
        if name.is_empty() || name != self.entry_point {
            return Err(invalid(format!(
                "compute entry point {name:?} does not match {:?}",
                self.entry_point
            )));
        }
        let limits = core_limits(limits);
        let maxima = [
            limits.max_compute_workgroup_size_x,
            limits.max_compute_workgroup_size_y,
            limits.max_compute_workgroup_size_z,
        ];
        if size
            .into_iter()
            .zip(maxima)
            .any(|(size, max)| size == 0 || size > max)
            || size.into_iter().product::<u32>() > limits.max_compute_invocations_per_workgroup
        {
            return Err(invalid(
                "compute workgroup size must be fixed, nonzero, and within core/device limits",
            ));
        }
        if workgroup_storage_bytes > limits.max_compute_workgroup_storage_size {
            return Err(WgpuRenderError::Capacity("compute workgroup storage"));
        }
        let mut groups = BTreeMap::<u32, BTreeMap<u32, ComputeBindingKind>>::new();
        let mut counts = [0_u32; 5];
        for ComputeBindingReflection {
            group,
            binding,
            kind,
        } in bindings
        {
            if group >= limits.max_bind_groups
                || group >= limits.max_bind_groups_plus_vertex_buffers
                || binding >= limits.max_bindings_per_bind_group
            {
                return Err(WgpuRenderError::Capacity(
                    "compute bind group or binding index",
                ));
            }
            if groups
                .entry(group)
                .or_default()
                .insert(binding, kind)
                .is_some()
            {
                return Err(invalid(format!(
                    "duplicate compute binding {group}:{binding}"
                )));
            }
            let counter = match kind {
                ComputeBindingKind::StorageBuffer { min_size, .. }
                | ComputeBindingKind::UniformBuffer { min_size } => {
                    let (index, max_size) =
                        if matches!(kind, ComputeBindingKind::UniformBuffer { .. }) {
                            (1, limits.max_uniform_buffer_binding_size)
                        } else {
                            (0, limits.max_storage_buffer_binding_size)
                        };
                    if u64::from(min_size) > max_size.min(limits.max_buffer_size) {
                        return Err(WgpuRenderError::Capacity("compute buffer binding size"));
                    }
                    index
                }
                ComputeBindingKind::SampledTexture => 2,
                ComputeBindingKind::StorageTexture(_) => 3,
                ComputeBindingKind::Sampler => 4,
            };
            counts[counter] += 1;
        }
        let [
            storage_buffers,
            uniform_buffers,
            sampled_textures,
            storage_textures,
            samplers,
        ] = counts;
        let stage = crate::gpu::StageRequirements {
            storage_buffers,
            uniform_buffers,
            sampled_textures,
            storage_textures,
            samplers,
            ..Default::default()
        };
        stage
            .check(&crate::gpu::device_capability_limits(
                &limits,
                wgpu::DownlevelFlags::COMPUTE_SHADERS,
                wgpu::Features::empty(),
            ))
            .map_err(|error| {
                WgpuRenderError::Capacity(match error.limit {
                    crate::gpu::StageLimit::CombinedBuffers => "compute buffers",
                    _ => "compute stage bindings",
                })
            })?;
        let mut resources = BTreeMap::new();
        for &b in typed {
            let expected = ComputeBindingReflection::from(b);
            if groups.get(&b.group).and_then(|g| g.get(&b.binding)) != Some(&expected.kind) {
                return Err(invalid("compute resource slot or category mismatch"));
            }
            if matches!(
                b.kind,
                ComputeShaderBindingKind::UniformBuffer { .. }
                    | ComputeShaderBindingKind::StorageBuffer { .. }
            ) {
                continue;
            }
            handle_layout(b.kind)?;
            if resources.insert((b.group, b.binding), b.kind).is_some() {
                return Err(invalid("duplicate compute resource ABI"));
            }
        }
        if resources.len() != (sampled_textures + storage_textures + samplers) as usize {
            return Err(invalid("incomplete compute resource ABI"));
        }
        Ok(ReflectedComputeEntry {
            resources,
            workgroup_size: size,
            workgroup_storage_bytes,
            groups,
        })
    }
}

impl From<ComputeShaderBinding> for ComputeBindingReflection {
    fn from(value: ComputeShaderBinding) -> Self {
        use ComputeShaderBindingKind as Kind;
        use ComputeShaderStorageAccess as Access;
        let kind = match value.kind {
            Kind::UniformBuffer { min_size } => ComputeBindingKind::UniformBuffer { min_size },
            Kind::StorageBuffer {
                read_only,
                min_size,
            } => ComputeBindingKind::StorageBuffer {
                read_only,
                min_size,
            },
            Kind::SampledTexture { .. } => ComputeBindingKind::SampledTexture,
            Kind::StorageTexture { access, .. } => {
                ComputeBindingKind::StorageTexture(match access {
                    Access::ReadOnly => ComputeStorageAccess::ReadOnly,
                    Access::WriteOnly => ComputeStorageAccess::WriteOnly,
                    Access::ReadWrite => ComputeStorageAccess::ReadWrite,
                })
            }
            Kind::Sampler { .. } => ComputeBindingKind::Sampler,
        };
        Self {
            group: value.group,
            binding: value.binding,
            kind,
        }
    }
}

fn check_module_groups(limits: &wgpu::Limits, groups: u32) -> Result<(), WgpuRenderError> {
    if groups > limits.max_bind_groups {
        return Err(WgpuRenderError::Capacity("compute module bind groups"));
    }
    Ok(())
}
