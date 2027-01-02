use std::collections::HashMap;

use nara_render_3d::EffectPsoContext3d;
use nara_render_core::gpu::WgpuRenderError;

use crate::{
    gpu::{
        PipelineKey, buffer_layout, compute_pipeline, repeat_linear_sampler, sampler_layout,
        shader_module, texture_layout,
    },
    shader::builtin::WATER_CAUSTICS,
};

const COMPUTE: wgpu::ShaderStages = wgpu::ShaderStages::COMPUTE;
const FRAGMENT: wgpu::ShaderStages = wgpu::ShaderStages::FRAGMENT;
const FILTERABLE: wgpu::TextureSampleType = wgpu::TextureSampleType::Float { filterable: true };

pub(super) const SPLAT_VARIANT: u64 = 0;
pub(super) const RESOLVE_VARIANT: u64 = 1;
pub(super) const PROJECT_VARIANT: u64 = 2;

pub(super) struct CausticsPipelines {
    pub(super) compute_layout: wgpu::BindGroupLayout,
    pub(super) project_layout: wgpu::BindGroupLayout,
    pub(super) project_layout_msaa: wgpu::BindGroupLayout,
    pub(super) shader: wgpu::ShaderModule,
    pub(super) splat: Option<wgpu::ComputePipeline>,
    pub(super) resolve: Option<wgpu::ComputePipeline>,
    pub(super) project: HashMap<(PipelineKey, bool), wgpu::RenderPipeline>,
    pub(super) linear_repeat: wgpu::Sampler,
    pub(super) linear_clamp: wgpu::Sampler,
}

pub(super) fn compute_layout_entries() -> [wgpu::BindGroupLayoutEntry; 6] {
    [
        buffer_layout(0, COMPUTE, wgpu::BufferBindingType::Uniform),
        texture_layout(1, COMPUTE, FILTERABLE, wgpu::TextureViewDimension::D2Array),
        texture_layout(2, COMPUTE, FILTERABLE, wgpu::TextureViewDimension::D2Array),
        sampler_layout(3, COMPUTE, wgpu::SamplerBindingType::Filtering),
        buffer_layout(
            4,
            COMPUTE,
            wgpu::BufferBindingType::Storage { read_only: false },
        ),
        wgpu::BindGroupLayoutEntry {
            binding: 5,
            visibility: COMPUTE,
            ty: wgpu::BindingType::StorageTexture {
                access: wgpu::StorageTextureAccess::WriteOnly,
                format: wgpu::TextureFormat::Rgba16Float,
                view_dimension: wgpu::TextureViewDimension::D2,
            },
            count: None,
        },
    ]
}

pub(super) fn project_layout_entries(multisampled_depth: bool) -> [wgpu::BindGroupLayoutEntry; 6] {
    let mut depth = texture_layout(
        1,
        FRAGMENT,
        wgpu::TextureSampleType::Depth,
        wgpu::TextureViewDimension::D2,
    );
    if let wgpu::BindingType::Texture { multisampled, .. } = &mut depth.ty {
        *multisampled = multisampled_depth;
    }
    [
        buffer_layout(0, FRAGMENT, wgpu::BufferBindingType::Uniform),
        depth,
        texture_layout(2, FRAGMENT, FILTERABLE, wgpu::TextureViewDimension::D2),
        texture_layout(3, FRAGMENT, FILTERABLE, wgpu::TextureViewDimension::D2),
        sampler_layout(4, FRAGMENT, wgpu::SamplerBindingType::Filtering),
        sampler_layout(5, FRAGMENT, wgpu::SamplerBindingType::Filtering),
    ]
}

pub(super) fn admit_caustics(
    device: nara_render_core::gpu::PipelineDevice<'_>,
    variant: u64,
    key: Option<PipelineKey>,
    multisampled_depth: bool,
) -> Result<(), WgpuRenderError> {
    let comp = compute_layout_entries();
    let proj = project_layout_entries(multisampled_depth);
    match variant {
        SPLAT_VARIANT => nara_render_core::gpu::PipelineTarget::admit_compute(
            device,
            "water caustics splat",
            &[&comp],
            crate::shader::builtin::WATER_CAUSTICS_CS_SPLAT_WORKGROUP_SIZE,
            0,
        ),
        RESOLVE_VARIANT => nara_render_core::gpu::PipelineTarget::admit_compute(
            device,
            "water caustics resolve",
            &[&comp],
            crate::shader::builtin::WATER_CAUSTICS_CS_RESOLVE_WORKGROUP_SIZE,
            0,
        ),
        PROJECT_VARIANT => key
            .ok_or(WgpuRenderError::InvalidTarget("missing caustics target"))?
            .target(0)
            .admit(
                device,
                "water caustics project",
                &[&nara_render_3d::scene_lighting_layout_entries(), &proj],
            ),
        _ => Err(WgpuRenderError::InvalidTarget("unknown caustics variant")),
    }
}

