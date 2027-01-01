use crate::gpu::GpuResult;
use crate::gpu::bindings;

use nara_asset::image::{AddressMode, SamplerDescriptor};
use nara_render_core::gpu::{RenderPassContext, WgpuRenderError};
use nara_render_data_3d::atmosphere3d::AtmosphereParams;

use super::{
    atlas::{copy_slot, storage_slot},
    cache::{
        CUBE_LAYERS, CUBE_MIPS, CUBE_SIZE, CloudIblParams, EnvironmentViews, IRRADIANCE_TERMS,
        IblSource, LUT_BYTES, LUT_SIZE, SAMPLED, buffer_entry, cube_view, sampler_entry, square,
        storage_view, texture_entry,
    },
    environment_map::RadianceMap,
};
use crate::shader::builtin::{
    IBL_ATMOSPHERIC_PROJECT, IBL_ATMOSPHERIC_PROJECT_PROJECT_ATMOSPHERIC_SKY_WORKGROUP_SIZE,
    IBL_BAKE, IBL_BAKE_DOWNSAMPLE_RADIANCE_WORKGROUP_SIZE, IBL_BAKE_INTEGRATE_BRDF_WORKGROUP_SIZE,
    IBL_BAKE_PREFILTER_SPECULAR_WORKGROUP_SIZE, IBL_BAKE_PROJECT_DIFFUSE_WORKGROUP_SIZE,
    IBL_BAKE_PROJECT_HDR_WORKGROUP_SIZE, IBL_BAKE_PROJECT_LDR_WORKGROUP_SIZE, dispatch,
};

pub(crate) struct Baker {
    project_hdr: BakePass,
    project_ldr: BakePass,
    project_atmospheric: Option<BakePass>,
    downsample: BakePass,
    diffuse: BakePass,
    prefilter: BakePass,
    pub(crate) project_capture: Option<BakePass>,
}

