//! Ordered WebGPU compute dispatches that share Nara's device and submission lifetime.

pub mod deformed_pool;
mod job;
use crate::shader::{
    ComputeShaderAsset, ComputeShaderBinding, ComputeShaderBindingKind, ComputeShaderStorageAccess,
};
pub use job::ComputeJob;

use std::{
    collections::{BTreeMap, btree_map::Entry},
    future::poll_fn,
    ops::Range,
    sync::{Arc, Mutex},
    task::{Poll, Waker},
};

#[cfg(feature = "shader-reflect")]
use nara_shader_build::compute;

use super::{
    GpuContext, GpuEpoch, GpuMap, GpuSubmission, GpuWorkStatus, WgpuImageOutput, WgpuRenderError,
    device::{capture_gpu_errors, scoped_gpu_error},
};
#[cfg(feature = "shader-reflect")]
use crate::shader::wgsl::{parse_wgsl, validate_authored};
use crate::{
    ComputeBindingKind, ComputeBindingReflection, ComputeEntryReflection, ComputeStorageAccess,
};

/// A storage or uniform binding owned by one GPU epoch.
#[derive(Debug, Clone)]
pub struct ComputeBuffer {
    raw: wgpu::Buffer,
    epoch: GpuEpoch,
}

impl ComputeBuffer {
    /// Uses WebGPU core limits, reduced to the limits of the supplied device.
    pub fn validate(
        size: u64,
        usage: wgpu::BufferUsages,
        limits: &wgpu::Limits,
    ) -> Result<(), WgpuRenderError> {
        use wgpu::BufferUsages as Usage;
        let bindable = Usage::STORAGE | Usage::UNIFORM;
        let supported = bindable
            | Usage::COPY_SRC
            | Usage::COPY_DST
            | Usage::VERTEX
            | Usage::INDEX
            | Usage::INDIRECT
            | Usage::QUERY_RESOLVE;
        if !usage.intersects(bindable) || !supported.contains(usage) {
            return Err(invalid(
                "compute buffer requires storage or uniform usage and compatible WebGPU usages",
            ));
        }
        if size == 0 || !size.is_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT) {
            return Err(invalid(
                "compute buffer size must be a nonzero multiple of 4 bytes",
            ));
        }
        let limits = core_limits(limits);
        // A uniform or storage arena can exceed the binding limit. Check that limit
        // against each bound range when creating a pass.
        if size > limits.max_buffer_size {
            return Err(WgpuRenderError::Capacity("compute buffer size"));
        }
        Ok(())
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn new(
        gpu: &GpuContext,
        label: &str,
        size: u64,
        usage: wgpu::BufferUsages,
    ) -> Result<Self, WgpuRenderError> {
        pollster::block_on(Self::new_async(gpu, label, size, usage))
    }

    /// Allocates a buffer and waits for the device's creation errors on native or WebGPU.
    pub async fn new_async(
        gpu: &GpuContext,
        label: &str,
        size: u64,
        usage: wgpu::BufferUsages,
    ) -> Result<Self, WgpuRenderError> {
        Self::validate(size, usage, &gpu.device().limits())?;
        let raw = validated_creation(gpu, || {
            gpu.record_compute_buffer_creation();
            gpu.device().create_buffer(&wgpu::BufferDescriptor {
                label: Some(label),
                size,
                usage,
                mapped_at_creation: false,
            })
        })
        .await?;
        Ok(Self {
            raw,
            epoch: gpu.epoch(),
        })
    }

    pub const fn epoch(&self) -> GpuEpoch {
        self.epoch
    }

    /// Borrows the buffer for copies, rendering, or indirect commands. Keep the allocation live
    /// for all recorded commands and let the device manage destruction through the handles.
    pub fn buffer(&self) -> &wgpu::Buffer {
        &self.raw
    }

    /// Queues a write for the next submission. The offset and length must be multiples of four.
    pub fn write_bytes(
        &self,
        gpu: &GpuContext,
        offset: u64,
        bytes: &[u8],
    ) -> Result<(), WgpuRenderError> {
        check_epoch(gpu, self.epoch)?;
        self.require_usage(wgpu::BufferUsages::COPY_DST)?;
        let length = bytes.len() as u64;
        if !offset.is_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT)
            || !length.is_multiple_of(wgpu::COPY_BUFFER_ALIGNMENT)
            || offset
                .checked_add(length)
                .is_none_or(|end| end > self.raw.size())
        {
            return Err(invalid(
                "compute buffer write must be 4-byte aligned and in bounds",
            ));
        }
        let owner = gpu.owner()?;
        gpu.collect(&owner)?;
        if !bytes.is_empty() {
            gpu.queue().write_buffer(&self.raw, offset, bytes);
        }
        owner.check_live()
    }

    pub fn write_pod<T: bytemuck::Pod>(
        &self,
        gpu: &GpuContext,
        offset: u64,
        values: &[T],
    ) -> Result<(), WgpuRenderError> {
        self.write_bytes(gpu, offset, bytemuck::cast_slice(values))
    }

    fn require_usage(&self, usage: wgpu::BufferUsages) -> Result<(), WgpuRenderError> {
        if self.raw.usage().contains(usage) {
            Ok(())
        } else {
            Err(invalid(format!("compute buffer requires {usage:?} usage")))
        }
    }
}