impl CausticsPipelines {
    pub(super) fn new(device: &wgpu::Device) -> Self {
        let compute_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_water_caustics_compute"),
            entries: &compute_layout_entries(),
        });
        let project_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_water_caustics_project"),
            entries: &project_layout_entries(false),
        });
        let project_layout_msaa =
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("nara_water_caustics_project_msaa"),
                entries: &project_layout_entries(true),
            });
        let linear_clamp = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_water_caustics_clamp"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            compute_layout,
            project_layout,
            project_layout_msaa,
            shader: shader_module(device, "nara_water_caustics", WATER_CAUSTICS()),
            splat: None,
            resolve: None,
            project: HashMap::new(),
            linear_repeat: repeat_linear_sampler(device, "nara_water_caustics_repeat"),
            linear_clamp,
        }
    }

    pub(super) fn resident(
        &self,
        variant: u64,
        key: Option<PipelineKey>,
        msaa_depth: bool,
    ) -> bool {
        match variant {
            SPLAT_VARIANT => self.splat.is_some(),
            RESOLVE_VARIANT => self.resolve.is_some(),
            PROJECT_VARIANT => key.is_some_and(|k| self.project.contains_key(&(k, msaa_depth))),
            _ => false,
        }
    }

    pub(super) fn ensure(
        &mut self,
        ctx: &EffectPsoContext3d<'_>,
        variant: u64,
        key: Option<PipelineKey>,
        msaa_depth: bool,
    ) {
        let device = ctx.device;
        let cache = ctx.pipeline_cache;
        match variant {
            SPLAT_VARIANT => {
                self.splat.get_or_insert_with(|| {
                    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some("nara_water_caustics_splat"),
                        bind_group_layouts: &[Some(&self.compute_layout)],
                        immediate_size: 0,
                    });
                    compute_pipeline(device, cache, &self.shader, Some(&layout), "cs_splat")
                });
            }
            RESOLVE_VARIANT => {
                self.resolve.get_or_insert_with(|| {
                    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some("nara_water_caustics_resolve"),
                        bind_group_layouts: &[Some(&self.compute_layout)],
                        immediate_size: 0,
                    });
                    compute_pipeline(device, cache, &self.shader, Some(&layout), "cs_resolve")
                });
            }
            PROJECT_VARIANT => {
                let key = key.expect("caustics project pipeline key");
                self.project.entry((key, msaa_depth)).or_insert_with(|| {
                    let proj_layout = if msaa_depth {
                        &self.project_layout_msaa
                    } else {
                        &self.project_layout
                    };
                    let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                        label: Some(if msaa_depth {
                            "nara_water_caustics_project_msaa"
                        } else {
                            "nara_water_caustics_project"
                        }),
                        bind_group_layouts: &[ctx.scene_lighting_layout, Some(proj_layout)],
                        immediate_size: 0,
                    });
                    let additive = wgpu::BlendState {
                        color: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::One,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Add,
                        },
                        alpha: wgpu::BlendComponent {
                            src_factor: wgpu::BlendFactor::Zero,
                            dst_factor: wgpu::BlendFactor::One,
                            operation: wgpu::BlendOperation::Add,
                        },
                    };
                    key.create(
                        device,
                        if msaa_depth {
                            "nara_water_caustics_project_msaa"
                        } else {
                            "nara_water_caustics_project"
                        },
                        &self.shader,
                        if msaa_depth {
                            "fs_project_msaa"
                        } else {
                            "fs_project"
                        },
                        &layout,
                        Some(additive),
                        cache,
                    )
                });
            }
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
#[test]
fn webgpu_core_water_caustics_layouts() {
    use nara_pbr_shader::binding_budget::assert_webgpu_core;
    use nara_render_core::gpu::{PipelineTarget::Compute, adapter_matrix::check as matrix};

    let comp = compute_layout_entries();
    matrix(Compute, &[&comp], (1, 1), "Restricted-1");
    nara_render_3d::assert_webgpu_core_layout("water caustics compute", &[&comp]);
    for msaa in [false, true] {
        let proj = project_layout_entries(msaa);
        matrix(
            crate::gpu::raster_target(0),
            &[&nara_render_3d::scene_lighting_layout_entries(), &proj],
            (5, 2),
            "Native-6",
        );
        nara_render_3d::assert_webgpu_core_layout(
            "water caustics project",
            &[&nara_render_3d::scene_lighting_layout_entries(), &proj],
        );
    }
    let entries = assert_webgpu_core("water_caustics", WATER_CAUSTICS(), false);
    assert!(entries.len() >= 4);
}