impl Baker {
    pub(crate) fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        let shader = bake_shader(device);
        let pass = |name, workgroup| BakePass::new(device, cache, &shader, name, workgroup);
        Self {
            project_hdr: pass("project_hdr", IBL_BAKE_PROJECT_HDR_WORKGROUP_SIZE),
            project_ldr: pass("project_ldr", IBL_BAKE_PROJECT_LDR_WORKGROUP_SIZE),
            project_atmospheric: None,
            downsample: pass(
                "downsample_radiance",
                IBL_BAKE_DOWNSAMPLE_RADIANCE_WORKGROUP_SIZE,
            ),
            diffuse: pass("project_diffuse", IBL_BAKE_PROJECT_DIFFUSE_WORKGROUP_SIZE),
            prefilter: pass(
                "prefilter_specular",
                IBL_BAKE_PREFILTER_SPECULAR_WORKGROUP_SIZE,
            ),
            project_capture: None,
        }
    }

    pub(crate) fn bake(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: IblSource<'_>,
        sampler: &wgpu::Sampler,
        radiance: &wgpu::Texture,
        (specular, maps): (&wgpu::Texture, &EnvironmentViews),
    ) -> GpuResult {
        let base = storage_view(radiance, wgpu::TextureViewDimension::D2Array, 0);
        match source {
            IblSource::Hdr(map) => {
                let hdr = upload_hdr(context, map)?;
                self.project_hdr
                    .record_project(context, &[texture_entry(0, &base), texture_entry(1, &hdr)]);
            }
            IblSource::Ldr(image) => {
                let ldr = context.sampled_image_full_res(image)?;
                let wrap = context.image_sampler(SamplerDescriptor {
                    address_mode_u: AddressMode::Repeat,
                    ..SamplerDescriptor::LINEAR_CLAMP
                });
                self.project_ldr.record_project(
                    context,
                    &[
                        texture_entry(0, &base),
                        texture_entry(2, &ldr),
                        sampler_entry(4, &wrap),
                    ],
                );
            }
            IblSource::Atmospheric(sky) => {
                #[repr(C)]
                #[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
                struct BakeAtmosphereParams {
                    sky: AtmosphereParams,
                    clouds: CloudIblParams,
                }
                let uniform = context.upload_buffer(
                    "nara_ibl_atmosphere",
                    wgpu::BufferUsages::UNIFORM,
                    bytemuck::bytes_of(&BakeAtmosphereParams {
                        sky: sky.params,
                        clouds: sky.clouds,
                    }),
                )?;
                let project = self.project_atmospheric.get_or_insert_with(|| {
                    let device = context.device;
                    let shader = bindings::shader(
                        device,
                        "nara_ibl_atmospheric_project",
                        IBL_ATMOSPHERIC_PROJECT(),
                    );
                    BakePass::new(
                        device,
                        context.pipeline_cache(),
                        &shader,
                        "project_atmospheric_sky",
                        IBL_ATMOSPHERIC_PROJECT_PROJECT_ATMOSPHERIC_SKY_WORKGROUP_SIZE,
                    )
                });
                project.record_project(
                    context,
                    &[texture_entry(0, &base), buffer_entry(7, &uniform)],
                );
            }
        }
        self.downsample(context, radiance, sampler);
        let source = cube_view(radiance, 0, None);
        context.record_scope("3d.ibl.diffuse", |context| {
            self.diffuse.record(
                context,
                wgpu::Extent3d {
                    width: 8,
                    height: IRRADIANCE_TERMS.div_ceil(8),
                    depth_or_array_layers: 1,
                },
                &[
                    texture_entry(3, &source),
                    sampler_entry(4, sampler),
                    buffer_entry(6, &maps.irradiance),
                ],
            )
        });

        self.prefilter(context, radiance, specular, maps.slot, sampler);
        Ok(())
    }

    pub(crate) fn downsample(
        &self,
        context: &mut RenderPassContext<'_>,
        radiance: &wgpu::Texture,
        sampler: &wgpu::Sampler,
    ) {
        context.record_scope("3d.ibl.downsample", |context| {
            for mip in 1..CUBE_MIPS {
                let source = cube_view(radiance, mip - 1, Some(1));
                self.downsample
                    .record_cube(context, radiance, 0, mip, &source, sampler);
            }
        });
    }

    pub(crate) fn prefilter(
        &self,
        context: &mut RenderPassContext<'_>,
        radiance: &wgpu::Texture,
        specular: &wgpu::Texture,
        slot: u32,
        sampler: &wgpu::Sampler,
    ) {
        context.record_scope("3d.ibl.prefilter", |context| {
            context.encoder.copy_texture_to_texture(
                radiance.as_image_copy(),
                copy_slot(specular, slot, 0),
                square(CUBE_SIZE, CUBE_LAYERS),
            );
            let source = cube_view(radiance, 0, None);
            for mip in 1..CUBE_MIPS {
                self.prefilter
                    .record_cube(context, specular, slot, mip, &source, sampler);
            }
        });
    }
}

pub(crate) fn bake_shader(device: &wgpu::Device) -> wgpu::ShaderModule {
    bindings::shader(device, "nara_ibl_bake", IBL_BAKE())
}

fn lut_requirements() -> nara_render_core::gpu::PipelineRequirements {
    use nara_render_core::gpu::LayoutEntries as L;
    let output = L(wgpu::ShaderStages::COMPUTE).at(5, L::storage::<[u32; 2]>(false, false));
    crate::gpu::binding_budget::compute(&[output], IBL_BAKE_INTEGRATE_BRDF_WORKGROUP_SIZE, 0)
}