/// Two equal allocations that can alternate as input and output of successive passes.
#[derive(Debug)]
pub struct ComputePingPongBuffer {
    current: ComputeBuffer,
    next: ComputeBuffer,
}

impl ComputePingPongBuffer {
    #[cfg(not(target_family = "wasm"))]
    pub fn new(
        gpu: &GpuContext,
        label: &str,
        size: u64,
        usage: wgpu::BufferUsages,
    ) -> Result<Self, WgpuRenderError> {
        pollster::block_on(Self::new_async(gpu, label, size, usage))
    }

    pub async fn new_async(
        gpu: &GpuContext,
        label: &str,
        size: u64,
        usage: wgpu::BufferUsages,
    ) -> Result<Self, WgpuRenderError> {
        Ok(Self {
            current: ComputeBuffer::new_async(gpu, &format!("{label} A"), size, usage).await?,
            next: ComputeBuffer::new_async(gpu, &format!("{label} B"), size, usage).await?,
        })
    }

    pub const fn current(&self) -> &ComputeBuffer {
        &self.current
    }

    pub const fn next(&self) -> &ComputeBuffer {
        &self.next
    }

    pub fn swap(&mut self) {
        std::mem::swap(&mut self.current, &mut self.next);
    }
}

/// One WGSL compute entry point with a bind group layout inferred from its resource usage.
#[derive(Debug, Clone, Copy)]
pub struct ComputePipelineSpec<'a> {
    pub label: &'a str,
    pub source: &'a str,
    pub entry_point: &'a str,
}

/// Validated pipeline tied to its device epoch. Reuse it across passes and graphs.
#[derive(Debug)]
pub struct ComputeShader {
    pipeline: wgpu::ComputePipeline,
    epoch: GpuEpoch,
    groups: BTreeMap<u32, ShaderGroup>,
    workgroup_size: [u32; 3],
}

