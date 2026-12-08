use std::{borrow::Cow, num::NonZeroU64, sync::Weak};

use nara_render_core::{Extent2d, gpu::RenderPassContext};

use crate::shader::builtin::PBR_HIZ;

use crate::MsaaSamples;

use super::HIZ_USAGE;

const TILE: u32 = 8;
const SEED_CACHE_SIZE: usize = 4;

pub(super) struct Pyramid {
    pub(super) extent: Extent2d,
    pub(super) view: wgpu::TextureView,
    first_level: wgpu::TextureView,
    seeds: Vec<SeedBinding>,
    #[cfg(test)]
    pub(super) seed_creations: usize,
    levels: Vec<Reduction>,
}

struct SeedBinding {
    depth: wgpu::TextureView,
    params: wgpu::Buffer,
    group: wgpu::BindGroup,
    residency: Option<Weak<()>>,
}

struct Reduction {
    group: wgpu::BindGroup,
    extent: Extent2d,
}

impl Pyramid {
    pub(super) fn new(
        context: &mut RenderPassContext<'_>,
        pipelines: &HizPipelines,
        extent: Extent2d,
    ) -> Self {
        let levels = extent.width.max(extent.height).ilog2() + 1;
        let texture = context.create_texture(&wgpu::TextureDescriptor {
            label: Some("nara_3d_hiz"),
            size: wgpu::Extent3d {
                width: extent.width,
                height: extent.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: levels,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::R32Float,
            usage: HIZ_USAGE,
            view_formats: &[],
        });
        let mip = |level| {
            texture.create_view(&wgpu::TextureViewDescriptor {
                base_mip_level: level,
                mip_level_count: Some(1),
                ..Default::default()
            })
        };
        let first_level = mip(0);
        let mut source = first_level.clone();
        let reductions = (1..levels)
            .map(|level| {
                let output = mip(level);
                let group = context
                    .device
                    .create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("nara_3d_hiz_reduce"),
                        layout: &pipelines.reduce_layout,
                        entries: &[texture_entry(2, &source), texture_entry(3, &output)],
                    });
                source = output;
                Reduction {
                    group,
                    extent: Extent2d {
                        width: (extent.width >> level).max(1),
                        height: (extent.height >> level).max(1),
                    },
                }
            })
            .collect();
        Self {
            extent,
            view: texture.create_view(&Default::default()),
            first_level,
            seeds: Vec::new(),
            #[cfg(test)]
            seed_creations: 0,
            levels: reductions,
        }
    }

    pub(super) fn prune_seeds(&mut self) {
        self.seeds.retain(|entry| {
            entry
                .residency
                .as_ref()
                .is_none_or(|residency| residency.strong_count() != 0)
        });
    }

    pub(super) fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pipelines: &HizPipelines,
        (depth, residency): (&wgpu::TextureView, Option<Weak<()>>),
        samples: MsaaSamples,
        params: &wgpu::Buffer,
    ) {
        let msaa = samples == MsaaSamples::X4;
        let seed = &pipelines.seed[usize::from(msaa)];
        self.prune_seeds();
        let entry = if let Some(index) = self
            .seeds
            .iter()
            .position(|entry| entry.depth == *depth && entry.params == *params)
        {
            self.seeds.remove(index)
        } else {
            if self.seeds.len() == SEED_CACHE_SIZE {
                self.seeds.remove(0);
            }
            #[cfg(test)]
            {
                self.seed_creations += 1;
            }
            let group = context
                .device
                .create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("nara_3d_hiz_seed"),
                    layout: &seed.layout,
                    entries: &[
                        texture_entry(u32::from(msaa), depth),
                        texture_entry(3, &self.first_level),
                        wgpu::BindGroupEntry {
                            binding: 4,
                            resource: params.as_entire_binding(),
                        },
                    ],
                });
            SeedBinding {
                depth: depth.clone(),
                params: params.clone(),
                group,
                residency,
            }
        };
        self.seeds.push(entry);
        let group = &self.seeds.last().expect("seed binding inserted").group;
        let record = |context: &mut RenderPassContext<'_>, pipeline, group, extent: Extent2d| {
            dispatch(
                context,
                pipeline,
                group,
                extent.width.div_ceil(TILE),
                extent.height.div_ceil(TILE),
            );
        };
        record(context, &seed.pipeline, group, self.extent);
        for level in &self.levels {
            record(context, &pipelines.reduce, &level.group, level.extent);
        }
    }
}

struct Seed {
    layout: wgpu::BindGroupLayout,
    pipeline: wgpu::ComputePipeline,
}

pub(super) struct HizPipelines {
    seed: [Seed; 2],
    reduce_layout: wgpu::BindGroupLayout,
    reduce: wgpu::ComputePipeline,
}

impl HizPipelines {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_3d_hiz"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(PBR_HIZ)),
        });
        let output = wgpu::BindGroupLayoutEntry {
            binding: 3,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::WriteOnly,
                format: wgpu::TextureFormat::R32Float,
                view_dimension: wgpu::TextureViewDimension::D2,
            },
            count: None,
        };
        let seed = [false, true].map(|msaa| {
            let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("nara_3d_hiz_seed"),
                entries: &[
                    sampled_texture(u32::from(msaa), wgpu::TextureSampleType::Depth, msaa),
                    output,
                    wgpu::BindGroupLayoutEntry {
                        binding: 4,
                        visibility: wgpu::ShaderStages::COMPUTE,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: NonZeroU64::new(8),
                        },
                        count: None,
                    },
                ],
            });
            let pipeline = compute_pipeline(
                device,
                &shader,
                &layout,
                if msaa { "seed_msaa" } else { "seed" },
            );
            Seed { layout, pipeline }
        });
        let reduce_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_3d_hiz_reduce"),
            entries: &[
                sampled_texture(
                    2,
                    wgpu::TextureSampleType::Float { filterable: false },
                    false,
                ),
                output,
            ],
        });
        let reduce = compute_pipeline(device, &shader, &reduce_layout, "reduce");
        Self {
            seed,
            reduce_layout,
            reduce,
        }
    }
}

pub(super) fn sampled_texture(
    binding: u32,
    sample_type: wgpu::TextureSampleType,
    multisampled: bool,
) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::COMPUTE,
        ty: wgpu::BindingType::Texture {
            sample_type,
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled,
        },
        count: None,
    }
}

fn texture_entry(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

pub(super) fn compute_pipeline(
    device: &wgpu::Device,
    module: &wgpu::ShaderModule,
    layout: &wgpu::BindGroupLayout,
    entry: &str,
) -> wgpu::ComputePipeline {
    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some(entry),
        bind_group_layouts: &[Some(layout)],
        immediate_size: 0,
    });
    device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
        label: Some(entry),
        layout: Some(&layout),
        module,
        entry_point: Some(entry),
        compilation_options: Default::default(),
        cache: None,
    })
}

pub(super) fn dispatch(
    context: &mut RenderPassContext<'_>,
    pipeline: &wgpu::ComputePipeline,
    group: &wgpu::BindGroup,
    x: u32,
    y: u32,
) {
    let mut pass = context
        .encoder
        .begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("nara_3d_hiz_compute"),
            timestamp_writes: None,
        });
    pass.set_pipeline(pipeline);
    pass.set_bind_group(0, group, &[]);
    pass.dispatch_workgroups(x, y, 1);
}
