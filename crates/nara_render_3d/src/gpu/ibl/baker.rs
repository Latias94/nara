use std::borrow::Cow;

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
    ) -> Result<(), WgpuRenderError> {
        let base = storage_view(radiance, wgpu::TextureViewDimension::D2Array, 0);
        context.insert_debug_marker("3d.ibl.project");
        match source {
            IblSource::Hdr(map) => {
                let hdr = upload_hdr(context, map)?;
                self.project_hdr.record(
                    context,
                    square(CUBE_SIZE, CUBE_LAYERS),
                    &[texture_entry(0, &base), texture_entry(1, &hdr)],
                );
            }
            IblSource::Ldr(image) => {
                let ldr = context.sampled_image_full_res(image)?;
                let wrap = context.image_sampler(SamplerDescriptor {
                    address_mode_u: AddressMode::Repeat,
                    ..SamplerDescriptor::LINEAR_CLAMP
                });
                self.project_ldr.record(
                    context,
                    square(CUBE_SIZE, CUBE_LAYERS),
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
                    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                        label: Some("nara_ibl_atmospheric_project"),
                        source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(IBL_ATMOSPHERIC_PROJECT())),
                    });
                    BakePass::new(
                        device,
                        context.pipeline_cache(),
                        &shader,
                        "project_atmospheric_sky",
                        IBL_ATMOSPHERIC_PROJECT_PROJECT_ATMOSPHERIC_SKY_WORKGROUP_SIZE,
                    )
                });
                project.record(
                    context,
                    square(CUBE_SIZE, CUBE_LAYERS),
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
        context.insert_debug_marker("3d.ibl.prefilter");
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
    }
}

pub(crate) fn bake_shader(device: &wgpu::Device) -> wgpu::ShaderModule {
    device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("nara_ibl_bake"),
        source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(IBL_BAKE())),
    })
}

pub(crate) fn bake_lut(context: &mut RenderPassContext<'_>) -> wgpu::Buffer {
    let buffer = context.create_buffer(&wgpu::BufferDescriptor {
        label: Some("nara_ibl_brdf_lut"),
        size: LUT_BYTES,
        usage: wgpu::BufferUsages::STORAGE,
        mapped_at_creation: false,
    });
    // Without compute the renderer binds the black environment. Its zero-initialized
    // lookup table keeps the same storage layout without dispatching the integrator.
    if !context.gpu_context().capabilities().supports_compute() {
        return buffer;
    }
    let shader = bake_shader(context.device);
    BakePass::new(
        context.device,
        context.pipeline_cache(),
        &shader,
        "integrate_brdf",
        IBL_BAKE_INTEGRATE_BRDF_WORKGROUP_SIZE,
    )
    .record(context, square(LUT_SIZE, 1), &[buffer_entry(5, &buffer)]);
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
        let mut pass = context
            .encoder
            .begin_compute_pass(&wgpu::ComputePassDescriptor {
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
) -> Result<wgpu::TextureView, WgpuRenderError> {
    let extent = map.extent();
    let layers = map.layers();
    let limits = context.device.limits();
    if extent.width.max(extent.height) > limits.max_texture_dimension_2d
        || layers.len() as u32 > limits.max_texture_array_layers
    {
        return Err(WgpuRenderError::Capacity("HDR environment extent"));
    }
    let texture = context.create_texture(&wgpu::TextureDescriptor {
        label: Some("nara_ibl_hdr_source"),
        size: wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: layers.len() as u32,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba32Float,
        usage: SAMPLED | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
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
            context.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: (chunk * rows_per_upload) as u32,
                        z: layer as u32,
                    },
                    ..texture.as_image_copy()
                },
                bytemuck::cast_slice(&rgba),
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(extent.width * 16),
                    rows_per_image: Some(rows),
                },
                wgpu::Extent3d {
                    width: extent.width,
                    height: rows,
                    depth_or_array_layers: 1,
                },
            );
        }
    }
    Ok(texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        usage: Some(SAMPLED),
        ..Default::default()
    }))
}
