use nara_render_core::gpu::{GpuAllocation, GpuAllocationId, PhysicalImageRevision};
use std::{
    collections::{HashMap, hash_map::Entry},
    sync::{
        Arc, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
};

#[cfg(all(test, not(target_family = "wasm")))]
#[path = "../../tests/unit/gpu/passes/material.rs"]
mod tests;

use nara_asset::image::{
    ImageAsset, ImageColorSpace, ImageContentHash, ImageExtent, ImageFormat, SamplerDescriptor,
};
use nara_pbr_shader::{
    MTOON_BINDING_OUTLINE_WIDTH_IMAGE, MTOON_BINDING_OUTLINE_WIDTH_SAMPLER,
    MTOON_BINDING_PARAMS_UNIFORM, MTOON_PARAMS_SIZE, MToonParams,
};
use nara_render_core::{
    RenderFramePacket, RenderPresentationStamp, RenderTarget,
    gpu::{
        RenderPassContext, WgpuRenderError, bind_group, binding, sampler_layout_entry,
        texture_binding, texture_layout_entry,
    },
};
pub(super) use nara_render_data_3d::surface_packing::{MaterialImages, SurfaceData};
use nara_render_data_3d::surface_packing::{SCALAR_COUNT, SCALAR_MAPS, ScalarLayout};

use super::instances::MToonMaterial;
use crate::material::{MaterialBindingError, MaterialLayoutTier};

use nara_render_core::gpu::dispatch_compute;

pub(super) const TEXTURE_SLOTS: usize = 10;
const MAX_MATERIAL_BINDINGS: usize = 1024;
const SCALAR_ATLAS_BINDING: u32 = 10;
const SCALAR_ATLAS_BYTES: u64 =
    nara_render_core::gpu::RenderMemoryBudget::DEFAULT_DESKTOP_SCALAR_ATLAS_BUDGET_BYTES;

/// Dynamic GPU byte budget whose limit can shrink or grow at runtime while preserving the
/// exact balance of all outstanding and in-flight [`DynamicByteReservation`] tokens.
struct DynamicByteBudget {
    limit: u64,
    used: Arc<AtomicU64>,
}

impl DynamicByteBudget {
    fn new(limit: u64) -> Self {
        Self {
            limit,
            used: Arc::default(),
        }
    }

    const fn limit(&self) -> u64 {
        self.limit
    }

    fn set_limit(&mut self, limit: u64) {
        self.limit = limit;
    }

    fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    fn reserve(&self, bytes: u64) -> Option<DynamicByteReservation> {
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|&next| next <= self.limit)
            })
            .ok()?;
        Some(DynamicByteReservation(Arc::new(DynamicReservedBytes {
            bytes,
            used: Arc::clone(&self.used),
        })))
    }
}

#[derive(Clone)]
struct DynamicByteReservation(
    #[expect(dead_code, reason = "RAII guard holding reservation alive until drop")]
    Arc<DynamicReservedBytes>,
);

struct DynamicReservedBytes {
    bytes: u64,
    used: Arc<AtomicU64>,
}

