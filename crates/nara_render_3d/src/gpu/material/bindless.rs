use super::*;
use crate::gpu::GpuResult;
use crate::gpu::bindings;
use crate::gpu::instances::MaterialTable;
use nara_render_core::gpu::{
    BINDLESS_RESERVED_TEXTURE_SLOTS, BINDLESS_SLOT_WHITE, BindlessLeanSlots, BindlessTextureTable,
    GpuContext, StaticSamplerPalette, pack_bindless_slot,
};
use std::collections::HashSet;

const SLOT_STRIDE: u64 = size_of::<BindlessLeanSlots>() as u64;
const SLOT_LABEL: &str = "nara_lean_material_slots";

pub(in crate::gpu) fn bindless_limits(gpu: &GpuContext) -> Option<(u32, u32)> {
    let limits = crate::gpu::binding_budget::limits(gpu);
    gpu.capabilities()
        .material_submission
        .bindless_material_limits()
        .filter(|_| {
            crate::gpu::pipeline::bindless_requirements()
                .check(&limits)
                .is_ok()
        })
}

/// One decision per surface slot shared by camera, shadow, replay and probe draws.
#[derive(Default)]
pub(in crate::gpu) struct BindlessPlan {
    admitted: Vec<bool>,
    pub(in crate::gpu) rebatch: bool,
    stats: crate::gpu::BindlessAdmissionStats,
    hashes: HashSet<ImageContentHash>,
    samplers: HashSet<SamplerDescriptor>,
}

impl BindlessPlan {
    // Resolution may reject slots per target. Keep the planning scratch in the world cache.
    pub(in crate::gpu) fn copy_admission_from(&mut self, plan: &Self) {
        self.admitted.clone_from(&plan.admitted);
        self.samplers.clone_from(&plan.samplers);
        self.stats = plan.stats;
        self.rebatch = false;
    }

    /// Returns the replacement capacity for a changed payload, or None to reuse the buffer.
    pub(in crate::gpu) fn slot_allocation(
        required_slots: u64,
        capacity_slots: u64,
        written: Option<u64>,
        frame: u64,
        limits: &wgpu::Limits,
    ) -> GpuResult<Option<u64>> {
        let max_slots = limits
            .max_buffer_size
            .min(limits.max_storage_buffer_binding_size)
            / SLOT_STRIDE;
        if required_slots > max_slots {
            return Err(WgpuRenderError::Capacity(SLOT_LABEL));
        }
        // Queue writes precede submission. Never overwrite an earlier target's payload.
        if written != Some(frame) && required_slots <= capacity_slots {
            return Ok(None);
        }
        let grown = required_slots.max(64).next_power_of_two();
        Ok(Some(capacity_slots.max(grown).min(max_slots)))
    }

    pub(in crate::gpu) fn contains(&self, slot: usize) -> bool {
        self.admitted.get(slot).copied().unwrap_or(false)
    }

    pub(in crate::gpu) fn stats(&self) -> crate::gpu::BindlessAdmissionStats {
        self.stats
    }

    pub(in crate::gpu) fn plan(&mut self, materials: &MaterialTable, limits: Option<(u32, u32)>) {
        self.rebatch = false;
        self.admitted.clear();
        self.hashes.clear();
        self.samplers.clear();
        self.stats = Default::default();
        let Some((textures, samplers)) = limits else {
            self.stats.fallback_unsupported_device =
                materials.entries.iter().filter(|e| e.is_some()).count();
            return;
        };
        self.stats.texture_capacity = textures;
        self.stats.sampler_capacity = samplers;
        self.samplers.insert(SamplerDescriptor::default());
        self.admitted.extend(materials.entries.iter().map(|entry| {
            let Some(material) = entry else { return false };
            let slots = &material.images.slots[..5];
            if material.custom.is_some()
                || material.mtoon.is_some()
                || material.tier() != MaterialLayoutTier::LeanPbr
            {
                self.stats.fallback_non_lean += 1;
                return false;
            }
            if slots.iter().any(|s| s.target.is_some()) {
                self.stats.fallback_render_target += 1;
                return false;
            }
            // Track only this material's insertions, including repeated maps shared by slots.
            let mut added_images = [None; 5];
            let mut added_samplers = [None; 5];
            for (i, slot) in slots.iter().enumerate() {
                if let Some(image) = &slot.image
                    && self.hashes.insert(image.content_hash())
                {
                    added_images[i] = Some(image.content_hash());
                }
                if self.samplers.insert(slot.sampler) {
                    added_samplers[i] = Some(slot.sampler);
                }
            }
            let textures_fit =
                self.hashes.len() + BINDLESS_RESERVED_TEXTURE_SLOTS as usize <= textures as usize;
            let samplers_fit = self.samplers.len() <= samplers as usize;
            if textures_fit && samplers_fit {
                self.stats.admitted += 1;
                return true;
            }
            if !textures_fit {
                self.stats.fallback_texture_overflow += 1;
            } else {
                self.stats.fallback_sampler_overflow += 1;
            }
            for hash in added_images.into_iter().flatten() {
                self.hashes.remove(&hash);
            }
            for sampler in added_samplers.into_iter().flatten() {
                self.samplers.remove(&sampler);
            }
            false
        }));
        self.stats.active_textures =
            (self.hashes.len() as u32).saturating_add(BINDLESS_RESERVED_TEXTURE_SLOTS);
        self.stats.active_samplers = self.samplers.len() as u32;
    }
}

