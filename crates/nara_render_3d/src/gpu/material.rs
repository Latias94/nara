use nara_render_core::gpu::{GpuAllocation, GpuAllocationId, GpuByteBudget, GpuByteReservation};
use std::{
    collections::{HashMap, hash_map::Entry},
    sync::Arc,
};

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/material_tests.rs"]
mod tests;

use bytemuck::{Pod, Zeroable};
use nara_asset::{
    AssetResolutionState, AssetResolver, BlendMode, Handle, TextureRef,
    image::{
        AddressMode, FilterMode, ImageAsset, ImageColorSpace, ImageContentHash, ImageFormat,
        MipmapFilterMode, SamplerDescriptor,
    },
    model::{AlphaMode, Material3dDescriptor, ShadingModel3d, TextureUvSet, UvTransform2d},
};
use nara_ecs::World;
use nara_render_core::{
    RenderFramePacket, RenderImage2d, RenderPresentationStamp, RenderTarget,
    gpu::{RenderPassContext, WgpuRenderError, bind_group, binding, texture_binding},
};

use crate::MaterialLayoutTier;

use nara_render_core::gpu::dispatch_compute;

pub(super) const TEXTURE_SLOTS: usize = 10;
const MATERIAL_MAPS: usize = 15;
// Source slot and RGBA channel for each logical range in the scalar atlas.
const SCALAR_MAPS: [(usize, u32); 10] = [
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
const SCALAR_COUNT: usize = SCALAR_MAPS.len();
const SCALAR_ATLAS_BINDING: u32 = 10;
const SCALAR_ATLAS_BYTES: u64 = 192 * 1024 * 1024;

pub(super) fn stock_texture_binding(tier: MaterialLayoutTier, binding: u32) -> bool {
    binding < 2 * tier.material_texture_slots() as u32
        && (tier != MaterialLayoutTier::FullPbr || !matches!(binding, 11 | 12 | 13 | 18 | 19))
}

type ScalarImages = [Option<ImageContentHash>; SCALAR_COUNT];
type TargetEncoder = (RenderTarget, RenderPresentationStamp);

fn target_encoder(frame: &RenderFramePacket) -> TargetEncoder {
    (frame.target().logical_id(), frame.presentation_stamp())
}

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
struct ScalarPage {
    image: ImageContentHash,
    slot: usize,
    extent: [u32; 2],
    mip_count: u32,
    channels: u32,
    wide: bool,
    first_word: u64,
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

    fn packing(&self) -> u32 {
        (u32::from(self.wide) << 6) | (self.pixels_per_word() << 7) | (self.words_per_pixel() << 10)
    }

    fn mips(&self) -> impl Iterator<Item = [u32; 2]> + '_ {
        (0..self.mip_count).map(|level| mip_extent(self.extent, level))
    }

    fn row_words(&self, width: u32) -> u32 {
        width.div_ceil(self.pixels_per_word()) * self.words_per_pixel()
    }
}

struct ScalarLayout {
    groups: [Option<usize>; SCALAR_COUNT],
    pages: Vec<ScalarPage>,
    words: u64,
}

impl ScalarLayout {
    fn new(slots: &[SampledSlot; MATERIAL_MAPS]) -> Self {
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

    fn allocation(&self, limits: &wgpu::Limits) -> Result<(wgpu::Extent3d, u64), WgpuRenderError> {
        let limit = u64::from(limits.max_texture_dimension_2d);
        // Two layers also keep the resource an array on OpenGL.
        let layers = self.words.div_ceil(limit * limit).max(2);
        let page = self.words.div_ceil(layers);
        let width = page.isqrt().max(1);
        let height = page.div_ceil(width).max(1);
        let (width, height) = if height > limit {
            (limit, page.div_ceil(limit))
        } else {
            (width, height)
        };
        let words = width * height * layers;
        if words > u64::from(u32::MAX) || layers > u64::from(limits.max_texture_array_layers) {
            return Err(WgpuRenderError::Capacity("3D packed scalar textures"));
        }
        Ok((
            wgpu::Extent3d {
                width: width as u32,
                height: height as u32,
                depth_or_array_layers: layers as u32,
            },
            words * 4,
        ))
    }
}
const MATERIAL_UNLIT: u32 = 1 << 0;
const BASE_COLOR_PREMULTIPLIED: u32 = 1 << 1;
const USE_VERTEX_COLORS: u32 = 1 << 2;
const STRAIGHT_BLEND_OUTPUT: u32 = 1 << 3;
const MAX_MATERIAL_BINDINGS: usize = 1024;

/// Shared by every draw of the material. Texture slot order matches the WESL bind group.
#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(super) struct SurfaceData {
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
pub(super) struct MaterialImages {
    slots: [SampledSlot; MATERIAL_MAPS],
}

#[derive(Default)]
struct SampledSlot {
    resolution: Option<(Option<Handle<ImageAsset>>, AssetResolutionState)>,
    image: Option<ImageAsset>,
    target: Option<Handle<RenderImage2d>>,
    sampler: SamplerDescriptor,
    uv1: bool,
    transform: UvTransform2d,
}

impl MaterialImages {
    pub(super) fn targets(&self) -> impl Iterator<Item = Handle<RenderImage2d>> + Clone + '_ {
        self.slots.iter().filter_map(|slot| slot.target)
    }