impl Drop for DynamicReservedBytes {
    fn drop(&mut self) {
        self.used.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FallbackTexture {
    White,
    Black,
    FlatNormal,
}

fn mtoon_fallback(slot: usize) -> FallbackTexture {
    match slot {
        // normal_image -> identity (0, 0, 1) tangent normal
        2 => FallbackTexture::FlatNormal,
        // matcap_image & shading_shift_image -> neutral zero when unresolved
        4 | 6 => FallbackTexture::Black,
        // base, shade_color, emissive, rim, uv_anim_mask, outline_width -> multiplicative 1.0
        _ => FallbackTexture::White,
    }
}

fn static_fallback_asset(kind: FallbackTexture) -> &'static ImageAsset {
    static BLACK: OnceLock<ImageAsset> = OnceLock::new();
    static FLAT_NORMAL: OnceLock<ImageAsset> = OnceLock::new();
    match kind {
        FallbackTexture::White => unreachable!("white fallback uses context.white_image()"),
        FallbackTexture::Black => BLACK.get_or_init(|| {
            ImageAsset::new(
                ImageExtent::new(1, 1),
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                vec![0, 0, 0, 255],
            )
            .expect("1x1 black fallback image")
        }),
        FallbackTexture::FlatNormal => FLAT_NORMAL.get_or_init(|| {
            ImageAsset::new(
                ImageExtent::new(1, 1),
                ImageFormat::Rgba8,
                ImageColorSpace::Linear,
                vec![128, 128, 255, 255],
            )
            .expect("1x1 flat normal fallback image")
        }),
    }
}

fn stock_texture_binding(tier: MaterialLayoutTier, binding: u32) -> bool {
    binding < 2 * tier.material_texture_slots() as u32
        && (tier != MaterialLayoutTier::FullPbr || !matches!(binding, 11 | 12 | 13 | 18 | 19))
}

/// Bind group layout entries for the stock material textures and samplers.
pub(super) fn stock_material_entries(tier: MaterialLayoutTier) -> Vec<wgpu::BindGroupLayoutEntry> {
    if tier == MaterialLayoutTier::MToon {
        let mut entries = Vec::with_capacity(19);
        for binding in 0..MTOON_BINDING_OUTLINE_WIDTH_IMAGE {
            entries.push(if binding.is_multiple_of(2) {
                texture_layout_entry(binding)
            } else {
                sampler_layout_entry(binding)
            });
        }
        // Vertex-only bindings 16..=17 for inverted-hull outline extrusion (0 fragment slots).
        entries.push(wgpu::BindGroupLayoutEntry {
            visibility: wgpu::ShaderStages::VERTEX,
            ..texture_layout_entry(MTOON_BINDING_OUTLINE_WIDTH_IMAGE)
        });
        entries.push(wgpu::BindGroupLayoutEntry {
            visibility: wgpu::ShaderStages::VERTEX,
            ..sampler_layout_entry(MTOON_BINDING_OUTLINE_WIDTH_SAMPLER)
        });
        entries.push(super::pipeline::buffer_entry::<MToonParams>(
            MTOON_BINDING_PARAMS_UNIFORM,
            wgpu::ShaderStages::VERTEX_FRAGMENT,
            wgpu::BufferBindingType::Uniform,
        ));
        return entries;
    }
    (0..(TEXTURE_SLOTS * 2) as u32)
        .filter(|&binding| stock_texture_binding(tier, binding))
        .map(|binding| match binding {
            SCALAR_ATLAS_BINDING if tier == MaterialLayoutTier::FullPbr => {
                wgpu::BindGroupLayoutEntry {
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Uint,
                        view_dimension: wgpu::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    ..texture_layout_entry(binding)
                }
            }
            _ if binding.is_multiple_of(2) => texture_layout_entry(binding),
            _ => sampler_layout_entry(binding),
        })
        .collect()
}

type ScalarImages = [Option<ImageContentHash>; SCALAR_COUNT];
type TargetEncoder = (RenderTarget, RenderPresentationStamp);

fn target_encoder(frame: &RenderFramePacket) -> TargetEncoder {
    (frame.target().logical_id(), frame.presentation_stamp())
}

fn scalar_allocation(
    layout: &ScalarLayout,
    limits: &wgpu::Limits,
    backend: wgpu::Backend,
) -> Result<(wgpu::Extent3d, u64), WgpuRenderError> {
    let ([width, height, depth_or_array_layers], bytes) = layout
        .atlas_size(
            limits.max_texture_dimension_2d,
            limits.max_texture_array_layers,
        )
        .ok_or(WgpuRenderError::Capacity("3D packed scalar textures"))?;
    let physical = nara_render_core::gpu::gl_safe_d2_array_layers(
        backend,
        width,
        height,
        depth_or_array_layers,
    );
    let bytes = bytes / u64::from(depth_or_array_layers) * u64::from(physical);
    if physical > limits.max_texture_array_layers || bytes / 4 > u64::from(u32::MAX) {
        return Err(WgpuRenderError::Capacity("3D packed scalar textures"));
    }
    Ok((
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: physical,
        },
        bytes,
    ))
}

struct MToonUniformEntry {
    buffer: wgpu::Buffer,
    hash: blake3::Hash,
    used: u64,
}

type CachedImageView = (
    wgpu::TextureView,
    Option<GpuAllocationId>,
    PhysicalImageRevision,
);