#[derive(Debug)]
struct ShaderGroup {
    layout: wgpu::BindGroupLayout,
    bindings: BTreeMap<u32, ComputeBindingKind>,
}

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
    fn layouts(&self) -> Result<BTreeMap<u32, Vec<wgpu::BindGroupLayoutEntry>>, WgpuRenderError> {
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

    #[cfg(not(target_family = "wasm"))]
    pub fn compile_prereflected(
        &self,
        gpu: &GpuContext,
        reflection: &impl StaticComputeEntry,
    ) -> Result<ComputeShader, WgpuRenderError> {
        pollster::block_on(self.compile_prereflected_async(gpu, reflection))
    }

    /// Compiles a stock shader using trusted reflection from the same build. WebGPU
    /// still validates the WGSL and explicit pipeline layout on the device.
    pub async fn compile_prereflected_async(
        &self,
        gpu: &GpuContext,
        reflection: &impl StaticComputeEntry,
    ) -> Result<ComputeShader, WgpuRenderError> {
        let entry = self.check_static(&gpu.device().limits(), reflection)?;
        self.create_pipeline(gpu, entry, self.shader_requirements())
            .await
    }

    #[cfg(all(feature = "shader-reflect", not(target_family = "wasm")))]
    pub fn compile(&self, gpu: &GpuContext) -> Result<ComputeShader, WgpuRenderError> {
        pollster::block_on(self.compile_async(gpu))
    }

    /// Compiles against the device. On WebGPU the validation result arrives asynchronously.
    #[cfg(feature = "shader-reflect")]
    pub async fn compile_async(&self, gpu: &GpuContext) -> Result<ComputeShader, WgpuRenderError> {
        let (entry, requirements) = self.reflect_with_requirements(&gpu.device().limits())?;
        self.create_pipeline(gpu, entry, requirements).await
    }

    fn shader_requirements(&self) -> super::PipelineRequirements {
        super::PipelineRequirements::default().with_wgsl(self.source)
    }

    async fn create_pipeline(
        &self,
        gpu: &GpuContext,
        entry: ReflectedComputeEntry,
        shader: super::PipelineRequirements,
    ) -> Result<ComputeShader, WgpuRenderError> {
        let descriptors = entry.layouts()?;
        // Sparse group indices consume pipeline slots even where no layout is bound.
        let count = descriptors.keys().next_back().map_or(0, |i| i + 1);
        let slots: Vec<_> = (0..count)
            .map(|i| descriptors.get(&i).map_or(&[][..], Vec::as_slice))
            .collect();
        let target = super::PipelineTarget::Compute;
        let mut requirements = target.requirements(&slots);
        requirements.requires_shader_f16 = shader.requires_shader_f16;
        requirements.workgroup_size = Some(entry.workgroup_size);
        requirements.workgroup_storage_bytes = Some(entry.workgroup_storage_bytes);
        target.validate(gpu.into(), "compute", &slots, requirements)?;
        let device = gpu.device();
        let ReflectedComputeEntry {
            workgroup_size,
            groups: bindings,
            ..
        } = entry;
        let (pipeline, groups) = validated_creation(gpu, || {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(self.label),
                source: wgpu::ShaderSource::Wgsl(self.source.into()),
            });
            let mut layouts = BTreeMap::new();
            for (group, entries) in descriptors {
                layouts.insert(
                    group,
                    device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                        label: Some(self.label),
                        entries: &entries,
                    }),
                );
            }
            let slots: Vec<_> = (0..count).map(|i| layouts.get(&i)).collect();
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some(self.label),
                bind_group_layouts: &slots,
                immediate_size: 0,
            });
            let pipeline = super::create_compute_pipeline(
                device,
                &wgpu::ComputePipelineDescriptor {
                    label: Some(self.label),
                    layout: Some(&layout),
                    module: &module,
                    entry_point: Some(self.entry_point),
                    compilation_options: Default::default(),
                    cache: gpu.pipeline_cache(),
                },
            );
            let groups = bindings
                .into_iter()
                .map(|(group, bindings)| {
                    let layout = layouts[&group].clone();
                    (group, ShaderGroup { layout, bindings })
                })
                .collect();
            (pipeline, groups)
        })
        .await?;
        Ok(ComputeShader {
            pipeline,
            epoch: gpu.epoch(),
            groups,
            workgroup_size,
        })
    }

    /// Parses and validates dynamic WGSL, returning the selected entry's resource layout.
    #[cfg(feature = "shader-reflect")]
    pub fn reflect(&self, limits: &wgpu::Limits) -> Result<ReflectedComputeEntry, WgpuRenderError> {
        self.reflect_with_requirements(limits)
            .map(|(entry, _)| entry)
    }

    #[cfg(feature = "shader-reflect")]
    fn reflect_with_requirements(
        &self,
        limits: &wgpu::Limits,
    ) -> Result<(ReflectedComputeEntry, super::PipelineRequirements), WgpuRenderError> {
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
        let stage = super::StageRequirements {
            storage_buffers,
            uniform_buffers,
            sampled_textures,
            storage_textures,
            samplers,
            ..Default::default()
        };
        stage
            .check(&super::device_capability_limits(
                &limits,
                wgpu::DownlevelFlags::COMPUTE_SHADERS,
                wgpu::Features::empty(),
            ))
            .map_err(|error| {
                WgpuRenderError::Capacity(match error.limit {
                    super::StageLimit::CombinedBuffers => "compute buffers",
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

impl ComputeShader {
    #[cfg(not(target_family = "wasm"))]
    pub fn from_asset(
        gpu: &GpuContext,
        asset: &ComputeShaderAsset,
        entry_point: Option<&str>,
    ) -> Result<Self, WgpuRenderError> {
        pollster::block_on(Self::from_asset_async(gpu, asset, entry_point))
    }

    /// Uses the cooked entry directly. Omitting the name selects the asset's primary entry.
    pub async fn from_asset_async(
        gpu: &GpuContext,
        asset: &ComputeShaderAsset,
        entry_point: Option<&str>,
    ) -> Result<Self, WgpuRenderError> {
        let entry = match entry_point {
            Some(name) => asset
                .entry(name)
                .ok_or_else(|| invalid(format!("unknown compute entry point {name:?}")))?,
            None => asset.primary_entry(),
        };
        let spec = ComputePipelineSpec {
            label: &entry.entry_point,
            source: asset.wgsl(),
            entry_point: &entry.entry_point,
        };
        let reflection = spec.check_asset_entry(&gpu.device().limits(), entry)?;
        spec.create_pipeline(gpu, reflection, spec.shader_requirements())
            .await
    }

    pub const fn epoch(&self) -> GpuEpoch {
        self.epoch
    }

    pub const fn workgroup_size(&self) -> [u32; 3] {
        self.workgroup_size
    }
}

/// A resource in a compute bind group. Slice offsets and sizes are bytes. An omitted size extends to the end.
#[derive(Debug, Clone, Copy)]
pub enum ComputeBinding<'a> {
    StorageBuffer {
        binding: u32,
        buffer: &'a ComputeBuffer,
        read_only: bool,
    },
    UniformBuffer {
        binding: u32,
        buffer: &'a ComputeBuffer,
    },
    StorageBufferSlice {
        binding: u32,
        buffer: &'a ComputeBuffer,
        offset: u64,
        size: Option<u64>,
        read_only: bool,
    },
    UniformBufferSlice {
        binding: u32,
        buffer: &'a ComputeBuffer,
        offset: u64,
        size: Option<u64>,
    },
    /// Caller-owned view. The caller must retain any pool lease through GPU completion.
    /// Use [`Self::ImageOutput`] for a pooled render output. When binding multiple views of
    /// a mipmapped or array texture with a writable binding, use [`Self::Texture`] so the graph
    /// can check the subresources before recording.
    TextureView {
        binding: u32,
        view: &'a wgpu::TextureView,
        storage: bool,
    },
    /// Creates a view with a known subresource range for dispatch hazard validation.
    /// The caller owns the texture and any external lease. Access comes from the shader.
    Texture {
        binding: u32,
        texture: &'a wgpu::Texture,
        view: &'a wgpu::TextureViewDescriptor<'a>,
    },
    /// Samples a submitted, same-epoch render output. The graph owns the lease.
    ImageOutput {
        binding: u32,
        image: &'a WgpuImageOutput,
    },
    Sampler {
        binding: u32,
        sampler: &'a wgpu::Sampler,
    },
}

impl<'a> ComputeBinding<'a> {
    fn index(self) -> u32 {
        match self {
            Self::StorageBuffer { binding, .. }
            | Self::StorageBufferSlice { binding, .. }
            | Self::UniformBufferSlice { binding, .. }
            | Self::UniformBuffer { binding, .. }
            | Self::TextureView { binding, .. }
            | Self::Texture { binding, .. }
            | Self::ImageOutput { binding, .. }
            | Self::Sampler { binding, .. } => binding,
        }
    }

    fn buffer(self) -> Option<(&'a ComputeBuffer, wgpu::BufferBindingType)> {
        match self {
            Self::StorageBuffer {
                buffer, read_only, ..
            }
            | Self::StorageBufferSlice {
                buffer, read_only, ..
            } => Some((buffer, wgpu::BufferBindingType::Storage { read_only })),
            Self::UniformBuffer { buffer, .. } | Self::UniformBufferSlice { buffer, .. } => {
                Some((buffer, wgpu::BufferBindingType::Uniform))
            }
            _ => None,
        }
    }

    fn resource(
        self,
        gpu: &GpuContext,
        kind: ComputeBindingKind,
        textures: &mut Vec<TextureAccess<'a>>,
    ) -> Result<PassResource<'a>, WgpuRenderError> {
        use wgpu::BindingResource as Resource;
        let expected_buffer = match kind {
            ComputeBindingKind::UniformBuffer { min_size } => {
                Some((wgpu::BufferBindingType::Uniform, min_size))
            }
            ComputeBindingKind::StorageBuffer {
                read_only,
                min_size,
            } => Some((wgpu::BufferBindingType::Storage { read_only }, min_size)),
            _ => None,
        };
        if let Some((ty, min_size)) = expected_buffer
            && let Some((buffer, binding_type)) = self.buffer()
            && ty == binding_type
        {
            let usage = if ty == wgpu::BufferBindingType::Uniform {
                wgpu::BufferUsages::UNIFORM
            } else {
                wgpu::BufferUsages::STORAGE
            };
            check_epoch(gpu, buffer.epoch)?;
            buffer.require_usage(usage)?;
            let (offset, size) = match self {
                Self::StorageBufferSlice { offset, size, .. }
                | Self::UniformBufferSlice { offset, size, .. } => (offset, size),
                _ => (0, None),
            };
            let limits = gpu.device().limits();
            let core = core_limits(&limits);
            let (alignment, maximum) = if usage == wgpu::BufferUsages::UNIFORM {
                (
                    limits.min_uniform_buffer_offset_alignment,
                    core.max_uniform_buffer_binding_size,
                )
            } else {
                (
                    limits.min_storage_buffer_offset_alignment,
                    core.max_storage_buffer_binding_size,
                )
            };
            let remaining = buffer
                .raw
                .size()
                .checked_sub(offset)
                .ok_or_else(|| invalid("compute binding offset out of bounds"))?;
            let size = size.unwrap_or(remaining);
            if size > maximum {
                return Err(WgpuRenderError::Capacity("compute buffer binding size"));
            }
            if !offset.is_multiple_of(u64::from(alignment))
                || size == 0
                || size > remaining
                || !size.is_multiple_of(4)
                || size < u64::from(min_size)
            {
                return Err(invalid(format!(
                    "compute binding requires aligned in-bounds range of at least {min_size} bytes"
                )));
            }
            return Ok(PassResource::Borrowed(Resource::Buffer(
                wgpu::BufferBinding {
                    buffer: &buffer.raw,
                    offset,
                    size: wgpu::BufferSize::new(size),
                },
            )));
        }
        let resource = match (self, kind) {
            (
                Self::TextureView {
                    view,
                    storage: false,
                    ..
                },
                ComputeBindingKind::SampledTexture,
            )
            | (
                Self::TextureView {
                    view,
                    storage: true,
                    ..
                },
                ComputeBindingKind::StorageTexture(_),
            ) => Resource::TextureView(view),
            (
                Self::Texture { texture, view, .. },
                ComputeBindingKind::SampledTexture | ComputeBindingKind::StorageTexture(_),
            ) => {
                TextureAccess {
                    texture,
                    opaque_view: None,
                    range: Some(view_range(texture, view)?),
                    aspect: view.aspect,
                    writable: texture_writable(kind),
                }
                .register(textures)?;
                return Ok(PassResource::CreatedView(texture.create_view(view)));
            }
            (Self::ImageOutput { image, .. }, ComputeBindingKind::SampledTexture) => {
                image.texture_for_submission(gpu)?;
                Resource::TextureView(image.0.target().view)
            }
            (Self::Sampler { sampler, .. }, ComputeBindingKind::Sampler) => {
                Resource::Sampler(sampler)
            }
            _ => {
                return Err(invalid(format!(
                    "compute binding {} does not match the shader's resource type or access",
                    self.index()
                )));
            }
        };
        if let Resource::TextureView(view) = &resource {
            let view = *view;
            let texture = view.texture();
            // A pooled image output views the sole mip, layer, and color aspect.
            let format = texture.format();
            let single_subresource = texture.mip_level_count() == 1
                && array_layers(texture) == 1
                && !format.is_combined_depth_stencil_format()
                && !format.is_multi_planar_format();
            TextureAccess {
                texture,
                opaque_view: Some(view),
                range: single_subresource.then_some((0..1, 0..1)),
                aspect: wgpu::TextureAspect::All,
                writable: texture_writable(kind),
            }
            .register(textures)?;
        }
        Ok(PassResource::Borrowed(resource))
    }
}

enum PassResource<'a> {
    Borrowed(wgpu::BindingResource<'a>),
    CreatedView(wgpu::TextureView),
}

fn texture_writable(kind: ComputeBindingKind) -> bool {
    matches!(
        kind,
        ComputeBindingKind::StorageTexture(
            ComputeStorageAccess::WriteOnly | ComputeStorageAccess::ReadWrite
        )
    )
}

struct TextureAccess<'a> {
    texture: &'a wgpu::Texture,
    opaque_view: Option<&'a wgpu::TextureView>,
    range: Option<(Range<u32>, Range<u32>)>,
    aspect: wgpu::TextureAspect,
    writable: bool,
}

impl<'a> TextureAccess<'a> {
    fn register(self, textures: &mut Vec<Self>) -> Result<(), WgpuRenderError> {
        for prior in textures.iter() {
            self.validate_pair(prior)?;
        }
        textures.push(self);
        Ok(())
    }

    fn validate_pair(&self, other: &Self) -> Result<(), WgpuRenderError> {
        use wgpu::TextureAspect::All;
        if self.texture != other.texture
            || !(self.writable || other.writable)
            || self.aspect != other.aspect && self.aspect != All && other.aspect != All
        {
            return Ok(());
        }
        let overlaps = match (&self.range, &other.range) {
            (Some((mips, layers)), Some((other_mips, other_layers))) => {
                mips.start < other_mips.end
                    && other_mips.start < mips.end
                    && layers.start < other_layers.end
                    && other_layers.start < layers.end
            }
            _ if self.opaque_view.is_some() && self.opaque_view == other.opaque_view => true,
            // WGPU does not expose the ranges of opaque views.
            _ => {
                return Err(invalid(
                    "compute bindings sharing a writable texture require explicit view descriptors",
                ));
            }
        };
        if !overlaps {
            return Ok(());
        }
        Err(invalid(
            "compute pass aliases a writable texture subresource",
        ))
    }
}

fn array_layers(texture: &wgpu::Texture) -> u32 {
    match texture.dimension() {
        wgpu::TextureDimension::D2 => texture.depth_or_array_layers(),
        _ => 1,
    }
}

fn view_range(
    texture: &wgpu::Texture,
    view: &wgpu::TextureViewDescriptor<'_>,
) -> Result<(Range<u32>, Range<u32>), WgpuRenderError> {
    use wgpu::TextureViewDimension as View;

    if texture
        .format()
        .aspect_specific_format(view.aspect)
        .is_none()
    {
        return Err(invalid(
            "compute texture view aspect is invalid for its format",
        ));
    }
    let layers = array_layers(texture);
    let default_layers = match view.dimension {
        Some(View::Cube) => 6,
        Some(View::D2Array | View::CubeArray) | None => {
            layers.saturating_sub(view.base_array_layer)
        }
        _ => 1,
    };
    let mips = subresources(
        view.base_mip_level,
        view.mip_level_count,
        texture.mip_level_count(),
    )?;
    let layers = subresources(
        view.base_array_layer,
        Some(view.array_layer_count.unwrap_or(default_layers)),
        layers,
    )?;
    Ok((mips, layers))
}

fn subresources(base: u32, count: Option<u32>, total: u32) -> Result<Range<u32>, WgpuRenderError> {
    let end = count.map_or(Some(total), |count| base.checked_add(count));
    match end {
        Some(end) if base < end && end <= total => Ok(base..end),
        _ => Err(invalid(
            "compute texture view subresource range is out of bounds",
        )),
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ComputeBindGroup<'a> {
    pub group: u32,
    pub bindings: &'a [ComputeBinding<'a>],
}

/// One dispatch. Every group and binding used by the entry point must appear exactly once.
#[derive(Debug, Clone, Copy)]
pub struct ComputePassSpec<'a> {
    pub label: &'a str,
    pub pipeline: &'a ComputeShader,
    pub bind_groups: &'a [ComputeBindGroup<'a>],
    pub workgroups: [u32; 3],
}

