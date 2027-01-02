//! CPU material snapshots, scalar atlas layout and surface uniform packing.
use crate::{DetailLayer3d, SurfaceMapping3d};
use bytemuck::{Pod, Zeroable};
use nara_asset::RenderImage2d;
use nara_asset::{
    AssetResolutionState, AssetResolver, BlendMode, Handle, TextureRef,
    image::{
        AddressMode, FilterMode, ImageAsset, ImageColorSpace, ImageContentHash, ImageFormat,
        MipmapFilterMode, SamplerDescriptor,
    },
    model::{
        AlphaMode, MToonDescriptor, MToonOutlineWidthMode, Material3dDescriptor, ShadingModel3d,
        TextureBinding3d, TextureUvSet, UvTransform2d,
    },
};
use nara_ecs::World;
pub const MATERIAL_MAPS: usize = 15;
/// Number of Group 2 texture/sampler pairs bound for native VRM 1.0 MToon materials
/// (8 fragment maps + 1 vertex-only outline width map).
pub const MTOON_TEXTURE_SLOTS: usize = 9;
const IMAGE_SLOTS: usize = MATERIAL_MAPS + 4;
// Source slot and RGBA channel mask. Contiguous RGB/RG detail channels share one descriptor.
pub const SCALAR_MAPS: [(usize, u32); 14] = [
    (5, 1),
    (6, 2),
    (9, 8),
    (10, 1),
    (11, 0b0010),
    (12, 1),
    (13, 1),
    (13, 2),
    (13, 4),
    (14, 1),
    (15, 0b111),
    (16, 0b11),
    (17, 1),
    (18, 1),
];
pub const SCALAR_COUNT: usize = SCALAR_MAPS.len();
fn mip_extent([width, height]: [u32; 2], level: u32) -> [u32; 2] {
    [width, height].map(|size| size.checked_shr(level).unwrap_or(0).max(1))
}

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct ScalarSource {
    width: u32,
    height: u32,
    mip_count: u32,
    first_texel: u32,
    // Filter modes (0..4), page packing (4..12), U/V addressing (12..16), anisotropy (16..21).
    filters: u32,
}