    pub(super) fn capture(
        world: &World,
        material: &Material3dDescriptor,
        preserve_all_slots: bool,
    ) -> Self {
        let mut images = Self::default();
        images.refresh(world, material, preserve_all_slots);
        images
    }

    pub(super) fn refresh(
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

    pub(super) fn surface_data(&self, material: &Material3dDescriptor) -> SurfaceData {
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

pub(super) fn uses_stock_transmission(material: &Material3dDescriptor) -> bool {
    material.shading_model == ShadingModel3d::Pbr && material.transmission_factor > 0.0
}

pub(super) struct ImageBindings {
    views: HashMap<Option<ImageContentHash>, wgpu::TextureView>,
    materials: HashMap<MaterialKey, MaterialBinding>,
    storage: HashMap<blake3::Hash, (wgpu::Buffer, u64)>,
    packer: Option<ScalarPacker>,
    packed: HashMap<ScalarImages, PackedScalars>,
    pending: HashMap<ScalarImages, (TargetEncoder, PackedScalars)>,
    scalar_budget: GpuByteBudget,
}

/// GPU backing bytes for FullPbr scalar atlases. `reserved_bytes` includes in-flight replacements.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScalarAtlasStats {
    pub limit_bytes: u64,
    pub reserved_bytes: u64,
    pub resident_atlases: usize,
    pub pending_atlases: usize,
}

#[derive(PartialEq, Eq, Hash)]
struct MaterialKey {
    tier: MaterialLayoutTier,
    slots: [(Option<ImageContentHash>, SamplerDescriptor); TEXTURE_SLOTS],
    frame_views: [Option<wgpu::TextureView>; TEXTURE_SLOTS],
    packed_view: Option<wgpu::TextureView>,
}

struct MaterialBinding {
    group: wgpu::BindGroup,
    used: u64,
    residency: [Option<GpuAllocationId>; TEXTURE_SLOTS],
    packed: Option<GpuAllocationId>,
}

impl ImageBindings {
    pub(super) fn new() -> Self {
        Self {
            views: HashMap::new(),
            materials: HashMap::new(),
            storage: HashMap::new(),
            packer: None,
            packed: HashMap::new(),
            pending: HashMap::new(),
            scalar_budget: GpuByteBudget::new(SCALAR_ATLAS_BYTES),
        }
    }

    pub(super) fn begin_frame(&mut self, frame: u64) {
        self.views.clear();
        self.pending.clear();
        self.packed
            .retain(|_, entry| frame.saturating_sub(entry.used) <= 3);
        self.storage
            .retain(|_, (_, used)| frame.saturating_sub(*used) <= 3);
        self.materials.retain(|_, binding| {
            frame.saturating_sub(binding.used) <= 3
                && binding
                    .packed
                    .as_ref()
                    .is_none_or(|packed| packed.is_live())
                && binding
                    .residency
                    .as_ref()
                    .iter()
                    .flatten()
                    .all(|residency| residency.is_live())
        });
    }

    pub(super) fn abort_frame(&mut self) {
        self.pending.clear();
        self.prune_packed_groups();
    }

    pub(super) fn finish_target(&mut self, packet: &RenderFramePacket, submitted: bool) {
        let owner = target_encoder(packet);
        self.pending.retain(|&images, (target, entry)| {
            if *target != owner {
                return true;
            }
            if submitted {
                self.packed.entry(images).or_insert_with(|| entry.clone());
            }
            false
        });
        self.prune_packed_groups();
    }

    pub(super) fn scalar_stats(&self) -> ScalarAtlasStats {
        ScalarAtlasStats {
            limit_bytes: self.scalar_budget.limit(),
            reserved_bytes: self.scalar_budget.used(),
            resident_atlases: self.packed.len(),
            pending_atlases: self.pending.len(),
        }
    }

    fn reserve_scalar_bytes(
        &mut self,
        bytes: u64,
        frame: u64,
    ) -> Result<GpuByteReservation, WgpuRenderError> {
        if bytes <= self.scalar_budget.limit() {
            loop {
                if let Some(reservation) = self.scalar_budget.reserve(bytes) {
                    return Ok(reservation);
                }
                let victim = self
                    .packed
                    .iter()
                    .filter(|(_, entry)| entry.used < frame)
                    .min_by_key(|(images, entry)| {
                        (
                            entry.used,
                            images.map(|hash| hash.map(ImageContentHash::as_bytes)),
                        )
                    })
                    .map(|(&key, _)| key);
                let Some(victim) = victim else { break };
                self.packed.remove(&victim);
                self.prune_packed_groups();
            }
        }
        Err(WgpuRenderError::ByteBudget {
            resource: "FullPbr scalar atlases",
            requested: bytes,
            used: self.scalar_budget.used(),
            limit: self.scalar_budget.limit(),
        })
    }

    fn prune_packed_groups(&mut self) {
        self.materials
            .retain(|_, material| material.packed.as_ref().is_none_or(|entry| entry.is_live()));
    }

    pub(super) fn view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        image: Option<&ImageAsset>,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        let hash = image.map(ImageAsset::content_hash);
        Ok(Self::cache_view(&mut self.views, context, hash, image)?.clone())
    }

    fn cache_view<'a>(
        views: &'a mut HashMap<Option<ImageContentHash>, wgpu::TextureView>,
        context: &mut RenderPassContext<'_>,
        hash: Option<ImageContentHash>,
        image: Option<&ImageAsset>,
    ) -> Result<&'a wgpu::TextureView, WgpuRenderError> {
        Ok(match views.entry(hash) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(match image {
                Some(image) => context.sampled_image(image)?,
                None => context.white_image()?,
            }),
        })
    }

    pub(super) fn material(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (tier, layout): (MaterialLayoutTier, &wgpu::BindGroupLayout),
        images: &MaterialImages,
        frame: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        let slot_count = tier.material_texture_slots();
        let mut frame_views = std::array::from_fn(|_| None);
        let mut residency = std::array::from_fn(|_| None);
        for (index, slot) in images.slots[..slot_count].iter().enumerate() {
            if let Some(target) = slot.target {
                let (output, view) = context
                    .frame_image_output(target)
                    .and_then(|output| output.native_view().map(|view| (output, view)))
                    .ok_or(WgpuRenderError::InvalidTarget(
                        "3D material image was not produced in the frame",
                    ))?;
                frame_views[index] = Some(view.clone());
                residency[index] = Some(output.allocation_id());
            }
        }
        let slots = std::array::from_fn(|index| {
            if index >= slot_count {
                return (None, SamplerDescriptor::default());
            }
            let slot = &images.slots[index];
            (
                slot.image.as_ref().map(ImageAsset::content_hash),
                slot.sampler,
            )
        });
        let packed = if tier == MaterialLayoutTier::FullPbr {
            let hashes = SCALAR_MAPS.map(|(slot, _)| {
                images.slots[slot]
                    .image
                    .as_ref()
                    .map(ImageAsset::content_hash)
            });
            let owner = target_encoder(context.frame);
            let entry = if self.packed.contains_key(&hashes) {
                self.packed.get_mut(&hashes).expect("resident scalar atlas")
            } else {
                if !self.pending.contains_key(&hashes) {
                    let layout = ScalarLayout::new(&images.slots);
                    let (size, bytes) = layout.allocation(&context.device.limits())?;
                    let reservation = self.reserve_scalar_bytes(bytes, frame)?;
                    for page in &layout.pages {
                        Self::cache_view(
                            &mut self.views,
                            context,
                            Some(page.image),
                            images.slots[page.slot].image.as_ref(),
                        )?;
                    }
                    let atlas = self
                        .packer
                        .get_or_insert_with(|| ScalarPacker::new(context.device))
                        .pack(context, &self.views, layout, size, reservation)?;
                    self.pending.insert(hashes, (owner, atlas));
                }
                &mut self
                    .pending
                    .get_mut(&hashes)
                    .expect("staged scalar atlas")
                    .1
            };
            entry.used = frame;
            Some(entry)
        } else {
            None
        };
        let key = MaterialKey {
            tier,
            slots,
            frame_views,
            packed_view: packed.as_ref().map(|entry| entry.view.clone()),
        };
        let cached = self.materials.get_mut(&key);
        if let Some(binding) = &cached
            && binding.used == frame
        {
            return Ok(binding.group.clone());
        }
        if let Some(entry) = &packed {
            context.retain_for_submission(entry.reservation.clone());
        }
        // Touch the shared images used directly by the draw, including on a bind group hit.
        for (index, slot) in images.slots[..slot_count].iter().enumerate() {
            if key.frame_views[index].is_none()
                && (tier != MaterialLayoutTier::FullPbr || !matches!(index, 5 | 6 | 9))
            {
                Self::cache_view(
                    &mut self.views,
                    context,
                    key.slots[index].0,
                    slot.image.as_ref(),
                )?;
            }
        }
        if let Some(binding) = cached {
            binding.used = frame;
            return Ok(binding.group.clone());
        }
        let samplers: [Option<wgpu::Sampler>; TEXTURE_SLOTS] = std::array::from_fn(|index| {
            stock_texture_binding(tier, index as u32 * 2 + 1)
                .then(|| context.image_sampler(key.slots[index].1))
        });
        let entries: Vec<_> = (0..slot_count * 2)
            .filter(|&index| stock_texture_binding(tier, index as u32))
            .map(|index| {
                let slot = index / 2;
                let resource = if index.is_multiple_of(2) {
                    let view = match (slot, &key.frame_views[slot], &packed) {
                        (_, Some(view), _) => view,
                        (slot, _, Some(packed)) if slot as u32 * 2 == SCALAR_ATLAS_BINDING => {
                            &packed.view
                        }
                        _ => &self.views[&key.slots[slot].0],
                    };
                    wgpu::BindingResource::TextureView(view)
                } else {
                    wgpu::BindingResource::Sampler(
                        samplers[slot].as_ref().expect("active slot sampler"),
                    )
                };
                wgpu::BindGroupEntry {
                    binding: index as u32,
                    resource,
                }
            })
            .collect();
        let group = bind_group(
            context.device,
            "nara_3d_material_textures",
            layout,
            &entries,
        );
        // A pathological stream of different materials cannot grow device residency indefinitely.
        if self.materials.len() < MAX_MATERIAL_BINDINGS {
            self.materials.insert(
                key,
                MaterialBinding {
                    group: group.clone(),
                    used: frame,
                    residency,
                    packed: packed.map(|packed| packed.residency.id()),
                },
            );
        }
        Ok(group)
    }

    pub(super) fn custom_storage(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (bytes, digest): (&[u8], blake3::Hash),
        frame: u64,
    ) -> Result<wgpu::Buffer, WgpuRenderError> {
        if let Some((buffer, used)) = self.storage.get_mut(&digest) {
            *used = frame;
            return Ok(buffer.clone());
        }
        let size = bytes.len() as u64;
        let limits = context.device.limits();
        let limit = limits
            .max_storage_buffer_binding_size
            .min(limits.max_buffer_size);
        if size > limit {
            return Err(crate::MaterialBindingError::BufferLimit {
                binding: 1,
                size,
                limit,
            }
            .into());
        }
        let buffer = context.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nara_3d_material_storage"),
            size,
            usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        context.write_buffer(&buffer, 0, bytes);
        if self.storage.len() < MAX_MATERIAL_BINDINGS {
            self.storage.insert(digest, (buffer.clone(), frame));
        }
        Ok(buffer)
    }
}