pub(super) struct ImageBindings {
    views: HashMap<Option<ImageContentHash>, CachedImageView>,
    materials: HashMap<MaterialKey, MaterialBinding>,
    // Solid-color draws share the same fallback textures and sampler layout.
    solid: Option<(MaterialLayoutTier, wgpu::BindGroup)>,
    storage: HashMap<blake3::Hash, (wgpu::Buffer, u64)>,
    mtoon_uniforms: HashMap<usize, MToonUniformEntry>,
    mtoon_overflow: Vec<wgpu::Buffer>,
    mtoon_overflow_used: usize,
    packer: Option<ScalarPacker>,
    packed: HashMap<ScalarImages, PackedScalars>,
    pending: HashMap<ScalarImages, (TargetEncoder, PackedScalars)>,
    scalar_budget: DynamicByteBudget,
    #[cfg(test)]
    pub(super) mtoon_buffers_created: usize,
    #[cfg(test)]
    pub(super) mtoon_bind_groups_created: usize,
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
    image_revisions: [(Option<GpuAllocationId>, PhysicalImageRevision); TEXTURE_SLOTS],
    frame_views: [Option<wgpu::TextureView>; TEXTURE_SLOTS],
    packed_view: Option<wgpu::TextureView>,
    mtoon_slot: Option<usize>,
}

struct MaterialBinding {
    group: wgpu::BindGroup,
    used: u64,
    residency: [Option<GpuAllocationId>; TEXTURE_SLOTS],
    packed: Option<GpuAllocationId>,
}

impl Default for ImageBindings {
    fn default() -> Self {
        Self::new()
    }
}

impl ImageBindings {
    pub(super) fn new() -> Self {
        Self {
            views: HashMap::new(),
            materials: HashMap::new(),
            solid: None,
            storage: HashMap::new(),
            mtoon_uniforms: HashMap::new(),
            mtoon_overflow: Vec::new(),
            mtoon_overflow_used: 0,
            packer: None,
            packed: HashMap::new(),
            pending: HashMap::new(),
            scalar_budget: DynamicByteBudget::new(SCALAR_ATLAS_BYTES),
            #[cfg(test)]
            mtoon_buffers_created: 0,
            #[cfg(test)]
            mtoon_bind_groups_created: 0,
        }
    }

    /// Updates the scalar atlas byte ceiling while preserving existing live and in-flight
    /// reservation balances, evicting oldest resident atlases when shrinking below usage.
    pub(super) fn set_scalar_budget_bytes(&mut self, bytes: u64) {
        self.scalar_budget.set_limit(bytes);
        while self.scalar_budget.used() > self.scalar_budget.limit() {
            let victim = self
                .packed
                .iter()
                .min_by_key(|(images, entry)| {
                    (
                        entry.used,
                        images.map(|hash| hash.map(ImageContentHash::as_bytes)),
                    )
                })
                .map(|(&key, _)| key);
            let Some(victim) = victim else {
                break;
            };
            self.packed.remove(&victim);
            self.prune_packed_groups();
        }
    }

    pub(super) fn prewarm_scalar_packer(
        &mut self,
        device: &wgpu::Device,
        cache: Option<&wgpu::PipelineCache>,
    ) -> bool {
        let hit = self.packer.is_some();
        self.packer
            .get_or_insert_with(|| ScalarPacker::new(device, cache));
        hit
    }

    pub(super) fn begin_frame(&mut self, frame: u64) {
        self.solid = None;
        self.views.clear();
        self.pending.clear();
        if self.mtoon_overflow_used == 0 && !self.mtoon_overflow.is_empty() {
            self.mtoon_overflow.clear();
        }
        self.mtoon_overflow_used = 0;
        self.packed
            .retain(|_, entry| frame.saturating_sub(entry.used) <= 3);
        self.storage
            .retain(|_, (_, used)| frame.saturating_sub(*used) <= 3);
        self.mtoon_uniforms
            .retain(|_, entry| frame.saturating_sub(entry.used) <= 3);
        let mtoon_uniforms = &self.mtoon_uniforms;
        self.materials.retain(|key, binding| {
            frame.saturating_sub(binding.used) <= 3
                && key
                    .mtoon_slot
                    .is_none_or(|slot| mtoon_uniforms.contains_key(&slot))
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
        self.solid = None;
        self.pending.clear();
        self.prune_packed_groups();
    }

    pub(super) fn finish_target(&mut self, packet: &RenderFramePacket, submitted: bool) {
        self.solid = None;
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
    ) -> Result<DynamicByteReservation, WgpuRenderError> {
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

    pub(super) fn sky_view(
        &mut self,
        context: &mut RenderPassContext<'_>,
        image: Option<&ImageAsset>,
    ) -> Result<(wgpu::TextureView, Option<GpuAllocationId>), WgpuRenderError> {
        let hash = image.map(ImageAsset::content_hash);
        let (view, id, _) = Self::cache_view(&mut self.views, context, hash, image)?;
        Ok((view.clone(), *id))
    }

    pub(super) fn view_with_residency(
        &mut self,
        context: &mut RenderPassContext<'_>,
        image: &ImageAsset,
    ) -> Result<(wgpu::TextureView, GpuAllocationId, PhysicalImageRevision), WgpuRenderError> {
        let hash = Some(image.content_hash());
        let (view, id, rev) = Self::cache_view(&mut self.views, context, hash, Some(image))?;
        Ok((
            view.clone(),
            id.expect("sampled image always produces a residency allocation ID"),
            *rev,
        ))
    }

    fn cache_view<'a>(
        views: &'a mut HashMap<Option<ImageContentHash>, CachedImageView>,
        context: &mut RenderPassContext<'_>,
        hash: Option<ImageContentHash>,
        image: Option<&ImageAsset>,
    ) -> Result<&'a CachedImageView, WgpuRenderError> {
        Ok(match views.entry(hash) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => entry.insert(match image {
                Some(image) => {
                    let (view, id, rev) = context.sampled_image_with_residency(image)?;
                    (view, Some(id), rev)
                }
                None => (context.white_image()?, None, PhysicalImageRevision::ZERO),
            }),
        })
    }

