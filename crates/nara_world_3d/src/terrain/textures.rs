use std::{
    collections::{HashMap, HashSet, hash_map::Entry},
    sync::{Arc, Once},
};

use nara_app::diagnostics::emit_diagnostic_to_tracing;
use nara_app::{App, CoreStage, PluginError};
use nara_asset::image::{
    ImageAsset, ImageAssetCreateError, ImageColorSpace, ImageContentHash, ImageExtent, ImageFormat,
    ImageMip,
};
use nara_asset::{AssetProductRef, AssetResolver, AssetServer, NpakEntryKind};
use nara_core::{Color, Diagnostic, DiagnosticSeverity};
use nara_ecs::{IntoScheduleConfigs, Local, World};
use nara_render_3d::RenderFeature3dPrepare;
use nara_render_core::gpu::{GpuAllocationId, PhysicalImageRevision, WgpuRenderError};
use nara_render_data_3d::{TerrainMaterialSet3d, resolve_image_product};

use super::{Terrain3d, Terrain3dSource, TerrainLayer3d, layer_texture_refs, layer_texture_slots};
use crate::{
    authored::{self, ProductRequest},
    gpu::{sampler_layout, texture_layout},
};

pub(crate) fn install_images(app: &mut App) -> Result<(), PluginError> {
    nara_scene::register_scene_dependency_validator(
        app,
        |world, entity, source: &Terrain3dSource| {
            for (index, layer) in source.settings.layers.iter().enumerate() {
                for (slot, reference) in TextureSlot::ALL.into_iter().zip(layer_texture_refs(layer))
                {
                    let Some(reference) = reference else { continue };
                    authored::validate_link::<ImageAsset>(
                        world,
                        entity,
                        &format!("nara.Terrain3dSource.layers[{index}].{}", slot.field()),
                        Some(reference),
                        NpakEntryKind::Image,
                    )?;
                }
            }
            Ok(())
        },
    )?;
    app.add_systems(
        CoreStage::TaskUpdate,
        request_images
            .after(authored::hydrate)
            .in_set(nara_scene::spatial::SpatialTaskSet::Terrain),
    )?;
    Ok(())
}

#[derive(Default)]
struct ImageRequests {
    terrains: nara_ecs::CachedQuery<&'static Terrain3d>,
    used: HashSet<AssetProductRef>,
    missing: HashMap<AssetProductRef, Option<ProductRequest>>,
}

fn request_images(world: &mut World, mut requests: Local<ImageRequests>) {
    if !world
        .resource::<AssetServer>()
        .loader_registry()
        .contains::<ImageAsset>()
    {
        return;
    }
    let ImageRequests {
        used,
        missing,
        terrains,
    } = &mut *requests;

    let server = world.resource::<AssetServer>();
    used.clear();
    used.extend(
        terrains
            .iter(world)
            .flat_map(Terrain3d::material_layers)
            .flat_map(layer_texture_slots)
            .flatten()
            .filter_map(|slot| AssetResolver::product_reference(slot, server)),
    );
    missing.retain(|reference, _| used.contains(reference));
    for &reference in &*used {
        if resolve_image_product(world, reference).is_some() {
            missing.remove(&reference);
        } else {
            authored::request_product::<ImageAsset>(
                world,
                reference,
                missing.entry(reference).or_default(),
            );
        }
    }
}

const MAX_LAYER_EDGE: u32 = 1024;
const MAX_LAYERS: usize = TerrainMaterialSet3d::MAX_LAYERS;

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum TextureSlot {
    Albedo,
    Normal,
    AoRoughnessHeight,
}

impl TextureSlot {
    const ALL: [Self; 3] = [Self::Albedo, Self::Normal, Self::AoRoughnessHeight];