impl ComputePassSpec<'_> {
    pub fn validate_dispatch(
        workgroups: [u32; 3],
        limits: &wgpu::Limits,
    ) -> Result<(), WgpuRenderError> {
        let max = core_limits(limits).max_compute_workgroups_per_dimension;
        if workgroups.into_iter().any(|size| size == 0 || size > max) {
            return Err(invalid(format!(
                "compute dispatch {workgroups:?} requires dimensions in 1..={max}"
            )));
        }
        Ok(())
    }

    fn create_groups(
        &self,
        gpu: &GpuContext,
        dispatch: &mut Dispatch,
    ) -> Result<(), WgpuRenderError> {
        if self.bind_groups.len() != self.pipeline.groups.len() {
            return Err(invalid("missing or extra compute bind groups"));
        }
        let mut buffers = Vec::new();
        let mut textures = Vec::new();
        for group in self.bind_groups {
            if dispatch
                .groups
                .iter()
                .any(|(index, _)| *index == group.group)
            {
                return Err(invalid(format!(
                    "duplicate compute bind group {}",
                    group.group
                )));
            }
            let reflected =
                self.pipeline.groups.get(&group.group).ok_or_else(|| {
                    invalid(format!("unexpected compute bind group {}", group.group))
                })?;
            let mut entries = BTreeMap::new();
            for &binding in group.bindings {
                let index = binding.index();
                let Entry::Vacant(entry) = entries.entry(index) else {
                    return Err(invalid(format!(
                        "duplicate compute binding {}:{index}",
                        group.group
                    )));
                };
                let kind = *reflected.bindings.get(&index).ok_or_else(|| {
                    invalid(format!(
                        "unexpected compute binding {}:{index}",
                        group.group
                    ))
                })?;
                entry.insert(binding.resource(gpu, kind, &mut textures)?);
                if let Some((buffer, ty)) = binding.buffer() {
                    let writable = ty == (wgpu::BufferBindingType::Storage { read_only: false });
                    if buffers
                        .iter()
                        .any(|&(other, prior)| other == &buffer.raw && (prior || writable))
                    {
                        return Err(invalid("compute pass aliases a writable buffer"));
                    }
                    buffers.push((&buffer.raw, writable));
                } else if let ComputeBinding::ImageOutput { image, .. } = binding {
                    dispatch.images.push(image.clone());
                }
            }
            if entries.len() != reflected.bindings.len() {
                return Err(invalid(format!(
                    "missing bindings for compute group {}",
                    group.group
                )));
            }
            let bindings: Vec<_> = entries
                .iter()
                .map(|(&binding, resource)| wgpu::BindGroupEntry {
                    binding,
                    resource: match resource {
                        PassResource::Borrowed(resource) => resource.clone(),
                        PassResource::CreatedView(view) => wgpu::BindingResource::TextureView(view),
                    },
                })
                .collect();
            let binding = super::bind_group(gpu.device(), self.label, &reflected.layout, &bindings);
            dispatch.groups.push((group.group, binding));
        }
        Ok(())
    }
}

