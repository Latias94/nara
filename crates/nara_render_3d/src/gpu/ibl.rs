use std::{
    borrow::Cow,
    collections::{HashMap, VecDeque},
};

use nara_asset::image::{AddressMode, ImageAsset, ImageContentHash, SamplerDescriptor};
use nara_render_core::{
    MAX_VIEWS_PER_TARGET, RenderViewId,
    gpu::{
        PooledTextureDescriptor, RenderPassContext, WgpuRenderError, sampler_layout_entry,
        texture_layout_entry,
    },
};

use crate::EnvironmentMap;

const CACHE_CAPACITY: usize = 8;
const CUBE_SIZE: u32 = 256;
const CUBE_MIPS: u32 = CUBE_SIZE.ilog2() + 1;
const IRRADIANCE_SIZE: u32 = 32;
const LUT_SIZE: u32 = 128;
const CUBE_LAYERS: u32 = 6;
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;
const SAMPLED: wgpu::TextureUsages = wgpu::TextureUsages::TEXTURE_BINDING;
const STORAGE: wgpu::TextureUsages = wgpu::TextureUsages::STORAGE_BINDING;
const OUTPUT: wgpu::TextureUsages = SAMPLED.union(STORAGE).union(wgpu::TextureUsages::COPY_SRC);
const BAKE_SHADER: &str = include_str!("ibl_bake.wgsl");

pub(super) const fn radiance_descriptor() -> PooledTextureDescriptor {
    PooledTextureDescriptor {
        size: square(CUBE_SIZE, CUBE_LAYERS),
        dimension: wgpu::TextureDimension::D2,
        view_dimension: Some(wgpu::TextureViewDimension::D2Array),
        view_aspect: wgpu::TextureAspect::All,
        format: FORMAT,
        usage: OUTPUT,
        sample_count: 1,
        mip_level_count: CUBE_MIPS,
    }
}

pub(super) const VIEW_LAYOUT_ENTRIES: [wgpu::BindGroupLayoutEntry; 4] = [
    cube_layout_entry(9),
    cube_layout_entry(10),
    texture_layout_entry(11),
    sampler_layout_entry(12),
];

const fn cube_layout_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::Cube,
            multisampled: false,
        },
        ..texture_layout_entry(binding)
    }
}

