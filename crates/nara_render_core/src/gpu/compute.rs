//! Ordered WebGPU compute dispatches that share Nara's device and submission lifetime.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

static NEXT_COMPUTE_BUFFER_ID: AtomicU64 = AtomicU64::new(1);

use naga::{AddressSpace, ImageClass, StorageAccess, TypeInner};

use super::{GpuContext, GpuEpoch, GpuSubmission, WgpuRenderError};
use crate::shader::wgsl::{parse_wgsl, validate_wgsl};

/// A whole-buffer storage or uniform binding owned by one GPU epoch.
#[derive(Debug, Clone)]
pub struct ComputeBuffer {
    id: u64,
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
        if size > limits.max_buffer_size
            || usage.contains(Usage::STORAGE) && size > limits.max_storage_buffer_binding_size
            || usage.contains(Usage::UNIFORM) && size > limits.max_uniform_buffer_binding_size
        {
            return Err(WgpuRenderError::Capacity("compute buffer size"));
        }
        Ok(())
    }

    pub fn new(
        gpu: &GpuContext,
        label: &str,
        size: u64,
        usage: wgpu::BufferUsages,
    ) -> Result<Self, WgpuRenderError> {
        Self::validate(size, usage, &gpu.device().limits())?;
        let owner = gpu.owner()?;
        gpu.collect(&owner)?;
        let raw = gpu.device().create_buffer(&wgpu::BufferDescriptor {
            label: Some(label),
            size,
            usage,
            mapped_at_creation: false,
        });
        owner.check_live()?;
        let id = NEXT_COMPUTE_BUFFER_ID.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            id,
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
    pub fn new(
        gpu: &GpuContext,
        label: &str,
        size: u64,
        usage: wgpu::BufferUsages,
    ) -> Result<Self, WgpuRenderError> {
        Ok(Self {
            current: ComputeBuffer::new(gpu, &format!("{label} A"), size, usage)?,
            next: ComputeBuffer::new(gpu, &format!("{label} B"), size, usage)?,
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
    bindings: BTreeMap<u32, BindingKind>,
}

#[derive(Debug, Clone, Copy)]
enum BindingKind {
    StorageBuffer { read_only: bool, min_size: u32 },
    UniformBuffer { min_size: u32 },
    TextureView { storage: bool },
    Sampler,
}

type ReflectedGroups = BTreeMap<u32, BTreeMap<u32, BindingKind>>;

impl ComputePipelineSpec<'_> {
    /// Checks WGSL, the selected entry point and the core/device resource limits on the CPU.
    /// Workgroup dimensions and workgroup storage sizes must be fixed at shader creation.
    pub fn validate(&self, limits: &wgpu::Limits) -> Result<[u32; 3], WgpuRenderError> {
        self.reflect(limits).map(|(size, _)| size)
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn compile(&self, gpu: &GpuContext) -> Result<ComputeShader, WgpuRenderError> {
        pollster::block_on(self.compile_async(gpu))
    }

    /// Compiles against the device. On WebGPU the validation result arrives asynchronously.
    pub async fn compile_async(&self, gpu: &GpuContext) -> Result<ComputeShader, WgpuRenderError> {
        let device = gpu.device();
        let (workgroup_size, bindings) = self.reflect(&device.limits())?;
        let (pipeline, groups) = validated_creation(gpu, || {
            let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(self.label),
                source: wgpu::ShaderSource::Wgsl(self.source.into()),
            });
            let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
                label: Some(self.label),
                layout: None,
                module: &module,
                entry_point: Some(self.entry_point),
                compilation_options: Default::default(),
                cache: None,
            });
            let groups = bindings
                .into_iter()
                .map(|(group, bindings)| {
                    let layout = pipeline.get_bind_group_layout(group);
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

    fn reflect(
        &self,
        limits: &wgpu::Limits,
    ) -> Result<([u32; 3], ReflectedGroups), WgpuRenderError> {
        let module = parse_wgsl(self.source).map_err(WgpuRenderError::Validation)?;
        let info = validate_wgsl(&module, self.source).map_err(WgpuRenderError::Validation)?;
        let (index, entry) = module
            .entry_points
            .iter()
            .enumerate()
            .find(|(_, entry)| {
                entry.stage == naga::ShaderStage::Compute && entry.name == self.entry_point
            })
            .ok_or_else(|| {
                invalid(format!(
                    "missing compute entry point {:?}",
                    self.entry_point
                ))
            })?;
        let limits = core_limits(limits);
        let size = entry.workgroup_size;
        let maxima = [
            limits.max_compute_workgroup_size_x,
            limits.max_compute_workgroup_size_y,
            limits.max_compute_workgroup_size_z,
        ];
        if entry.workgroup_size_overrides.is_some()
            || size
                .into_iter()
                .zip(maxima)
                .any(|(size, max)| size == 0 || size > max)
            || size.into_iter().product::<u32>() > limits.max_compute_invocations_per_workgroup
        {
            return Err(invalid(
                "compute workgroup size must be fixed, nonzero, and within core/device limits",
            ));
        }
        let mut groups = ReflectedGroups::new();
        let mut counts = [0_u32; 5];
        let mut workgroup_bytes = 0_u64;
        for (handle, global) in module.global_variables.iter() {
            if info.get_entry_point(index)[handle].is_empty() {
                continue;
            }
            let ty = &module.types[global.ty].inner;
            if global.space == AddressSpace::WorkGroup {
                if matches!(
                    ty,
                    TypeInner::Array {
                        size: naga::ArraySize::Pending(_),
                        ..
                    }
                ) {
                    return Err(invalid("compute workgroup storage size must be fixed"));
                }
                workgroup_bytes += u64::from(ty.size(module.to_ctx())).next_multiple_of(16);
            }
            let Some(binding) = global.binding else {
                continue;
            };
            if binding.group >= limits.max_bind_groups
                || binding.binding >= limits.max_bindings_per_bind_group
            {
                return Err(WgpuRenderError::Capacity(
                    "compute bind group or binding index",
                ));
            }
            let kind = match (global.space, ty) {
                (AddressSpace::Storage { access }, ty)
                    if !matches!(ty, TypeInner::BindingArray { .. }) =>
                {
                    BindingKind::StorageBuffer {
                        read_only: access == StorageAccess::LOAD,
                        min_size: ty.size(module.to_ctx()),
                    }
                }
                (AddressSpace::Uniform, ty) if !matches!(ty, TypeInner::BindingArray { .. }) => {
                    BindingKind::UniformBuffer {
                        min_size: ty.size(module.to_ctx()),
                    }
                }
                (
                    AddressSpace::Handle,
                    TypeInner::Image {
                        class: ImageClass::Storage { .. },
                        ..
                    },
                ) => BindingKind::TextureView { storage: true },
                (
                    AddressSpace::Handle,
                    TypeInner::Image {
                        class: ImageClass::Sampled { .. } | ImageClass::Depth { .. },
                        ..
                    },
                ) => BindingKind::TextureView { storage: false },
                (AddressSpace::Handle, TypeInner::Sampler { .. }) => BindingKind::Sampler,
                _ => return Err(invalid("unsupported compute resource type")),
            };
            let (counter, maximum, name) = match kind {
                BindingKind::StorageBuffer { .. } => (
                    0,
                    limits.max_storage_buffers_per_shader_stage,
                    "compute storage buffers",
                ),
                BindingKind::UniformBuffer { .. } => (
                    1,
                    limits.max_uniform_buffers_per_shader_stage,
                    "compute uniform buffers",
                ),
                BindingKind::TextureView { storage: false } => (
                    2,
                    limits.max_sampled_textures_per_shader_stage,
                    "compute sampled textures",
                ),
                BindingKind::TextureView { storage: true } => (
                    3,
                    limits.max_storage_textures_per_shader_stage,
                    "compute storage textures",
                ),
                BindingKind::Sampler => {
                    (4, limits.max_samplers_per_shader_stage, "compute samplers")
                }
            };
            counts[counter] += 1;
            if counts[counter] > maximum {
                return Err(WgpuRenderError::Capacity(name));
            }
            groups
                .entry(binding.group)
                .or_default()
                .insert(binding.binding, kind);
        }
        if workgroup_bytes > u64::from(limits.max_compute_workgroup_storage_size) {
            return Err(WgpuRenderError::Capacity("compute workgroup storage"));
        }
        Ok((size, groups))
    }
}

impl ComputeShader {
    pub const fn epoch(&self) -> GpuEpoch {
        self.epoch
    }

    pub const fn workgroup_size(&self) -> [u32; 3] {
        self.workgroup_size
    }
}

/// A resource in a compute bind group. Buffers are bound over their full size.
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
    TextureView {
        binding: u32,
        view: &'a wgpu::TextureView,
        storage: bool,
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
            | Self::UniformBuffer { binding, .. }
            | Self::TextureView { binding, .. }
            | Self::Sampler { binding, .. } => binding,
        }
    }

    fn resource(
        self,
        gpu: &GpuContext,
        kind: BindingKind,
    ) -> Result<wgpu::BindingResource<'a>, WgpuRenderError> {
        match (self, kind) {
            (
                Self::StorageBuffer {
                    buffer, read_only, ..
                },
                BindingKind::StorageBuffer {
                    read_only: expected,
                    min_size,
                },
            ) if read_only == expected => {
                buffer_resource(gpu, buffer, wgpu::BufferUsages::STORAGE, min_size)
            }
            (Self::UniformBuffer { buffer, .. }, BindingKind::UniformBuffer { min_size }) => {
                buffer_resource(gpu, buffer, wgpu::BufferUsages::UNIFORM, min_size)
            }
            (
                Self::TextureView { view, storage, .. },
                BindingKind::TextureView { storage: expected },
            ) if storage == expected => Ok(wgpu::BindingResource::TextureView(view)),
            (Self::Sampler { sampler, .. }, BindingKind::Sampler) => {
                Ok(wgpu::BindingResource::Sampler(sampler))
            }
            _ => Err(invalid(format!(
                "compute binding {} does not match the shader's resource type or access",
                self.index()
            ))),
        }
    }
}

fn buffer_resource<'a>(
    gpu: &GpuContext,
    buffer: &'a ComputeBuffer,
    usage: wgpu::BufferUsages,
    min_size: u32,
) -> Result<wgpu::BindingResource<'a>, WgpuRenderError> {
    check_epoch(gpu, buffer.epoch)?;
    buffer.require_usage(usage)?;
    if buffer.raw.size() < u64::from(min_size) {
        return Err(invalid(format!(
            "compute binding requires at least {min_size} bytes"
        )));
    }
    Ok(buffer.raw.as_entire_binding())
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
        let max = limits.max_compute_workgroups_per_dimension;
        if workgroups.into_iter().any(|size| size == 0 || size > max) {
            return Err(invalid(format!(
                "compute dispatch {workgroups:?} requires dimensions in 1..={max}"
            )));
        }
        Ok(())
    }
}