pub(super) struct BindlessMaterialState {
    textures: BindlessTextureTable,
    samplers: StaticSamplerPalette,
    slots: Vec<BindlessLeanSlots>,
    scratch: Vec<BindlessLeanSlots>,
    buffer: Option<wgpu::Buffer>,
    group: Option<(u64, u64, wgpu::BindGroup)>,
    written: Option<u64>,
    #[cfg(test)]
    rebuilds: usize,
    #[cfg(test)]
    uploads: usize,
}

impl BindlessMaterialState {
    fn new(
        context: &mut RenderPassContext<'_>,
        (textures, samplers): (u32, u32),
    ) -> GpuResult<Self> {
        let fixed = [
            context.white_image()?,
            context.sampled_image(static_fallback_asset(FallbackTexture::FlatNormal))?,
            context.sampled_image(static_fallback_asset(FallbackTexture::Black))?,
        ];
        Ok(Self {
            textures: BindlessTextureTable::new(textures, fixed),
            samplers: StaticSamplerPalette::new(samplers, |s| context.image_sampler(s)),
            slots: Vec::new(),
            scratch: Vec::new(),
            buffer: None,
            group: None,
            written: None,
            #[cfg(test)]
            rebuilds: 0,
            #[cfg(test)]
            uploads: 0,
        })
    }

    pub(super) fn begin_frame(&mut self, frame: u64) {
        self.textures.begin_frame(frame, 120);
        if self
            .group
            .as_ref()
            .is_some_and(|g| g.0 != self.textures.revision())
        {
            self.group = None;
        }
        #[cfg(test)]
        {
            self.rebuilds = 0;
            self.uploads = 0;
        }
    }

    fn resolve(
        &mut self,
        context: &mut RenderPassContext<'_>,
        views: &mut HashMap<Option<ImageContentHash>, CachedImageView>,
        materials: &MaterialTable,
        plan: &mut BindlessPlan,
        frame: u64,
    ) -> GpuResult {
        // Rebuild a saturated palette only when the new admitted set cannot fit.
        if !self.samplers.fits(&plan.samplers) {
            self.samplers = StaticSamplerPalette::new(self.samplers.max_samplers(), |s| {
                context.image_sampler(s)
            });
            self.group = None;
        }
        self.scratch.clear();
        self.scratch
            .resize(plan.admitted.len(), BindlessLeanSlots::default());
        'material: for (i, row) in self.scratch.iter_mut().enumerate() {
            if !plan.contains(i) {
                continue;
            }
            let images = &materials.get(i).images;
            for (word, slot) in row.slots.iter_mut().zip(&images.slots) {
                let tex = if let Some(image) = &slot.image {
                    let hash = image.content_hash();
                    let (view, id, revision) =
                        ImageBindings::cache_view(views, context, Some(hash), Some(image))?;
                    let Some(index) = self.textures.acquire(hash, view, *id, *revision, frame)
                    else {
                        plan.admitted[i] = false;
                        plan.rebatch = true;
                        plan.stats.admitted = plan.stats.admitted.saturating_sub(1);
                        plan.stats.fallback_texture_overflow += 1;
                        continue 'material;
                    };
                    index
                } else {
                    BINDLESS_SLOT_WHITE
                };
                let Some(sampler) = self
                    .samplers
                    .acquire(slot.sampler, |s| context.image_sampler(s))
                else {
                    plan.admitted[i] = false;
                    plan.rebatch = true;
                    plan.stats.admitted = plan.stats.admitted.saturating_sub(1);
                    plan.stats.fallback_sampler_overflow += 1;
                    continue 'material;
                };
                *word = pack_bindless_slot(tex, sampler);
            }
        }
        Ok(())
    }

    fn upload(
        &mut self,
        context: &mut RenderPassContext<'_>,
        layout: &wgpu::BindGroupLayout,
        frame: u64,
    ) -> GpuResult {
        if self.slots != self.scratch {
            let required_slots = self.scratch.len() as u64;
            let capacity_slots = self.buffer.as_ref().map_or(0, |b| b.size() / SLOT_STRIDE);
            if let Some(slots) = BindlessPlan::slot_allocation(
                required_slots,
                capacity_slots,
                self.written,
                frame,
                &context.device.limits(),
            )? {
                self.buffer = Some(bindings::buffer(
                    context,
                    SLOT_LABEL,
                    slots * SLOT_STRIDE,
                    bindings::STORAGE_UPLOAD,
                ));
                self.group = None;
            }
            context.write_buffer(
                self.buffer
                    .as_ref()
                    .ok_or(WgpuRenderError::Capacity("missing bindless slot buffer"))?,
                0,
                bytemuck::cast_slice(&self.scratch),
            );
            std::mem::swap(&mut self.slots, &mut self.scratch);
            #[cfg(test)]
            {
                self.uploads += 1;
            }
        }
        self.written = Some(frame);
        let revisions = (self.textures.revision(), self.samplers.revision());
        if self.group.as_ref().is_some_and(|g| (g.0, g.1) == revisions) {
            return Ok(());
        }
        let mut views = Vec::new();
        self.textures.collect_views(&mut views);
        let group = bind_group(
            context.device,
            "nara_lean_bindless",
            layout,
            &[
                binding(0, wgpu::BindingResource::TextureViewArray(&views)),
                binding(
                    1,
                    wgpu::BindingResource::SamplerArray(&self.samplers.sampler_refs()),
                ),
                binding(
                    2,
                    self.buffer
                        .as_ref()
                        .ok_or(WgpuRenderError::Capacity("missing bindless slot buffer"))?
                        .as_entire_binding(),
                ),
            ],
        );
        self.group = Some((revisions.0, revisions.1, group));
        #[cfg(test)]
        {
            self.rebuilds += 1;
        }
        Ok(())
    }
}