#[derive(Clone, Copy)]
pub(super) enum IblSource<'a> {
    Hdr(&'a EnvironmentMap),
    Ldr(&'a ImageAsset),
}

impl IblSource<'_> {
    pub(super) fn key(self) -> CacheKey {
        match self {
            Self::Hdr(map) => CacheKey::Hdr(map.content_hash()),
            Self::Ldr(image) => CacheKey::Ldr(image.content_hash()),
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
pub(super) enum CacheKey {
    Hdr([u8; 32]),
    Ldr(ImageContentHash),
}

pub(super) struct IblBindings {
    maps: EnvironmentViews,
    brdf_lut: wgpu::TextureView,
    sampler: wgpu::Sampler,
}

impl IblBindings {
    pub(super) fn entries(&self) -> [wgpu::BindGroupEntry<'_>; 4] {
        [
            texture_entry(9, &self.maps.irradiance),
            texture_entry(10, &self.maps.specular),
            texture_entry(11, &self.brdf_lut),
            sampler_entry(12, &self.sampler),
        ]
    }
}

#[derive(Clone)]
struct EnvironmentViews {
    irradiance: wgpu::TextureView,
    specular: wgpu::TextureView,
}

struct CacheEntry {
    key: CacheKey,
    maps: EnvironmentViews,
    pending: bool,
}

struct Lut {
    view: wgpu::TextureView,
    pending: bool,
}

/// Per-device IBL products. The host calls `abort_frame` for a rejected submission.
#[derive(Default)]
pub(super) struct IblCache {
    // Keep recent submitted maps through a rejected frame, with a bounded tail for new bakes.
    entries: VecDeque<CacheEntry>,
    lut: Option<Lut>,
    fallback: Option<(EnvironmentViews, wgpu::TextureView)>,
    baker: Option<Baker>,
}

impl IblCache {
    pub(super) fn begin_frame(&mut self) {
        while self.entries.len() > CACHE_CAPACITY {
            self.entries.pop_front();
        }
        for entry in &mut self.entries {
            entry.pending = false;
        }
        if let Some(lut) = &mut self.lut {
            lut.pending = false;
        }
    }

    pub(super) fn abort_frame(&mut self) {
        self.entries.retain(|entry| !entry.pending);
        if self.lut.as_ref().is_some_and(|lut| lut.pending) {
            self.lut = None;
        }
    }

    pub(super) fn needs_bake(&self, source: IblSource<'_>) -> bool {
        let key = source.key();
        // Planning runs before begin_frame, so consult only the entries that it will retain.
        !self
            .entries
            .iter()
            .rev()
            .take(CACHE_CAPACITY)
            .any(|entry| entry.key == key)
    }

    pub(super) fn bake(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: IblSource<'_>,
        radiance: &wgpu::Texture,
        target_environments: &HashMap<CacheKey, RenderViewId>,
    ) -> Result<(), WgpuRenderError> {
        let key = source.key();
        // Another target in this submission may have recorded this bake since planning.
        if self.entries.iter().any(|entry| entry.key == key) {
            return Ok(());
        }
        let sampler = context.image_sampler(SamplerDescriptor::LINEAR_CLAMP);
        let baker = self.baker.get_or_insert_with(|| Baker::new(context.device));
        let maps = baker.bake(context, source, &sampler, radiance)?;
        // Keep both the planning-time hits and every source this target may use again.
        if self.entries.len() >= CACHE_CAPACITY + MAX_VIEWS_PER_TARGET
            && let Some(oldest_unused) = self
                .entries
                .iter()
                .position(|entry| entry.pending && !target_environments.contains_key(&entry.key))
        {
            self.entries.remove(oldest_unused);
        }
        self.entries.push_back(CacheEntry {
            key,
            maps,
            pending: true,
        });
        self.lut.get_or_insert_with(|| Lut {
            view: baker.bake_lut(context),
            pending: true,
        });
        Ok(())
    }

    pub(super) fn bindings(
        &mut self,
        context: &mut RenderPassContext<'_>,
        source: Option<IblSource<'_>>,
    ) -> Result<IblBindings, WgpuRenderError> {
        let sampler = context.image_sampler(SamplerDescriptor::LINEAR_CLAMP);
        let Some(source) = source else {
            let (maps, brdf_lut) = self.fallback.get_or_insert_with(|| fallback(context));
            return Ok(IblBindings {
                maps: maps.clone(),
                brdf_lut: brdf_lut.clone(),
                sampler,
            });
        };
        let key = source.key();
        let entry = self
            .entries
            .iter()
            .position(|entry| entry.key == key)
            .and_then(|index| self.entries.remove(index))
            .ok_or(WgpuRenderError::InvalidTarget(
                "3D environment must be baked before shading",
            ))?;
        let maps = entry.maps.clone();
        self.entries.push_back(entry);
        let lut = self.lut.as_ref().ok_or(WgpuRenderError::InvalidTarget(
            "3D environment is missing its BRDF lookup",
        ))?;
        Ok(IblBindings {
            maps,
            brdf_lut: lut.view.clone(),
            sampler,
        })
    }
}

struct Baker {
    project_hdr: BakePass,
    project_ldr: BakePass,
    downsample: BakePass,
    diffuse: BakePass,
    prefilter: BakePass,
    brdf: BakePass,
}

impl Baker {
    fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_ibl_bake"),
            source: wgpu::ShaderSource::Wgsl(Cow::Borrowed(BAKE_SHADER)),
        });
        let pass = |name| BakePass::new(device, &shader, name);
        Self {
            project_hdr: pass("project_hdr"),
            project_ldr: pass("project_ldr"),
            downsample: pass("downsample_radiance"),
            diffuse: pass("convolve_diffuse"),
            prefilter: pass("prefilter_specular"),
            brdf: pass("integrate_brdf"),
        }
    }

    fn bake(
        &self,
        context: &mut RenderPassContext<'_>,
        source: IblSource<'_>,
        sampler: &wgpu::Sampler,
        radiance: &wgpu::Texture,
    ) -> Result<EnvironmentViews, WgpuRenderError> {
        let base = storage_view(radiance, wgpu::TextureViewDimension::D2Array, 0);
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
                let ldr = context.sampled_image(image)?;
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
        }
        for mip in 1..CUBE_MIPS {
            let source = cube_view(radiance, mip - 1, Some(1));
            self.downsample
                .record_cube(context, radiance, mip, &source, sampler);
        }

        let source = cube_view(radiance, 0, None);
        let irradiance = output_texture(
            context,
            "nara_ibl_irradiance",
            IRRADIANCE_SIZE,
            CUBE_LAYERS,
            1,
        );
        self.diffuse
            .record_cube(context, &irradiance, 0, &source, sampler);

        let specular = output_texture(
            context,
            "nara_ibl_specular",
            CUBE_SIZE,
            CUBE_LAYERS,
            CUBE_MIPS,
        );
        context.encoder.copy_texture_to_texture(
            radiance.as_image_copy(),
            specular.as_image_copy(),
            square(CUBE_SIZE, CUBE_LAYERS),
        );
        for mip in 1..CUBE_MIPS {
            self.prefilter
                .record_cube(context, &specular, mip, &source, sampler);
        }

        Ok(EnvironmentViews {
            irradiance: cube_view(&irradiance, 0, None),
            specular: cube_view(&specular, 0, None),
        })
    }

    fn bake_lut(&self, context: &mut RenderPassContext<'_>) -> wgpu::TextureView {
        let texture = output_texture(context, "nara_ibl_brdf_lut", LUT_SIZE, 1, 1);
        let target = storage_view(&texture, wgpu::TextureViewDimension::D2, 0);
        self.brdf
            .record(context, square(LUT_SIZE, 1), &[texture_entry(5, &target)]);
        texture.create_view(&wgpu::TextureViewDescriptor {
            usage: Some(SAMPLED),
            ..Default::default()
        })
    }
}