    fn field(self) -> &'static str {
        match self {
            Self::Albedo => "albedo_texture",
            Self::Normal => "normal_texture",
            Self::AoRoughnessHeight => "ao_roughness_height_texture",
        }
    }

    fn color_space(self) -> ImageColorSpace {
        match self {
            Self::Albedo => ImageColorSpace::Srgb,
            Self::Normal | Self::AoRoughnessHeight => ImageColorSpace::Linear,
        }
    }

    fn neutral_texel(self) -> [u8; 4] {
        match self {
            Self::Normal => [128, 128, 255, 255],
            Self::Albedo => [255; 4],
            Self::AoRoughnessHeight => [255, 255, 128, 255],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct ArrayKey {
    slot: TextureSlot,
    layers: [Option<ImageContentHash>; MAX_LAYERS],
    count: usize,
}

struct TextureArray {
    key: ArrayKey,
    layers: Vec<Option<ImageAsset>>,
}

pub(super) struct TerrainTextures([TextureArray; 3]);

impl TerrainTextures {
    pub(super) fn capture(world: &World, palette: &[TerrainLayer3d]) -> Self {
        Self(std::array::from_fn(|index| {
            let slot = TextureSlot::ALL[index];
            let layers: Vec<_> = palette
                .iter()
                .map(|layer| {
                    let image = AssetResolver::resolve(world, layer_texture_slots(layer)[index]).value?;
                    if image.format() != ImageFormat::Rgba8 {
                        static WARN: Once = Once::new();
                        WARN.call_once(|| emit_diagnostic_to_tracing(&Diagnostic {
                            severity: DiagnosticSeverity::Warning,
                            code: Some("terrain_layer_format".into()),
                            message: format!("TerrainLayer3d.{} uses {:?}. Terrain layers require RGBA8 and use a neutral fallback for unsupported formats.", slot.field(), image.format()),
                            location: None,
                        }));
                        return None;
                    }
                    (image.color_space() == slot.color_space()).then(|| image.clone())
                })
                .collect();
            TextureArray {
                key: ArrayKey {
                    slot,
                    layers: std::array::from_fn(|i| {
                        layers
                            .get(i)
                            .and_then(Option::as_ref)
                            .map(ImageAsset::content_hash)
                    }),
                    count: layers.len(),
                },
                layers,
            }
        }))
    }
}

pub(super) struct TerrainTextureCache {
    pub(super) sampler: wgpu::Sampler,
    pub(super) fallback: wgpu::TextureView,
    arrays: HashMap<ArrayKey, CachedArray>,
    active: HashSet<ArrayKey>,
}

struct CachedArray {
    layers: Arc<[ImageAsset]>,
    has_streamable: bool,
    resident: Option<(wgpu::TextureView, GpuAllocationId, PhysicalImageRevision)>,
}

impl CachedArray {
    fn new(layers: Arc<[ImageAsset]>) -> Self {
        let has_streamable = layers.iter().any(ImageAsset::is_streamable);
        Self {
            layers,
            has_streamable,
            resident: None,
        }
    }

    fn view(
        &mut self,
        gpu: &mut RenderFeature3dPrepare<'_, '_>,
    ) -> Result<Option<wgpu::TextureView>, WgpuRenderError> {
        // Always re-query the core cache (O(1) steady-state hit) so any committed coherent
        // D2Array mip migration or physical revision bump invalidates our cached view cleanly
        // without pinning retired GPU memory.
        match gpu.sampled_image_array_with_residency(&self.layers) {
            Ok((view, allocation_id, revision)) => {
                let changed = self
                    .resident
                    .as_ref()
                    .is_none_or(|(_, id, rev)| *id != allocation_id || *rev != revision);
                if changed {
                    self.resident = Some((view.clone(), allocation_id, revision));
                }
                Ok(Some(view))
            }
            Err(WgpuRenderError::TargetsBusy) => {
                if let Some(waker) = gpu.gpu_context().callbacks().redraw_waker() {
                    waker.wake();
                }
                // If an earlier live view exists, continue sampling it instead of flickering.
                if let Some((view, id, _)) = &self.resident
                    && id.is_live()
                {
                    return Ok(Some(view.clone()));
                }
                self.resident = None;
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct TerrainArrays {
    pub(super) views: [wgpu::TextureView; 3],
    pub(super) ids: [Option<GpuAllocationId>; 3],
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
        let fallback = gpu
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("nara_terrain3d_neutral_array"),
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 4,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
                texture_binding_view_dimension: None,
            })
            .create_view(&wgpu::TextureViewDescriptor {
                dimension: Some(wgpu::TextureViewDimension::D2Array),
                ..Default::default()
            });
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
        textures: Option<(&TerrainTextures, &Terrain3d, f32)>,
    ) -> Result<(TerrainArrays, [u32; MAX_LAYERS]), WgpuRenderError> {
        let mut views = TerrainArrays {
            views: std::array::from_fn(|_| self.fallback.clone()),
            ids: [None; 3],
        };
        let mut masks = [0; MAX_LAYERS];
        let Some((textures, terrain, px_per_local_unit)) = textures else {
            return Ok((views, masks));
        };
        let edge_limit = MAX_LAYER_EDGE.min(gpu.device().limits().max_texture_dimension_2d);
        for (slot, array) in textures.0.iter().enumerate() {
            if array.key.layers.iter().all(Option::is_none) {
                continue;
            }
            let cached = match self.arrays.entry(array.key) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => {
                    let layers = array
                        .build_layers(edge_limit, gpu.gpu_context().adapter().get_info().backend)
                        .map_err(|error| WgpuRenderError::Validation(error.to_string()))?;
                    entry.insert(CachedArray::new(layers))
                }
            };
            if cached.has_streamable
                && let Some(first) = cached.layers.first()
            {
                let max_extent = first.extent().width.max(first.extent().height);
                let max_mip = first.mip_level_count().saturating_sub(1);
                let macro_blend = crate::gpu::finite(terrain.settings.macro_blend_strength, 0.0);
                let macro_scale = if slot == TextureSlot::Albedo as usize && macro_blend > 0.0 {
                    crate::gpu::finite(terrain.settings.macro_uv_scale, 0.01).max(0.0)
                } else {
                    f32::INFINITY
                };
                let min_uv_scale = terrain
                    .material_layers()
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| array.key.layers.get(*i).is_some_and(Option::is_some))
                    .map(|(_, layer)| {
                        if layer.uv_scale.is_finite() && layer.uv_scale > 0.0 {
                            layer.uv_scale
                        } else {
                            0.0
                        }
                    })
                    .fold(macro_scale, f32::min);
                let desired_mip =
                    terrain_array_desired_mip(max_extent, max_mip, min_uv_scale, px_per_local_unit);
                let priority = px_per_local_unit.clamp(1.0, 65_535.0) as u32;
                gpu.submit_array_mip_demand(&cached.layers, desired_mip, false, priority);
            }
            // Pending arrays keep their sampling bits clear so the shader uses neutral values.
            if let Some(view) = cached.view(gpu)? {
                views.views[slot] = view;
                let id = cached.resident.as_ref().unwrap().1;
                views.ids[slot] = (id != GpuAllocationId::UNTRACKED).then_some(id);
                for (mask, layer) in masks.iter_mut().zip(array.key.layers) {
                    *mask |= u32::from(layer.is_some()) << slot;
                }
            }
        }
        Ok((views, masks))
    }
}

pub(super) fn terrain_array_desired_mip(
    max_extent: u32,
    max_mip: u32,
    min_uv_scale: f32,
    px_per_local_unit: f32,
) -> u32 {
    if max_mip == 0
        || !px_per_local_unit.is_finite()
        || px_per_local_unit <= 0.0
        || !min_uv_scale.is_finite()
        || min_uv_scale <= 0.0
    {
        return 0;
    }
    let texels_per_pixel = (max_extent as f32 * min_uv_scale) / px_per_local_unit;
    if texels_per_pixel <= 1.0 {
        0
    } else {
        (texels_per_pixel.log2().floor() as u32).min(max_mip)
    }
}

impl TextureArray {
    fn build_layers(
        &self,
        edge_limit: u32,
        backend: wgpu::Backend,
    ) -> Result<Arc<[ImageAsset]>, ImageAssetCreateError> {
        let mut extent = ImageExtent::new(1, 1);
        for image in self.layers.iter().flatten() {
            extent.width = extent.width.max(image.extent().width).min(edge_limit);
            extent.height = extent.height.max(image.extent().height).min(edge_limit);
        }
        let mut layers: Vec<ImageAsset> = Vec::with_capacity(self.layers.len());
        for (index, source) in self.layers.iter().enumerate() {
            let duplicate = self.key.layers[..index]
                .iter()
                .position(|hash| *hash == self.key.layers[index]);
            let layer = match duplicate {
                Some(index) => layers[index].clone(),
                None => build_layer(source.as_ref(), extent, self.key.slot)?,
            };
            layers.push(layer);
        }
        if let Some(first) = layers.first() {
            let count = nara_render_core::gpu::gl_safe_d2_array_layers(
                backend,
                extent.width,
                extent.height,
                layers.len() as u32,
            );
            layers.resize(count as usize, first.clone());
        }
        Ok(layers.into())
    }
}

fn build_layer(
    source: Option<&ImageAsset>,
    extent: ImageExtent,
    slot: TextureSlot,
) -> Result<ImageAsset, ImageAssetCreateError> {
    let levels = extent.mip_level_count();
    if let Some(image) = source
        && image.extent() == extent
        && image.mip_level_count() == levels
    {
        return Ok(image.clone());
    }

    let mut bytes = Vec::new();
    let mut previous: Option<(ImageExtent, usize)> = None;
    for level in 0..levels {
        let target = extent.mip_extent(level).expect("valid terrain mip level");
        let offset = bytes.len();
        bytes.resize(offset + (target.pixel_count() * 4) as usize, 0);
        let (prior_bytes, output) = bytes.split_at_mut(offset);
        if let Some(image) = source {
            // Keep authored mips when their dimensions fit. Avoid discarding detail along a
            // short axis when another axis needs to shrink. For streamable images, load only the
            // exact needed mip level on demand instead of assuming all mips are CPU-resident.
            let width = target.width.min(image.extent().width);
            let height = target.height.min(image.extent().height);
            let mut chosen_level = 0u32;
            for candidate in 0..image.mip_level_count() {
                let Some(ext) = image.extent().mip_extent(candidate) else {
                    break;
                };
                if ext.width >= width && ext.height >= height {
                    chosen_level = candidate;
                } else {
                    break;
                }
            }
            let authored_extent = image
                .extent()
                .mip_extent(chosen_level)
                .expect("the base mip meets the minimum extent");
            let decoded_owned;
            let authored_bytes: &[u8] = if chosen_level >= image.tail_base_mip() {
                let offset = (chosen_level - image.tail_base_mip()) as usize;
                image
                    .resident_mips()
                    .nth(offset)
                    .expect("validated resident mip")
                    .1
                    .bytes
            } else {
                decoded_owned = image.decode_mip(chosen_level).map_err(|_| {
                    ImageAssetCreateError::InvalidMipCount {
                        extent: authored_extent,
                        count: image.mip_level_count(),
                    }
                })?;
                &decoded_owned
            };
            let authored = ImageMip {
                extent: authored_extent,
                bytes: authored_bytes,
            };
            if authored.extent == target {
                output.copy_from_slice(authored.bytes);
            } else {
                let mip = previous
                    .filter(|(extent, _)| {
                        extent.width <= authored.extent.width
                            && extent.height <= authored.extent.height
                    })
                    .map_or(authored, |(extent, start)| ImageMip {
                        extent,
                        bytes: &prior_bytes[start..],
                    });
                resample_mip(mip, target, slot, output);
            }
        } else {
            for pixel in output.as_chunks_mut::<4>().0.iter_mut() {
                pixel.copy_from_slice(&slot.neutral_texel());
            }
        }
        previous = Some((target, offset));
    }
    ImageAsset::with_mips(
        extent,
        ImageFormat::Rgba8,
        slot.color_space(),
        levels,
        bytes,
    )
}

// In scaled coordinates, a destination texel spans `source` units and a source texel
// spans `target` units. This includes fractional edge texels in odd-sized footprints.
fn box_taps(index: u32, source: u32, target: u32) -> impl Iterator<Item = (u64, u64)> {
    let (source, target) = (u64::from(source), u64::from(target));
    let start = u64::from(index) * source;
    let end = start + source;
    (start / target..end.div_ceil(target)).map(move |sample| {
        let sample_start = sample * target;
        (
            sample,
            end.min(sample_start + target) - start.max(sample_start),
        )
    })
}

fn resample_mip(mip: ImageMip<'_>, target: ImageExtent, slot: TextureSlot, bytes: &mut [u8]) {
    let [width, height] = [mip.extent.width, mip.extent.height];
    let area = mip.extent.pixel_count() as f64;
    let decode: [f64; 256] = std::array::from_fn(|code| match slot {
        TextureSlot::Albedo => f64::from(Color::from_srgb_u8(code as u8, 0, 0, 255).r),
        TextureSlot::Normal | TextureSlot::AoRoughnessHeight => code as f64 / 255.0,
    });
    let (texels, _) = mip.bytes.as_chunks::<4>();
    for (y, row) in (0..target.height).zip(bytes.chunks_exact_mut(target.width as usize * 4)) {
        for (x, pixel) in (0..target.width).zip(row.as_chunks_mut::<4>().0.iter_mut()) {
            let mut sum = [0.0; 4];
            for (src_y, weight_y) in box_taps(y, height, target.height) {
                for (src_x, weight_x) in box_taps(x, width, target.width) {
                    // The validated RGBA8 source proves that every texel index fits usize.
                    let [r, g, b, a] = texels[(src_y * u64::from(width) + src_x) as usize];
                    let weight = (weight_x * weight_y) as f64;
                    sum[0] += decode[usize::from(r)] * weight;
                    sum[1] += decode[usize::from(g)] * weight;
                    sum[2] += decode[usize::from(b)] * weight;
                    sum[3] += f64::from(a) * weight;
                }
            }
            let [r, g, b, a] = sum.map(|channel| channel / area);
            let rgb = match slot {
                TextureSlot::Albedo => [r, g, b].map(linear_to_srgb),
                TextureSlot::Normal => normalize_normal([r, g, b]),
                TextureSlot::AoRoughnessHeight => [r, g, b],
            };
            let [r, g, b] = rgb.map(|value| (value * 255.0).round() as u8);
            pixel.copy_from_slice(&[r, g, b, a.round() as u8]);
        }
    }
}

fn linear_to_srgb(value: f64) -> f64 {
    if value <= 0.0031308 {
        12.92 * value
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    }
}

fn normalize_normal(rgb: [f64; 3]) -> [f64; 3] {
    let normal = rgb.map(|value| value * 2.0 - 1.0);
    let length = normal.iter().map(|value| value * value).sum::<f64>().sqrt();
    if length < 2.0 / 255.0 {
        return [0.5, 0.5, 1.0];
    }
    normal.map(|value| value / length * 0.5 + 0.5)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nara_asset::AssetSlot;

    #[test]
    fn inline_maps_resolve_without_asset_resources_and_filter_orm_in_rgb_order() {
        let make_image = |space, bytes: Vec<u8>| {
            AssetSlot::inline(
                ImageAsset::new(ImageExtent::new(2, 1), ImageFormat::Rgba8, space, bytes).unwrap(),
            )
        };
        let layer = TerrainLayer3d {
            albedo_texture: Some(make_image(ImageColorSpace::Srgb, vec![180; 8])),
            normal_texture: Some(make_image(
                ImageColorSpace::Linear,
                [128, 128, 255, 255].repeat(2),
            )),
            ao_roughness_height_texture: Some(make_image(
                ImageColorSpace::Linear,
                vec![32, 128, 224, 255, 64, 160, 192, 255],
            )),
            ..Default::default()
        };
        assert_eq!(layer_texture_refs(&layer), [None; 3]);
        let textures = TerrainTextures::capture(&World::new(), &[layer]);
        for array in &textures.0 {
            assert!(array.key.layers[0].is_some());
        }
        let packed = textures.0[2]
            .build_layers(1, wgpu::Backend::Vulkan)
            .unwrap();
        assert_eq!(packed.len(), 1);
        let gl = textures.0[2].build_layers(1, wgpu::Backend::Gl).unwrap();
        assert_eq!(gl.len(), 2);
        assert_eq!(gl[1].pixels(), packed[0].pixels());
        assert_eq!(packed[0].pixels(), &[48, 144, 208, 255]);
    }

    #[test]
    fn checkerboard_mips_average_in_linear_light() {
        const EDGE: usize = 2048;
        let mut checkerboard = vec![255; EDGE * EDGE * 4];
        for (index, pixel) in checkerboard.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            if (index + index / EDGE).is_multiple_of(2) {
                pixel[..3].fill(0);
            }
        }
        let image = ImageAsset::new(
            ImageExtent::new(EDGE as u32, EDGE as u32),
            ImageFormat::Rgba8,
            ImageColorSpace::Srgb,
            checkerboard,
        )
        .unwrap();
        let extent = ImageExtent::new(MAX_LAYER_EDGE, MAX_LAYER_EDGE);
        let layer = build_layer(Some(&image), extent, TextureSlot::Albedo).unwrap();
        assert_eq!(layer.extent(), extent);
        assert_eq!(layer.mip_level_count(), extent.mip_level_count());
        for mip in layer.mips() {
            assert!(
                mip.bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|pixel| *pixel == [188, 188, 188, 255])
            );
        }
    }

    #[test]
    fn box_filter_weights_include_fractional_edges_and_support_wide_coordinates() {
        let mut pixels = [0; 8];
        resample_mip(
            ImageMip {
                extent: ImageExtent::new(3, 1),
                bytes: &[0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 255, 255],
            },
            ImageExtent::new(2, 1),
            TextureSlot::AoRoughnessHeight,
            &mut pixels,
        );
        assert_eq!(pixels, [0, 0, 0, 0, 170, 170, 170, 170]);

        let source = u32::MAX;
        let target = source - 1;
        assert_eq!(
            box_taps(target - 1, source, target).collect::<Vec<_>>(),
            [
                (u64::from(source - 2), 1),
                (u64::from(source - 1), u64::from(target))
            ],
        );
    }

    #[test]
    fn normal_mips_renormalize_the_average_and_handle_opposing_texels() {
        let extent = ImageExtent::new(1, 1);
        for (source, expected) in [
            (
                [255, 128, 128, 255, 128, 128, 255, 255],
                [218, 128, 218, 255],
            ),
            ([255, 128, 128, 255, 0, 127, 127, 255], [128, 128, 255, 255]),
        ] {
            let mut pixel = [0; 4];
            resample_mip(
                ImageMip {
                    extent: ImageExtent::new(2, 1),
                    bytes: &source,
                },
                extent,
                TextureSlot::Normal,
                &mut pixel,
            );
            assert_eq!(pixel, expected);
        }
    }

    #[test]
    fn terrain_array_desired_mip_maps_close_up_and_distant_footprints() {
        // Close-up: 256px texture with uv_scale 0.03 = 7.68 texels/unit vs 13.7 px/unit -> mip 0.
        assert_eq!(terrain_array_desired_mip(256, 8, 0.03, 13.714), 0);
        // Far away: 256px texture with uv_scale 0.03 = 7.68 texels/unit vs 1.71 px/unit -> ~4.48 -> mip 2.
        assert_eq!(terrain_array_desired_mip(256, 8, 0.03, 1.714), 2);
        // Zero uv_scale (constant UV) or unbounded camera distance conservatively requests mip 0.
        assert_eq!(terrain_array_desired_mip(256, 8, 0.0, 10.0), 0);
        assert_eq!(terrain_array_desired_mip(256, 8, 0.25, f32::INFINITY), 0);
    }
}