struct Dispatch {
    label: String,
    pipeline: wgpu::ComputePipeline,
    groups: Vec<(u32, wgpu::BindGroup)>,
    indirect: Option<(wgpu::Buffer, u64)>,
    workgroups: [u32; 3],
    images: Vec<WgpuImageOutput>,
}

/// Reusable sequence of dispatches. Pass boundaries let WGPU transition resources between steps.
#[derive(Default)]
pub struct GpuComputeGraph {
    epoch: Option<GpuEpoch>,
    passes: Vec<Arc<Dispatch>>,
}

impl GpuComputeGraph {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn add_pass(
        &mut self,
        gpu: &GpuContext,
        spec: ComputePassSpec<'_>,
    ) -> Result<(), WgpuRenderError> {
        pollster::block_on(self.add_pass_async(gpu, spec))
    }

    /// Validates and owns the bindings for this dispatch. Call before recording a frame.
    pub async fn add_pass_async(
        &mut self,
        gpu: &GpuContext,
        spec: ComputePassSpec<'_>,
    ) -> Result<(), WgpuRenderError> {
        self.add_dispatch(gpu, spec, None).await
    }

    async fn add_dispatch(
        &mut self,
        gpu: &GpuContext,
        spec: ComputePassSpec<'_>,
        indirect: Option<(&ComputeBuffer, u64)>,
    ) -> Result<(), WgpuRenderError> {
        self.check_epoch(gpu)?;
        check_epoch(gpu, spec.pipeline.epoch)?;
        if let Some((buffer, offset)) = indirect {
            check_epoch(gpu, buffer.epoch)?;
            buffer.require_usage(wgpu::BufferUsages::INDIRECT)?;
            if !offset.is_multiple_of(4)
                || offset
                    .checked_add(12)
                    .is_none_or(|end| end > buffer.raw.size())
            {
                return Err(invalid(
                    "indirect dispatch requires three aligned u32 arguments",
                ));
            }
            let writable = wgpu::BufferBindingType::Storage { read_only: false };
            if spec
                .bind_groups
                .iter()
                .flat_map(|group| group.bindings)
                .any(|binding| {
                    binding.buffer().is_some_and(|(other, access)| {
                        other.raw == buffer.raw && access == writable
                    })
                })
            {
                return Err(invalid("indirect arguments alias writable storage"));
            }
        }
        ComputePassSpec::validate_dispatch(spec.workgroups, &gpu.device().limits())?;
        let mut dispatch = Dispatch {
            label: spec.label.into(),
            pipeline: spec.pipeline.pipeline.clone(),
            groups: Vec::with_capacity(spec.bind_groups.len()),
            indirect: indirect.map(|(buffer, offset)| (buffer.raw.clone(), offset)),
            workgroups: spec.workgroups,
            images: Vec::new(),
        };
        validated_creation(gpu, || spec.create_groups(gpu, &mut dispatch)).await??;
        self.passes.push(Arc::new(dispatch));
        self.epoch = Some(gpu.epoch());
        Ok(())
    }

