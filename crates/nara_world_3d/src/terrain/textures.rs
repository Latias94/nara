use std::collections::{HashMap, HashSet};

use nara_asset::image::{
    ImageAsset, ImageColorSpace, ImageContentHash, ImageExtent, ImageFormat, ImageMip,
};
use nara_ecs::World;
use nara_render_3d::RenderFeature3dPrepare;
use nara_render_data::resolve_image_product;

use super::{TerrainLayer3d, layer_texture_refs};
use crate::gpu::{sampler_layout, texture_layout};

const MAX_LAYER_EDGE: u32 = 1024;
const FORMATS: [wgpu::TextureFormat; 3] = [
    wgpu::TextureFormat::Rgba8UnormSrgb,
    wgpu::TextureFormat::Rgba8Unorm,
    wgpu::TextureFormat::Rgba8Unorm,
];

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ArrayKey {
    format: wgpu::TextureFormat,
    layers: [Option<ImageContentHash>; 4],
}

struct TextureArray {
    key: ArrayKey,
    layers: [Option<ImageAsset>; 4],
}

pub(super) struct TerrainTextures([TextureArray; 3]);

impl TerrainTextures {
    pub(super) fn capture(world: &World, layers: &[TerrainLayer3d; 4]) -> Self {
        let references = layers.each_ref().map(layer_texture_refs);
        Self(std::array::from_fn(|slot| {
            let format = FORMATS[slot];
            let color_space = if format.is_srgb() {
                ImageColorSpace::Srgb
            } else {
                ImageColorSpace::Linear
            };
            let layers = references.map(|layer| {
                resolve_image_product(world, layer[slot]?)
                    .filter(|image| {
                        image.format() == ImageFormat::Rgba8 && image.color_space() == color_space
                    })
                    .cloned()
            });
            TextureArray {
                key: ArrayKey {
                    format,
                    layers: layers
                        .each_ref()
                        .map(|image| image.as_ref().map(ImageAsset::content_hash)),
                },
                layers,
            }
        }))
    }

    pub(super) fn mask(&self, layer: usize) -> u32 {
        self.0.iter().enumerate().fold(0, |mask, (slot, array)| {
            mask | (u32::from(array.key.layers[layer].is_some()) << slot)
        })
    }
}

pub(super) struct TerrainTextureCache {
    pub(super) sampler: wgpu::Sampler,
    fallback: wgpu::TextureView,
    arrays: HashMap<ArrayKey, wgpu::TextureView>,
    active: HashSet<ArrayKey>,
}

impl TerrainTextureCache {
    pub(super) fn layout() -> [wgpu::BindGroupLayoutEntry; 4] {
        let array_layout = |binding| {
            texture_layout(
                binding,
                wgpu::ShaderStages::FRAGMENT,
                wgpu::TextureSampleType::Float { filterable: true },
                wgpu::TextureViewDimension::D2Array,
            )
        };
        [
            array_layout(3),
            array_layout(4),
            array_layout(5),
            sampler_layout(
                6,
                wgpu::ShaderStages::FRAGMENT,
                wgpu::SamplerBindingType::Filtering,
            ),
        ]
    }

    pub(super) fn new(gpu: &mut RenderFeature3dPrepare<'_, '_>) -> Self {
        let sampler = gpu.device().create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nara_terrain3d_repeat"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Linear,
            ..Default::default()
        });
        let fallback = array_view(&create_array(
            gpu,
            ImageExtent::new(1, 1),
            wgpu::TextureFormat::Rgba8Unorm,
            1,
        ));
        Self {
            sampler,
            fallback,
            arrays: HashMap::new(),
            active: HashSet::new(),
        }
    }

    pub(super) fn retain(&mut self, textures: &[TerrainTextures]) {
        self.active.clear();
        self.active.extend(
            textures
                .iter()
                .flat_map(|terrain| terrain.0.iter())
                .map(|array| array.key),
        );
        self.arrays.retain(|key, _| self.active.contains(key));
    }

    pub(super) fn views(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
        textures: Option<&TerrainTextures>,
    ) -> [wgpu::TextureView; 3] {
        let Some(textures) = textures else {
            return std::array::from_fn(|_| self.fallback.clone());
        };
        textures.0.each_ref().map(|array| {
            if array.key.layers.iter().all(Option::is_none) {
                self.fallback.clone()
            } else {
                self.arrays
                    .entry(array.key)
                    .or_insert_with(|| array.upload(gpu))
                    .clone()
            }
        })
    }
}

