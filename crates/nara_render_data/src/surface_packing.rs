//! CPU material snapshots, scalar atlas layout and surface uniform packing.
use bytemuck::{Pod, Zeroable};
use nara_asset::RenderImage2d;
use nara_asset::{
    AssetResolutionState, AssetResolver, BlendMode, Handle, TextureRef,
    image::{
        AddressMode, FilterMode, ImageAsset, ImageColorSpace, ImageContentHash, ImageFormat,
        MipmapFilterMode, SamplerDescriptor,
    },
    model::{AlphaMode, Material3dDescriptor, ShadingModel3d, TextureUvSet, UvTransform2d},
};
use nara_ecs::World;
pub const MATERIAL_MAPS: usize = 15;
// Source slot and RGBA channel for each logical range in the scalar atlas.
pub const SCALAR_MAPS: [(usize, u32); 10] = [
    (5, 0),
    (6, 1),
    (9, 3),
    (10, 0),
    (11, 1),
    (12, 0),
    (13, 0),
    (13, 1),
    (13, 2),
    (14, 0),
];
pub const SCALAR_COUNT: usize = SCALAR_MAPS.len();
fn mip_extent([width, height]: [u32; 2], level: u32) -> [u32; 2] {
    [(width >> level).max(1), (height >> level).max(1)]
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ScalarSource {
    width: u32,
    height: u32,
    mip_count: u32,
    first_texel: u32,
    address_u: u32,
    address_v: u32,
    filters: u32,
    anisotropy: u32,
}

impl ScalarSource {
    fn sources(
        slots: &[SampledSlot; MATERIAL_MAPS],
        layout: &ScalarLayout,
    ) -> [Self; SCALAR_COUNT] {
        std::array::from_fn(|map| {
            let (index, channel) = SCALAR_MAPS[map];
            let slot = &slots[index];
            let (width, height, mip_count) = slot.image.as_ref().map_or((1, 1, 0), |image| {
                let extent = image.extent();
                (extent.width, extent.height, image.mip_level_count())
            });
            let sampler = slot.sampler;
            let address = |mode| match mode {
                AddressMode::ClampToEdge => 0,
                AddressMode::Repeat => 1,
                AddressMode::MirrorRepeat => 2,
            };
            let (first_texel, packing) = layout.groups[map].map_or((0, 0), |group| {
                let group = &layout.pages[group];
                let component = (group.channels & ((1 << channel) - 1)).count_ones();
                (group.first_word as u32, group.packing() | (component << 4))
            });
            Self {
                width,
                height,
                mip_count,
                first_texel,
                address_u: address(sampler.address_mode_u),
                address_v: address(sampler.address_mode_v),
                filters: u32::from(sampler.mag_filter == FilterMode::Linear)
                    | (u32::from(sampler.min_filter == FilterMode::Linear) << 1)
                    | (match sampler.mipmap_filter {
                        MipmapFilterMode::Nearest => 0,
                        MipmapFilterMode::Linear => 1,
                        MipmapFilterMode::BaseOnly => 2,
                    } << 2)
                    | packing,
                anisotropy: u32::from(sampler.effective_anisotropy_clamp().get()),
            }
        })
    }
}

/// Sources with identical pixels share one range, even when samplers or UV transforms differ.
pub struct ScalarPage {
    pub image: ImageContentHash,
    pub slot: usize,
    extent: [u32; 2],
    mip_count: u32,
    pub channels: u32,
    wide: bool,
    pub first_word: u64,
}

impl ScalarPage {
    fn words_per_pixel(&self) -> u32 {
        self.channels
            .count_ones()
            .div_ceil(if self.wide { 2 } else { 4 })
    }

    fn pixels_per_word(&self) -> u32 {
        let lanes = if self.wide { 2 } else { 4 };
        lanes / self.channels.count_ones().next_power_of_two().min(lanes)
    }

    pub fn packing(&self) -> u32 {
        (u32::from(self.wide) << 6) | (self.pixels_per_word() << 7) | (self.words_per_pixel() << 10)
    }

    pub fn mips(&self) -> impl Iterator<Item = [u32; 2]> + '_ {
        (0..self.mip_count).map(|level| mip_extent(self.extent, level))
    }

    pub fn row_words(&self, width: u32) -> u32 {
        width.div_ceil(self.pixels_per_word()) * self.words_per_pixel()
    }
}

pub struct ScalarLayout {
    groups: [Option<usize>; SCALAR_COUNT],
    pub pages: Vec<ScalarPage>,
    pub words: u64,
}