impl ScalarSource {
    fn sources(slots: &[SampledSlot; IMAGE_SLOTS], layout: &ScalarLayout) -> [Self; SCALAR_COUNT] {
        std::array::from_fn(|map| {
            let (index, channels) = SCALAR_MAPS[map];
            let slot = &slots[index];
            let (width, height, mip_count) = slot.image.as_ref().map_or((1, 1, 0), |image| {
                let extent = image.extent();
                (extent.width, extent.height, image.mip_level_count())
            });
            let sampler = slot.sampler;
            let address = |mode| -> u32 {
                match mode {
                    AddressMode::ClampToEdge => 0,
                    AddressMode::Repeat => 1,
                    AddressMode::MirrorRepeat => 2,
                }
            };
            let (first_texel, packing) = layout.groups[map]
                .and_then(|index| layout.pages.get(index))
                .map_or((0, 0), |group| {
                    let component =
                        (group.channels & ((1 << channels.trailing_zeros()) - 1)).count_ones();
                    (group.first_word, group.packing() | (component << 4))
                });
            Self {
                width,
                height,
                mip_count,
                first_texel,
                filters: u32::from(sampler.mag_filter == FilterMode::Linear)
                    | (u32::from(sampler.min_filter == FilterMode::Linear) << 1)
                    | (match sampler.mipmap_filter {
                        MipmapFilterMode::Nearest => 0,
                        MipmapFilterMode::Linear => 1,
                        MipmapFilterMode::BaseOnly => 2,
                    } << 2)
                    | packing
                    | (address(sampler.address_mode_u) << 12)
                    | (address(sampler.address_mode_v) << 14)
                    | (u32::from(sampler.effective_anisotropy_clamp().get()) << 16),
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
    pub first_word: u32,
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

    /// Visit each mip in shader parameter order, returning the exclusive end word.
    /// Reject an unaddressable range before publishing an offset or dispatch extent.
    pub fn visit_mips(&self, mut visit: impl FnMut([u32; 8])) -> Option<u32> {
        let channels = (0..4)
            .filter(|&channel| self.channels & (1 << channel) != 0)
            .enumerate()
            .map(|(lane, channel)| channel << (2 * lane))
            .sum::<u32>();
        let mut offset = self.first_word;
        for level in 0..self.mip_count {
            let [width, height] = mip_extent(self.extent, level);
            let row_words = u64::from(width)
                .div_ceil(u64::from(self.pixels_per_word()))
                .checked_mul(u64::from(self.words_per_pixel()))?;
            let words = row_words.checked_mul(u64::from(height))?;
            let end = u64::from(offset).checked_add(words)?;
            let next = u32::try_from(end).ok()?;
            visit([
                offset,
                level,
                width,
                height,
                u32::try_from(row_words).ok()?,
                channels,
                self.packing(),
                0,
            ]);
            offset = next;
        }
        Some(offset)
    }
}

/// Rejections when packing material scalar channels into the normalized `[0, 1]` R32 atlas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ScalarPackingError {
    #[error(
        "material scalar slot {slot} received HDR image format {format:?}; scalar packing requires normalized LDR channels"
    )]
    UnsupportedHdrFormat { slot: usize, format: ImageFormat },
    #[error("material scalar atlas word addressing overflowed u32")]
    AddressOverflow,
}

pub struct ScalarLayout {
    groups: [Option<usize>; SCALAR_COUNT],
    pub pages: Vec<ScalarPage>,
    pub words: u64,
}

impl ScalarLayout {
    /// Physical R32 array extent and padded byte count within the device and u32 addressing limits.
    pub fn atlas_size(&self, max_dimension: u32, max_layers: u32) -> Option<([u32; 3], u64)> {
        let limit = u64::from(max_dimension);
        if limit == 0 || self.words > u64::from(u32::MAX) {
            return None;
        }
        // Two layers also keep the resource an array on OpenGL.
        let layers = self.words.div_ceil(limit * limit).max(2);
        let page = self.words.div_ceil(layers);
        let mut width = page.isqrt().max(1);
        if page.div_ceil(width) > limit {
            width = limit;
        }
        let height = page.div_ceil(width).max(1);
        let words = width.checked_mul(height)?.checked_mul(layers)?;
        if words > u64::from(u32::MAX) || layers > u64::from(max_layers) {
            return None;
        }
        Some((
            [
                u32::try_from(width).ok()?,
                u32::try_from(height).ok()?,
                u32::try_from(layers).ok()?,
            ],
            words.checked_mul(4)?,
        ))
    }

    /// Validates all scalar slots and computes atlas page ranges, rejecting HDR images explicitly.
    pub fn try_new(slots: &[SampledSlot; IMAGE_SLOTS]) -> Result<Self, ScalarPackingError> {
        let mut pages: Vec<ScalarPage> = Vec::new();
        let mut groups = [None; SCALAR_COUNT];
        for (group_index, &(slot, channels)) in SCALAR_MAPS.iter().enumerate() {
            let Some(image) = slots[slot].image.as_ref() else {
                continue;
            };
            if image.format().is_hdr() {
                return Err(ScalarPackingError::UnsupportedHdrFormat {
                    slot,
                    format: image.format(),
                });
            }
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
            pages[index].channels |= channels;
            groups[group_index] = Some(index);
        }
        let words = pages
            .iter_mut()
            .try_fold(0, |offset, page| {
                page.first_word = offset;
                page.visit_mips(|_| {})
            })
            .ok_or(ScalarPackingError::AddressOverflow)?;
        Ok(Self {
            groups,
            pages,
            words: u64::from(words),
        })
    }

    pub fn new(slots: &[SampledSlot; IMAGE_SLOTS]) -> Self {
        // Propagate capacity or format rejection to atlas_size before allocation or upload.
        // Descriptors for an invalid layout must never alias a truncated address or pack HDR.
        Self::try_new(slots).unwrap_or(Self {
            groups: [None; SCALAR_COUNT],
            pages: Vec::new(),
            words: u64::MAX,
        })
    }
}
const MATERIAL_UNLIT: u32 = 1 << 0;
const BASE_COLOR_PREMULTIPLIED: u32 = 1 << 1;
const VERTEX_ALPHA_AS_AO: u32 = 1 << 8;
const INSTANCE_CUSTOM_X_AS_AO: u32 = 1 << 9;
const USE_VERTEX_COLORS: u32 = 1 << 2;
const STRAIGHT_BLEND_OUTPUT: u32 = 1 << 3;

const PROCEDURAL_DETAIL: u32 = 1 << 4;
const AUTHORED_DETAIL: u32 = 1 << 6;
const SHARP_BILINEAR: u32 = 1 << 7;

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Pod, Zeroable)]
struct DetailParams {
    uv_scale: [f32; 2],
    mapping: u32,
    sharpness: f32,
    albedo_strength: f32,
    normal_strength: f32,
    roughness_strength: f32,
    strength: f32,
    maps: u32,
    reserved: u32,
}