impl ImageBindings {
    pub(in crate::gpu) fn prepare_bindless(
        &mut self,
        context: &mut RenderPassContext<'_>,
        materials: &MaterialTable,
        plan: &mut BindlessPlan,
        layout: Option<&wgpu::BindGroupLayout>,
        frame: u64,
    ) -> GpuResult {
        let Some(layout) = layout.filter(|_| plan.admitted.contains(&true)) else {
            return Ok(());
        };
        let limits = bindless_limits(context.gpu_context()).ok_or(WgpuRenderError::DeviceLost)?;
        let state = match &mut self.bindless {
            Some(state) => state,
            None => self
                .bindless
                .insert(BindlessMaterialState::new(context, limits)?),
        };
        state.resolve(context, &mut self.views, materials, plan, frame)?;
        state.upload(context, layout, frame)
    }

    pub(in crate::gpu) fn bindless_group(&self) -> GpuResult<wgpu::BindGroup> {
        self.bindless
            .as_ref()
            .and_then(|s| s.group.as_ref())
            .map(|g| g.2.clone())
            .ok_or(WgpuRenderError::DeviceLost)
    }

    #[cfg(test)]
    pub(in crate::gpu) fn bindless_slot_buffer(&self) -> Option<&wgpu::Buffer> {
        self.bindless.as_ref()?.buffer.as_ref()
    }

    #[cfg(test)]
    pub(in crate::gpu) fn bindless_stats(&self) -> Option<[usize; 4]> {
        self.bindless.as_ref().map(|s| {
            [
                s.rebuilds,
                s.uploads,
                s.textures.active_texture_count(),
                s.samplers.len(),
            ]
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bindless_slot_growth_caps_at_whole_slots_under_both_device_limits() {
        let stride = size_of::<BindlessLeanSlots>() as u64;
        let cap = 77 * stride + stride - 1;
        for (buffer, storage) in [(cap, 2 * cap), (2 * cap, cap)] {
            let limits = wgpu::Limits {
                max_buffer_size: buffer,
                max_storage_buffer_binding_size: storage,
                ..Default::default()
            };
            let allocate =
                |required| BindlessPlan::slot_allocation(required, 64, Some(1), 2, &limits);
            assert_eq!(allocate(77).unwrap(), Some(77));
            assert!(matches!(
                allocate(78),
                Err(WgpuRenderError::Capacity("nara_lean_material_slots"))
            ));
        }
    }

    #[test]
    fn bindless_changed_payload_isolated_from_earlier_target_in_same_frame() {
        // A changed payload needs its own buffer even if the first target only reused
        // last frame's bytes. The replacement retains headroom for the next frame.
        let limits = wgpu::Limits::default();
        let allocate = |required, frame| {
            BindlessPlan::slot_allocation(required, 512, Some(91), frame, &limits)
        };
        assert_eq!(allocate(502, 91).unwrap(), Some(512));
        assert_eq!(allocate(4, 91).unwrap(), Some(512));
        assert_eq!(allocate(4, 92).unwrap(), None);
        assert_eq!(allocate(505, 92).unwrap(), None);
    }
}