impl ScalarLayout {
    pub fn new(slots: &[SampledSlot; MATERIAL_MAPS]) -> Self {
        let mut pages: Vec<ScalarPage> = Vec::new();
        let groups = SCALAR_MAPS.map(|(slot, channel)| {
            let image = slots[slot].image.as_ref()?;
            let hash = image.content_hash();
            let index = pages
                .iter()
                .position(|page| page.image == hash)
                .unwrap_or_else(|| {
                    let extent = image.extent();
                    pages.push(ScalarPage {
                        image: hash,
                        slot,
                        extent: [extent.width, extent.height],
                        mip_count: image.mip_level_count(),
                        channels: 0,
                        // BC interpolation and the hardware sRGB conversion need more than eight bits.
                        wide: image.format() != ImageFormat::Rgba8
                            || image.color_space() != ImageColorSpace::Linear,
                        first_word: 0,
                    });
                    pages.len() - 1
                });
            pages[index].channels |= 1 << channel;
            Some(index)
        });
        let mut words = 0;
        for page in &mut pages {
            page.first_word = words;
            words += page
                .mips()
                .map(|[w, h]| u64::from(page.row_words(w)) * u64::from(h))
                .sum::<u64>();
        }
        Self {
            groups,
            pages,
            words,
        }
    }
}
const MATERIAL_UNLIT: u32 = 1 << 0;
const BASE_COLOR_PREMULTIPLIED: u32 = 1 << 1;
const USE_VERTEX_COLORS: u32 = 1 << 2;
const STRAIGHT_BLEND_OUTPUT: u32 = 1 << 3;

/// Shared by every draw of the material. Texture slot order matches the WESL bind group.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub struct SurfaceData {
    base_color: [f32; 4],
    emissive_cutoff: [f32; 4],
    surface: [f32; 4],
    coat: [f32; 4],
    sheen: [f32; 4],
    flags: [u32; 4],
    transmission: [f32; 4],
    attenuation: [f32; 4],
    subsurface: [f32; 4],
    anisotropy_height: [f32; 4],
    uv_transform: [[[f32; 4]; 2]; MATERIAL_MAPS],
    layer_sources: [ScalarSource; SCALAR_COUNT],
}

#[derive(Default)]
pub struct MaterialImages {
    pub slots: [SampledSlot; MATERIAL_MAPS],
}

#[derive(Default)]
pub struct SampledSlot {
    resolution: Option<(Option<Handle<ImageAsset>>, AssetResolutionState)>,
    pub image: Option<ImageAsset>,
    pub target: Option<Handle<RenderImage2d>>,
    pub sampler: SamplerDescriptor,
    uv1: bool,
    transform: UvTransform2d,
}

impl MaterialImages {
    pub fn targets(&self) -> impl Iterator<Item = Handle<RenderImage2d>> + Clone + '_ {
        self.slots.iter().filter_map(|slot| slot.target)
    }

    pub fn capture(
        world: &World,
        material: &Material3dDescriptor,
        preserve_all_slots: bool,
    ) -> Self {
        let mut images = Self::default();
        images.refresh(world, material, preserve_all_slots);
        images
    }

    pub fn refresh(
        &mut self,
        world: &World,
        material: &Material3dDescriptor,
        preserve_all_slots: bool,
    ) -> u16 {
        let mut changed = 0;

        let active = |index| match index {
            5..=7 => material.clearcoat_factor > 0.0,
            8 | 9 => material.sheen_color.to_vec3().max_element() > 0.0,
            10 => uses_stock_transmission(material),
            11 => uses_stock_transmission(material) && material.thickness_factor > 0.0,
            12 => material.subsurface_factor > 0.0 && material.subsurface_radius > 0.0,
            13 => material.anisotropy_strength > 0.0,
            14 => material.height_scale > 0.0,
            _ => true,
        };
        for (i, (_, map)) in material.texture_slots().into_iter().enumerate() {
            let Some(map) = map.filter(|_| preserve_all_slots || active(i)) else {
                continue;
            };
            let slot = &mut self.slots[i];
            if let TextureRef::Image(source) = &map.texture {
                let r = AssetResolver::resolve(world, Some(source));
                let key = Some((r.handle, r.state));
                if slot.resolution == key
                    && slot.image.as_ref().map(ImageAsset::content_hash)
                        == r.value.map(ImageAsset::content_hash)
                {
                    continue;
                }
                slot.resolution = key;
                slot.image = r.value.cloned();
                changed |= 1 << i;
            }
            slot.target = map.texture.target();
            slot.sampler = map.sampler;
            slot.uv1 = map.uv_set == TextureUvSet::Uv1;
            slot.transform = map.uv_transform;
        }
        changed
    }

    pub fn surface_data(&self, material: &Material3dDescriptor) -> SurfaceData {
        let mut flags = [0; 4];
        for (index, slot) in self.slots.iter().enumerate() {
            let bit = 1 << index;
            if slot.uv1 {
                flags[0] |= bit;
            }
            if slot.uv1
                || slot.transform.scale.min_element() <= 0.0
                || slot.transform.rotation != 0.0
            {
                flags[1] |= bit;
            }
            if matches!(index, 2 | 7 | 13 | 14) && (slot.image.is_some() || slot.target.is_some()) {
                flags[2] |= bit;
                if matches!(index, 2 | 7)
                    && slot
                        .image
                        .as_ref()
                        .is_some_and(|image| image.format() == ImageFormat::Bc5)
                {
                    flags[2] |= bit << 16;
                }
            }
        }
        if material.shading_model == ShadingModel3d::Unlit {
            flags[3] |= MATERIAL_UNLIT;
        }
        if self.slots[0].target.is_some() {
            flags[3] |= BASE_COLOR_PREMULTIPLIED;
        }
        if material.use_vertex_colors {
            flags[3] |= USE_VERTEX_COLORS;
        }
        if matches!(
            material.alpha_mode,
            AlphaMode::Blend(BlendMode::Straight | BlendMode::Additive)
        ) {
            flags[3] |= STRAIGHT_BLEND_OUTPUT;
        }
        let cutoff = match material.alpha_mode {
            AlphaMode::Mask { cutoff } => cutoff,
            _ => 0.0,
        };
        let color = material.base_color;
        SurfaceData {
            base_color: [color.r, color.g, color.b, color.a],
            emissive_cutoff: material.emissive.to_vec3().extend(cutoff).to_array(),
            surface: [
                material.metallic,
                material.roughness,
                material.normal_scale,
                material.occlusion_strength,
            ],
            coat: [
                material.clearcoat_factor,
                material.clearcoat_roughness,
                material.clearcoat_normal_scale,
                0.0,
            ],
            sheen: material
                .sheen_color
                .to_vec3()
                .extend(material.sheen_roughness)
                .to_array(),
            flags,
            transmission: [
                material.transmission_factor,
                material.ior,
                material.thickness_factor,
                material.attenuation_distance.recip(),
            ],
            attenuation: material.attenuation_color.to_vec3().extend(0.0).to_array(),
            subsurface: material
                .subsurface_color
                .to_vec3()
                .extend(material.subsurface_factor)
                .to_array(),
            anisotropy_height: [
                material.anisotropy_strength,
                material.anisotropy_rotation,
                material.height_scale,
                material.subsurface_radius,
            ],
            layer_sources: ScalarSource::sources(&self.slots, &ScalarLayout::new(&self.slots)),
            uv_transform: std::array::from_fn(|index| {
                let transform = self.slots[index].transform;
                let (sin, cos) = transform.rotation.sin_cos();
                [
                    [
                        cos * transform.scale.x,
                        sin * transform.scale.y,
                        transform.offset.x,
                        0.0,
                    ],
                    [
                        -sin * transform.scale.x,
                        cos * transform.scale.y,
                        transform.offset.y,
                        0.0,
                    ],
                ]
            }),
        }
    }
}