    /// Records a graph of caller-owned resources into an encoder from this context's device.
    /// Graphs with [`ComputeBinding::ImageOutput`] must use [`Self::submit`] so their leases stay
    /// alive through verified completion.
    pub fn record_into(
        &self,
        gpu: &GpuContext,
        encoder: &mut (impl crate::gpu::PassEncoder + ?Sized),
    ) -> Result<(), WgpuRenderError> {
        self.check_epoch(gpu)?;
        let has_image_bindings = self.passes.iter().any(|pass| !pass.images.is_empty());
        if has_image_bindings {
            return Err(invalid(
                "compute graphs with image output leases must use submit",
            ));
        }
        self.encode(encoder);
        Ok(())
    }

    /// Retains the pipeline, bind groups, and image output leases through verified completion.
    /// Poll the context to service completion callbacks and retire the retained handles.
    pub fn submit(&self, gpu: &GpuContext) -> Result<GpuSubmission, WgpuRenderError> {
        let owner = gpu.owner()?;
        gpu.collect(&owner)?;
        self.check_epoch(gpu)?;
        for image in self.passes.iter().flat_map(|dispatch| &dispatch.images) {
            image.texture_for_submission(gpu)?;
        }
        let mut encoder = gpu.create_command_encoder("nara_compute");
        self.encode(&mut encoder);
        gpu.submit_owned(
            &owner,
            [encoder.finish()],
            vec![Box::new(self.passes.clone())],
        )
        .map(|(ticket, _)| ticket)
    }