/// Resolved at extraction so inactive and missing maps can reuse the plain material slot.
/// Image content identities also let different authoring references share one atlas.
pub struct DetailSnapshot {
    images: [Option<ImageAsset>; 4],
    params: DetailParams,
}

impl DetailSnapshot {
    pub fn capture(world: &World, layer: &DetailLayer3d) -> Option<Self> {
        let layer = layer.active()?;
        if layer.render_target_fields().next().is_some() {
            return None;
        }
        let maps = [&layer.albedo, &layer.normal, &layer.roughness, &layer.mask];
        let images = maps.map(|map| {
            map.as_ref()
                .and_then(|texture| texture.resolve(world))
                .cloned()
        });
        if images[..3].iter().all(Option::is_none)
            || (layer.mask.is_some() && images[3].is_none())
            || images.iter().flatten().any(|image| image.format().is_hdr())
        {
            return None;
        }
        let (mapping, sharpness) = match layer.mapping {
            SurfaceMapping3d::Uv0 => (0, 0.0),
            SurfaceMapping3d::Uv1 => (1, 0.0),
            SurfaceMapping3d::WorldTriplanar { sharpness } => (2, sharpness),
        };
        let mut bits = 0;
        for (index, image) in images.iter().enumerate() {
            if image.is_some() {
                bits |= 1 << index;
            }
        }
        // Equality and hashing both use the packed bytes, including float signs.
        let canonical = |v: f32| if v == 0.0 { 0.0 } else { v };
        Some(Self {
            images,
            params: DetailParams {
                uv_scale: layer.uv_scale.to_array().map(canonical),
                mapping,
                sharpness: canonical(sharpness),
                albedo_strength: canonical(layer.albedo_strength),
                normal_strength: canonical(layer.normal_strength),
                roughness_strength: canonical(layer.roughness_strength),
                strength: canonical(layer.strength),
                maps: bits,
                reserved: 0,
            },
        })
    }

    fn key(&self) -> ([Option<ImageContentHash>; 4], &[u8]) {
        (
            self.images
                .each_ref()
                .map(|image| image.as_ref().map(ImageAsset::content_hash)),
            bytemuck::bytes_of(&self.params),
        )
    }
}

impl PartialEq for DetailSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for DetailSnapshot {}

impl std::hash::Hash for DetailSnapshot {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.key().hash(state);
    }
}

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
    detail: DetailParams,
}

const _: () = assert!(size_of::<SurfaceData>() == 960);

#[derive(Default)]
pub struct MaterialImages {
    pub slots: [SampledSlot; IMAGE_SLOTS],
    detail: DetailParams,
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

/// Native VRM 1.0 MToon rendering state extracted alongside [`MaterialImages`] without
/// enlarging PBR [`SurfaceData`] (which remains locked at 960 bytes).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MToonSurfaceState {
    pub outline_width_mode: MToonOutlineWidthMode,
    pub outline_width_factor: f32,
    pub render_queue_offset: i8,
    pub transparent_with_z_write: bool,
    pub normal_two_channel: bool,
    pub base_color_premultiplied: bool,
}

impl MToonSurfaceState {
    /// Whether this MToon material emits an inverted-hull outline pass.
    #[must_use]
    pub const fn has_outline(self) -> bool {
        !matches!(self.outline_width_mode, MToonOutlineWidthMode::None)
            && self.outline_width_factor > 0.0
    }
}