pub(in crate::gpu) fn supported(gpu: &nara_render_core::gpu::GpuContext) -> bool {
    use nara_render_core::gpu::{LayoutEntries as L, PipelineTarget};
    use wgpu::TextureViewDimension::*;
    let l = L(wgpu::ShaderStages::COMPUTE);
    let cube = l.at(
        0,
        L::storage_texture(
            wgpu::StorageTextureAccess::WriteOnly,
            super::cache::FORMAT,
            D2Array,
        ),
    );
    let sample = |i, d| {
        l.at(
            i,
            L::sampled(
                wgpu::TextureSampleType::Float { filterable: true },
                d,
                false,
            ),
        )
    };
    let sampler = l.at(4, L::FILTERING);
    let radiance = sample(3, Cube);
    let admit = |entries: &[_], size| {
        PipelineTarget::admit_compute(gpu, "ibl_bake", &[entries], size, 0).is_ok()
    };
    lut_requirements()
        .check(&crate::gpu::binding_budget::limits(gpu))
        .is_ok()
        && admit(
            &[cube, sample(1, D2Array)],
            IBL_BAKE_PROJECT_HDR_WORKGROUP_SIZE,
        )
        && admit(
            &[cube, sample(2, D2), sampler],
            IBL_BAKE_PROJECT_LDR_WORKGROUP_SIZE,
        )
        && admit(
            &[cube, l.at(7, L::uniform::<()>(false))],
            IBL_ATMOSPHERIC_PROJECT_PROJECT_ATMOSPHERIC_SKY_WORKGROUP_SIZE,
        )
        && admit(
            &[cube, sampler, sample(8, D2Array)],
            crate::shader::builtin::IBL_BAKE_PROJECT_CAPTURE_WORKGROUP_SIZE,
        )
        && admit(
            &[radiance, sampler, l.at(6, L::storage::<()>(false, false))],
            IBL_BAKE_PROJECT_DIFFUSE_WORKGROUP_SIZE,
        )
        && [
            IBL_BAKE_DOWNSAMPLE_RADIANCE_WORKGROUP_SIZE,
            IBL_BAKE_PREFILTER_SPECULAR_WORKGROUP_SIZE,
        ]
        .into_iter()
        .all(|size| admit(&[cube, radiance, sampler], size))
}

pub(crate) fn bake_lut(context: &mut RenderPassContext<'_>, bake: bool) -> wgpu::Buffer {
    let buffer = bindings::buffer(
        context,
        "nara_ibl_brdf_lut",
        LUT_BYTES,
        wgpu::BufferUsages::STORAGE,
    );
    // Without compute the renderer binds the black environment. Its zero-initialized
    // lookup table keeps the same storage layout without dispatching the integrator.
    if !bake
        || lut_requirements()
            .check(&crate::gpu::binding_budget::limits(context.gpu_context()))
            .is_err()
    {
        return buffer;
    }
    let shader = bake_shader(context.device);
    let pass = BakePass::new(
        context.device,
        context.pipeline_cache(),
        &shader,
        "integrate_brdf",
        IBL_BAKE_INTEGRATE_BRDF_WORKGROUP_SIZE,
    );
    context.record_scope("3d.ibl.brdf_lut", |context| {
        pass.record(context, square(LUT_SIZE, 1), &[buffer_entry(5, &buffer)]);
    });
    buffer
}

pub(crate) struct BakePass {
    pub(crate) pipeline: wgpu::ComputePipeline,
    pub(crate) layout: wgpu::BindGroupLayout,
    label: &'static str,
    workgroup: [u32; 3],
}

impl BakePass {
    pub(crate) fn new(
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
        shader: &wgpu::ShaderModule,
        label: &'static str,
        workgroup: [u32; 3],
    ) -> Self {
        let pipeline = nara_render_core::gpu::create_compute_pipeline(
            device,
            &wgpu::ComputePipelineDescriptor {
                label: Some(label),
                layout: None,
                module: shader,
                entry_point: Some(label),
                compilation_options: Default::default(),
                cache,
            },
        );
        let layout = pipeline.get_bind_group_layout(0);
        Self {
            pipeline,
            layout,
            label,
            workgroup,
        }
    }