    fn check_epoch(&self, gpu: &GpuContext) -> Result<(), WgpuRenderError> {
        check_epoch(gpu, self.epoch.unwrap_or_else(|| gpu.epoch()))
    }

    fn encode(&self, encoder: &mut (impl crate::gpu::PassEncoder + ?Sized)) {
        for dispatch in &self.passes {
            let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(&dispatch.label),
                timestamp_writes: None,
            });
            pass.set_pipeline(&dispatch.pipeline);
            for (group, binding) in &dispatch.groups {
                pass.set_bind_group(*group, binding, &[]);
            }
            let [x, y, z] = dispatch.workgroups;
            if let Some((buffer, offset)) = &dispatch.indirect {
                pass.dispatch_workgroups_indirect(buffer, *offset);
            } else {
                pass.dispatch_workgroups(x, y, z);
            }
        }
    }
}

/// Copies and maps a native compute buffer, waiting at most `timeout` for GPU completion.
#[cfg(not(target_family = "wasm"))]
pub fn readback_compute_buffer(
    gpu: &GpuContext,
    buffer: &ComputeBuffer,
    timeout: std::time::Duration,
) -> Result<Vec<u8>, WgpuRenderError> {
    let start = std::time::Instant::now();
    pollster::block_on(readback(gpu, buffer, |submission| {
        super::poll_gpu(
            gpu,
            Some(submission),
            timeout.saturating_sub(start.elapsed()),
        )
    }))
}

