use std::{borrow::Cow, num::NonZeroU64};

use crate::{
    Extent2d,
    shader::builtin::{
        DEPTH_PYRAMID, DEPTH_PYRAMID_REDUCE_WORKGROUP_SIZE, DEPTH_PYRAMID_SEED_MSAA_WORKGROUP_SIZE,
        DEPTH_PYRAMID_SEED_WORKGROUP_SIZE, dispatch,
    },
};

use super::{
    GpuAllocationId, RenderPassContext, bind_group, binding, compute_pipeline, dispatch_compute,
    sampled_texture_layout, texture_binding,
};

const SEED_CACHE_SIZE: usize = 4;

pub struct DepthPyramid {
    resident: super::ResidentBytes,
    pub extent: Extent2d,
    pub view: wgpu::TextureView,
    first_level: wgpu::TextureView,
    active: wgpu::Buffer,
    seeds: Vec<SeedBinding>,
    seed_creations: u64,
    levels: Vec<Reduction>,
}

struct SeedBinding {
    depth: wgpu::TextureView,
    params: wgpu::Buffer,
    group: wgpu::BindGroup,
    residency: Option<GpuAllocationId>,
}

struct Reduction {
    active: wgpu::Buffer,
    group: wgpu::BindGroup,
    extent: Extent2d,
}

impl DepthPyramid {
    pub const USAGE: wgpu::TextureUsages = wgpu::TextureUsages::STORAGE_BINDING
        .union(wgpu::TextureUsages::TEXTURE_BINDING)
        .union(wgpu::TextureUsages::COPY_SRC)
        .union(wgpu::TextureUsages::COPY_DST);

    /// Number of seed bind groups created over this pyramid's lifetime.
    pub const fn seed_bind_groups_created(&self) -> u64 {
        self.seed_creations
    }

    pub fn new(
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
            usage: Self::USAGE,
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
        let device = context.device;
        let mut bounds = || {
            context.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_hiz_bounds"),
                size: 8,
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::UNIFORM,
                mapped_at_creation: false,
            })
        };
        let active = bounds();
        let reductions = (1..levels)
            .map(|level| {
                let output = mip(level);
                let active = bounds();
                let group = bind_group(
                    device,
                    "nara_3d_hiz_reduce",
                    &pipelines.reduce_layout,
                    &[
                        texture_binding(2, &source),
                        texture_binding(3, &output),
                        binding(5, active.as_entire_binding()),
                    ],
                );
                source = output;
                Reduction {
                    active,
                    group,
                    extent: Extent2d {
                        width: (extent.width >> level).max(1),
                        height: (extent.height >> level).max(1),
                    },
                }
            })
            .collect();
        let bytes = (0..levels)
            .map(|level| {
                u64::from((extent.width >> level).max(1))
                    * u64::from((extent.height >> level).max(1))
                    * 4
                    + 8
            })
            .sum();
        Self {
            resident: context.gpu_context().callbacks().track_residency(bytes),
            extent,
            view: texture.create_view(&Default::default()),
            first_level,
            active,
            seeds: Vec::new(),
            seed_creations: 0,
            levels: reductions,
        }
    }

    pub fn prune_seeds(&mut self) {
        self.seeds.retain(|entry| {
            entry
                .residency
                .as_ref()
                .is_none_or(|residency| residency.is_live())
        });
    }

    pub fn record(
        &mut self,
        context: &mut RenderPassContext<'_>,
        pipelines: &HizPipelines,
        (depth, residency): (&wgpu::TextureView, Option<GpuAllocationId>),
        multisampled: bool,
        params: &wgpu::Buffer,
    ) {
        context.retain_for_submission(self.resident.clone());
        let msaa = multisampled;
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
            self.seed_creations += 1;
            let group = bind_group(
                context.device,
                "nara_3d_hiz_seed",
                &seed.layout,
                &[
                    texture_binding(u32::from(msaa), depth),
                    texture_binding(3, &self.first_level),
                    binding(4, params.as_entire_binding()),
                    binding(5, self.active.as_entire_binding()),
                ],
            );
            SeedBinding {
                depth: depth.clone(),
                params: params.clone(),
                group,
                residency,
            }
        };
        self.seeds.push(entry);
        let group = &self.seeds.last().expect("seed binding inserted").group;
        let mut active = context
            .resolved_view_plan()
            .map_or(self.extent, |p| p.resolution.render_rect.extent());
        active.width = active.width.min(self.extent.width);
        active.height = active.height.min(self.extent.height);
        context.write_buffer(
            &self.active,
            0,
            bytemuck::bytes_of(&[active.width, active.height]),
        );
        let device = context.device;
        let record =
            |context: &mut RenderPassContext, pipeline, group, extent: Extent2d, workgroup| {
                let groups =
                    dispatch::dispatch_workgroups_2d([extent.width, extent.height], workgroup);
                dispatch_compute(
                    context,
                    Some("nara_3d_hiz_compute"),
                    pipeline,
                    group,
                    groups,
                );
            };
        record(
            context,
            pipelines.pipeline(device, usize::from(msaa)),
            group,
            active,
            if msaa {
                DEPTH_PYRAMID_SEED_MSAA_WORKGROUP_SIZE
            } else {
                DEPTH_PYRAMID_SEED_WORKGROUP_SIZE
            },
        );
        for level in &self.levels {
            if active.width == 1 && active.height == 1 {
                break;
            }
            context.write_buffer(
                &level.active,
                0,
                bytemuck::bytes_of(&[active.width, active.height]),
            );
            active = next_level(active);
            debug_assert!(
                active.width <= level.extent.width && active.height <= level.extent.height
            );
            record(
                context,
                pipelines.pipeline(device, 2),
                &level.group,
                active,
                DEPTH_PYRAMID_REDUCE_WORKGROUP_SIZE,
            );
        }
    }
}