    fn cache_full_res_view(
        context: &mut RenderPassContext<'_>,
        image: Option<&ImageAsset>,
    ) -> Result<wgpu::TextureView, WgpuRenderError> {
        match image {
            Some(image) => context.sampled_image_full_res(image),
            None => context.white_image(),
        }
    }

    fn mtoon_uniform(
        &mut self,
        context: &mut RenderPassContext<'_>,
        slot: usize,
        params: &MToonParams,
        digest: blake3::Hash,
        frame: u64,
    ) -> (wgpu::Buffer, bool) {
        if let Some(entry) = self.mtoon_uniforms.get_mut(&slot) {
            entry.used = frame;
            if entry.hash != digest {
                context.write_buffer(&entry.buffer, 0, &params.to_bytes());
                entry.hash = digest;
            }
            return (entry.buffer.clone(), true);
        }
        // Evict one stale slot before allocating or falling back to per-frame overflow reuse.
        if self.mtoon_uniforms.len() >= MAX_MATERIAL_BINDINGS
            && let Some(victim) = self
                .mtoon_uniforms
                .iter()
                .filter(|(_, entry)| entry.used < frame)
                .min_by_key(|&(key, entry)| (entry.used, *key))
                .map(|(&key, _)| key)
        {
            self.mtoon_uniforms.remove(&victim);
            self.materials
                .retain(|key, _| key.mtoon_slot != Some(victim));
        }
        let bytes = params.to_bytes();
        if self.mtoon_uniforms.len() < MAX_MATERIAL_BINDINGS {
            let buffer = context.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_3d_mtoon_params"),
                size: MTOON_PARAMS_SIZE as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            #[cfg(test)]
            {
                self.mtoon_buffers_created += 1;
            }
            context.write_buffer(&buffer, 0, &bytes);
            self.mtoon_uniforms.insert(
                slot,
                MToonUniformEntry {
                    buffer: buffer.clone(),
                    hash: digest,
                    used: frame,
                },
            );
            return (buffer, true);
        }
        // Reuse persistent per-frame overflow buffers when > MAX_MATERIAL_BINDINGS MToon
        // materials are simultaneously active in a single frame.
        let cursor = self.mtoon_overflow_used;
        self.mtoon_overflow_used += 1;
        let buffer = if let Some(existing) = self.mtoon_overflow.get(cursor) {
            existing.clone()
        } else {
            let buffer = context.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nara_3d_mtoon_params_overflow"),
                size: MTOON_PARAMS_SIZE as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            #[cfg(test)]
            {
                self.mtoon_buffers_created += 1;
            }
            self.mtoon_overflow.push(buffer.clone());
            buffer
        };
        context.write_buffer(&buffer, 0, &bytes);
        (buffer, false)
    }