/// Copies and maps a buffer with `COPY_SRC`. The browser drives the completion callback.
/// On native, drive [`GpuContext::poll`] on the owner thread between polls of this future.
pub async fn readback_compute_buffer_async(
    gpu: &GpuContext,
    buffer: &ComputeBuffer,
) -> Result<Vec<u8>, WgpuRenderError> {
    readback(gpu, buffer, |_| Ok(())).await
}

async fn readback(
    gpu: &GpuContext,
    buffer: &ComputeBuffer,
    drive: impl FnOnce(wgpu::SubmissionIndex) -> Result<(), WgpuRenderError>,
) -> Result<Vec<u8>, WgpuRenderError> {
    check_epoch(gpu, buffer.epoch)?;
    buffer.require_usage(wgpu::BufferUsages::COPY_SRC)?;
    let staging = validated_creation(gpu, || {
        gpu.create_map_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_compute_readback"),
            size: buffer.raw.size(),
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        })
    })
    .await?;
    let completion = Arc::new(Mutex::new(ReadbackCompletion::default()));
    let (map, submission) = {
        let owner = gpu.owner()?;
        gpu.collect(&owner)?;
        let mut encoder = gpu.create_command_encoder("nara_compute_readback");
        encoder.copy_buffer_to_buffer(&buffer.raw, 0, staging.buffer(), 0, buffer.raw.size());
        let (ticket, submission) = gpu.submit_owned(&owner, [encoder.finish()], Vec::new())?;
        let map = gpu.map_buffer_owned(&owner, &ticket, &staging, wgpu::MapMode::Read)?;
        // The map and managed proof callbacks are delivered before this notification.
        let wake = Arc::downgrade(&completion);
        gpu.queue().on_submitted_work_done(move || {
            if let Some(completion) = wake.upgrade() {
                let waker = {
                    let mut completion = completion
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    completion.done = true;
                    completion.waker.take()
                };
                if let Some(waker) = waker {
                    waker.wake();
                }
            }
        });
        (map, submission)
    };
    drive(submission)?;
    poll_fn(|context| {
        gpu.callbacks().check_live()?;
        let mut completion = completion
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if completion.done {
            Poll::Ready(Ok::<(), WgpuRenderError>(()))
        } else {
            completion.waker = Some(context.waker().clone());
            Poll::Pending
        }
    })
    .await?;
    gpu.collect(&gpu.owner()?)?;
    readback_bytes(gpu, staging.buffer(), map)
}

#[derive(Default)]
struct ReadbackCompletion {
    done: bool,
    waker: Option<Waker>,
}

fn readback_bytes(
    gpu: &GpuContext,
    buffer: &wgpu::Buffer,
    map: GpuMap,
) -> Result<Vec<u8>, WgpuRenderError> {
    match map.status(gpu.epoch()) {
        GpuWorkStatus::Complete => (),
        GpuWorkStatus::Cancelled => return Err(WgpuRenderError::StaleSubmission),
        GpuWorkStatus::Pending | GpuWorkStatus::Failed => {
            return Err(WgpuRenderError::Device(
                "compute readback map did not complete".into(),
            ));
        }
    }
    let bytes = (|| {
        let mapped = buffer
            .get_mapped_range(..)
            .map_err(|error| WgpuRenderError::Device(error.to_string()))?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(mapped.len())
            .map_err(|_| WgpuRenderError::Capacity("compute readback bytes"))?;
        bytes.extend_from_slice(&mapped);
        Ok(bytes)
    })();
    buffer.unmap();
    bytes
}

async fn validated_creation<T>(
    gpu: &GpuContext,
    create: impl FnOnce() -> T,
) -> Result<T, WgpuRenderError> {
    let (value, errors) = {
        let owner = gpu.owner()?;
        gpu.collect(&owner)?;
        capture_gpu_errors(gpu.device(), create)
    };
    for error in errors {
        if let Some(error) = error.await {
            return Err(scoped_gpu_error(error));
        }
    }
    gpu.callbacks().check_live()?;
    Ok(value)
}

fn check_module_groups(limits: &wgpu::Limits, groups: u32) -> Result<(), WgpuRenderError> {
    if groups > limits.max_bind_groups {
        return Err(WgpuRenderError::Capacity("compute module bind groups"));
    }
    Ok(())
}

fn core_limits(limits: &wgpu::Limits) -> wgpu::Limits {
    // Preserve the negotiated layout width without raising portable stage or buffer budgets.
    wgpu::Limits {
        max_bind_groups: limits.max_bind_groups,
        ..wgpu::Limits::defaults()
    }
    .or_worse_values_from(limits)
}

fn check_epoch(gpu: &GpuContext, epoch: GpuEpoch) -> Result<(), WgpuRenderError> {
    if gpu.epoch() != epoch {
        return Err(WgpuRenderError::StaleSubmission);
    }
    gpu.callbacks().check_live()
}

fn invalid(message: impl Into<String>) -> WgpuRenderError {
    WgpuRenderError::Validation(message.into())
}