/// Returns the 9 MToon texture bindings in exact Group 2 slot order:
/// 0..=7 fragment (`base`, `shade_color`, `normal`, `emissive`, `matcap`, `rim`, `shading_shift`,
/// `uv_anim_mask`) and slot 8 vertex-only (`outline_width`).
#[must_use]
pub fn mtoon_texture_slots(
    material: &Material3dDescriptor,
) -> [Option<&TextureBinding3d>; MTOON_TEXTURE_SLOTS] {
    let mtoon = material.mtoon.as_deref();
    [
        material.base_color_texture.as_ref(),
        mtoon.and_then(|m| m.shade_color_texture.as_ref()),
        material.normal_texture.as_ref(),
        material.emissive_texture.as_ref(),
        mtoon.and_then(|m| m.matcap_texture.as_ref()),
        mtoon.and_then(|m| m.rim_texture.as_ref()),
        mtoon.and_then(|m| m.shading_shift_texture.as_ref()),
        mtoon.and_then(|m| m.uv_animation_mask_texture.as_ref()),
        mtoon.and_then(|m| m.outline_width_texture.as_ref()),
    ]
}

impl SampledSlot {
    /// Reconcile the complete binding, including an absent or disabled slot.
    pub fn sync(&mut self, world: &World, binding: Option<&TextureBinding3d>) -> bool {
        let mut next = Self::default();
        let mut image = None;
        if let Some(map) = binding {
            if let TextureRef::Image(source) = &map.texture {
                let resolved = AssetResolver::resolve(world, Some(source));
                next.resolution = Some((resolved.handle, resolved.state));
                image = resolved.value;
            }
            next.target = map.texture.target();
            next.sampler = map.sampler;
            next.uv1 = map.uv_set == TextureUvSet::Uv1;
            next.transform = map.uv_transform;
        }
        if self.resolution == next.resolution
            && self.target == next.target
            && self.image.as_ref().map(ImageAsset::content_hash)
                == image.map(ImageAsset::content_hash)
            && self.sampler == next.sampler
            && self.uv1 == next.uv1
            && self.transform == next.transform
        {
            return false;
        }
        next.image = image.cloned();
        *self = next;
        true
    }
}

impl MaterialImages {
    /// Unbound slots with default samplers can share the layout tier's solid Group 2.
    #[must_use]
    pub fn is_solid_default_samplers(&self) -> bool {
        self.slots.iter().all(|slot| {
            slot.image.is_none()
                && slot.target.is_none()
                && slot.sampler == SamplerDescriptor::default()
        })
    }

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