    pub(super) fn material(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (tier, layout): (MaterialLayoutTier, &wgpu::BindGroupLayout),
        material_slot: usize,
        images: &MaterialImages,
        mtoon: Option<&MToonMaterial>,
        frame: u64,
    ) -> Result<wgpu::BindGroup, WgpuRenderError> {
        // Full PBR packs additional scalar maps beyond the directly bound slots;
        // MToon embeds per-material uniform parameters at Group 2 binding 18.
        if tier != MaterialLayoutTier::MToon
            && images.slots.iter().all(|slot| {
                slot.image.is_none()
                    && slot.target.is_none()
                    && slot.sampler == SamplerDescriptor::default()
            })
        {
            if let Some((cached_tier, group)) = &self.solid
                && *cached_tier == tier
            {
                return Ok(group.clone());
            }
            let group = self.resolve_material(
                context,
                (tier, layout),
                material_slot,
                images,
                mtoon,
                frame,
            )?;
            self.solid = Some((tier, group.clone()));
            return Ok(group);
        }
        self.resolve_material(context, (tier, layout), material_slot, images, mtoon, frame)
    }

    fn resolve_material(
        &mut self,
        context: &mut RenderPassContext<'_>,
        (tier, layout): (MaterialLayoutTier, &wgpu::BindGroupLayout),
        material_slot: usize,
        images: &MaterialImages,
        mtoon: Option<&MToonMaterial>,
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
        let slot_image = |index: usize| -> Option<&ImageAsset> {
            let slot = &images.slots[index];
            if let Some(image) = slot.image.as_ref() {
                return Some(image);
            }
            if tier == MaterialLayoutTier::MToon {
                let fallback = mtoon_fallback(index);
                if fallback != FallbackTexture::White {
                    return Some(static_fallback_asset(fallback));
                }
            }
            None
        };
        let slots = std::array::from_fn(|index| {
            if index >= slot_count {
                return (None, SamplerDescriptor::default());
            }
            let slot = &images.slots[index];
            (
                slot_image(index).map(ImageAsset::content_hash),
                slot.sampler,
            )
        });
        let mtoon_entry = (tier == MaterialLayoutTier::MToon).then(|| {
            if let Some(mtoon) = mtoon {
                (mtoon.params, mtoon.params_hash)
            } else {
                let params = MToonParams::default();
                let hash = blake3::hash(&params.to_bytes());
                (params, hash)
            }
        });
        let packed = if tier == MaterialLayoutTier::FullPbr {
            if !context
                .gpu_context()
                .capabilities()
                .supports_compute_storage_textures()
            {
                return Err(WgpuRenderError::InvalidTarget(
                    "FullPbr requires scalar atlas compute",
                ));
            }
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
                    let (size, bytes) = scalar_allocation(
                        &layout,
                        &context.device.limits(),
                        context.adapter.get_info().backend,
                    )?;
                    let mut full_res_views: HashMap<ImageContentHash, wgpu::TextureView> =
                        HashMap::with_capacity(layout.pages.len());
                    for page in &layout.pages {
                        let view = Self::cache_full_res_view(
                            context,
                            images.slots[page.slot].image.as_ref(),
                        )?;
                        full_res_views.insert(page.image, view);
                    }
                    let reservation = self.reserve_scalar_bytes(bytes, frame)?;
                    let atlas = self
                        .packer
                        .get_or_insert_with(|| {
                            ScalarPacker::new(context.device, context.pipeline_cache())
                        })
                        .pack(context, &full_res_views, layout, size, reservation)?;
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
        let packed_info = packed.as_ref().map(|entry| {
            (
                entry.view.clone(),
                entry.residency.id(),
                entry.reservation.clone(),
            )
        });
        // Resolve physical sampled-image views and revisions BEFORE cache lookup so any
        // committed mip promotion or demotion invalidates stale material bind groups immediately.
        let mut image_revisions = [(None, PhysicalImageRevision::ZERO); TEXTURE_SLOTS];
        for index in 0..slot_count {
            if frame_views[index].is_none()
                && (tier != MaterialLayoutTier::FullPbr || !matches!(index, 5 | 6 | 9))
            {
                let &(_, alloc_id, rev) =
                    Self::cache_view(&mut self.views, context, slots[index].0, slot_image(index))?;
                image_revisions[index] = (alloc_id, rev);
                residency[index] = alloc_id;
            }
        }
        let key = MaterialKey {
            tier,
            slots,
            image_revisions,
            frame_views,
            packed_view: packed_info.as_ref().map(|(view, _, _)| view.clone()),
            mtoon_slot: (tier == MaterialLayoutTier::MToon).then_some(material_slot),
        };
        if let Some(binding) = self.materials.get(&key)
            && binding.used == frame
        {
            return Ok(binding.group.clone());
        }
        if let Some((_, _, reservation)) = &packed_info {
            context.retain_for_submission(reservation.clone());
        }
        let mtoon_buffer = mtoon_entry
            .map(|(params, hash)| self.mtoon_uniform(context, material_slot, &params, hash, frame));
        let cacheable_mtoon = mtoon_buffer.as_ref().is_none_or(|&(_, resident)| resident);
        if cacheable_mtoon && let Some(binding) = self.materials.get_mut(&key) {
            binding.used = frame;
            return Ok(binding.group.clone());
        }
        let samplers: [Option<wgpu::Sampler>; TEXTURE_SLOTS] = std::array::from_fn(|index| {
            stock_texture_binding(tier, index as u32 * 2 + 1)
                .then(|| context.image_sampler(key.slots[index].1))
        });
        let mut entries: Vec<_> = (0..slot_count * 2)
            .filter(|&index| stock_texture_binding(tier, index as u32))
            .map(|index| {
                let slot = index / 2;
                let resource = if index.is_multiple_of(2) {
                    let view = match (slot, &key.frame_views[slot], &packed_info) {
                        (_, Some(view), _) => view,
                        (slot, _, Some((packed_view, _, _)))
                            if slot as u32 * 2 == SCALAR_ATLAS_BINDING =>
                        {
                            packed_view
                        }
                        _ => &self.views[&key.slots[slot].0].0,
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
        if let Some((buffer, _)) = mtoon_buffer.as_ref() {
            entries.push(wgpu::BindGroupEntry {
                binding: MTOON_BINDING_PARAMS_UNIFORM,
                resource: buffer.as_entire_binding(),
            });
        }
        let group = bind_group(
            context.device,
            "nara_3d_material_textures",
            layout,
            &entries,
        );
        #[cfg(test)]
        if tier == MaterialLayoutTier::MToon {
            self.mtoon_bind_groups_created += 1;
        }
        // A pathological stream of different materials cannot grow device residency indefinitely.
        if cacheable_mtoon && self.materials.len() < MAX_MATERIAL_BINDINGS {
            self.materials.insert(
                key,
                MaterialBinding {
                    group: group.clone(),
                    used: frame,
                    residency,
                    packed: packed_info.map(|(_, id, _)| id),
                },
            );
        }
        Ok(group)
    }

    pub(super) fn touch_custom_storage(&mut self, digest: blake3::Hash, frame: u64) {
        if let Some((_, used)) = self.storage.get_mut(&digest) {
            *used = frame;
        }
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
            return Err(MaterialBindingError::BufferLimit {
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
    reservation: DynamicByteReservation,
}

struct ScalarPacker {
    pipeline: wgpu::ComputePipeline,
    layout: wgpu::BindGroupLayout,
}

impl ScalarPacker {
    const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R32Uint;

    fn new(device: &wgpu::Device, cache: Option<&wgpu::PipelineCache>) -> Self {
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nara_pbr_pack_layer"),
            source: wgpu::ShaderSource::Wgsl(crate::shader::builtin::PBR_PACK_LAYER().into()),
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
                cache,
            },
        );
        Self { pipeline, layout }
    }

    fn pack(
        &self,
        context: &mut RenderPassContext<'_>,
        views: &HashMap<ImageContentHash, wgpu::TextureView>,
        layout: ScalarLayout,
        size: wgpu::Extent3d,
        reservation: DynamicByteReservation,
    ) -> Result<PackedScalars, WgpuRenderError> {
        const PARAM_BYTES: u64 = 32;
        let alignment =
            u64::from(context.device.limits().min_uniform_buffer_offset_alignment).max(1);
        let stride = PARAM_BYTES.div_ceil(alignment) * alignment;
        let mut dispatches = Vec::new();
        let mut bytes = Vec::new();
        for page in &layout.pages {
            page.visit_mips(|parameters| {
                let [_, _, _, height, row_words, ..] = parameters;
                bytes.extend_from_slice(bytemuck::bytes_of(&parameters));
                bytes.resize(bytes.len() + (stride - PARAM_BYTES) as usize, 0);
                dispatches.push((&views[&page.image], [row_words, height]));
            })
            .ok_or(WgpuRenderError::Capacity("3D packed scalar textures"))?;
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
            label: Some("nara_pbr_scalar_layers"),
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

#[cfg(test)]
impl ImageBindings {
    /// Finds the cached material bind group that references this frame image.
    pub(super) fn frame_image_group(&self, view: &wgpu::TextureView) -> Option<&wgpu::BindGroup> {
        self.materials.iter().find_map(|(key, binding)| {
            key.frame_views
                .iter()
                .flatten()
                .any(|target| target == view)
                .then_some(&binding.group)
        })
    }
}