struct Dispatch {
    label: String,
    pipeline: wgpu::ComputePipeline,
    groups: Vec<(u32, wgpu::BindGroup)>,
    workgroups: [u32; 3],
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
        self.check_epoch(gpu)?;
        check_epoch(gpu, spec.pipeline.epoch)?;
        ComputePassSpec::validate_dispatch(spec.workgroups, &gpu.device().limits())?;
        let mut groups = BTreeMap::new();
        let mut buffers = BTreeMap::new();
        for group in spec.bind_groups {
            let reflected =
                spec.pipeline.groups.get(&group.group).ok_or_else(|| {
                    invalid(format!("unexpected compute bind group {}", group.group))
                })?;
            let mut entries = BTreeMap::new();
            for &binding in group.bindings {
                let index = binding.index();
                let kind = *reflected.bindings.get(&index).ok_or_else(|| {
                    invalid(format!(
                        "unexpected compute binding {}:{index}",
                        group.group
                    ))
                })?;
                let resource = binding.resource(gpu, kind)?;
                let buffer_access = match binding {
                    ComputeBinding::StorageBuffer {
                        buffer, read_only, ..
                    } => Some((buffer.id, !read_only)),
                    ComputeBinding::UniformBuffer { buffer, .. } => Some((buffer.id, false)),
                    _ => None,
                };
                if let Some((buffer_id, writable)) = buffer_access
                    && buffers
                        .insert(buffer_id, writable)
                        .is_some_and(|prior| prior || writable)
                {
                    return Err(invalid("compute pass aliases a writable buffer"));
                }
                if entries
                    .insert(
                        index,
                        wgpu::BindGroupEntry {
                            binding: index,
                            resource,
                        },
                    )
                    .is_some()
                {
                    return Err(invalid(format!(
                        "duplicate compute binding {}:{index}",
                        group.group
                    )));
                }
            }
            if entries.len() != reflected.bindings.len() {
                return Err(invalid(format!(
                    "missing bindings for compute group {}",
                    group.group
                )));
            }
            if groups
                .insert(
                    group.group,
                    (&reflected.layout, entries.into_values().collect::<Vec<_>>()),
                )
                .is_some()
            {
                return Err(invalid(format!(
                    "duplicate compute bind group {}",
                    group.group
                )));
            }
        }
        if groups.len() != spec.pipeline.groups.len() {
            return Err(invalid("missing compute bind groups"));
        }
        let groups = validated_creation(gpu, || {
            groups
                .into_iter()
                .map(|(index, (layout, entries))| {
                    (
                        index,
                        gpu.device().create_bind_group(&wgpu::BindGroupDescriptor {
                            label: Some(spec.label),
                            layout,
                            entries: &entries,
                        }),
                    )
                })
                .collect()
        })
        .await?;
        self.passes.push(Arc::new(Dispatch {
            label: spec.label.into(),
            pipeline: spec.pipeline.pipeline.clone(),
            groups,
            workgroups: spec.workgroups,
        }));
        self.epoch = Some(gpu.epoch());
        Ok(())
    }

    /// Records into an encoder from this context's device. WGPU retains the encoded resources.
    pub fn record_into(
        &self,
        gpu: &GpuContext,
        encoder: &mut wgpu::CommandEncoder,
    ) -> Result<(), WgpuRenderError> {
        self.check_epoch(gpu)?;
        self.encode(encoder);
        Ok(())
    }

    /// Retains the pipeline and all bind groups through verified queue completion.
    /// Poll the context to service completion callbacks and retire the retained handles.
    pub fn submit(&self, gpu: &GpuContext) -> Result<GpuSubmission, WgpuRenderError> {
        let owner = gpu.owner()?;
        gpu.collect(&owner)?;
        self.check_epoch(gpu)?;
        let mut encoder = gpu.device().create_command_encoder(&Default::default());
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

    fn encode(&self, encoder: &mut wgpu::CommandEncoder) {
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
            pass.dispatch_workgroups(x, y, z);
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
    check_epoch(gpu, buffer.epoch)?;
    buffer.require_usage(wgpu::BufferUsages::COPY_SRC)?;
    let owner = gpu.owner()?;
    gpu.collect(&owner)?;
    let staging = gpu.create_map_buffer(&wgpu::BufferDescriptor {
        label: Some("compute readback"),
        size: buffer.raw.size(),
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let mut encoder = gpu.device().create_command_encoder(&Default::default());
    encoder.copy_buffer_to_buffer(&buffer.raw, 0, staging.buffer(), 0, buffer.raw.size());
    let (ticket, submission) = gpu.submit_owned(
        &owner,
        [encoder.finish()],
        vec![Box::new((buffer.clone(), staging.buffer().clone()))],
    )?;
    let map = gpu.map_buffer_owned(&owner, &ticket, &staging, wgpu::MapMode::Read)?;
    let result = gpu.device().poll(wgpu::PollType::Wait {
        submission_index: Some(submission),
        timeout: Some(timeout.saturating_sub(start.elapsed())),
    });
    gpu.collect(&owner)?;
    result.map_err(|error| WgpuRenderError::Device(error.to_string()))?;
    if map.status(gpu.epoch()) != super::GpuWorkStatus::Complete {
        return Err(WgpuRenderError::Device(
            "compute readback map did not complete".into(),
        ));
    }
    let mapped = staging
        .buffer()
        .get_mapped_range(..)
        .map_err(|error| WgpuRenderError::Device(error.to_string()))?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(mapped.len())
        .map_err(|_| WgpuRenderError::Capacity("compute readback bytes"))?;
    bytes.extend_from_slice(&mapped);
    drop(mapped);
    staging.buffer().unmap();
    Ok(bytes)
}

async fn validated_creation<T>(
    gpu: &GpuContext,
    create: impl FnOnce() -> T,
) -> Result<T, WgpuRenderError> {
    let (value, errors) = {
        let owner = gpu.owner()?;
        gpu.collect(&owner)?;
        let device = gpu.device();
        let oom = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let internal = device.push_error_scope(wgpu::ErrorFilter::Internal);
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let value = create();
        (value, [validation.pop(), internal.pop(), oom.pop()])
    };
    for error in errors {
        match error.await {
            Some(wgpu::Error::Validation { description, .. }) => return Err(invalid(description)),
            Some(error) => return Err(WgpuRenderError::Device(error.to_string())),
            None => {}
        }
    }
    gpu.callbacks().check_live()?;
    Ok(value)
}

fn core_limits(limits: &wgpu::Limits) -> wgpu::Limits {
    wgpu::Limits::defaults().or_worse_values_from(limits)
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
