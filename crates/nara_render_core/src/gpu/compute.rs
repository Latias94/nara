//! Ordered WebGPU compute dispatches that share Nara's device and submission lifetime.

mod bindings;
mod buffer;
pub mod deformed_pool;
mod job;
mod readback;
mod reflection;
use crate::{ComputeBindingKind, shader::ComputeShaderAsset};
pub use bindings::{ComputeBindGroup, ComputeBinding, ComputePassSpec};
pub use buffer::{ComputeBuffer, ComputePingPongBuffer};
pub use job::ComputeJob;
#[cfg(not(target_family = "wasm"))]
pub use readback::readback_compute_buffer;
pub use readback::readback_compute_buffer_async;
pub use reflection::{ReflectedComputeEntry, StaticComputeEntry, TypedComputeEntry};
use std::{collections::BTreeMap, sync::Arc};

use super::{
    GpuContext, GpuEpoch, GpuSubmission, WgpuImageOutput, WgpuRenderError,
    device::{capture_gpu_errors, scoped_gpu_error},
};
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
impl ComputePipelineSpec<'_> {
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
            check_epoch(gpu, buffer.epoch())?;
            buffer.require_usage(wgpu::BufferUsages::INDIRECT)?;
            if !offset.is_multiple_of(4)
                || offset
                    .checked_add(12)
                    .is_none_or(|end| end > buffer.buffer().size())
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
                        other.buffer() == buffer.buffer() && access == writable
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
            indirect: indirect.map(|(buffer, offset)| (buffer.buffer().clone(), offset)),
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