struct BakePass {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
    label: &'static str,
}

impl BakePass {
    fn new(device: &wgpu::Device, shader: &wgpu::ShaderModule, label: &'static str) -> Self {
        let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(label),
            layout: None,
            module: shader,
            entry_point: Some(label),
            compilation_options: Default::default(),
            cache: None,
        });
        let layout = pipeline.get_bind_group_layout(0);
        Self {
            pipeline,
            layout,
            label,
        }
    }

    fn record_cube(
        &self,
        context: &mut RenderPassContext<'_>,
        target: &wgpu::Texture,
        mip: u32,
        radiance: &wgpu::TextureView,
        sampler: &wgpu::Sampler,
    ) {
        let output = storage_view(target, wgpu::TextureViewDimension::D2Array, mip);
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

    fn record(
        &self,
        context: &mut RenderPassContext<'_>,
        size: wgpu::Extent3d,
        entries: &[wgpu::BindGroupEntry<'_>],
    ) {
        let bindings = context
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some(self.label),
                layout: &self.layout,
                entries,
            });
        let mut pass = context
            .encoder
            .begin_compute_pass(&wgpu::ComputePassDescriptor {
                label: Some(self.label),
                ..Default::default()
            });
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &bindings, &[]);
        pass.dispatch_workgroups(
            size.width.div_ceil(8),
            size.height.div_ceil(8),
            size.depth_or_array_layers,
        );
    }
}

fn upload_hdr(
    context: &mut RenderPassContext<'_>,
    map: &EnvironmentMap,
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

fn fallback(context: &mut RenderPassContext<'_>) -> (EnvironmentViews, wgpu::TextureView) {
    // WebGPU initializes sampled textures to zero. Both cube bindings share the same black cube.
    let texture = context.create_texture(&wgpu::TextureDescriptor {
        label: Some("nara_ibl_black"),
        size: square(1, CUBE_LAYERS),
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage: SAMPLED,
        view_formats: &[],
    });
    let cube = cube_view(&texture, 0, None);
    let lut = texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2),
        array_layer_count: Some(1),
        ..Default::default()
    });
    (
        EnvironmentViews {
            irradiance: cube.clone(),
            specular: cube,
        },
        lut,
    )
}

fn output_texture(
    context: &mut RenderPassContext<'_>,
    label: &'static str,
    side: u32,
    layers: u32,
    mips: u32,
) -> wgpu::Texture {
    context.create_texture(&wgpu::TextureDescriptor {
        label: Some(label),
        size: square(side, layers),
        mip_level_count: mips,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: FORMAT,
        usage: OUTPUT | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

const fn square(side: u32, layers: u32) -> wgpu::Extent3d {
    wgpu::Extent3d {
        width: side,
        height: side,
        depth_or_array_layers: layers,
    }
}

fn cube_view(
    texture: &wgpu::Texture,
    base_mip_level: u32,
    mip_level_count: Option<u32>,
) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::Cube),
        usage: Some(SAMPLED),
        base_mip_level,
        mip_level_count,
        ..Default::default()
    })
}

fn storage_view(
    texture: &wgpu::Texture,
    dimension: wgpu::TextureViewDimension,
    mip: u32,
) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(dimension),
        usage: Some(STORAGE),
        base_mip_level: mip,
        mip_level_count: Some(1),
        ..Default::default()
    })
}

fn texture_entry(binding: u32, view: &wgpu::TextureView) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::TextureView(view),
    }
}

fn sampler_entry(binding: u32, sampler: &wgpu::Sampler) -> wgpu::BindGroupEntry<'_> {
    wgpu::BindGroupEntry {
        binding,
        resource: wgpu::BindingResource::Sampler(sampler),
    }
}

#[cfg(test)]
#[path = "ibl_tests.rs"]
mod tests;