impl TextureArray {
    fn upload(&self, gpu: &mut RenderFeature3dPrepare<'_, '_>) -> wgpu::TextureView {
        let edge_limit = MAX_LAYER_EDGE.min(gpu.device().limits().max_texture_dimension_2d);
        let mut extent = ImageExtent::new(1, 1);
        let mut mips = 1;
        for image in self.layers.iter().flatten() {
            extent.width = extent.width.max(image.extent().width).min(edge_limit);
            extent.height = extent.height.max(image.extent().height).min(edge_limit);
            mips = mips.max(image.mip_level_count());
        }
        let texture = create_array(
            gpu,
            extent,
            self.key.format,
            mips.min(extent.mip_level_count()),
        );
        let mut scratch = Vec::new();
        for (layer, image) in self.layers.iter().enumerate() {
            // A 2D array has one extent for all slices. The shader supplies constant
            // neutral values for missing slices without sampling or uploading their texels.
            if let Some(image) = image {
                upload_layer(gpu.queue(), &texture, layer as u32, image, &mut scratch);
            }
        }
        array_view(&texture)
    }
}

fn create_array(
    gpu: &mut RenderFeature3dPrepare<'_, '_>,
    extent: ImageExtent,
    format: wgpu::TextureFormat,
    mip_level_count: u32,
) -> wgpu::Texture {
    gpu.create_texture(&wgpu::TextureDescriptor {
        label: Some("nara_terrain3d_layer_array"),
        size: wgpu::Extent3d {
            width: extent.width,
            height: extent.height,
            depth_or_array_layers: 4,
        },
        mip_level_count,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    })
}

fn array_view(texture: &wgpu::Texture) -> wgpu::TextureView {
    texture.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    })
}

fn upload_layer(
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    layer: u32,
    image: &ImageAsset,
    scratch: &mut Vec<u8>,
) {
    let extent = ImageExtent::new(texture.width(), texture.height());
    for level in 0..texture.mip_level_count() {
        let target = ImageExtent::new(
            (extent.width >> level).max(1),
            (extent.height >> level).max(1),
        );
        let source_extent = image.extent();
        let ratio = (source_extent.width / target.width).max(source_extent.height / target.height);
        let source_level = ratio.max(1).ilog2().min(image.mip_level_count() - 1);
        if let Some(mip) = image.mips().nth(source_level as usize) {
            let bytes = if mip.extent == target {
                mip.bytes
            } else {
                resample_mip(mip, target, scratch);
                scratch.as_slice()
            };
            queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: level,
                    origin: wgpu::Origin3d {
                        x: 0,
                        y: 0,
                        z: layer,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                bytes,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(target.width * 4),
                    rows_per_image: None,
                },
                wgpu::Extent3d {
                    width: target.width,
                    height: target.height,
                    depth_or_array_layers: 1,
                },
            );
        }
    }
}

fn resample_mip(mip: ImageMip<'_>, target: ImageExtent, bytes: &mut Vec<u8>) {
    let stride = target.width as usize * 4;
    bytes.resize(stride * target.height as usize, 0);
    let source_width = mip.extent.width as usize;
    let source_x = |x| (2 * x + 1) * source_width / (2 * target.width as usize);
    for (y, row) in bytes.chunks_exact_mut(stride).enumerate() {
        let source_y = (2 * y + 1) * mip.extent.height as usize / (2 * target.height as usize);
        let source_row = source_y * source_width;
        for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
            let offset = (source_row + source_x(x)) * 4;
            pixel.copy_from_slice(&mip.bytes[offset..offset + 4]);
        }
    }
}