fn next_level(size: Extent2d) -> Extent2d {
    Extent2d {
        width: (size.width / 2).max(1),
        height: (size.height / 2).max(1),
    }
}
struct Seed {
    layout: wgpu::BindGroupLayout,
}

pub struct HizPipelines {
    seed: [Seed; 2],
    reduce_layout: wgpu::BindGroupLayout,
    shader: wgpu::ShaderModule,
    cache: Option<wgpu::PipelineCache>,
    variants: [std::sync::OnceLock<wgpu::ComputePipeline>; 3],
}

impl HizPipelines {
    pub fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_3d_hiz"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(DEPTH_PYRAMID)),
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
        let bounds = wgpu::BindGroupLayoutEntry {
            binding: 5,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: false,
                min_binding_size: NonZeroU64::new(8),
            },
            count: None,
        };
        let seed = [false, true].map(|msaa| {
            let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("nara_3d_hiz_seed"),
                entries: &[
                    sampled_texture_layout(u32::from(msaa), wgpu::TextureSampleType::Depth, msaa),
                    output,
                    bounds,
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
            Seed { layout }
        });
        let reduce_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_3d_hiz_reduce"),
            entries: &[
                sampled_texture_layout(
                    2,
                    wgpu::TextureSampleType::Float { filterable: false },
                    false,
                ),
                output,
                bounds,
            ],
        });
        Self {
            seed,
            reduce_layout,
            shader,
            cache: cache.cloned(),
            variants: Default::default(),
        }
    }
    fn pipeline(&self, device: &wgpu::Device, index: usize) -> &wgpu::ComputePipeline {
        let entry = ["seed", "seed_msaa", "reduce"][index];
        let layout = if index == 2 {
            &self.reduce_layout
        } else {
            &self.seed[index].layout
        };
        self.variants[index].get_or_init(|| {
            compute_pipeline(device, &self.shader, layout, entry, self.cache.as_ref())
        })
    }
    /// Warm one seed (Some) or the reduction (None), returning whether it was cached.
    pub fn prewarm(&self, device: &wgpu::Device, multisampled: Option<bool>) -> bool {
        let index = multisampled.map_or(2, usize::from);
        let hit = self.variants[index].get().is_some();
        self.pipeline(device, index);
        hit
    }
}

#[test]
fn e07_reverse_z_odd_tail_reaches_last_mip() {
    for (w, h) in [(1, 1), (5, 7), (13, 9), (1, 9), (17, 1)] {
        for farthest in [w - 1, (h - 1) * w, w * h - 1] {
            let mut size = Extent2d::new(w, h).unwrap();
            let mut source = vec![1f32; (w * h) as usize];
            source[farthest as usize] = 0.;
            while size.width > 1 || size.height > 1 {
                let next = next_level(size);
                let mut output = vec![1f32; (next.width * next.height) as usize];
                for y in 0..size.height {
                    for x in 0..size.width {
                        let dest = ((y / 2).min(next.height - 1) * next.width
                            + (x / 2).min(next.width - 1))
                            as usize;
                        output[dest] = output[dest].min(source[(y * size.width + x) as usize]);
                    }
                }
                size = next;
                source = output;
            }
            assert_eq!(source, [0.]);
        }
    }
}