    fn record_project(
        &self,
        context: &mut RenderPassContext<'_>,
        entries: &[wgpu::BindGroupEntry<'_>],
    ) {
        context.record_scope("3d.ibl.project", |context| {
            self.record(context, square(CUBE_SIZE, CUBE_LAYERS), entries);
        });
    }

    fn record_cube(
        &self,
        context: &mut RenderPassContext<'_>,
        target: &wgpu::Texture,
        slot: u32,
        mip: u32,
        radiance: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) {
        let output = storage_slot(target, slot, mip);
        self.record(
            context,
            square(target.width() >> mip, CUBE_LAYERS),
            &[
                texture_entry(0, &output),
                texture_entry(3, radiance),
                sampler_entry(4, sampler),
            ],
        );
    }

    pub(crate) fn record(
        &self,
        context: &mut RenderPassContext<'_>,
        size: wgpu::Extent3d,
        entries: &[wgpu::BindGroupEntry<'_>],
    ) {
        let bindings = nara_render_core::gpu::GpuContext::create_bind_group(
            context.device,
            &wgpu::BindGroupDescriptor {
                label: Some(self.label),
                layout: &self.layout,
                entries,
            },
        );
        let mut pass = context.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some(self.label),
            ..Default::default()
        });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &bindings, &[]);
        let [x, y, z] = dispatch::dispatch_workgroups_3d(
            [size.width, size.height, size.depth_or_array_layers],
            self.workgroup,
        );
        pass.dispatch_workgroups(x, y, z);
    }
}

fn upload_hdr(
    context: &mut RenderPassContext<'_>,
    map: &RadianceMap,
) -> GpuResult<wgpu::TextureView> {
    let extent = map.extent();
    let layers = map.layers();
    let limits = context.device.limits();
    if extent.width.max(extent.height) > limits.max_texture_dimension_2d
        || layers.len() as u32 > limits.max_texture_array_layers
    {
        return Err(WgpuRenderError::Capacity("HDR environment extent"));
    }
    let texture = context.create_texture(&crate::gpu::bindings::texture(
        "nara_ibl_hdr_source",
        wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: layers.len() as u32,
        },
        wgpu::TextureFormat::Rgba32Float,
        SAMPLED | wgpu::TextureUsages::COPY_DST,
    ));
    // Pack whole rows in bounded chunks so a large panorama needs no full-size RGBA CPU copy.
    let width = extent.width as usize;
    let rows_per_upload = (65_536 / width).min(extent.height as usize).max(1);
    let chunk_size = width * rows_per_upload;
    let mut rgba = Vec::with_capacity(chunk_size);
    for (layer, pixels) in layers.iter().enumerate() {
        for (chunk, pixels) in pixels.chunks(chunk_size).enumerate() {
            rgba.clear();
            rgba.extend(pixels.iter().map(|&[r, g, b]| [r, g, b, 1.0]));
            let rows = (pixels.len() / width) as u32;
            bindings::write_layer(
                context,
                &texture,
                layer as u32,
                [0, (chunk * rows_per_upload) as u32, extent.width, rows],
                bytemuck::cast_slice(&rgba),
            );
        }
    }
    Ok(texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        usage: Some(SAMPLED),
        ..Default::default()
    }))
}

#[test]
fn lut_integrator_rejects_small_workgroups() {
    use nara_render_core::gpu::{
        PipelineRequirementViolation::WorkgroupInvocations, PipelineRequirementsExt,
    };
    let limits = wgpu::Limits {
        max_compute_invocations_per_workgroup: 32,
        ..Default::default()
    };
    let req = lut_requirements();
    assert_eq!(req.compute.writable_storage_buffers, 1);
    assert_eq!(req.max_binding_index, Some(5));
    assert_eq!(
        req.check_against_device(
            &limits,
            wgpu::DownlevelFlags::all(),
            wgpu::Features::empty()
        ),
        Err(WorkgroupInvocations {
            required: 64,
            available: 32
        })
    );
}