#[derive(Clone)]
struct PackedScalars {
    view: wgpu::TextureView,
    residency: Arc<GpuAllocation>,
    used: u64,
    reservation: GpuByteReservation,
}

struct ScalarPacker {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
}

impl ScalarPacker {
    const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R32Uint;

    fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_pbr_pack_layer"),
            source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::PBR_PACK_LAYER.into()),
        });
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nara_pbr_pack_layer"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::StorageTexture {
                        access: wgpu::StorageTextureAccess::WriteOnly,
                        format: Self::FORMAT,
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::COMPUTE,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: wgpu::BufferSize::new(32),
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nara_pbr_pack_layer"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = nara_render_core::gpu::create_compute_pipeline(
            device,
            &wgpu::ComputePipelineDescriptor {
                label: Some("nara_pbr_pack_layer"),
                layout: Some(&pipeline_layout),
                module: &shader,
                entry_point: Some("pack"),
                compilation_options: Default::default(),
                cache: None,
            },
        );
        Self { pipeline, layout }
    }

    fn pack(
        &self,
        context: &mut RenderPassContext<'_>,
        views: &HashMap<Option<ImageContentHash>, wgpu::TextureView>,
        layout: ScalarLayout,
        size: wgpu::Extent3d,
        reservation: GpuByteReservation,
    ) -> Result<PackedScalars, WgpuRenderError> {
        const PARAM_BYTES: u64 = 32;
        let alignment =
            u64::from(context.device.limits().min_uniform_buffer_offset_alignment).max(1);
        let stride = PARAM_BYTES.div_ceil(alignment) * alignment;
        let mut dispatches = Vec::new();
        let mut bytes = Vec::new();
        for page in &layout.pages {
            let mut offset = page.first_word as u32;
            let channels = (0..4)
                .filter(|&channel| page.channels & (1 << channel) != 0)
                .enumerate()
                .map(|(lane, channel)| channel << (2 * lane))
                .sum::<u32>();
            for (mip, [width, height]) in page.mips().enumerate() {
                let row_words = page.row_words(width);
                let parameters = [
                    offset,
                    mip as u32,
                    width,
                    height,
                    row_words,
                    channels,
                    page.packing(),
                    0,
                ];
                bytes.extend_from_slice(bytemuck::bytes_of(&parameters));
                bytes.resize(bytes.len() + (stride - PARAM_BYTES) as usize, 0);
                dispatches.push((&views[&Some(page.image)], [row_words, height]));
                offset += row_words * height;
            }
        }
        let parameters = (!bytes.is_empty())
            .then(|| {
                context.upload_buffer("nara_pbr_pack_layer", wgpu::BufferUsages::UNIFORM, &bytes)
            })
            .transpose()?;
        let texture = context.create_texture(&wgpu::TextureDescriptor {
            label: Some("nara_pbr_scalar_layers"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: Self::FORMAT,
            usage: wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        });
        if let Some(parameters) = &parameters {
            for (index, (image, extent)) in dispatches.into_iter().enumerate() {
                let bindings = bind_group(
                    context.device,
                    "nara_pbr_pack_layer",
                    &self.layout,
                    &[
                        texture_binding(0, image),
                        texture_binding(1, &view),
                        binding(
                            2,
                            wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                buffer: parameters,
                                offset: index as u64 * stride,
                                size: wgpu::BufferSize::new(PARAM_BYTES),
                            }),
                        ),
                    ],
                );
                dispatch_compute(
                    context.encoder,
                    Some("nara_pbr_pack_layer"),
                    &self.pipeline,
                    &bindings,
                    crate::shader::builtin::dispatch::dispatch_workgroups_2d(
                        extent,
                        crate::shader::builtin::PBR_PACK_LAYER_PACK_WORKGROUP_SIZE,
                    ),
                );
            }
        }
        Ok(PackedScalars {
            view,
            used: 0,
            residency: Arc::new(GpuAllocation::default()),
            reservation,
        })
    }
}

impl SurfaceData {
    /// Match fragment.wesl's perceptual roughness floor. The stock metallic-roughness
    /// texture multiplies the authored value by a normalized channel.
    pub(super) fn transmission_lod_fraction(&self) -> f32 {
        self.surface[1].clamp(0.045, 1.) * ((self.transmission[1] - 1.) * 2.).clamp(0., 1.)
    }
}