        let mtoon = (material.shading_model == ShadingModel3d::MToon && !preserve_all_slots)
            .then(|| mtoon_texture_slots(material));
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
            let binding = match &mtoon {
                Some(slots) => slots.get(i).copied().flatten(),
                None => map.filter(|_| preserve_all_slots || active(i)),
            };
            if self.slots[i].sync(world, binding) {
                changed |= 1 << i;
            }
        }
        changed
    }

    /// Extracts native MToon pass state when `material.shading_model == ShadingModel3d::MToon`.
    #[must_use]
    pub fn mtoon_state(&self, material: &Material3dDescriptor) -> Option<MToonSurfaceState> {
        if material.shading_model != ShadingModel3d::MToon {
            return None;
        }
        let default_mtoon = MToonDescriptor::default();
        let mtoon = material.mtoon.as_deref().unwrap_or(&default_mtoon);
        let outline_width_factor =
            if mtoon.outline_width_factor.is_finite() && mtoon.outline_width_factor > 0.0 {
                mtoon.outline_width_factor
            } else {
                0.0
            };
        Some(MToonSurfaceState {
            outline_width_mode: mtoon.outline_width_mode,
            outline_width_factor,
            render_queue_offset: mtoon.clamped_render_queue_offset(),
            transparent_with_z_write: mtoon.transparent_with_z_write,
            normal_two_channel: self.slots[2]
                .image
                .as_ref()
                .is_some_and(|image| image.format() == ImageFormat::Bc5),
            base_color_premultiplied: self.slots[0].target.is_some(),
        })
    }

    pub fn set_detail(&mut self, snapshot: Option<&DetailSnapshot>) {
        self.detail = snapshot.map_or(DetailParams::default(), |detail| detail.params);
        for (index, slot) in self.slots[MATERIAL_MAPS..].iter_mut().enumerate() {
            slot.image = snapshot.and_then(|detail| detail.images[index].clone());
            slot.sampler = if slot.image.is_some() && index != 3 {
                DetailLayer3d::TILE_SAMPLER
            } else {
                DetailLayer3d::MASK_SAMPLER
            };
        }
    }

    pub fn has_detail(&self) -> bool {
        self.detail.maps != 0
    }

    pub fn surface_data(&self, material: &Material3dDescriptor) -> SurfaceData {
        self.surface_data_with_layout(material, &ScalarLayout::new(&self.slots))
    }

    /// Reuse a layout computed from the current slots during atlas packing.
    pub fn surface_data_with_layout(
        &self,
        material: &Material3dDescriptor,
        layout: &ScalarLayout,
    ) -> SurfaceData {
        let mut flags = [0; 4];
        for (index, slot) in self.slots[..MATERIAL_MAPS].iter().enumerate() {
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
        if self.has_detail() {
            flags[3] |= AUTHORED_DETAIL;
            if self.detail.mapping == 1 {
                // Derive the detail normal tangent frame from UV1.
                flags[1] |= 1 << 16;
            }
        }
        if material.shading_model == ShadingModel3d::Unlit {
            flags[3] |= MATERIAL_UNLIT;
        }
        if self.slots[0].target.is_some() {
            flags[3] |= BASE_COLOR_PREMULTIPLIED;
        }
        if material.vertex_alpha_as_ao {
            flags[3] |= VERTEX_ALPHA_AS_AO;
        }
        if material.instance_custom_x_as_ao {
            flags[3] |= INSTANCE_CUSTOM_X_AS_AO;
        }
        if material.use_vertex_colors {
            flags[3] |= USE_VERTEX_COLORS;
        }
        if material.sharp_bilinear {
            flags[3] |= SHARP_BILINEAR;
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
            attenuation: material
                .attenuation_color
                .to_vec3()
                .extend(if material.bloom_contribution.is_finite() {
                    material.bloom_contribution.clamp(0.0, 1.0)
                } else {
                    1.0
                })
                .to_array(),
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
            detail: self.detail,
            layer_sources: ScalarSource::sources(&self.slots, layout),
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
    material.shading_model != ShadingModel3d::MToon
        && (material.height_scale > 0.0
            || (material.shading_model == ShadingModel3d::Pbr
                && (material.clearcoat_factor > 0.0
                    || material.sheen_color.to_vec3().max_element() > 0.0
                    || uses_stock_transmission(material)
                    || (material.subsurface_factor > 0.0 && material.subsurface_radius > 0.0)
                    || material.anisotropy_strength > 0.0)))
}

pub fn uses_stock_transmission(material: &Material3dDescriptor) -> bool {
    material.shading_model == ShadingModel3d::Pbr && material.transmission_factor > 0.0
}

/// Write the procedural microstructure and base projection controls into unused
/// affine row W components. Authored detail has its own parameters and flag.
pub fn pack_surface(mut surface: SurfaceData, fields: [u32; 6]) -> SurfaceData {
    const BASE_TRIPLANAR: u32 = 1 << 5;
    if fields[0] != 0 {
        surface.flags[3] |= PROCEDURAL_DETAIL;
    }
    if fields[4] != 0 {
        surface.flags[3] |= BASE_TRIPLANAR;
    }
    for (row, bits) in surface.uv_transform.iter_mut().flatten().zip(fields) {
        row[3] = f32::from_bits(bits);
    }
    surface
}

impl SurfaceData {
    /// Bloom contribution factor in `[0, 1]` packed in `attenuation.w`.
    #[must_use]
    pub const fn bloom_contribution(&self) -> f32 {
        self.attenuation[3]
    }

    /// Match fragment.wesl's perceptual roughness floor. The stock metallic-roughness
    /// texture multiplies the authored value by a normalized channel.
    pub fn transmission_lod_fraction(&self) -> f32 {
        // Bound the positive peaks of the band-limited height and masked roughness
        // before scaling by IOR, in the same order as fragment.wesl and transmit_scene.
        let mut roughness = self.surface[1].clamp(0.045, 1.0);
        if self.flags[3] & PROCEDURAL_DETAIL != 0 {
            roughness += self.uv_transform[1][0][3];
        }
        const DETAIL_ROUGHNESS: u32 = 1 << 2;
        if self.flags[3] & AUTHORED_DETAIL != 0 && self.detail.maps & DETAIL_ROUGHNESS != 0 {
            roughness += self.detail.strength * self.detail.roughness_strength;
        }
        roughness.min(1.0) * ((self.transmission[1] - 1.0) * 2.0).clamp(0.0, 1.0)
    }
}

#[cfg(test)]
#[path = "../tests/unit/surface_packing.rs"]
mod tests;