/// Whether stock shading needs the extended PBR lobes or height mapping.
pub fn uses_tier2_layers(material: &Material3dDescriptor) -> bool {
    material.height_scale > 0.0
        || (material.shading_model == ShadingModel3d::Pbr
            && (material.clearcoat_factor > 0.0
                || material.sheen_color.to_vec3().max_element() > 0.0
                || uses_stock_transmission(material)
                || (material.subsurface_factor > 0.0 && material.subsurface_radius > 0.0)
                || material.anisotropy_strength > 0.0))
}

pub fn uses_stock_transmission(material: &Material3dDescriptor) -> bool {
    material.shading_model == ShadingModel3d::Pbr && material.transmission_factor > 0.0
}

impl SurfaceData {
    /// Match fragment.wesl's perceptual roughness floor. The stock metallic-roughness
    /// texture multiplies the authored value by a normalized channel.
    pub fn transmission_lod_fraction(&self) -> f32 {
        self.surface[1].clamp(0.045, 1.) * ((self.transmission[1] - 1.) * 2.).clamp(0., 1.)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tier2_requires_height_or_an_active_pbr_layer() {
        let plain = Material3dDescriptor::default();
        assert!(!uses_tier2_layers(&plain));
        for material in [
            Material3dDescriptor {
                subsurface_radius: 1.0,
                ..plain.clone()
            },
            Material3dDescriptor {
                subsurface_factor: 1.0,
                ..plain.clone()
            },
        ] {
            assert!(!uses_tier2_layers(&material));
        }
        for mut material in [
            Material3dDescriptor {
                clearcoat_factor: 0.1,
                ..plain.clone()
            },
            Material3dDescriptor {
                sheen_color: nara_core::LinearRgb::new(0.0, 0.1, 0.0),
                ..plain.clone()
            },
            Material3dDescriptor {
                transmission_factor: 0.1,
                ..plain.clone()
            },
            Material3dDescriptor {
                subsurface_factor: 0.1,
                subsurface_radius: 1.0,
                ..plain.clone()
            },
            Material3dDescriptor {
                anisotropy_strength: 0.1,
                ..plain.clone()
            },
            Material3dDescriptor {
                height_scale: 0.1,
                ..plain
            },
        ] {
            assert!(uses_tier2_layers(&material));
            material.shading_model = ShadingModel3d::Unlit;
            assert_eq!(uses_tier2_layers(&material), material.height_scale > 0.0);
        }
    }
}
